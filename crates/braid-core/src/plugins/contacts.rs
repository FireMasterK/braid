//! Contacts vCard sync.
//!
//! The phone owns the address book; braid keeps a SQLite-format cache so the
//! messaging UI can show names and the contact chooser works
//! offline. Sync is a two-step dance: ask for the uid index, then fetch only the
//! vCards whose timestamps changed.

use std::collections::BTreeMap;

use anyhow::Result;
use async_trait::async_trait;
use base64::Engine;
use braid_desktop::contacts_from_vcards;
use braid_proto::{
    ContactsRequestAllUidsTimestamps, ContactsRequestVcardsByUid, ContactsResponseUidsTimestamps,
    ContactsResponseVcards, Packet,
};

use crate::plugin::{Plugin, PluginContext, PluginMetadata};

static METADATA: PluginMetadata = PluginMetadata {
    id: "contacts",
    name: "Contacts",
    description: "Mirror the phone's address book for messaging.",
    incoming: &[
        "kdeconnect.contacts.response_uids_timestamps",
        "kdeconnect.contacts.response_vcards",
    ],
    outgoing: &[
        "kdeconnect.contacts.request_all_uids_timestamps",
        "kdeconnect.contacts.request_vcards_by_uid",
    ],
    default_enabled: true,
};

/// Contact synchronisation.
#[derive(Debug, Default)]
pub struct ContactsPlugin {
    /// The timestamp last seen for each uid, so only changes are fetched.
    timestamps: std::sync::Mutex<BTreeMap<String, i64>>,
}

impl ContactsPlugin {
    /// A plugin with an empty index.
    pub fn new() -> Self {
        Self::default()
    }

    /// Ask the phone for the full uid/timestamp index.
    ///
    /// The answer drives the vCard fetch, so this is what the UI's "refresh"
    /// button sends.
    pub async fn request_index(&self, ctx: &PluginContext) -> Result<()> {
        ctx.send(
            "kdeconnect.contacts.request_all_uids_timestamps",
            &ContactsRequestAllUidsTimestamps::default(),
        )
        .await
    }

    /// Ask the phone for specific vCards by uid.
    pub async fn request_vcards(&self, ctx: &PluginContext, uids: Vec<String>) -> Result<()> {
        if uids.is_empty() {
            return Ok(());
        }
        ctx.send("kdeconnect.contacts.request_vcards_by_uid", &ContactsRequestVcardsByUid { uids })
            .await
    }
}

#[async_trait]
impl Plugin for ContactsPlugin {
    fn metadata(&self) -> &'static PluginMetadata {
        &METADATA
    }

    async fn on_connected(&self, ctx: &PluginContext) -> Result<()> {
        self.request_index(ctx).await
    }

    async fn handle(&self, ctx: &PluginContext, packet: Packet) -> Result<()> {
        if packet.is("kdeconnect.contacts.response_uids_timestamps") {
            let response: ContactsResponseUidsTimestamps =
                serde_json::from_value(serde_json::Value::Object(packet.body))?;

            let mut wanted = Vec::new();
            {
                let mut timestamps = self
                    .timestamps
                    .lock()
                    .map_err(|_| anyhow::anyhow!("contact index poisoned"))?;
                for uid in &response.uids {
                    let remote = response.timestamp(uid).unwrap_or(0);
                    if timestamps.get(uid).copied().unwrap_or(-1) != remote {
                        wanted.push(uid.clone());
                        timestamps.insert(uid.clone(), remote);
                    }
                }
                timestamps.retain(|uid, _| response.uids.contains(uid));
            }

            if !wanted.is_empty() {
                ctx.send(
                    "kdeconnect.contacts.request_vcards_by_uid",
                    &ContactsRequestVcardsByUid { uids: wanted },
                )
                .await?;
            }
            return Ok(());
        }

        let response: ContactsResponseVcards =
            serde_json::from_value(serde_json::Value::Object(packet.body))?;

        let engine = base64::engine::general_purpose::STANDARD;
        let pairs: Vec<(String, String)> = response
            .pairs()
            .filter_map(|(uid, encoded)| {
                let decoded = engine.decode(encoded.trim()).ok()?;
                Some((uid.to_string(), String::from_utf8(decoded).ok()?))
            })
            .collect();

        if pairs.is_empty() {
            return Ok(());
        }
        let contacts = contacts_from_vcards(&pairs);
        let count = contacts.len();
        ctx.services.store.replace_contacts(&contacts).await?;
        tracing::debug!(count, "updated the contact cache");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn asks_for_the_index_on_connect() {
        let (ctx, _device, packets, _events) = crate::plugin::testing::context("contacts").await;
        ContactsPlugin::new().on_connected(&ctx).await.unwrap();
        let packet = packets.recv().await.unwrap();
        assert_eq!(packet.packet_type, "kdeconnect.contacts.request_all_uids_timestamps");
    }

    #[tokio::test]
    async fn new_uids_are_requested() {
        let (ctx, _device, packets, _events) =
            crate::plugin::testing::context("contacts-request").await;
        let plugin = ContactsPlugin::new();
        let packet = Packet::parse(
            br#"{"id":1,"type":"kdeconnect.contacts.response_uids_timestamps","body":{
                "uids":["a","b"],"a":100,"b":200}}"#,
        )
        .unwrap();
        plugin.handle(&ctx, packet).await.unwrap();
        let packet = packets.recv().await.unwrap();
        assert_eq!(packet.packet_type, "kdeconnect.contacts.request_vcards_by_uid");
        let uids = packet.get("uids").and_then(|v| v.as_array()).unwrap();
        assert_eq!(uids.len(), 2);
    }

    #[tokio::test]
    async fn unchanged_uids_are_not_refetched() {
        let (ctx, _device, packets, _events) =
            crate::plugin::testing::context("contacts-cache").await;
        let plugin = ContactsPlugin::new();
        let body = serde_json::json!({"uids": ["a"], "a": 100});
        for _ in 0..2 {
            let packet = Packet::with_body(
                "kdeconnect.contacts.response_uids_timestamps",
                body.as_object().unwrap().clone(),
            );
            plugin.handle(&ctx, packet).await.unwrap();
        }
        assert!(packets.try_recv().is_ok());
        assert!(packets.try_recv().is_err());
    }

    #[tokio::test]
    async fn vcards_are_base64_decoded_into_the_cache() {
        let (ctx, _device, packets, _events) =
            crate::plugin::testing::context("contacts-vcards").await;
        let plugin = ContactsPlugin::new();
        let vcard = "BEGIN:VCARD\nFN:Alice\nTEL:+15550001\nEND:VCARD";
        let encoded = base64::engine::general_purpose::STANDARD.encode(vcard);
        let packet = Packet::with_body(
            "kdeconnect.contacts.response_vcards",
            serde_json::json!({"uids": ["uid-1"], "vcards": [encoded]})
                .as_object()
                .unwrap()
                .clone(),
        );
        plugin.handle(&ctx, packet).await.unwrap();

        let contacts = ctx.services.store.contacts().await.unwrap();
        assert_eq!(contacts.len(), 1);
        assert_eq!(contacts[0].name, "Alice");
        assert_eq!(contacts[0].uid, "uid-1");
        assert!(packets.try_recv().is_err());
    }
}
