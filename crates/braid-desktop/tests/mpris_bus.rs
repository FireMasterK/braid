//! MPRIS in both directions, against a real session bus.
//!
//! Braid has two jobs here and they fail in different ways, so both are tested
//! through real D-Bus traffic rather than through the internal helpers:
//!
//! * **Being controlled.** A phone sends `kdeconnect.mpris.request` naming a
//!   player by its MPRIS `Identity`. Braid has to find that player's bus name,
//!   drive it, and read its state back with the wire's units (milliseconds for
//!   `pos`/`length`, a percentage for `volume`).
//! * **Controlling.** Braid publishes a phone's player as
//!   `org.mpris.MediaPlayer2.braid_*`. Local clients drive it and braid has to
//!   turn those calls into `kdeconnect.mpris.request` with the units the peer
//!   expects (`Seek` in microseconds, `SetPosition` in milliseconds).
//!
//! These need `DBUS_SESSION_BUS_ADDRESS`; without one they skip instead of
//! failing, because `cargo test` on a build machine has no session. Everything
//! they create is namespaced by process id and removed on the way out, so a
//! developer's own players are untouched.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use braid_desktop::{
    MPRIS_PATH, MprisEvent, MprisService, MprisWatcher, PlayerState, RemotePlayer,
    remote_player_bus_name,
};
use braid_proto::{LoopStatus, MprisAction, MprisRequest};
use futures::StreamExt;
use tokio::sync::mpsc;
use zbus::object_server::SignalEmitter;
use zbus::{Connection, proxy};
use zbus::{ObjectPath, OwnedVariant, Variant};

/// How long to wait for the bus, a signal or a request.
const PATIENCE: Duration = Duration::from_secs(5);

/// A session bus, or `None` when there is none to test against.
async fn session_bus() -> Option<Connection> {
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none() {
        eprintln!("no session bus; skipping the MPRIS bus test");
        return None;
    }
    match Connection::session().await {
        Ok(connection) => Some(connection),
        Err(error) => {
            eprintln!("no session bus ({error}); skipping the MPRIS bus test");
            None
        }
    }
}

/// The MPRIS surface a client sees, used to check what braid publishes.
#[proxy(interface = "org.mpris.MediaPlayer2.Player", default_path = "/org/mpris/MediaPlayer2")]
trait ClientPlayer {
    fn play(&self) -> zbus::Result<()>;
    fn play_pause(&self) -> zbus::Result<()>;
    fn next(&self) -> zbus::Result<()>;
    fn previous(&self) -> zbus::Result<()>;
    fn set_position(&self, track_id: ObjectPath<'_>, position: i64) -> zbus::Result<()>;

    #[zbus(signal)]
    fn seeked(&self, position: i64) -> zbus::Result<()>;

    #[zbus(property)]
    fn metadata(&self) -> zbus::Result<HashMap<String, OwnedVariant>>;
    #[zbus(property)]
    fn position(&self) -> zbus::Result<i64>;
    #[zbus(property)]
    fn playback_status(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn can_play(&self) -> zbus::Result<bool>;
    #[zbus(property)]
    fn can_go_next(&self) -> zbus::Result<bool>;
    #[zbus(property)]
    fn can_go_previous(&self) -> zbus::Result<bool>;
}

#[proxy(interface = "org.mpris.MediaPlayer2", default_path = "/org/mpris/MediaPlayer2")]
trait ClientRoot {
    #[zbus(property)]
    fn identity(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn desktop_entry(&self) -> zbus::Result<String>;
}

/// The mutable state behind the fake player.
#[derive(Debug)]
struct FakeState {
    title: String,
    artist: String,
    length_us: i64,
    position_us: i64,
    volume: f64,
    loop_status: String,
    shuffle: bool,
    playing: bool,
    /// Transport methods and property setters the client called, in order.
    actions: Vec<String>,
    seeks: Vec<i64>,
    set_positions: Vec<(String, i64)>,
    set_volumes: Vec<f64>,
    set_loop_statuses: Vec<String>,
    set_shuffles: Vec<bool>,
}

impl Default for FakeState {
    fn default() -> Self {
        Self {
            title: "Original".into(),
            artist: "Tester".into(),
            length_us: 210_000_000,
            position_us: 0,
            volume: 0.5,
            loop_status: "None".into(),
            shuffle: false,
            playing: false,
            actions: Vec::new(),
            seeks: Vec::new(),
            set_positions: Vec::new(),
            set_volumes: Vec::new(),
            set_loop_statuses: Vec::new(),
            set_shuffles: Vec::new(),
        }
    }
}

impl FakeState {
    /// The metadata dictionary MPRIS clients read.
    fn metadata(&self) -> HashMap<String, OwnedVariant> {
        let mut metadata = HashMap::new();
        for (key, value) in [
            ("mpris:trackid", Variant::from(FAKE_TRACK_ID)),
            ("xesam:title", Variant::from(self.title.clone())),
            ("xesam:album", Variant::from("Test Album")),
        ] {
            if let Ok(value) = OwnedVariant::try_from(value) {
                metadata.insert(key.to_string(), value);
            }
        }
        if let Ok(value) = OwnedVariant::try_from(Variant::from(vec![self.artist.clone()])) {
            metadata.insert("xesam:artist".into(), value);
        }
        if let Ok(value) = OwnedVariant::try_from(Variant::from(self.length_us)) {
            metadata.insert("mpris:length".into(), value);
        }
        metadata
    }
}

/// The track a fake player claims to be on.
const FAKE_TRACK_ID: &str = "/dev/braid/test/track/one";

/// Serial number for fake players, so tests never share a bus name.
static NEXT_FAKE: AtomicUsize = AtomicUsize::new(0);

/// Which property changed, so the fake can emit the matching signal.
#[derive(Debug, Clone, Copy)]
enum Changed {
    PlaybackStatus,
    Metadata,
    Volume,
    LoopStatus,
    Shuffle,
}

/// Shared state of a fake local player, as two D-Bus interfaces.
#[derive(Debug)]
struct FakeInner {
    identity: String,
    state: Mutex<FakeState>,
    connection: Mutex<Option<Connection>>,
}

/// `org.mpris.MediaPlayer2.Player` half of the fake.
#[derive(Debug, Clone)]
struct FakePlayer(Arc<FakeInner>);

/// `org.mpris.MediaPlayer2` half of the fake.
#[derive(Debug, Clone)]
struct FakeRoot(Arc<FakeInner>);

impl FakePlayer {
    /// Publish a player under `identity` and return it with its bus name.
    async fn publish(connection: &Connection, identity: &str) -> (Self, String) {
        // Tests in one binary share a session bus, so every fake needs its own
        // name; reusing one would have them steal it from each other.
        let serial = NEXT_FAKE.fetch_add(1, Ordering::Relaxed);
        let bus_name = format!("org.mpris.MediaPlayer2.braidtest{}{serial}", std::process::id());
        let inner = Arc::new(FakeInner {
            identity: identity.to_string(),
            state: Mutex::new(FakeState::default()),
            connection: Mutex::new(Some(connection.clone())),
        });
        connection.request_name(bus_name.clone()).await.expect("claiming the fake player's name");
        let player = Self(inner.clone());
        connection
            .object_server()
            .at(MPRIS_PATH, player.clone())
            .await
            .expect("exporting the fake player's Player interface");
        connection
            .object_server()
            .at(MPRIS_PATH, FakeRoot(inner))
            .await
            .expect("exporting the fake player's root interface");
        (player, bus_name)
    }

    /// Stop owning the bus name and drop both interfaces.
    async fn unpublish(self, connection: &Connection, bus_name: &str) {
        connection.object_server().remove::<Self, _>(MPRIS_PATH).await.ok();
        connection.object_server().remove::<FakeRoot, _>(MPRIS_PATH).await.ok();
        connection.release_name(bus_name).await.ok();
    }

    fn record(&self, action: &str) {
        self.0.state.lock().unwrap().actions.push(action.to_string());
    }

    /// Change the track, the way a real player would when it moves on.
    async fn change_track(&self, title: &str) {
        self.0.state.lock().unwrap().title = title.to_string();
        self.notify(Changed::Metadata).await;
    }

    /// Start or stop playback, emitting the property change.
    async fn set_playing(&self, playing: bool) {
        self.0.state.lock().unwrap().playing = playing;
        self.notify(Changed::PlaybackStatus).await;
    }

    /// Seek, the way a player does when someone drags the progress bar: the
    /// position moves and only the `Seeked` signal says so.
    async fn move_position(&self, position_us: i64) {
        self.0.state.lock().unwrap().position_us = position_us;
        let Some(connection) = self.0.connection.lock().unwrap().clone() else {
            return;
        };
        let Ok(emitter) = SignalEmitter::new(&connection, MPRIS_PATH) else {
            return;
        };
        if let Err(error) = FakePlayer::seeked(&emitter, position_us).await {
            eprintln!("emitting a fake player Seeked failed: {error}");
        }
    }

    /// Emit the `PropertiesChanged` signal for one property.
    async fn notify(&self, changed: Changed) {
        let Some(connection) = self.0.connection.lock().unwrap().clone() else {
            return;
        };
        let Ok(emitter) = SignalEmitter::new(&connection, MPRIS_PATH) else {
            return;
        };
        let result = match changed {
            Changed::PlaybackStatus => self.playback_status_changed(&emitter).await,
            Changed::Metadata => self.metadata_changed(&emitter).await,
            Changed::Volume => self.volume_changed(&emitter).await,
            Changed::LoopStatus => self.loop_status_changed(&emitter).await,
            Changed::Shuffle => self.shuffle_changed(&emitter).await,
        };
        if let Err(error) = result {
            eprintln!("emitting a fake player property change failed: {error}");
        }
    }
}

#[zbus::interface(name = "org.mpris.MediaPlayer2.Player")]
impl FakePlayer {
    async fn play(&self) {
        self.record("Play");
        self.set_playing(true).await;
    }

    async fn pause(&self) {
        self.record("Pause");
        self.set_playing(false).await;
    }

    async fn play_pause(&self) {
        self.record("PlayPause");
        let playing = !self.0.state.lock().unwrap().playing;
        self.set_playing(playing).await;
    }

    async fn stop(&self) {
        self.record("Stop");
        self.set_playing(false).await;
    }

    async fn next(&self) {
        self.record("Next");
    }

    async fn previous(&self) {
        self.record("Previous");
    }

    async fn seek(&self, offset: i64) {
        let mut state = self.0.state.lock().unwrap();
        state.seeks.push(offset);
        state.position_us = (state.position_us + offset).max(0);
    }

    async fn set_position(&self, track_id: ObjectPath<'_>, position: i64) {
        let mut state = self.0.state.lock().unwrap();
        state.set_positions.push((track_id.as_str().to_string(), position));
        state.position_us = position.max(0);
    }

    #[zbus(signal)]
    async fn seeked(emitter: &SignalEmitter<'_>, position: i64) -> zbus::Result<()>;

    async fn open_uri(&self, _uri: String) {}

    #[zbus(property)]
    fn playback_status(&self) -> String {
        if self.0.state.lock().unwrap().playing { "Playing".into() } else { "Paused".into() }
    }

    #[zbus(property)]
    fn metadata(&self) -> HashMap<String, OwnedVariant> {
        self.0.state.lock().unwrap().metadata()
    }

    #[zbus(property)]
    fn position(&self) -> i64 {
        self.0.state.lock().unwrap().position_us
    }

    #[zbus(property)]
    fn volume(&self) -> f64 {
        self.0.state.lock().unwrap().volume
    }

    #[zbus(property)]
    async fn set_volume(&self, volume: f64) {
        self.0.state.lock().unwrap().set_volumes.push(volume);
        self.0.state.lock().unwrap().volume = volume;
        self.notify(Changed::Volume).await;
    }

    #[zbus(property)]
    fn loop_status(&self) -> String {
        self.0.state.lock().unwrap().loop_status.clone()
    }

    #[zbus(property)]
    async fn set_loop_status(&self, status: String) {
        self.0.state.lock().unwrap().set_loop_statuses.push(status.clone());
        self.0.state.lock().unwrap().loop_status = status;
        self.notify(Changed::LoopStatus).await;
    }

    #[zbus(property)]
    fn shuffle(&self) -> bool {
        self.0.state.lock().unwrap().shuffle
    }

    #[zbus(property)]
    async fn set_shuffle(&self, shuffle: bool) {
        self.0.state.lock().unwrap().set_shuffles.push(shuffle);
        self.0.state.lock().unwrap().shuffle = shuffle;
        self.notify(Changed::Shuffle).await;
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
        true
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

#[zbus::interface(name = "org.mpris.MediaPlayer2")]
impl FakeRoot {
    #[zbus(property)]
    fn identity(&self) -> String {
        self.0.identity.clone()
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

/// A unique identity, so a developer's real player never matches.
fn test_identity(label: &str) -> String {
    format!("Braid Test {label} {}", std::process::id())
}

#[tokio::test]
async fn a_peer_player_is_found_by_identity_and_driven_with_wire_units() {
    let Some(bus) = session_bus().await else {
        return;
    };
    let identity = test_identity("Controlled");
    let (fake, bus_name) = FakePlayer::publish(&bus, &identity).await;
    let service = MprisService::new(bus.clone());

    // The peer speaks identities; D-Bus speaks bus names. Both resolve.
    let players = service.list_players().await.expect("listing players");
    assert!(players.contains(&identity), "the identity should be listed: {players:?}");
    assert!(!players.contains(&bus_name), "bus names are not what peers see");
    assert_eq!(service.bus_name_for(&identity).await.as_deref(), Some(bus_name.as_str()));
    assert_eq!(service.bus_name_for(&bus_name).await.as_deref(), Some(bus_name.as_str()));
    assert_eq!(service.identity(&bus_name).await, identity);
    assert_eq!(service.bus_name_for("no such player").await, None);

    // Transport controls reach the player.
    service.control(&bus_name, MprisAction::PlayPause).await.expect("toggling playback");
    service.control(&bus_name, MprisAction::Next).await.expect("skipping a track");
    assert_eq!(fake.0.state.lock().unwrap().actions, ["PlayPause", "Next"]);

    // Volume is a percentage on the wire and a fraction in MPRIS.
    service.set_volume(&bus_name, 42).await.expect("setting the volume");
    assert_eq!(fake.0.state.lock().unwrap().set_volumes, [0.42]);

    service.set_loop_status(&bus_name, LoopStatus::Track).await.expect("setting the loop status");
    assert_eq!(fake.0.state.lock().unwrap().set_loop_statuses, ["Track"]);

    service.set_shuffle(&bus_name, true).await.expect("setting shuffle");
    assert_eq!(fake.0.state.lock().unwrap().set_shuffles, [true]);

    // `Seek` is microseconds end to end; it must not be converted.
    service.seek(&bus_name, -5_000_000).await.expect("seeking");
    assert_eq!(fake.0.state.lock().unwrap().seeks, [-5_000_000]);

    // `SetPosition` is seconds here and microseconds in MPRIS, and it names
    // the track so a client cannot move a player onto the wrong track.
    service.set_position(&bus_name, 30).await.expect("setting the position");
    assert_eq!(
        fake.0.state.lock().unwrap().set_positions,
        [(FAKE_TRACK_ID.to_string(), 30_000_000)]
    );

    // Reading back converts to the model's units, not the wire's.
    let state = service.player_state(&bus_name).await.expect("reading the state");
    assert_eq!(state.identity, identity);
    assert_eq!(state.title.as_deref(), Some("Original"));
    assert_eq!(state.artist.as_deref(), Some("Tester"));
    assert_eq!(state.length_seconds, 210);
    assert_eq!(state.position_seconds, 30);
    assert_eq!(state.volume_percent, 42);
    assert_eq!(state.loop_status, "Track");
    assert!(state.shuffle);
    assert!(state.is_playing);

    fake.unpublish(&bus, &bus_name).await;
}

#[tokio::test]
async fn local_player_changes_are_reported_to_the_daemon() {
    let Some(bus) = session_bus().await else {
        return;
    };
    let identity = test_identity("Watched");
    let (fake, bus_name) = FakePlayer::publish(&bus, &identity).await;
    let mut watcher = MprisWatcher::spawn(bus.clone());

    // The first event is the player list, and it is in wire names.
    let listed = next_event(&mut watcher, |event| matches!(event, MprisEvent::Players(_))).await;
    match listed {
        MprisEvent::Players(players) => {
            assert!(players.contains(&identity), "the listener needs identities: {players:?}")
        }
        other => panic!("unexpected event {other:?}"),
    }

    // Playback starting has to reach the phone, or its button never updates.
    fake.set_playing(true).await;
    let played = next_event(
        &mut watcher,
        |event| matches!(event, MprisEvent::Player(state) if state.bus_name == bus_name),
    )
    .await;
    match played {
        MprisEvent::Player(state) => {
            assert_eq!(state.identity, identity);
            assert!(state.is_playing);
            assert_eq!(state.title.as_deref(), Some("Original"));
        }
        other => panic!("unexpected event {other:?}"),
    }

    // So does a track change.
    fake.change_track("Second").await;
    let changed = next_event(&mut watcher, |event| matches!(event, MprisEvent::Player(state) if state.title.as_deref() == Some("Second"))).await;
    match changed {
        MprisEvent::Player(state) => assert_eq!(state.bus_name, bus_name),
        other => panic!("unexpected event {other:?}"),
    }

    // A seek is announced only by `Seeked`; without this the phone's progress
    // bar stays where the track started.
    fake.move_position(45_000_000).await;
    let seeked = next_event(
        &mut watcher,
        |event| matches!(event, MprisEvent::Player(state) if state.position_seconds == 45),
    )
    .await;
    match seeked {
        MprisEvent::Player(state) => assert_eq!(state.bus_name, bus_name),
        other => panic!("unexpected event {other:?}"),
    }

    fake.unpublish(&bus, &bus_name).await;
}

#[tokio::test]
async fn a_phone_player_is_published_and_its_controls_reach_the_wire() {
    let Some(bus) = session_bus().await else {
        return;
    };
    // Keep the session bus connection alive for the duration of the test.
    let service = MprisService::new(bus.clone());

    let device_id = format!("testdevice{:04}", std::process::id() % 10_000);
    let player = "BraidTestPlayer".to_string();
    let (requests, mut received) = mpsc::unbounded_channel();
    let remote = RemotePlayer::publish(
        &device_id,
        &player,
        format!("{player} (Test Phone)"),
        PlayerState {
            bus_name: player.clone(),
            title: Some("Song".into()),
            artist: Some("Band".into()),
            album: Some("Record".into()),
            is_playing: true,
            position_seconds: 10,
            length_seconds: 210,
            volume_percent: 50,
            can_play: true,
            can_pause: true,
            can_go_next: true,
            can_go_previous: true,
            can_seek: true,
            loop_status: "None".into(),
            ..PlayerState::default()
        },
        move |request: MprisRequest| {
            let _ = requests.send(request);
        },
    )
    .await
    .expect("publishing a remote player");

    let bus_name = remote.bus_name().to_string();
    assert_eq!(bus_name, remote_player_bus_name(&device_id, &player));

    // What a local MPRIS client sees.
    // What a local MPRIS client sees. The proxies skip zbus's property cache so
    // every read goes to the bus, which is what a Shell widget does when it
    // reacts to `PropertiesChanged`.
    let client = ClientPlayerProxy::builder(&bus)
        .destination(bus_name.clone())
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .expect("connecting to the published player");
    let root = ClientRootProxy::builder(&bus)
        .destination(bus_name.clone())
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .expect("connecting to the published player");
    let properties = zbus::fdo::PropertiesProxy::builder(&bus)
        .destination(bus_name.clone())
        .path(MPRIS_PATH)
        .build()
        .await
        .expect("connecting to the published player's properties");
    let mut property_changes =
        properties.receive_properties_changed().await.expect("subscribing to property changes");
    // Subscribe before driving the player so no signal can be missed.
    let mut seeked = client.receive_seeked().await.expect("subscribing to Seeked");
    assert_eq!(root.identity().await.expect("identity"), format!("{player} (Test Phone)"));
    // GNOME's media widget titles a source with the desktop file's app when one
    // resolves, so a phone player must not claim Braid's own desktop entry or
    // every phone player would be listed as "Braid".
    assert_eq!(root.desktop_entry().await.expect("desktop entry"), "");
    assert_eq!(client.playback_status().await.expect("status"), "Playing");
    let metadata = client.metadata().await.expect("metadata");
    assert_eq!(text(&metadata, "xesam:title").as_deref(), Some("Song"));
    assert_eq!(text(&metadata, "xesam:album").as_deref(), Some("Record"));
    // `mpris:length` is microseconds in MPRIS, and the phone sent seconds.
    assert_eq!(i64_value(&metadata, "mpris:length"), Some(210_000_000));
    assert_eq!(client.position().await.expect("position"), 10_000_000);

    // Everything GNOME Shell's media widget reads before it shows a source:
    // `CanPlay` gates the player's existence in the list, the capability flags
    // decide which buttons it offers, and `xesam:artist` must be an array of
    // strings or the widget logs the metadata as buggy.
    assert!(client.can_play().await.expect("can play"));
    assert!(client.can_go_next().await.expect("can go next"));
    assert!(client.can_go_previous().await.expect("can go previous"));
    assert_eq!(string_array(&metadata, "xesam:artist"), Some(vec!["Band".to_string()]));

    // The widget's buttons call the Player methods directly, so the proxy
    // path must reach the phone just like `MprisService::control` does.
    client.play_pause().await.expect("play/pause");
    let request = expect_request(&mut received).await;
    assert_eq!(request.player, player);
    assert_eq!(request.parsed_action(), Some(MprisAction::PlayPause));

    // Transport calls become requests for the phone.
    client.next().await.expect("next");
    let request = expect_request(&mut received).await;
    assert_eq!(request.player, player);
    assert_eq!(request.parsed_action(), Some(MprisAction::Next));

    client.previous().await.expect("previous");
    let request = expect_request(&mut received).await;
    assert_eq!(request.parsed_action(), Some(MprisAction::Previous));

    // Volume crosses as a percentage, with no transport action smuggled in.
    service.set_volume(&bus_name, 30).await.expect("volume");
    let request = expect_request(&mut received).await;
    assert_eq!(request.set_volume, Some(30));
    assert_eq!(request.action, None);

    service.set_loop_status(&bus_name, LoopStatus::Playlist).await.expect("loop");
    let request = expect_request(&mut received).await;
    assert_eq!(request.set_loop_status.as_deref(), Some("Playlist"));
    assert_eq!(request.action, None);

    service.set_shuffle(&bus_name, true).await.expect("shuffle");
    let request = expect_request(&mut received).await;
    assert_eq!(request.set_shuffle, Some(true));

    // A relative seek is microseconds on both sides of the wire.
    service.seek(&bus_name, -2_000_000).await.expect("seek");
    let request = expect_request(&mut received).await;
    assert_eq!(request.seek, Some(-2_000_000));
    assert_eq!(request.action, None);
    // The client must see the move immediately, and hear about it.
    let signal = tokio::time::timeout(PATIENCE, seeked.next())
        .await
        .expect("a Seeked signal")
        .expect("a Seeked signal");
    assert_eq!(*signal.args().expect("seek arguments").position(), 8_000_000);

    // An absolute SetPosition is microseconds locally and milliseconds on the
    // wire, and it only applies to the track the client read.
    let track_id = text(&metadata, "mpris:trackid").expect("a track id");
    let track_id = ObjectPath::try_from(track_id.as_str()).expect("a valid track path");
    client.set_position(track_id.clone(), 60_000_000).await.expect("set position");
    let request = expect_request(&mut received).await;
    assert_eq!(request.set_position, Some(60_000));
    assert_eq!(request.action, None);

    // A stale track id is ignored outright, as the spec requires.
    let stale = ObjectPath::try_from("/dev/braid/track/stale").expect("a valid object path");
    client.set_position(stale, 1_000_000).await.expect("a stale set position is not an error");
    assert!(
        tokio::time::timeout(Duration::from_millis(300), received.recv()).await.is_err(),
        "a SetPosition for another track must not reach the phone"
    );

    // A phone-side update rewrites what clients see, and clients are told.
    let mut state = remote.state();
    state.title = Some("New Song".into());
    state.is_playing = false;
    state.length_seconds = 100;
    remote.update(state).await.expect("updating the published player");
    // Other properties are announced independently; wait for the one that
    // carries the new track.
    let signal = loop {
        let signal = tokio::time::timeout(PATIENCE, property_changes.next())
            .await
            .expect("a PropertiesChanged signal")
            .expect("a PropertiesChanged signal");
        if signal
            .args()
            .expect("the signal's arguments")
            .changed_properties()
            .contains_key("Metadata")
        {
            break signal;
        }
    };
    let change = signal.args().expect("the signal's arguments");
    assert_eq!(change.interface_name(), "org.mpris.MediaPlayer2.Player");
    assert!(
        change.changed_properties().contains_key("Metadata"),
        "clients must be told the track moved: {change:?}"
    );

    // The transport state is announced on its own, and it changed too.
    let signal = loop {
        let signal = tokio::time::timeout(PATIENCE, property_changes.next())
            .await
            .expect("a PropertiesChanged signal")
            .expect("a PropertiesChanged signal");
        if signal
            .args()
            .expect("the signal's arguments")
            .changed_properties()
            .contains_key("PlaybackStatus")
        {
            break signal;
        }
    };
    let change = signal.args().expect("the signal's arguments");
    assert!(
        change.changed_properties().contains_key("PlaybackStatus"),
        "clients must be told playback stopped: {change:?}"
    );

    let metadata = client.metadata().await.expect("metadata");
    assert_eq!(text(&metadata, "xesam:title").as_deref(), Some("New Song"));
    assert_eq!(i64_value(&metadata, "mpris:length"), Some(100_000_000));
    assert_eq!(client.playback_status().await.expect("status"), "Paused");

    // Capability flags get their own announcement. GNOME Shell only re-reads
    // `CanPlay` from `PropertiesChanged` (it never polls), so a player that
    // stops being playable has to say so or the widget keeps offering it.
    let mut state = remote.state();
    state.can_play = false;
    remote.update(state).await.expect("updating capabilities");
    loop {
        let signal = tokio::time::timeout(PATIENCE, property_changes.next())
            .await
            .expect("a PropertiesChanged signal")
            .expect("a PropertiesChanged signal");
        if signal
            .args()
            .expect("the signal's arguments")
            .changed_properties()
            .contains_key("CanPlay")
        {
            break;
        }
    }
    assert!(!client.can_play().await.expect("can play"));

    // A phone with no track must not publish empty strings: GNOME falls back
    // to "Unknown title"/"Unknown artist" only when the members are absent.
    let mut state = remote.state();
    state.title = Some(String::new());
    state.artist = Some(String::new());
    remote.update(state).await.expect("clearing the track");
    let metadata = client.metadata().await.expect("metadata");
    assert_eq!(text(&metadata, "xesam:title"), None);
    assert_eq!(string_array(&metadata, "xesam:artist"), None);
    assert!(text(&metadata, "mpris:trackid").is_some(), "the track id is mandatory");

    // A seek made on the phone moves the clients too, and they are told with
    // `Seeked` rather than having to poll `Position`.
    let mut state = remote.state();
    state.position_seconds = 90;
    remote.update(state).await.expect("a phone-side seek");
    let mut heard = false;
    while !heard {
        let signal = tokio::time::timeout(PATIENCE, seeked.next())
            .await
            .expect("a Seeked signal")
            .expect("a Seeked signal");
        let args = signal.args().expect("seek arguments");
        // Earlier seeks may still be queued; wait for this one.
        heard = *args.position() == 90_000_000;
    }
    assert_eq!(client.position().await.expect("position"), 90_000_000);

    remote.close().await.expect("closing the remote player");
}

/// The next event matching `predicate`, or a panic after [`PATIENCE`].
async fn next_event(
    watcher: &mut MprisWatcher,
    mut predicate: impl FnMut(&MprisEvent) -> bool,
) -> MprisEvent {
    let deadline = tokio::time::Instant::now() + PATIENCE;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "timed out waiting for an MPRIS event");
        match tokio::time::timeout(remaining, watcher.recv()).await {
            Ok(Some(event)) if predicate(&event) => return event,
            Ok(Some(_)) => continue,
            Ok(None) => panic!("the MPRIS watcher stopped"),
            Err(_) => panic!("timed out waiting for an MPRIS event"),
        }
    }
}

/// The next request a published player forwards to the phone.
async fn expect_request(requests: &mut mpsc::UnboundedReceiver<MprisRequest>) -> MprisRequest {
    tokio::time::timeout(PATIENCE, requests.recv())
        .await
        .expect("a request for the phone")
        .expect("the remote player is still open")
}

fn text(metadata: &HashMap<String, OwnedVariant>, key: &str) -> Option<String> {
    match &**metadata.get(key)? {
        Variant::Str(text) => Some(text.as_str().to_owned()),
        Variant::ObjectPath(path) => Some(path.as_str().to_owned()),
        _ => None,
    }
}

fn i64_value(metadata: &HashMap<String, OwnedVariant>, key: &str) -> Option<i64> {
    match &**metadata.get(key)? {
        Variant::I64(value) => Some(*value),
        Variant::U64(value) => i64::try_from(*value).ok(),
        _ => None,
    }
}

fn string_array(metadata: &HashMap<String, OwnedVariant>, key: &str) -> Option<Vec<String>> {
    match &**metadata.get(key)? {
        Variant::Array(array) => array
            .iter()
            .map(|value| match value {
                Variant::Str(text) => Some(text.as_str().to_owned()),
                _ => None,
            })
            .collect(),
        _ => None,
    }
}
