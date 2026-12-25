//! A phone driving the desktop, end to end over a real session bus.
//!
//! `kdeconnect.mpris.request` names players by their MPRIS `Identity`, carries
//! `pos`/`length` in milliseconds, `volume` as a percentage, `Seek` in
//! microseconds and `SetPosition` in milliseconds. The plugin has to bridge all
//! of that to a bus name and back, so this test stands up a real player, sends
//! the packet a phone would send, and checks both the effect on the player and
//! the body of the reply.
//!
//! These need `DBUS_SESSION_BUS_ADDRESS`; without one they skip instead of
//! failing, because `cargo test` on a build machine has no session.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use braid_core::device::PacketSender;
use braid_core::plugin::{Plugin, PluginContext};
use braid_core::plugins::mpris::MprisPlugin;
use braid_core::transport::PeerCertificate;
use braid_desktop::{MPRIS_PATH, MprisService};
use braid_proto::Packet;
use zbus::{Connection, interface};
use zbus::{ObjectPath, OwnedVariant, Variant};

/// What the fake player was asked to do.
#[derive(Debug, Default)]
struct Recordings {
    actions: Vec<String>,
    seeks: Vec<i64>,
    set_positions: Vec<(String, i64)>,
    set_volumes: Vec<f64>,
}

/// A local player with a fixed track, recording every control it receives.
#[derive(Debug, Clone)]
struct FakePlayer {
    recordings: Arc<Mutex<Recordings>>,
    /// The `mpris:artUrl` this player reports, when it has artwork.
    art: Option<String>,
}

impl FakePlayer {
    /// Publish the player, optionally with artwork at `art`, so a peer can ask
    /// for it.
    async fn publish_with_art(
        connection: &Connection,
        identity: &str,
        art: Option<&std::path::Path>,
    ) -> (Self, String) {
        let bus_name = format!("org.mpris.MediaPlayer2.braidctltest{}", std::process::id());
        let art = art.map(|path| {
            url::Url::from_file_path(path).expect("a temporary path is absolute").to_string()
        });
        let player = Self { recordings: Arc::new(Mutex::new(Recordings::default())), art };
        connection.request_name(bus_name.clone()).await.expect("claiming the fake player's name");
        connection
            .object_server()
            .at(MPRIS_PATH, player.clone())
            .await
            .expect("exporting the player");
        connection
            .object_server()
            .at(MPRIS_PATH, FakeRoot { identity: identity.to_string() })
            .await
            .expect("exporting the player's root interface");
        (player, bus_name)
    }

    async fn unpublish(self, connection: &Connection, bus_name: &str) {
        connection.object_server().remove::<Self, _>(MPRIS_PATH).await.ok();
        connection.object_server().remove::<FakeRoot, _>(MPRIS_PATH).await.ok();
        connection.release_name(bus_name).await.ok();
    }

    fn record(&self, action: &str) {
        self.recordings.lock().unwrap().actions.push(action.to_string());
    }

    fn recordings(&self) -> std::sync::MutexGuard<'_, Recordings> {
        self.recordings.lock().unwrap()
    }
}

/// The `org.mpris.MediaPlayer2` half, which only carries the identity.
#[derive(Debug, Clone)]
struct FakeRoot {
    identity: String,
}

#[interface(name = "org.mpris.MediaPlayer2")]
impl FakeRoot {
    #[zbus(property)]
    fn identity(&self) -> String {
        self.identity.clone()
    }

    #[zbus(property)]
    fn can_quit(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn can_raise(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn has_track_list(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn supported_uri_schemes(&self) -> Vec<String> {
        Vec::new()
    }

    #[zbus(property)]
    fn supported_mime_types(&self) -> Vec<String> {
        Vec::new()
    }

    async fn raise(&self) {}

    async fn quit(&self) {}
}

#[interface(name = "org.mpris.MediaPlayer2.Player")]
impl FakePlayer {
    fn play(&self) {
        self.record("Play");
    }

    fn pause(&self) {
        self.record("Pause");
    }

    fn play_pause(&self) {
        self.record("PlayPause");
    }

    fn stop(&self) {
        self.record("Stop");
    }

    fn next(&self) {
        self.record("Next");
    }

    fn previous(&self) {
        self.record("Previous");
    }

    fn seek(&self, offset: i64) {
        self.recordings().seeks.push(offset);
    }

    fn set_position(&self, track_id: ObjectPath<'_>, position: i64) {
        self.recordings().set_positions.push((track_id.as_str().to_string(), position));
    }

    fn open_uri(&self, _uri: String) {}

    #[zbus(property)]
    fn playback_status(&self) -> String {
        "Playing".into()
    }

    #[zbus(property)]
    fn metadata(&self) -> HashMap<String, OwnedVariant> {
        let mut metadata = HashMap::new();
        for (key, value) in [
            ("mpris:trackid", Variant::from("/dev/braid/test/track/one")),
            ("xesam:title", Variant::from("Song")),
            ("xesam:album", Variant::from("Record")),
        ] {
            if let Ok(value) = OwnedVariant::try_from(value) {
                metadata.insert(key.to_string(), value);
            }
        }
        if let Ok(value) = OwnedVariant::try_from(Variant::from(vec!["Band"])) {
            metadata.insert("xesam:artist".into(), value);
        }
        if let Ok(value) = OwnedVariant::try_from(Variant::from(210_000_000i64)) {
            metadata.insert("mpris:length".into(), value);
        }
        if let Some(art) = &self.art
            && let Ok(value) = OwnedVariant::try_from(Variant::from(art.clone()))
        {
            metadata.insert("mpris:artUrl".into(), value);
        }
        metadata
    }

    #[zbus(property)]
    fn position(&self) -> i64 {
        42_000_000
    }

    #[zbus(property)]
    fn volume(&self) -> f64 {
        0.8
    }

    #[zbus(property)]
    fn set_volume(&self, volume: f64) {
        self.recordings().set_volumes.push(volume);
    }

    #[zbus(property)]
    fn loop_status(&self) -> String {
        "Playlist".into()
    }

    #[zbus(property)]
    fn shuffle(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_play(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_pause(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_go_next(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_go_previous(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn can_seek(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_control(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn rate(&self) -> f64 {
        1.0
    }

    #[zbus(property)]
    fn minimum_rate(&self) -> f64 {
        1.0
    }

    #[zbus(property)]
    fn maximum_rate(&self) -> f64 {
        1.0
    }
}

/// The MPRIS surface a client sees, used to check what braid publishes for a
/// phone's player.
#[zbus::proxy(
    interface = "org.mpris.MediaPlayer2.Player",
    default_path = "/org/mpris/MediaPlayer2"
)]
trait PublishedPlayer {
    #[zbus(property)]
    fn metadata(&self) -> zbus::Result<HashMap<String, OwnedVariant>>;
}

/// A session bus, or `None` when there is none to test against.
async fn session_bus() -> Option<Connection> {
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none() {
        eprintln!("no session bus; skipping the MPRIS control test");
        return None;
    }
    match Connection::session().await {
        Ok(connection) => Some(connection),
        Err(error) => {
            eprintln!("no session bus ({error}); skipping the MPRIS control test");
            None
        }
    }
}

/// A plugin context whose desktop has a live MPRIS service, plus the queue the
/// plugin's packets land in.
///
/// This mirrors `plugin::testing::context`, which is only compiled into the
/// crate's unit tests, so an integration test can inject a real MPRIS service.
async fn context_with_mpris(
    bus: &Connection,
    name: &str,
) -> (PluginContext, crossfire::AsyncRx<crossfire::mpsc::Array<Packet>>) {
    let config = Arc::new(braid_core::Config {
        commands: braid_core::services::default_commands(),
        device: braid_core::config::DeviceConfig::generate(),
        config_dir: std::env::temp_dir().join(format!("braid-mpris-control-{name}")),
        listen_port: braid_core::config::DEFAULT_LISTEN_PORT,
        plugins: Default::default(),
        discoverable: true,
        telephony: braid_core::config::TelephonyConfig::default(),
        telephony_overrides: Default::default(),
        clipboard: braid_core::config::ClipboardConfig::default(),
    });
    let identity = braid_proto::Identity::new(
        "0123456789abcdef0123456789abcdef",
        "test-phone",
        braid_proto::DeviceType::new("phone"),
        Vec::new(),
        Vec::new(),
    );
    let device = braid_core::RemoteDevice::new(identity, PeerCertificate::default()).shared();
    let services = braid_core::services::DesktopServices::null(
        std::env::temp_dir().join(format!("braid-mpris-downloads-{name}")),
    )
    .await
    .expect("in-memory desktop services")
    .with_mpris(Arc::new(MprisService::new(bus.clone())));
    // Serving artwork needs the identity the peer paired with.
    services.set_certificate(
        braid_core::trust::Certificate::generate("0123456789abcdef0123456789abcdef")
            .expect("generating a test certificate"),
    );
    let (packets, packets_rx) = crossfire::mpsc::bounded_async(16);
    device.set_sender(Some(PacketSender::new(packets))).await;
    device.set_state(braid_core::DeviceState::Connected).await;
    let (events, _events_rx) = crossfire::mpmc::bounded_async(16);
    let ctx = PluginContext::new(device, config, Arc::new(services), events);
    (ctx, packets_rx)
}

#[tokio::test]
async fn a_request_named_by_identity_controls_the_player_and_answers_with_wire_units() {
    let Some(bus) = session_bus().await else {
        return;
    };
    let identity = format!("Braid Control Test {}", std::process::id());
    // A real artwork file, so the plugin can serve its bytes.
    let art_dir = tempfile::tempdir().expect("a temporary directory");
    let art_path = art_dir.path().join("cover.png");
    let mut art_bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    art_bytes.extend_from_slice(b"braid cover art");
    std::fs::write(&art_path, &art_bytes).expect("writing the artwork");
    let art_url = url::Url::from_file_path(&art_path).unwrap().to_string();

    let (player, bus_name) = FakePlayer::publish_with_art(&bus, &identity, Some(&art_path)).await;
    let (ctx, packets) = context_with_mpris(&bus, "mpris-control").await;
    let plugin = MprisPlugin::new();

    // What phones send when the user presses play on the desktop's player: the
    // identity from the list, an action, and both queries.
    let mut request = Packet::new("kdeconnect.mpris.request");
    request.set("player", serde_json::json!(identity));
    request.set("action", serde_json::json!("PlayPause"));
    request.set("requestNowPlaying", serde_json::json!(true));
    request.set("requestVolume", serde_json::json!(true));
    plugin.handle(&ctx, request).await.expect("handling the request");

    assert_eq!(player.recordings().actions, ["PlayPause"]);

    let reply = packets.recv().await.expect("a reply to the phone");
    assert_eq!(reply.packet_type, "kdeconnect.mpris");
    assert_eq!(reply.get_str("player"), Some(identity.as_str()));
    assert_eq!(reply.get("pos").and_then(|v| v.as_i64()), Some(42_000));
    assert_eq!(reply.get("length").and_then(|v| v.as_i64()), Some(210_000));
    assert_eq!(reply.get("volume").and_then(|v| v.as_i64()), Some(80));
    assert_eq!(reply.get_str("title"), Some("Song"));
    assert_eq!(reply.get_str("artist"), Some("Band"));
    assert_eq!(reply.get_str("album"), Some("Record"));
    assert_eq!(reply.get_str("nowPlaying"), Some("Band - Song"));
    assert_eq!(reply.get_bool("isPlaying"), Some(true));
    assert_eq!(reply.get_str("loopStatus"), Some("Playlist"));
    assert_eq!(reply.get_bool("shuffle"), Some(true));
    assert_eq!(reply.get_bool("canGoPrevious"), Some(false));

    // A packet that asks for the artwork *and* the current track gets both: the
    // art as a payload announced by its own packet, then the track.
    let mut art = Packet::new("kdeconnect.mpris.request");
    art.set("player", serde_json::json!(identity));
    art.set("requestNowPlaying", serde_json::json!(true));
    art.set("albumArtUrl", serde_json::json!(art_url));
    plugin.handle(&ctx, art).await.expect("handling an album-art request");

    let transfer = packets.recv().await.expect("an album-art packet");
    assert_eq!(transfer.packet_type, "kdeconnect.mpris");
    assert_eq!(transfer.get_bool("transferringAlbumArt"), Some(true));
    assert_eq!(transfer.get_str("player"), Some(identity.as_str()));
    assert_eq!(transfer.get_str("albumArtUrl"), Some(art_url.as_str()));
    assert_eq!(transfer.payload_size(), Some(art_bytes.len() as u64));

    // The peer dials the announced port as a TLS client and reads the bytes.
    let port = transfer.payload_port().expect("the payload port");
    let certificate = ctx.services.certificate().expect("the test device has a certificate");
    let received = braid_core::transfer::receive_bytes(braid_core::transfer::PayloadRequest {
        peer: std::net::SocketAddr::from(([127, 0, 0, 1], port)),
        port,
        certificate: certificate.as_ref(),
        size: Some(art_bytes.len() as u64),
        timeout: std::time::Duration::from_secs(5),
    })
    .await
    .expect("receiving the artwork payload");
    assert_eq!(received, art_bytes);

    let reply = packets.recv().await.expect("a reply to the phone");
    assert_eq!(reply.packet_type, "kdeconnect.mpris");
    assert_eq!(reply.get_str("title"), Some("Song"));

    // A request naming artwork the player is not showing must not hand out a
    // file, and still answers the track query.
    let mut stale = Packet::new("kdeconnect.mpris.request");
    stale.set("player", serde_json::json!(identity));
    stale.set("requestNowPlaying", serde_json::json!(true));
    stale.set("albumArtUrl", serde_json::json!("file:///tmp/not-this-track.png"));
    plugin.handle(&ctx, stale).await.expect("handling a stale album-art request");
    let reply = packets.recv().await.expect("a reply to the phone");
    assert_eq!(reply.packet_type, "kdeconnect.mpris");
    assert_eq!(reply.get_str("title"), Some("Song"));

    // `Seek` is microseconds, `SetPosition` is milliseconds, and the player
    // needs both in what MPRIS calls them: microseconds, and a track id.
    let mut seek = Packet::new("kdeconnect.mpris.request");
    seek.set("player", serde_json::json!(identity));
    seek.set("Seek", serde_json::json!(-5_000_000));
    plugin.handle(&ctx, seek).await.expect("handling a seek");
    assert_eq!(player.recordings().seeks, [-5_000_000]);

    let mut position = Packet::new("kdeconnect.mpris.request");
    position.set("player", serde_json::json!(identity));
    // 12.6 s rounds to the nearest whole second the player's API takes.
    position.set("SetPosition", serde_json::json!(12_600));
    plugin.handle(&ctx, position).await.expect("handling a position");
    assert_eq!(
        player.recordings().set_positions,
        [("/dev/braid/test/track/one".to_string(), 13_000_000)]
    );

    // Volume is a percentage on the wire and a fraction in MPRIS.
    let mut volume = Packet::new("kdeconnect.mpris.request");
    volume.set("player", serde_json::json!(identity));
    volume.set("setVolume", serde_json::json!(35));
    plugin.handle(&ctx, volume).await.expect("handling a volume change");
    assert_eq!(player.recordings().set_volumes, [0.35]);

    player.unpublish(&bus, &bus_name).await;
}

#[tokio::test]
async fn phone_album_art_is_fetched_and_published_as_a_local_file() {
    let Some(bus) = session_bus().await else {
        return;
    };
    let (ctx, packets) = context_with_mpris(&bus, "mpris-art-from-phone").await;
    // The payload connection goes back to the phone's address.
    ctx.device.set_address(Some("127.0.0.1:1".parse().unwrap())).await;
    let plugin = MprisPlugin::new();
    let player = format!("Artwork Test {}", std::process::id());
    let url = format!("kdeconnect://art/{}", braid_core::random::uuid_v4());

    // The phone says it moves artwork over payloads, and lists its player.
    let mut list = Packet::new("kdeconnect.mpris");
    list.set("playerList", serde_json::json!([player]));
    list.set("supportAlbumArtPayload", serde_json::json!(true));
    plugin.handle(&ctx, list).await.expect("a player list");
    let query = packets.recv().await.expect("a now-playing request");
    assert_eq!(query.packet_type, "kdeconnect.mpris.request");

    // Its next update names artwork that exists only on the phone.
    let mut state = Packet::new("kdeconnect.mpris");
    state.set("player", serde_json::json!(player));
    state.set("title", serde_json::json!("Song"));
    state.set("artist", serde_json::json!("Band"));
    state.set("albumArtUrl", serde_json::json!(url));
    plugin.handle(&ctx, state).await.expect("a player update");
    let request = packets.recv().await.expect("an album-art request");
    assert_eq!(request.packet_type, "kdeconnect.mpris.request");
    assert_eq!(request.get_str("player"), Some(player.as_str()));
    assert_eq!(request.get_str("albumArtUrl"), Some(url.as_str()));

    // Answer the way the phone does: a `transferringAlbumArt` packet with the
    // image behind it.
    let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    bytes.extend_from_slice(url.as_bytes());
    let certificate = ctx.services.certificate().expect("the test device has a certificate");
    let server =
        braid_core::transfer::PayloadServer::bind(certificate).await.expect("a payload port");
    let port = server.port();
    let expected = bytes.clone();
    let sending = tokio::spawn(async move {
        server.send_bytes(bytes, std::time::Duration::from_secs(5), None).await
    });

    let mut transfer = Packet::new("kdeconnect.mpris");
    transfer.set("player", serde_json::json!(player));
    transfer.set("albumArtUrl", serde_json::json!(url));
    transfer.set("transferringAlbumArt", serde_json::json!(true));
    transfer.set_payload(expected.len() as u64, port);
    plugin.handle(&ctx, transfer).await.expect("an album-art payload");
    sending.await.unwrap().expect("the artwork transfer");

    // Local MPRIS clients see a file on this machine, not the phone's URL.
    let published =
        braid_desktop::remote_player_bus_name("0123456789abcdef0123456789abcdef", &player);
    let player_proxy = PublishedPlayerProxy::builder(&bus)
        .destination(published.as_str())
        .build()
        .await
        .expect("the published player");
    let metadata = player_proxy.metadata().await.expect("metadata");
    let art = match &**metadata.get("mpris:artUrl").expect("artwork in the metadata") {
        Variant::Str(text) => text.as_str().to_owned(),
        other => panic!("unexpected artwork value {other:?}"),
    };
    assert!(art.starts_with("file://"), "expected a local file, got {art}");
    let path = url::Url::parse(&art).unwrap().to_file_path().unwrap();
    assert_eq!(std::fs::read(path).expect("the cached artwork"), expected);
}

#[tokio::test]
async fn a_request_for_a_player_that_is_gone_gets_the_list_back() {
    let Some(bus) = session_bus().await else {
        return;
    };
    let (ctx, packets) = context_with_mpris(&bus, "mpris-control-missing").await;
    let plugin = MprisPlugin::new();

    let mut request = Packet::new("kdeconnect.mpris.request");
    request.set("player", serde_json::json!("A Player That Is Not Running"));
    request.set("action", serde_json::json!("Next"));
    plugin.handle(&ctx, request).await.expect("handling the request");

    let reply = packets.recv().await.expect("a reply to the phone");
    assert_eq!(reply.packet_type, "kdeconnect.mpris");
    assert!(reply.get("playerList").is_some(), "a missing player is answered with the list");
}
