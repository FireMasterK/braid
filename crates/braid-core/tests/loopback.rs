//! End-to-end tests with two daemons in one process.
//!
//! These exercise the whole stack the way the real daemon does: two independent
//! `DeviceManager`s discover each other over UDP broadcast, dial each other's
//! TCP listener, complete the inverted TLS handshake, pair, and then exchange
//! packets and payloads. Unit tests cover each layer in isolation; this file is
//! the one that would catch a layer wired up wrong.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use braid_core::{
    Config, DesktopServices, DeviceManager, ManagerCommand, ManagerEvent, ManagerHandle,
};
use braid_desktop::{Sink, SinkProvider};
use tokio::sync::{Mutex, broadcast};
use tokio::task::JoinHandle;

/// How long the tests wait for discovery and connections.
const PATIENCE: Duration = Duration::from_secs(30);

/// A running daemon plus the state the tests inspect.
struct Daemon {
    handle: ManagerHandle,
    runner: JoinHandle<anyhow::Result<()>>,
    events: broadcast::Receiver<ManagerEvent>,
    seen: Vec<ManagerEvent>,
    id: String,
    name: String,
    directory: PathBuf,
}

impl Daemon {
    /// Start a daemon with its own configuration, trust store and downloads
    /// directory.
    async fn start(name: &str) -> Self {
        Self::start_with_sinks(name, None).await
    }

    /// Start a daemon, optionally with a fake audio-sink provider.
    async fn start_with_sinks(name: &str, sinks: Option<Arc<dyn SinkProvider>>) -> Self {
        let directory = std::env::temp_dir().join(format!("braid-loopback-{name}"));
        std::fs::remove_dir_all(&directory).ok();
        std::fs::create_dir_all(&directory).expect("creating the test directory");

        let mut config =
            Config::load_or_create_in(&directory).await.expect("loading the test configuration");
        config.device.name = name.to_string();
        // The protocol fixes the TCP port, so let the kernel choose one; the
        // announcement carries the real value.
        config.listen_port = 0;

        let mut services = DesktopServices::null(directory.join("downloads"))
            .await
            .expect("building in-memory desktop services");
        if let Some(sinks) = sinks {
            services.sinks = sinks;
        }
        let (manager, handle) =
            DeviceManager::start(config, services).await.expect("starting the daemon");

        // Subscribe before the manager runs so no event is missed.
        let events = handle.subscribe();
        let runner = tokio::spawn(manager.run());

        let id = handle.config().device.id.clone();
        Self { handle, runner, events, seen: Vec::new(), id, name: name.to_string(), directory }
    }

    /// Drain whatever has been emitted so far into `seen`.
    fn pump(&mut self) {
        while let Ok(event) = self.events.try_recv() {
            self.seen.push(event);
        }
    }

    /// Wait until one of the events seen so far, or a future one, satisfies
    /// `predicate`.
    async fn wait_for(
        &mut self,
        what: &str,
        mut predicate: impl FnMut(&ManagerEvent) -> bool,
    ) -> ManagerEvent {
        let deadline = Instant::now() + PATIENCE;
        loop {
            self.pump();
            if let Some(event) = self.seen.iter().find(|event| predicate(event)) {
                return event.clone();
            }
            assert!(
                Instant::now() < deadline,
                "{} timed out waiting for {what}; saw {:?}",
                self.name,
                self.seen
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// The id of the named device, once discovery has produced it.
    fn peer_named(&self, name: &str) -> Option<String> {
        self.seen.iter().find_map(|event| match event {
            ManagerEvent::DeviceAdded(snapshot) | ManagerEvent::DeviceChanged(snapshot)
                if snapshot.name == name =>
            {
                Some(snapshot.id.clone())
            }
            _ => None,
        })
    }

    /// Wait for the named peer to appear and connect, then return its id.
    ///
    /// Matching on the name keeps unrelated devices that happen to be on the
    /// network out of the test.
    async fn wait_for_peer(&mut self, name: &str) -> String {
        self.wait_for("a peer to connect", |event| match event {
            ManagerEvent::DeviceChanged(snapshot) => {
                snapshot.name == name && snapshot.state == "connected"
            }
            _ => false,
        })
        .await;

        // Both daemons may dial each other, so one connection can replace the
        // other. Pairing is only meaningful once that has settled.
        tokio::time::sleep(Duration::from_millis(300)).await;
        self.peer_named(name)
            .unwrap_or_else(|| panic!("{} knows no device named {name}", self.name))
    }

    /// Stop the daemon and clean up its directory.
    async fn stop(self) {
        let _ = self.handle.command(ManagerCommand::Shutdown).await;
        let _ = tokio::time::timeout(Duration::from_secs(10), self.runner).await;
        std::fs::remove_dir_all(&self.directory).ok();
    }
}

/// Sink calls a test has observed, in order.
#[derive(Debug, Default)]
struct FakeSinkState {
    sinks: Vec<Sink>,
    volume_calls: Vec<(String, i64)>,
    mute_calls: Vec<(String, bool)>,
    default_calls: Vec<String>,
}

/// A fake audio provider shared with the daemon under test.
#[derive(Debug, Clone, Default)]
struct FakeSinks {
    state: Arc<Mutex<FakeSinkState>>,
}

impl FakeSinks {
    fn new(sinks: Vec<Sink>) -> Self {
        Self { state: Arc::new(Mutex::new(FakeSinkState { sinks, ..FakeSinkState::default() })) }
    }

    fn speaker(name: &str, volume: i64) -> Sink {
        Sink { name: name.into(), description: name.into(), volume, muted: false, enabled: true }
    }

    /// Wait until the provider has seen a call matching `predicate`.
    async fn wait_for_calls(
        &self,
        what: &str,
        predicate: impl Fn(&FakeSinkState) -> bool,
    ) -> FakeSinkState {
        let deadline = Instant::now() + PATIENCE;
        loop {
            {
                let state = self.state.lock().await;
                if predicate(&state) {
                    return FakeSinkState {
                        sinks: state.sinks.clone(),
                        volume_calls: state.volume_calls.clone(),
                        mute_calls: state.mute_calls.clone(),
                        default_calls: state.default_calls.clone(),
                    };
                }
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
}

#[async_trait]
impl SinkProvider for FakeSinks {
    async fn sinks(&self) -> anyhow::Result<Vec<Sink>> {
        Ok(self.state.lock().await.sinks.clone())
    }

    async fn set_volume(&self, name: &str, volume: i64) -> anyhow::Result<()> {
        let mut state = self.state.lock().await;
        state.volume_calls.push((name.to_owned(), volume));
        if let Some(sink) = state.sinks.iter_mut().find(|sink| sink.name == name) {
            sink.volume = volume;
        }
        Ok(())
    }

    async fn set_muted(&self, name: &str, muted: bool) -> anyhow::Result<()> {
        let mut state = self.state.lock().await;
        state.mute_calls.push((name.to_owned(), muted));
        if let Some(sink) = state.sinks.iter_mut().find(|sink| sink.name == name) {
            sink.muted = muted;
        }
        Ok(())
    }

    async fn set_default_sink(&self, name: &str) -> anyhow::Result<()> {
        let mut state = self.state.lock().await;
        state.default_calls.push(name.to_owned());
        for sink in &mut state.sinks {
            sink.enabled = sink.name == name;
        }
        Ok(())
    }
}

/// Pair the two daemons, accepting on the answering side.
async fn pair(initiator: &mut Daemon, responder: &mut Daemon, responder_name: &str) {
    let responder_id =
        initiator.peer_named(responder_name).expect("the initiator knows the responder");
    let initiator_id = initiator.id.clone();

    initiator
        .handle
        .command(ManagerCommand::Pair(responder_id))
        .await
        .expect("sending the pair request");

    responder
        .wait_for("the pairing prompt", |event| matches!(event, ManagerEvent::PairRequested { .. }))
        .await;

    responder
        .handle
        .command(ManagerCommand::AcceptPair(initiator_id))
        .await
        .expect("accepting the pair request");

    initiator
        .wait_for("pairing to finish", |event| {
            matches!(event, ManagerEvent::PairingFinished { paired: true, .. })
        })
        .await;
    responder
        .wait_for("pairing to finish", |event| {
            matches!(event, ManagerEvent::PairingFinished { paired: true, .. })
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_daemons_pair_and_share_text() {
    let mut desktop = Daemon::start("loopback-text-desktop").await;
    let mut phone = Daemon::start("loopback-text-phone").await;

    let desktop_id = desktop.id.clone();
    let phone_id = desktop.wait_for_peer("loopback-text-phone").await;
    let desktop_as_seen_by_phone = phone.wait_for_peer("loopback-text-desktop").await;
    assert_eq!(desktop_as_seen_by_phone, desktop_id, "both daemons must agree on the desktop's id");

    pair(&mut desktop, &mut phone, "loopback-text-phone").await;

    desktop
        .handle
        .command(ManagerCommand::ShareText {
            device_id: phone_id.clone(),
            text: "hello braid".into(),
        })
        .await
        .expect("sharing text");

    let event =
        phone.wait_for("the text share", |event| matches!(event, ManagerEvent::Share { .. })).await;
    match event {
        ManagerEvent::Share { device_id, kind, text } => {
            assert_eq!(device_id, desktop_id);
            assert_eq!(kind, "text");
            assert_eq!(text, "hello braid");
        }
        other => panic!("unexpected event {other:?}"),
    }

    desktop.stop().await;
    phone.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_daemons_pair_and_transfer_a_file() {
    let mut desktop = Daemon::start("loopback-file-desktop").await;
    let mut phone = Daemon::start("loopback-file-phone").await;

    let desktop_id = desktop.id.clone();
    let phone_id = desktop.wait_for_peer("loopback-file-phone").await;
    phone.wait_for_peer("loopback-file-desktop").await;

    pair(&mut desktop, &mut phone, "loopback-file-phone").await;

    // `share_file` hashes the file and serves it from a payload port; the phone
    // must download it, verify the hash and only then report it.
    let source = desktop.directory.join("braid-loopback.txt");
    let contents = b"payload transfer over the real socket\n".repeat(64);
    tokio::fs::write(&source, &contents).await.expect("writing the file to share");

    desktop
        .handle
        .command(ManagerCommand::ShareFile { device_id: phone_id.clone(), path: source })
        .await
        .expect("sharing the file");

    let event = phone
        .wait_for("the file", {
            let desktop_id = desktop_id.clone();
            move |event| match event {
                ManagerEvent::FileReceived { device_id, .. } => device_id == &desktop_id,
                // A share from any other device on the network is not our answer.
                ManagerEvent::Error { device_id, .. } => {
                    device_id.as_deref() == Some(desktop_id.as_str())
                }
                _ => false,
            }
        })
        .await;
    let path = match event {
        ManagerEvent::FileReceived { path, .. } => path,
        ManagerEvent::Error { message, .. } => panic!("the transfer failed: {message}"),
        other => panic!("unexpected event {other:?}"),
    };

    let received = tokio::fs::read(&path).await.expect("reading the received file");
    assert_eq!(received, contents);
    assert_eq!(path.file_name().unwrap(), "braid-loopback.txt");

    // The other direction: the phone shares, the desktop downloads. Both sides
    // must answer the payload connection with the right TLS role.
    let reply = phone.directory.join("braid-loopback-reply.txt");
    let reply_contents = b"payload transfer back over the real socket\n".repeat(48);
    tokio::fs::write(&reply, &reply_contents).await.expect("writing the file to share back");

    phone
        .handle
        .command(ManagerCommand::ShareFile { device_id: desktop_id.clone(), path: reply })
        .await
        .expect("sharing the file back");

    let event = desktop
        .wait_for("the reply file", move |event| match event {
            ManagerEvent::FileReceived { device_id, .. } => device_id == &phone_id,
            ManagerEvent::Error { device_id, .. } => {
                device_id.as_deref() == Some(phone_id.as_str())
            }
            _ => false,
        })
        .await;
    let reply_path = match event {
        ManagerEvent::FileReceived { path, .. } => path,
        ManagerEvent::Error { message, .. } => panic!("the reverse transfer failed: {message}"),
        other => panic!("unexpected event {other:?}"),
    };
    assert_eq!(tokio::fs::read(&reply_path).await.unwrap(), reply_contents);
    assert_eq!(reply_path.file_name().unwrap(), "braid-loopback-reply.txt");

    desktop.stop().await;
    phone.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_daemons_control_each_others_system_volume() {
    let desktop_sinks = FakeSinks::new(vec![FakeSinks::speaker("desktop-speaker", 60)]);
    let phone_sinks = FakeSinks::new(vec![FakeSinks::speaker("phone-speaker", 40)]);

    let mut desktop =
        Daemon::start_with_sinks("loopback-audio-desktop", Some(Arc::new(desktop_sinks.clone())))
            .await;
    let mut phone =
        Daemon::start_with_sinks("loopback-audio-phone", Some(Arc::new(phone_sinks.clone()))).await;

    let phone_id = desktop.wait_for_peer("loopback-audio-phone").await;
    let desktop_id = phone.wait_for_peer("loopback-audio-desktop").await;
    pair(&mut desktop, &mut phone, "loopback-audio-phone").await;

    // Desktop controls the phone: percentages cross the wire as raw volume and
    // are converted back by the receiving provider.
    desktop
        .handle
        .command(ManagerCommand::RemoteSystemVolume {
            device_id: phone_id,
            name: "phone-speaker".into(),
            volume: Some(50),
            muted: Some(true),
            default: true,
        })
        .await
        .expect("controlling the phone's sink");

    let state = phone_sinks
        .wait_for_calls("the phone sink to change", |state| {
            !state.volume_calls.is_empty()
                && !state.mute_calls.is_empty()
                && !state.default_calls.is_empty()
        })
        .await;
    assert_eq!(state.volume_calls, vec![("phone-speaker".to_owned(), 50)]);
    assert_eq!(state.mute_calls, vec![("phone-speaker".to_owned(), true)]);
    assert_eq!(state.default_calls, vec!["phone-speaker".to_owned()]);
    assert!(state.sinks[0].enabled);

    // Phone controls the desktop through the same protocol, in the other
    // direction.
    phone
        .handle
        .command(ManagerCommand::RemoteSystemVolume {
            device_id: desktop_id,
            name: "desktop-speaker".into(),
            volume: Some(25),
            muted: Some(false),
            default: true,
        })
        .await
        .expect("controlling the desktop's sink");

    let state = desktop_sinks
        .wait_for_calls("the desktop sink to change", |state| {
            !state.volume_calls.is_empty()
                && !state.mute_calls.is_empty()
                && !state.default_calls.is_empty()
        })
        .await;
    assert_eq!(state.volume_calls, vec![("desktop-speaker".to_owned(), 25)]);
    assert_eq!(state.mute_calls, vec![("desktop-speaker".to_owned(), false)]);
    assert_eq!(state.default_calls, vec!["desktop-speaker".to_owned()]);

    desktop.stop().await;
    phone.stop().await;
}
