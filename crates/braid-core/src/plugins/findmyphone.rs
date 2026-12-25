//! `kdeconnect.findmyphone.request` — make the other device ring.
//!
//! On the desktop the useful direction is ringing the phone, but braid also
//! rings locally when a phone asks, using the freedesktop alarm sound so no
//! audio assets have to be bundled.

use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use braid_proto::{FindMyPhoneRequest, Packet};

use crate::plugin::{Plugin, PluginContext, PluginMetadata};

static METADATA: PluginMetadata = PluginMetadata {
    id: "findmyphone",
    name: "Find my phone",
    description: "Ring a device so it can be found.",
    incoming: &["kdeconnect.findmyphone.request"],
    outgoing: &["kdeconnect.findmyphone.request"],
    default_enabled: true,
};

/// Rings devices.
#[derive(Debug, Default, Clone, Copy)]
pub struct FindMyPhonePlugin;

impl FindMyPhonePlugin {
    /// Ask a phone to ring.
    pub async fn ring(&self, ctx: &PluginContext) -> Result<()> {
        self.ring_with(ctx, false).await
    }

    /// Ask a phone to ring, either aloud or as a silent alarm.
    ///
    /// `silent` is optional on the wire and a missing field means an audible
    /// ring, so a plain ring sends no body at all.
    pub async fn ring_with(&self, ctx: &PluginContext, silent: bool) -> Result<()> {
        let request = if silent {
            FindMyPhoneRequest { silent: Some(true) }
        } else {
            FindMyPhoneRequest::default()
        };
        ctx.send("kdeconnect.findmyphone.request", &request).await
    }
}

#[async_trait]
impl Plugin for FindMyPhonePlugin {
    fn metadata(&self) -> &'static PluginMetadata {
        &METADATA
    }

    async fn handle(&self, ctx: &PluginContext, packet: Packet) -> Result<()> {
        let request: FindMyPhoneRequest =
            serde_json::from_value(serde_json::Value::Object(packet.body))?;
        let silent = request.silent.unwrap_or(false);
        if !silent {
            tokio::spawn(ring());
        }
        ctx.services
            .notify(
                "Braid",
                "Find my phone",
                &format!("{} is ringing", ctx.device_name().await),
                &[],
                silent,
            )
            .await;
        Ok(())
    }
}

/// Play the freedesktop alarm sound, with a fallback that only shows a
/// notification when no player is installed.
async fn ring() {
    for _ in 0..3 {
        if play_once().await {
            tokio::time::sleep(Duration::from_millis(500)).await;
        } else {
            return;
        }
    }
}

async fn play_once() -> bool {
    let attempts: [(&str, &[&str]); 2] = [
        ("canberra-gtk-play", &["-i", "alarm-clock-elapsed"]),
        ("paplay", &["/usr/share/sounds/freedesktop/stereo/alarm-clock-elapsed.oga"]),
    ];

    for (program, args) in attempts {
        let spawned = tokio::process::Command::new(program)
            .args(args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        match tokio::time::timeout(Duration::from_secs(20), spawned).await {
            Ok(Ok(status)) if status.success() => return true,
            _ => continue,
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sends_a_ring_request() {
        let (ctx, _device, packets, _events) = crate::plugin::testing::context("findmyphone").await;
        FindMyPhonePlugin.ring(&ctx).await.unwrap();
        let packet = packets.recv().await.unwrap();
        assert_eq!(packet.packet_type, "kdeconnect.findmyphone.request");
        assert!(packet.body.is_empty());
    }

    #[tokio::test]
    async fn accepts_a_silent_ring() {
        let (ctx, _device, _packets, _events) =
            crate::plugin::testing::context("findmyphone-silent").await;
        let mut packet = Packet::new("kdeconnect.findmyphone.request");
        packet.set("silent", serde_json::json!(true));
        FindMyPhonePlugin.handle(&ctx, packet).await.unwrap();
    }
}
