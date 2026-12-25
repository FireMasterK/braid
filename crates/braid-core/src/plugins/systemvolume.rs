//! `kdeconnect.systemvolume` — let a phone control the desktop's audio sinks.
//!
//! The phone asks with `kdeconnect.systemvolume.request` and braid answers with
//! one `kdeconnect.systemvolume` packet carrying a `sinkList`, then accepts
//! requests carrying `name` plus `volume`, `muted` or `enabled`.
//!
//! Volume on this wire is raw, in units of `maxVolume` (PulseAudio's
//! `PA_VOLUME_NORM`, 65536), not a percentage. Conversion happens only at the
//! [`SinkProvider`](braid_desktop::SinkProvider) boundary.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use braid_desktop::Sink;
use braid_proto::{
    Packet, SYSTEM_VOLUME_MAX, SystemVolume, SystemVolumeList, SystemVolumeRequest, percent_to_raw,
    raw_to_percent,
};
use tokio::sync::Mutex;

use crate::manager::ManagerEvent;
use crate::plugin::{Plugin, PluginContext, PluginMetadata};

static METADATA: PluginMetadata = PluginMetadata {
    id: "systemvolume",
    name: "System volume",
    description: "Control the desktop's audio volume from the phone, and the phone's from here.",
    incoming: &["kdeconnect.systemvolume", "kdeconnect.systemvolume.request"],
    outgoing: &["kdeconnect.systemvolume", "kdeconnect.systemvolume.request"],
    default_enabled: true,
};

/// One sink as the phone reported it.
///
/// Volume is kept raw, in units of [`RemoteSink::max_volume`], so a control
/// request can be scaled exactly the way the peer expects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteSink {
    /// Sink name.
    pub name: String,
    /// Human readable description.
    pub description: String,
    /// Raw volume.
    pub volume: i64,
    /// The sink's maximum raw volume.
    pub max_volume: i64,
    /// Whether the sink is muted.
    pub muted: bool,
    /// Whether the sink is the phone's default output.
    pub enabled: bool,
}

impl RemoteSink {
    fn from_proto(sink: SystemVolume) -> Option<Self> {
        Some(Self {
            name: sink.name?,
            description: sink.description.unwrap_or_default(),
            volume: sink.volume.unwrap_or(0).max(0),
            max_volume: sink.max_volume.unwrap_or(SYSTEM_VOLUME_MAX).max(1),
            muted: sink.muted.unwrap_or(false),
            enabled: sink.enabled.unwrap_or(false),
        })
    }

    /// Volume as a percentage, for D-Bus and the UI.
    pub fn volume_percent(&self) -> i64 {
        raw_to_percent(self.volume, self.max_volume)
    }

    fn apply(&mut self, update: SystemVolume) {
        if let Some(description) = update.description {
            self.description = description;
        }
        if let Some(max_volume) = update.max_volume {
            self.max_volume = max_volume.max(1);
        }
        if let Some(volume) = update.volume {
            self.volume = volume.clamp(0, self.max_volume);
        }
        if let Some(muted) = update.muted {
            self.muted = muted;
        }
        if let Some(enabled) = update.enabled {
            self.enabled = enabled;
        }
    }
}

/// Audio sink control.
#[derive(Debug, Default, Clone)]
pub struct SystemVolumePlugin {
    /// The phone's sinks, keyed by device id.
    remote: Arc<Mutex<HashMap<String, Vec<RemoteSink>>>>,
}

impl SystemVolumePlugin {
    /// A plugin with an empty remote cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// The sinks a phone last advertised.
    pub async fn remote_sinks(&self, device_id: &str) -> Vec<RemoteSink> {
        self.remote.lock().await.get(device_id).cloned().unwrap_or_default()
    }

    /// Set one sink's volume and/or mute state locally.
    ///
    /// `volume` is a percentage; the wire conversion happens in
    /// [`Self::handle`].
    pub async fn set(
        &self,
        ctx: &PluginContext,
        name: String,
        volume: Option<i64>,
        muted: Option<bool>,
    ) -> Result<()> {
        if let Some(volume) = volume {
            ctx.services.sinks.set_volume(&name, volume).await?;
        }
        if let Some(muted) = muted {
            ctx.services.sinks.set_muted(&name, muted).await?;
        }
        Ok(())
    }

    /// Make one sink the default output.
    pub async fn set_default(&self, ctx: &PluginContext, name: &str) -> Result<()> {
        ctx.services.sinks.set_default_sink(name).await
    }

    /// Send the complete sink list in one packet.
    async fn send_sinks(&self, ctx: &PluginContext) -> Result<()> {
        let sinks = ctx.services.sinks.sinks().await?;
        ctx.send("kdeconnect.systemvolume", &sink_list(sinks)).await
    }

    /// Send a full local sink list to every phone that can display one.
    pub async fn publish_list(&self, contexts: &[PluginContext], sinks: Vec<Sink>) {
        let body = sink_list(sinks);
        for ctx in contexts {
            if ctx.device.is_paired().await
                && ctx.peer_supports("kdeconnect.systemvolume").await
                && let Err(error) = ctx.send("kdeconnect.systemvolume", &body).await
            {
                tracing::debug!(%error, "publishing the audio sink list failed");
            }
        }
    }

    /// Send one changed local sink to every phone that can display it.
    pub async fn publish_update(&self, contexts: &[PluginContext], sink: Sink) {
        let body = SystemVolume::update(
            sink.name,
            sink.description,
            percent_to_raw(sink.volume, SYSTEM_VOLUME_MAX),
            SYSTEM_VOLUME_MAX,
            sink.muted,
        );
        for ctx in contexts {
            if ctx.device.is_paired().await
                && ctx.peer_supports("kdeconnect.systemvolume").await
                && let Err(error) = ctx.send("kdeconnect.systemvolume", &body).await
            {
                tracing::debug!(%error, "publishing an audio sink update failed");
            }
        }
    }

    /// Send the desktop's sinks to the peer, so a phone can control them.
    ///
    /// The phone normally asks for these itself; this is the same answer, for
    /// when the UI wants to push a fresh list.
    pub async fn advertise(&self, ctx: &PluginContext) -> Result<()> {
        self.send_sinks(ctx).await
    }

    /// Ask the phone for its sink list.
    pub async fn request_remote(&self, ctx: &PluginContext) -> Result<()> {
        ctx.send("kdeconnect.systemvolume.request", &SystemVolumeRequest::request_list()).await
    }

    /// Control one of the phone's sinks.
    ///
    /// `volume` is a percentage. It is scaled by the `maxVolume` the phone
    /// advertised for that sink, not by our own constant, because a phone
    /// may not use `PA_VOLUME_NORM`.
    pub async fn control_remote(
        &self,
        ctx: &PluginContext,
        name: String,
        volume: Option<i64>,
        muted: Option<bool>,
        default: bool,
    ) -> Result<()> {
        if volume.is_none() && muted.is_none() && !default {
            return Ok(());
        }

        let device_id = ctx.device_id().await;
        let max_volume = self
            .remote
            .lock()
            .await
            .get(&device_id)
            .and_then(|sinks| sinks.iter().find(|sink| sink.name == name))
            .map_or(SYSTEM_VOLUME_MAX, |sink| sink.max_volume);
        let request = SystemVolumeRequest {
            name: Some(name),
            volume: volume.map(|volume| percent_to_raw(volume, max_volume)),
            muted,
            enabled: default.then_some(true),
            request_sinks: None,
        };
        ctx.send("kdeconnect.systemvolume.request", &request).await
    }

    /// Replace the cached sinks for one phone and tell the desktop.
    async fn cache_list(&self, ctx: &PluginContext, list: SystemVolumeList) {
        let device_id = ctx.device_id().await;
        let sinks: Vec<RemoteSink> =
            list.sink_list.into_iter().filter_map(RemoteSink::from_proto).collect();
        self.remote.lock().await.insert(device_id.clone(), sinks);
        ctx.emit(ManagerEvent::SystemVolumeChanged { device_id }).await;
    }

    /// Merge one sink update into the cache and tell the desktop.
    ///
    /// A phone that sends an update before its list (or after a reconnect) gets
    /// asked for the full list instead, so the UI never shows a lone row.
    async fn cache_update(&self, ctx: &PluginContext, update: SystemVolume) -> Result<()> {
        let Some(name) = update.name.clone() else {
            return Ok(());
        };
        let device_id = ctx.device_id().await;

        let mut cache = self.remote.lock().await;
        let Some(sinks) = cache.get_mut(&device_id) else {
            drop(cache);
            self.request_remote(ctx).await?;
            return Ok(());
        };
        let Some(index) = sinks.iter().position(|sink| sink.name == name) else {
            drop(cache);
            self.request_remote(ctx).await?;
            return Ok(());
        };
        if update.enabled == Some(true) {
            for (other, sink) in sinks.iter_mut().enumerate() {
                if other != index {
                    sink.enabled = false;
                }
            }
        }
        sinks[index].apply(update);
        drop(cache);

        ctx.emit(ManagerEvent::SystemVolumeChanged { device_id }).await;
        Ok(())
    }

    async fn drop_remote(&self, ctx: &PluginContext) {
        let device_id = ctx.device_id().await;
        if self.remote.lock().await.remove(&device_id).is_some() {
            ctx.emit(ManagerEvent::SystemVolumeChanged { device_id }).await;
        }
    }

    /// Apply a request that names one sink.
    ///
    /// Returns `true` when the sink existed. An unknown name is not an error:
    /// the peer may have a stale list, so we resend ours and let it recover.
    async fn apply_request(
        &self,
        ctx: &PluginContext,
        request: SystemVolumeRequest,
    ) -> Result<bool> {
        let Some(name) = request.name else {
            return Ok(false);
        };

        let sinks = ctx.services.sinks.sinks().await?;
        if !sinks.iter().any(|sink| sink.name == name) {
            tracing::debug!(%name, "systemvolume request for an unknown sink; resending the list");
            self.send_sinks(ctx).await?;
            return Ok(false);
        }

        let volume = request.volume.map(|volume| raw_to_percent(volume, SYSTEM_VOLUME_MAX));
        self.set(ctx, name.clone(), volume, request.muted).await?;

        // The protocol only ever sends `enabled: true`; there is no way to ask
        // for "not default", because some other sink must be default.
        if request.enabled == Some(true) {
            self.set_default(ctx, &name).await?;
        }
        Ok(true)
    }

    async fn handle_request(
        &self,
        ctx: &PluginContext,
        request: SystemVolumeRequest,
    ) -> Result<()> {
        // Presence of `name` wins: some clients include `requestSinks` on every
        // packet, and older braid versions defaulted it to true, which turned
        // every control command into a list request.
        if request.name.is_some() {
            self.apply_request(ctx, request).await?;
            return Ok(());
        }

        if request.request_sinks == Some(true) {
            self.send_sinks(ctx).await?;
        }
        Ok(())
    }
}

/// The wire form of a desktop sink list.
fn sink_list(sinks: Vec<Sink>) -> SystemVolumeList {
    SystemVolumeList::new(
        sinks
            .into_iter()
            .map(|sink| {
                SystemVolume::sink(
                    sink.name,
                    sink.description,
                    percent_to_raw(sink.volume, SYSTEM_VOLUME_MAX),
                    SYSTEM_VOLUME_MAX,
                    sink.muted,
                    sink.enabled,
                )
            })
            .collect(),
    )
}

#[async_trait]
impl Plugin for SystemVolumePlugin {
    fn metadata(&self) -> &'static PluginMetadata {
        &METADATA
    }

    async fn handle(&self, ctx: &PluginContext, packet: Packet) -> Result<()> {
        // Unpaired devices must not be able to change what the desktop plays.
        if !ctx.device.is_paired().await {
            tracing::debug!(
                packet_type = packet.type_(),
                "ignoring systemvolume from an unpaired device"
            );
            return Ok(());
        }

        if packet.is("kdeconnect.systemvolume.request") {
            let request: SystemVolumeRequest =
                serde_json::from_value(serde_json::Value::Object(packet.body))?;
            return self.handle_request(ctx, request).await;
        }

        // The peer's own sinks: either a complete `sinkList` or one update.
        let body = serde_json::Value::Object(packet.body);
        if body.get("sinkList").is_some() {
            let list: SystemVolumeList = serde_json::from_value(body)?;
            self.cache_list(ctx, list).await;
            return Ok(());
        }
        let update: SystemVolume = serde_json::from_value(body)?;
        self.cache_update(ctx, update).await
    }

    async fn on_connected(&self, ctx: &PluginContext) -> Result<()> {
        if !ctx.device.is_paired().await {
            return Ok(());
        }

        // Ask the peer for its sinks if it can receive a request. A phone that
        // only controls this desktop advertises `kdeconnect.systemvolume`
        // instead and has nothing to answer with.
        if ctx.peer_supports("kdeconnect.systemvolume.request").await
            && let Err(error) = self.request_remote(ctx).await
        {
            tracing::debug!(%error, "asking the phone for its audio sinks failed");
        }

        // Tell the peer what the desktop has, without waiting to be asked. A
        // peer that only lists sinks may not accept a sink list at all.
        if ctx.peer_supports("kdeconnect.systemvolume").await
            && let Err(error) = self.advertise(ctx).await
        {
            tracing::debug!(%error, "advertising desktop audio sinks failed");
        }
        Ok(())
    }

    async fn on_disconnected(&self, ctx: &PluginContext) {
        self.drop_remote(ctx).await;
    }

    async fn on_unpaired(&self, ctx: &PluginContext) {
        self.drop_remote(ctx).await;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use braid_desktop::{Sink, SinkProvider};
    use tokio::sync::Mutex;

    use super::*;
    use crate::pairing::PairState;
    use crate::services::DesktopServices;

    #[derive(Debug, Default)]
    struct FakeState {
        sinks: Vec<Sink>,
        volume_calls: Vec<(String, i64)>,
        mute_calls: Vec<(String, bool)>,
        default_calls: Vec<String>,
    }

    #[derive(Debug, Clone, Default)]
    struct FakeSinks {
        state: Arc<Mutex<FakeState>>,
    }

    impl FakeSinks {
        fn new(sinks: Vec<Sink>) -> Self {
            Self { state: Arc::new(Mutex::new(FakeState { sinks, ..FakeState::default() })) }
        }

        async fn state(&self) -> tokio::sync::MutexGuard<'_, FakeState> {
            self.state.lock().await
        }
    }

    #[async_trait]
    impl SinkProvider for FakeSinks {
        async fn sinks(&self) -> Result<Vec<Sink>> {
            Ok(self.state.lock().await.sinks.clone())
        }

        async fn set_volume(&self, name: &str, volume: i64) -> Result<()> {
            let mut state = self.state.lock().await;
            state.volume_calls.push((name.to_owned(), volume));
            if let Some(sink) = state.sinks.iter_mut().find(|sink| sink.name == name) {
                sink.volume = volume;
            }
            Ok(())
        }

        async fn set_muted(&self, name: &str, muted: bool) -> Result<()> {
            let mut state = self.state.lock().await;
            state.mute_calls.push((name.to_owned(), muted));
            if let Some(sink) = state.sinks.iter_mut().find(|sink| sink.name == name) {
                sink.muted = muted;
            }
            Ok(())
        }

        async fn set_default_sink(&self, name: &str) -> Result<()> {
            let mut state = self.state.lock().await;
            state.default_calls.push(name.to_owned());
            for sink in &mut state.sinks {
                sink.enabled = sink.name == name;
            }
            Ok(())
        }
    }

    fn two_sinks() -> Vec<Sink> {
        vec![
            Sink {
                name: "speakers".into(),
                description: "Built-in Speakers".into(),
                volume: 60,
                muted: false,
                enabled: true,
            },
            Sink {
                name: "headphones".into(),
                description: "Headphones".into(),
                volume: 25,
                muted: true,
                enabled: false,
            },
        ]
    }

    async fn context(
        name: &str,
        sinks: FakeSinks,
        paired: bool,
        peer_capabilities: &[&str],
    ) -> (
        PluginContext,
        Arc<crate::device::RemoteDevice>,
        crossfire::AsyncRx<crossfire::mpsc::Array<Packet>>,
        crossfire::MAsyncRx<crossfire::mpmc::Array<ManagerEvent>>,
    ) {
        let mut services = DesktopServices::null(
            std::env::temp_dir().join(format!("braid-systemvolume-test-{name}")),
        )
        .await
        .unwrap();
        services.sinks = Arc::new(sinks);
        let (ctx, device, packets, events) =
            crate::plugin::testing::context_with_services(name, services).await;

        if paired {
            device.set_pairing(PairState::Paired).await;
        }
        let mut identity = device.identity().await;
        identity.incoming_capabilities =
            peer_capabilities.iter().map(|capability| (*capability).to_owned()).collect();
        device.set_identity(identity).await;

        (ctx, device, packets, events)
    }

    fn control(name: &str, fields: serde_json::Value) -> Packet {
        let mut packet = Packet::new("kdeconnect.systemvolume.request");
        packet.set("name", serde_json::json!(name));
        for (key, value) in fields.as_object().unwrap() {
            packet.set(key, value.clone());
        }
        packet
    }

    #[tokio::test]
    async fn a_list_request_is_answered_with_one_sink_list_packet() {
        let (ctx, _device, packets, _events) = context(
            "systemvolume-list",
            FakeSinks::new(two_sinks()),
            true,
            &["kdeconnect.systemvolume.request"],
        )
        .await;

        let mut packet = Packet::new("kdeconnect.systemvolume.request");
        packet.set("requestSinks", serde_json::json!(true));
        SystemVolumePlugin::new().handle(&ctx, packet).await.unwrap();

        let reply = packets.recv().await.unwrap();
        assert_eq!(reply.packet_type, "kdeconnect.systemvolume");
        let sinks = reply.get("sinkList").and_then(|value| value.as_array()).unwrap();
        assert_eq!(sinks.len(), 2);
        assert_eq!(sinks[0]["name"], "speakers");
        assert_eq!(sinks[0]["description"], "Built-in Speakers");
        assert_eq!(sinks[0]["volume"], percent_to_raw(60, SYSTEM_VOLUME_MAX));
        assert_eq!(sinks[0]["maxVolume"], SYSTEM_VOLUME_MAX);
        assert_eq!(sinks[0]["muted"], false);
        assert_eq!(sinks[0]["enabled"], true);
        assert_eq!(sinks[1]["enabled"], false);
        assert!(packets.try_recv().is_err(), "sinks must be sent in one packet");
    }

    #[tokio::test]
    async fn volume_and_mute_requests_reach_the_provider() {
        let sinks = FakeSinks::new(two_sinks());
        let (ctx, _device, packets, _events) = context(
            "systemvolume-control",
            sinks.clone(),
            true,
            &["kdeconnect.systemvolume.request"],
        )
        .await;

        // Raw 32768 is 50% of the 65536 maximum peers advertise.
        SystemVolumePlugin::new()
            .handle(&ctx, control("speakers", serde_json::json!({"volume": 32768, "muted": true})))
            .await
            .unwrap();

        let state = sinks.state().await;
        assert_eq!(state.volume_calls, vec![("speakers".to_owned(), 50)]);
        assert_eq!(state.mute_calls, vec![("speakers".to_owned(), true)]);
        assert!(packets.try_recv().is_err(), "a control request must not resend the list");
    }

    #[tokio::test]
    async fn enabled_requests_change_the_default_sink() {
        let sinks = FakeSinks::new(two_sinks());
        let (ctx, _device, _packets, _events) = context(
            "systemvolume-default",
            sinks.clone(),
            true,
            &["kdeconnect.systemvolume.request"],
        )
        .await;

        SystemVolumePlugin::new()
            .handle(&ctx, control("headphones", serde_json::json!({"enabled": true})))
            .await
            .unwrap();

        let state = sinks.state().await;
        assert_eq!(state.default_calls, vec!["headphones".to_owned()]);
        assert!(state.sinks[1].enabled);
        assert!(!state.sinks[0].enabled);
    }

    #[tokio::test]
    async fn an_unknown_sink_resends_the_list_instead_of_failing() {
        let sinks = FakeSinks::new(two_sinks());
        let (ctx, _device, packets, _events) = context(
            "systemvolume-unknown",
            sinks.clone(),
            true,
            &["kdeconnect.systemvolume.request"],
        )
        .await;

        SystemVolumePlugin::new()
            .handle(&ctx, control("gone", serde_json::json!({"volume": 100})))
            .await
            .unwrap();

        let state = sinks.state().await;
        assert!(state.volume_calls.is_empty());
        let reply = packets.recv().await.unwrap();
        assert!(reply.get("sinkList").is_some());
    }

    #[tokio::test]
    async fn unpaired_devices_cannot_control_the_desktop() {
        let sinks = FakeSinks::new(two_sinks());
        let (ctx, _device, packets, _events) = context(
            "systemvolume-unpaired",
            sinks.clone(),
            false,
            &["kdeconnect.systemvolume.request"],
        )
        .await;

        let mut list = Packet::new("kdeconnect.systemvolume.request");
        list.set("requestSinks", serde_json::json!(true));
        SystemVolumePlugin::new().handle(&ctx, list).await.unwrap();
        SystemVolumePlugin::new()
            .handle(&ctx, control("speakers", serde_json::json!({"volume": 65536})))
            .await
            .unwrap();

        let state = sinks.state().await;
        assert!(state.volume_calls.is_empty());
        assert!(packets.try_recv().is_err());
    }

    #[tokio::test]
    async fn connecting_asks_for_the_phone_sinks_and_advertises_ours() {
        let (ctx, _device, packets, _events) = context(
            "systemvolume-connect",
            FakeSinks::new(two_sinks()),
            true,
            &["kdeconnect.systemvolume", "kdeconnect.systemvolume.request"],
        )
        .await;

        SystemVolumePlugin::new().on_connected(&ctx).await.unwrap();

        let request = packets.recv().await.unwrap();
        assert_eq!(request.packet_type, "kdeconnect.systemvolume.request");
        assert_eq!(request.get("requestSinks"), Some(&serde_json::json!(true)));
        let list = packets.recv().await.unwrap();
        assert_eq!(list.packet_type, "kdeconnect.systemvolume");
        assert!(list.get("sinkList").is_some());
    }

    #[tokio::test]
    async fn a_phone_that_only_receives_lists_is_sent_the_desktop_sinks() {
        // The phone controls the desktop: it receives `systemvolume` packets
        // but cannot answer a request for its own sinks.
        let (ctx, _device, packets, _events) = context(
            "systemvolume-connect-phone",
            FakeSinks::new(two_sinks()),
            true,
            &["kdeconnect.systemvolume"],
        )
        .await;

        SystemVolumePlugin::new().on_connected(&ctx).await.unwrap();

        let list = packets.recv().await.unwrap();
        assert_eq!(list.packet_type, "kdeconnect.systemvolume");
        assert!(list.get("sinkList").is_some());
        assert!(packets.try_recv().is_err(), "the phone cannot answer a request");
    }

    #[tokio::test]
    async fn a_sink_listing_peer_is_asked_for_its_sinks_without_being_sent_ours() {
        // Such a peer accepts requests and sends lists, but does not accept a
        // list from us.
        let (ctx, _device, packets, _events) = context(
            "systemvolume-connect-provider",
            FakeSinks::new(two_sinks()),
            true,
            &["kdeconnect.systemvolume.request"],
        )
        .await;

        SystemVolumePlugin::new().on_connected(&ctx).await.unwrap();

        let request = packets.recv().await.unwrap();
        assert_eq!(request.packet_type, "kdeconnect.systemvolume.request");
        assert_eq!(request.get("requestSinks"), Some(&serde_json::json!(true)));
        assert!(packets.try_recv().is_err(), "the provider cannot receive a sink list");
    }

    #[tokio::test]
    async fn connecting_unpaired_stays_silent() {
        let (ctx, _device, packets, _events) = context(
            "systemvolume-connect-unpaired",
            FakeSinks::new(two_sinks()),
            false,
            &["kdeconnect.systemvolume", "kdeconnect.systemvolume.request"],
        )
        .await;

        SystemVolumePlugin::new().on_connected(&ctx).await.unwrap();
        assert!(packets.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_peer_sink_list_is_cached_not_applied_to_the_desktop() {
        let sinks = FakeSinks::new(two_sinks());
        let (ctx, _device, packets, events) = context(
            "systemvolume-peer-list",
            sinks.clone(),
            true,
            &["kdeconnect.systemvolume.request"],
        )
        .await;
        let plugin = SystemVolumePlugin::new();

        let mut packet = Packet::new("kdeconnect.systemvolume");
        packet.set(
            "sinkList",
            serde_json::json!([
                {"name":"phone-speaker","description":"Phone","volume":500,"maxVolume":1000,"muted":false,"enabled":true},
                {"name":"phone-buds","description":"Buds","volume":250,"maxVolume":1000,"muted":true,"enabled":false}
            ]),
        );
        plugin.handle(&ctx, packet).await.unwrap();

        let device_id = ctx.device_id().await;
        let remote = plugin.remote_sinks(&device_id).await;
        assert_eq!(remote.len(), 2);
        assert_eq!(remote[0].name, "phone-speaker");
        assert_eq!(remote[0].volume_percent(), 50);
        assert_eq!(remote[0].max_volume, 1000);
        assert!(remote[0].enabled);
        assert!(remote[1].muted);

        let state = sinks.state().await;
        assert!(state.volume_calls.is_empty());
        assert!(packets.try_recv().is_err());
        drop(state);
        assert!(matches!(events.recv().await.unwrap(), ManagerEvent::SystemVolumeChanged { .. }));
    }

    #[tokio::test]
    async fn peer_updates_merge_into_the_cached_sink() {
        let (ctx, _device, _packets, _events) = context(
            "systemvolume-peer-update",
            FakeSinks::new(two_sinks()),
            true,
            &["kdeconnect.systemvolume.request"],
        )
        .await;
        let plugin = SystemVolumePlugin::new();

        let mut list = Packet::new("kdeconnect.systemvolume");
        list.set(
            "sinkList",
            serde_json::json!([{"name":"phone-speaker","description":"Phone","volume":500,"maxVolume":1000,"muted":false,"enabled":true}]),
        );
        plugin.handle(&ctx, list).await.unwrap();

        let mut update = Packet::new("kdeconnect.systemvolume");
        update.set("name", serde_json::json!("phone-speaker"));
        update.set("volume", serde_json::json!(750));
        update.set("muted", serde_json::json!(true));
        plugin.handle(&ctx, update).await.unwrap();

        let device_id = ctx.device_id().await;
        let remote = plugin.remote_sinks(&device_id).await;
        assert_eq!(remote[0].volume_percent(), 75);
        assert_eq!(remote[0].description, "Phone");
        assert!(remote[0].enabled);
        assert!(remote[0].muted);
    }

    #[tokio::test]
    async fn an_unknown_peer_update_asks_for_the_full_list() {
        let (ctx, _device, packets, _events) = context(
            "systemvolume-peer-unknown",
            FakeSinks::new(two_sinks()),
            true,
            &["kdeconnect.systemvolume.request"],
        )
        .await;
        let plugin = SystemVolumePlugin::new();

        let mut update = Packet::new("kdeconnect.systemvolume");
        update.set("name", serde_json::json!("not-cached"));
        update.set("volume", serde_json::json!(750));
        plugin.handle(&ctx, update).await.unwrap();

        let request = packets.recv().await.unwrap();
        assert_eq!(request.packet_type, "kdeconnect.systemvolume.request");
        assert_eq!(request.get("requestSinks"), Some(&serde_json::json!(true)));
    }

    #[tokio::test]
    async fn remote_control_scales_by_the_cached_max_volume() {
        let (ctx, _device, packets, _events) = context(
            "systemvolume-remote-control",
            FakeSinks::new(two_sinks()),
            true,
            &["kdeconnect.systemvolume.request"],
        )
        .await;
        let plugin = SystemVolumePlugin::new();

        let mut list = Packet::new("kdeconnect.systemvolume");
        list.set(
            "sinkList",
            serde_json::json!([{"name":"phone-speaker","description":"Phone","volume":500,"maxVolume":1000,"muted":false,"enabled":true}]),
        );
        plugin.handle(&ctx, list).await.unwrap();

        plugin
            .control_remote(&ctx, "phone-speaker".into(), Some(50), Some(true), false)
            .await
            .unwrap();
        let request = packets.recv().await.unwrap();
        assert_eq!(request.packet_type, "kdeconnect.systemvolume.request");
        assert_eq!(request.get("name"), Some(&serde_json::json!("phone-speaker")));
        assert_eq!(request.get("volume"), Some(&serde_json::json!(500)));
        assert_eq!(request.get("muted"), Some(&serde_json::json!(true)));
        assert!(request.get("enabled").is_none());
    }

    #[tokio::test]
    async fn remote_default_requests_enabled_only() {
        let (ctx, _device, packets, _events) = context(
            "systemvolume-remote-default",
            FakeSinks::new(two_sinks()),
            true,
            &["kdeconnect.systemvolume.request"],
        )
        .await;
        let plugin = SystemVolumePlugin::new();

        plugin.control_remote(&ctx, "phone-speaker".into(), None, None, true).await.unwrap();
        let request = packets.recv().await.unwrap();
        assert_eq!(request.get("name"), Some(&serde_json::json!("phone-speaker")));
        assert_eq!(request.get("enabled"), Some(&serde_json::json!(true)));
        assert!(request.get("volume").is_none());
    }

    #[tokio::test]
    async fn disconnecting_clears_the_remote_cache() {
        let (ctx, _device, _packets, events) = context(
            "systemvolume-remote-disconnect",
            FakeSinks::new(two_sinks()),
            true,
            &["kdeconnect.systemvolume.request"],
        )
        .await;
        let plugin = SystemVolumePlugin::new();

        let mut list = Packet::new("kdeconnect.systemvolume");
        list.set(
            "sinkList",
            serde_json::json!([{"name":"phone-speaker","volume":500,"maxVolume":1000}]),
        );
        plugin.handle(&ctx, list).await.unwrap();
        let _ = events.recv().await.unwrap();

        plugin.on_disconnected(&ctx).await;
        let device_id = ctx.device_id().await;
        assert!(plugin.remote_sinks(&device_id).await.is_empty());
        assert!(matches!(events.recv().await.unwrap(), ManagerEvent::SystemVolumeChanged { .. }));
    }
}
