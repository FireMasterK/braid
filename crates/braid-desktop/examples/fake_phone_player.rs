//! Publish a fake phone player, for checking MPRIS clients by hand.
//!
//! Braid's desktop half turns a paired device's player into an ordinary MPRIS
//! player, which is what GNOME's media widget, `playerctl` and every other
//! session-bus client talk to. This example stands in for the phone so that
//! surface can be exercised without one:
//!
//! ```text
//! cargo run -p braid-desktop --example fake_phone_player
//! # elsewhere:
//! playerctl -p org.mpris.MediaPlayer2.braid_demo-device_Demo_Player_* play-pause
//! # or, to check it the way GNOME Shell reads it:
//! gjs -m crates/braid-desktop/examples/shell-media-widget.js
//! ```
//!
//! Requests that would travel to the phone are printed, so the wire body can be
//! compared with what KDE Connect clients send.

use std::time::Duration;

use braid_desktop::{PlayerState, RemotePlayer};
use braid_proto::MprisRequest;

/// The device id the example publishes under.
const DEVICE_ID: &str = "demo-device";

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let name = std::env::args().nth(1).unwrap_or_else(|| "Demo Player".to_string());
    let seconds = std::env::args().nth(2).and_then(|value| value.parse().ok()).unwrap_or(60_u64);

    let player = RemotePlayer::publish(
        DEVICE_ID,
        &name,
        format!("{name} (Demo Phone)"),
        PlayerState {
            bus_name: name.clone(),
            title: Some("Example Song".into()),
            artist: Some("Example Band".into()),
            album: Some("Example Record".into()),
            is_playing: true,
            position_seconds: 30,
            length_seconds: 200,
            volume_percent: 60,
            can_play: true,
            can_pause: true,
            can_go_next: true,
            can_go_previous: true,
            can_seek: true,
            loop_status: "None".into(),
            ..PlayerState::default()
        },
        |request: MprisRequest| println!("request for the phone: {request:?}"),
    )
    .await?;

    println!("published {} as {}", player.identity(), player.bus_name());
    println!("holding it for {seconds}s; press Ctrl-C to stop early");

    tokio::select! {
        () = tokio::time::sleep(Duration::from_secs(seconds)) => {}
        result = tokio::signal::ctrl_c() => result?,
    }

    player.close().await?;
    Ok(())
}
