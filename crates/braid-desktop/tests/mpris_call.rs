//! Call-time media control, against a private session bus.
//!
//! `MprisService::pause_all_playing` and `resume_paused` are what a ringing or
//! answered call uses to quiet the desktop. They act on *every* player on the
//! bus, so testing them on the developer's session would pause whatever they
//! are listening to and race the other MPRIS tests in this crate. Instead this
//! file starts its own `dbus-daemon` and publishes fake players there.
//!
//! If `dbus-daemon` is missing the tests skip, matching the rest of the suite.

use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use braid_desktop::{MPRIS_PATH, MprisService};
use tokio::io::AsyncBufReadExt;
use zbus::connection::Builder;
use zbus::{Connection, interface};

/// Serial number for fake players, so tests never share a bus name.
static NEXT_FAKE: AtomicUsize = AtomicUsize::new(0);

/// What a fake player recorded and reports.
#[derive(Debug, Default)]
struct FakeState {
    playing: bool,
    /// Pause calls, so the test can tell a restore apart from a second pause.
    pauses: u32,
    /// Play calls, so the test can tell what the restore touched.
    plays: u32,
}

/// A player that only knows the transport state call handling touches.
///
/// Each player owns its own bus connection: every MPRIS player lives at the
/// same object path, and two players sharing a connection would overwrite one
/// another's interfaces.
#[derive(Debug, Clone)]
struct FakePlayer {
    state: Arc<Mutex<FakeState>>,
    /// Kept alive so the exported objects stay on the bus.
    _connection: Connection,
}

impl FakePlayer {
    /// Publish a player on `connection` and return it with its bus name.
    async fn publish(connection: Connection) -> (Self, String) {
        let serial = NEXT_FAKE.fetch_add(1, Ordering::Relaxed);
        let bus_name =
            format!("org.mpris.MediaPlayer2.braidcalltest{}{serial}", std::process::id());
        let player = Self {
            state: Arc::new(Mutex::new(FakeState::default())),
            _connection: connection.clone(),
        };
        connection.request_name(bus_name.clone()).await.expect("claiming the fake player's name");
        connection
            .object_server()
            .at(MPRIS_PATH, player.clone())
            .await
            .expect("exporting the fake player");
        connection
            .object_server()
            .at(MPRIS_PATH, FakeRoot)
            .await
            .expect("exporting the fake player's root interface");
        (player, bus_name)
    }

    /// Put the player in the given transport state, as a phone-side event would.
    fn set_playing(&self, playing: bool) {
        self.state.lock().unwrap().playing = playing;
    }

    fn pauses(&self) -> u32 {
        self.state.lock().unwrap().pauses
    }

    fn plays(&self) -> u32 {
        self.state.lock().unwrap().plays
    }
}

/// The `org.mpris.MediaPlayer2` half, which only carries the identity.
#[derive(Debug, Clone, Copy)]
struct FakeRoot;

#[interface(name = "org.mpris.MediaPlayer2")]
impl FakeRoot {
    #[zbus(property)]
    fn identity(&self) -> String {
        "Braid Call Test".to_string()
    }
}

#[interface(name = "org.mpris.MediaPlayer2.Player")]
impl FakePlayer {
    fn play(&self) {
        let mut state = self.state.lock().unwrap();
        state.plays += 1;
        state.playing = true;
    }

    fn pause(&self) {
        let mut state = self.state.lock().unwrap();
        state.pauses += 1;
        state.playing = false;
    }

    #[zbus(property)]
    fn playback_status(&self) -> String {
        if self.state.lock().unwrap().playing { "Playing".into() } else { "Paused".into() }
    }

    #[zbus(property)]
    fn can_play(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_pause(&self) -> bool {
        true
    }
}

/// A `dbus-daemon` whose lifetime is the test's.
#[derive(Debug)]
struct BusGuard(tokio::process::Child);

impl Drop for BusGuard {
    fn drop(&mut self) {
        let _ = self.0.start_kill();
    }
}

/// A private session bus, or `None` when one cannot be started.
struct PrivateBus {
    address: String,
    _guard: BusGuard,
}

impl PrivateBus {
    /// A new connection to this bus. Players need separate connections.
    async fn connect(&self) -> Connection {
        Builder::address(self.address.as_str())
            .build()
            .await
            .expect("connecting to the private bus")
    }
}

async fn private_bus() -> Option<PrivateBus> {
    let mut child = match tokio::process::Command::new("dbus-daemon")
        .args(["--session", "--nofork", "--print-address"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            eprintln!("no dbus-daemon ({error}); skipping the call media test");
            return None;
        }
    };
    let stdout = child.stdout.take().expect("the daemon's address is piped");
    let mut reader = tokio::io::BufReader::new(stdout);
    let mut address = String::new();
    // A daemon that never answers would hang the test; a read error would
    // leave the address empty.
    if tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut address)).await.is_err() {
        eprintln!("dbus-daemon did not print an address; skipping the call media test");
        return None;
    }
    let address = address.trim().to_string();
    if address.is_empty() {
        eprintln!("dbus-daemon printed no address; skipping the call media test");
        return None;
    }
    Some(PrivateBus { address, _guard: BusGuard(child) })
}

#[tokio::test]
async fn a_call_pauses_playing_players_and_resumes_only_those() {
    let Some(bus) = private_bus().await else {
        return;
    };
    let service = MprisService::new(bus.connect().await);
    let (playing, playing_bus) = FakePlayer::publish(bus.connect().await).await;
    let (idle, idle_bus) = FakePlayer::publish(bus.connect().await).await;
    playing.set_playing(true);

    let paused = service.pause_all_playing().await.expect("pausing players");

    assert!(paused.contains(&playing_bus), "the playing player should be paused: {paused:?}");
    assert!(!paused.contains(&idle_bus), "a player already paused must be untouched");
    assert_eq!(playing.pauses(), 1);
    assert_eq!(idle.pauses(), 0, "an idle player must not be paused for a call");

    // The restore only resumes players still paused: a player the user
    // restarted during the call is left at their choice.
    playing.set_playing(true);
    service.resume_paused(std::slice::from_ref(&playing_bus)).await.expect("resuming players");
    assert_eq!(playing.plays(), 0, "a player the user resumed must not be restarted");

    // A player the call left paused is started again.
    playing.set_playing(false);
    service.resume_paused(std::slice::from_ref(&playing_bus)).await.expect("resuming players");
    assert_eq!(playing.plays(), 1);
    assert_eq!(idle.plays(), 0, "a player the call never touched must stay paused");
}

#[tokio::test]
async fn an_idle_bus_makes_pausing_a_no_op() {
    let Some(bus) = private_bus().await else {
        return;
    };
    let service = MprisService::new(bus.connect().await);
    // Nothing is playing, so there is nothing to remember or restore.
    assert!(service.pause_all_playing().await.expect("pausing players").is_empty());
    service.resume_paused(&[]).await.expect("resuming no players");
}
