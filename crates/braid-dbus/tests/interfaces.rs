//! The bus surface, exercised through a real session bus.
//!
//! These tests need `DBUS_SESSION_BUS_ADDRESS`; without one they skip rather
//! than fail, because `cargo test` on a build machine has no session. The
//! project's `just test` runs inside the developer's session, so they do run
//! there, and `just nested-shell` runs them inside the devkit bus.
//!
//! Nothing here claims `dev.braid.Daemon`: the proxies are pointed at the
//! test's own unique name, so a daemon the developer is running is untouched.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use braid_core::services::DesktopServices;
use braid_core::{Config, DeviceManager, ManagerCommand};
use braid_dbus::proxy::{AudioProxy, DaemonProxy};
use braid_dbus::service::{self, DaemonState};
use braid_desktop::{Sink, SinkProvider};
use tokio::sync::Mutex;
use zbus::Connection;
use zbus::fdo::ObjectManagerProxy;
use zbus::proxy::CacheProperties;
use zbus::{OwnedVariant, Variant};

/// A session bus, or `None` when there is none to test against.
async fn session_bus() -> Option<Connection> {
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none() {
        eprintln!("no session bus; skipping the D-Bus test");
        return None;
    }
    match Connection::session().await {
        Ok(connection) => Some(connection),
        Err(error) => {
            eprintln!("no session bus ({error}); skipping the D-Bus test");
            None
        }
    }
}

/// A directory no other test shares.
fn scratch_dir(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("braid-dbus-{name}-{}", std::process::id()))
}

/// A running manager plus the objects it describes, installed on `connection`.
struct Daemon {
    connection: Connection,
    handle: braid_core::ManagerHandle,
    devices: tokio::task::JoinHandle<anyhow::Result<()>>,
    dir: PathBuf,
}

impl Daemon {
    async fn start(name: &str) -> Option<Self> {
        Self::start_with_sinks(name, None).await
    }

    /// Start a daemon, optionally with a fake audio-sink provider.
    async fn start_with_sinks(name: &str, sinks: Option<Arc<dyn SinkProvider>>) -> Option<Self> {
        let connection = session_bus().await?;
        let dir = scratch_dir(name);
        let _ = tokio::fs::remove_dir_all(&dir).await;

        let mut config = Config::load_or_create_in(&dir).await.expect("a fresh configuration");
        // The protocol's TCP port is fixed; the kernel can pick one for tests
        // that never accept a connection.
        config.listen_port = 0;
        // A developer's daemon is usually running on this bus, and it would
        // discover every test instance as a device. Tests only need the D-Bus
        // surface, so stay off the network. The value is persisted so the bus
        // properties and the file agree.
        config.discoverable = false;
        config.save().await.expect("saving the test configuration");

        let mut services = DesktopServices::null(std::env::temp_dir())
            .await
            .unwrap()
            .with_clipboard_config(config.clipboard.clone());
        if let Some(sinks) = sinks {
            services.sinks = sinks;
        }
        let (manager, handle) = DeviceManager::start(config, services).await.unwrap();
        let state = DaemonState::new(handle.clone());
        service::install(&connection, state).await.unwrap();
        let devices = tokio::spawn(manager.run());

        Some(Self { connection, handle, devices, dir })
    }

    /// A proxy aimed at this test's connection rather than the well-known name.
    async fn proxy(&self) -> DaemonProxy<'static> {
        let destination = self.connection.unique_name().expect("a unique name").to_string();
        DaemonProxy::builder(&self.connection)
            .destination(destination)
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .expect("the daemon object is installed")
    }

    async fn object_manager(&self) -> ObjectManagerProxy<'static> {
        let destination = self.connection.unique_name().expect("a unique name").to_string();
        ObjectManagerProxy::builder(&self.connection)
            .destination(destination)
            .path(braid_dbus::OBJECT_PATH_ROOT)
            .build()
            .await
            .expect("the object manager is installed")
    }

    async fn stop(self) {
        let _ = self.handle.command(ManagerCommand::Shutdown).await;
        let _ = tokio::time::timeout(Duration::from_secs(10), self.devices).await;
        let _ = tokio::fs::remove_dir_all(&self.dir).await;
    }
}

fn config_file(dir: &Path) -> PathBuf {
    dir.join("config.toml")
}

/// What a fake sink provider has been asked to do.
#[derive(Debug, Default)]
struct FakeSinkState {
    sinks: Vec<Sink>,
    volume_calls: Vec<(String, i64)>,
    mute_calls: Vec<(String, bool)>,
    default_calls: Vec<String>,
}

/// A fake audio provider a daemon can be built around.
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

    /// Wait until every recorded call satisfies `predicate`.
    async fn wait_for_calls(
        &self,
        what: &str,
        predicate: impl Fn(&FakeSinkState) -> bool,
    ) -> FakeSinkState {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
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
            assert!(tokio::time::Instant::now() < deadline, "timed out waiting for {what}");
            tokio::time::sleep(Duration::from_millis(20)).await;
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

fn dictionary_text(dictionary: &HashMap<String, OwnedVariant>, key: &str) -> Option<String> {
    match dictionary.get(key).map(|value| &**value)? {
        Variant::Str(text) => Some(text.as_str().to_owned()),
        _ => None,
    }
}

fn dictionary_i64(dictionary: &HashMap<String, OwnedVariant>, key: &str) -> Option<i64> {
    match dictionary.get(key).map(|value| &**value)? {
        Variant::I32(number) => Some(i64::from(*number)),
        Variant::I64(number) => Some(*number),
        Variant::U32(number) => Some(i64::from(*number)),
        Variant::U64(number) => i64::try_from(*number).ok(),
        Variant::U8(number) => Some(i64::from(*number)),
        _ => None,
    }
}

fn dictionary_bool(dictionary: &HashMap<String, OwnedVariant>, key: &str) -> Option<bool> {
    match dictionary.get(key).map(|value| &**value)? {
        Variant::Bool(flag) => Some(*flag),
        _ => None,
    }
}

/// The configuration as persisted, once the daemon has flushed it.
///
/// D-Bus setters hand the change to the manager and return, and the manager
/// publishes the new value before it writes the file. A read right after the
/// call can therefore still see the previous contents, so wait for the write
/// instead of assuming it already happened.
async fn saved_config(dir: &Path, expected: &str) -> String {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let contents = tokio::fs::read_to_string(config_file(dir)).await.unwrap_or_default();
        if contents.contains(expected) || tokio::time::Instant::now() >= deadline {
            return contents;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn daemon_properties_describe_this_installation() {
    let Some(daemon) = Daemon::start("properties").await else {
        return;
    };
    let config = Config::load_or_create_in(&daemon.dir).await.unwrap();
    let proxy = daemon.proxy().await;

    assert_eq!(proxy.id().await.unwrap(), config.device.id);
    assert_eq!(proxy.device_type().await.unwrap(), config.device.kind.as_str());
    assert_eq!(proxy.protocol_version().await.unwrap(), braid_proto::PROTOCOL_VERSION);
    assert_eq!(proxy.discoverable().await.unwrap(), config.discoverable);
    assert!(proxy.devices().await.unwrap().is_empty(), "no peer has connected");

    daemon.stop().await;
}

#[tokio::test]
async fn renaming_writes_the_configuration() {
    let Some(daemon) = Daemon::start("rename").await else {
        return;
    };
    let proxy = daemon.proxy().await;

    proxy.set_name_method("Workstation").await.unwrap();
    assert_eq!(proxy.name().await.unwrap(), "Workstation");

    let saved = saved_config(&daemon.dir, "Workstation").await;
    assert!(
        saved.contains("Workstation"),
        "the name belongs in config.toml so the next start keeps it:\n{saved}"
    );

    // The same check the daemon makes: a name the wire protocol cannot carry is
    // refused, and the old one stays.
    assert!(proxy.set_name_method("").await.is_err());
    assert_eq!(proxy.name().await.unwrap(), "Workstation");

    daemon.stop().await;
}

#[tokio::test]
async fn discoverability_round_trips_through_the_bus() {
    let Some(daemon) = Daemon::start("discoverable").await else {
        return;
    };
    let proxy = daemon.proxy().await;

    proxy.set_discoverable(false).await.unwrap();
    assert!(!proxy.discoverable().await.unwrap());
    let saved = saved_config(&daemon.dir, "discoverable = false").await;
    assert!(saved.contains("discoverable = false"), "the choice is remembered:\n{saved}");

    proxy.set_discoverable(true).await.unwrap();
    assert!(proxy.discoverable().await.unwrap());

    daemon.stop().await;
}

#[tokio::test]
async fn plugin_toggles_are_exported_and_persisted() {
    let Some(daemon) = Daemon::start("plugins").await else {
        return;
    };
    let proxy = daemon.proxy().await;

    // The property lists every plugin, so a frontend can switch back on a
    // plugin it has no id for in advance.
    let plugins = proxy.available_plugins().await.unwrap();
    let sms = plugins
        .iter()
        .find(|(id, _, _, _)| id == "sms")
        .expect("the sms plugin is part of this build");
    assert!(sms.3, "plugins start enabled");
    assert!(!sms.1.is_empty() && !sms.2.is_empty(), "each plugin is described");

    proxy.set_plugin_enabled("sms", false).await.unwrap();
    let plugins = proxy.available_plugins().await.unwrap();
    let sms = plugins.iter().find(|(id, _, _, _)| id == "sms").unwrap();
    assert!(!sms.3, "the toggled-off plugin stays in the list");

    let saved = saved_config(&daemon.dir, "sms = false").await;
    assert!(saved.contains("sms = false"), "the choice is remembered:\n{saved}");

    assert!(
        proxy.set_plugin_enabled("not-a-plugin", false).await.is_err(),
        "an unknown plugin is an error, not a silent no-op"
    );

    daemon.stop().await;
}

#[tokio::test]
async fn clipboard_settings_round_trip_through_the_bus() {
    let Some(daemon) = Daemon::start("clipboard").await else {
        return;
    };
    let proxy = daemon.proxy().await;

    assert!(proxy.clipboard_send().await.unwrap(), "a fresh installation shares both ways");
    assert!(proxy.clipboard_receive().await.unwrap());
    assert!(proxy.clipboard_sync_on_connect().await.unwrap());
    assert!(proxy.clipboard_share_files().await.unwrap());
    assert_eq!(proxy.clipboard_max_file_size().await.unwrap(), 50);

    proxy.set_clipboard_send(false).await.unwrap();
    proxy.set_clipboard_receive(false).await.unwrap();
    proxy.set_clipboard_sync_on_connect(false).await.unwrap();
    proxy.set_clipboard_share_files(false).await.unwrap();
    proxy.set_clipboard_max_file_size(8).await.unwrap();

    assert!(!proxy.clipboard_send().await.unwrap());
    assert!(!proxy.clipboard_receive().await.unwrap());
    assert!(!proxy.clipboard_sync_on_connect().await.unwrap());
    assert!(!proxy.clipboard_share_files().await.unwrap());
    assert_eq!(proxy.clipboard_max_file_size().await.unwrap(), 8);

    let saved = saved_config(&daemon.dir, "sync_on_connect = false").await;
    assert!(saved.contains("[clipboard]"), "the policy lives in config.toml:\n{saved}");
    assert!(saved.contains("send = false"), "{saved}");
    assert!(saved.contains("receive = false"), "{saved}");
    assert!(saved.contains("share_files = false"), "{saved}");
    assert!(saved.contains("max_file_size_mb = 8"), "{saved}");

    daemon.stop().await;
}

#[tokio::test]
async fn call_settings_round_trip_through_the_bus() {
    let Some(daemon) = Daemon::start("calls").await else {
        return;
    };
    let proxy = daemon.proxy().await;

    assert_eq!(proxy.call_ringing_volume().await.unwrap(), "lower");
    assert!(!proxy.call_ringing_pause().await.unwrap());
    assert_eq!(proxy.call_talking_volume().await.unwrap(), "mute");
    assert!(proxy.call_talking_microphone().await.unwrap());
    assert!(proxy.call_talking_pause().await.unwrap());

    proxy.set_call_ringing_volume("mute").await.unwrap();
    proxy.set_call_ringing_pause(true).await.unwrap();
    proxy.set_call_talking_volume("lower").await.unwrap();
    proxy.set_call_talking_microphone(false).await.unwrap();
    proxy.set_call_talking_pause(false).await.unwrap();

    assert_eq!(proxy.call_ringing_volume().await.unwrap(), "mute");
    assert!(proxy.call_ringing_pause().await.unwrap());
    assert_eq!(proxy.call_talking_volume().await.unwrap(), "lower");
    assert!(!proxy.call_talking_microphone().await.unwrap());
    assert!(!proxy.call_talking_pause().await.unwrap());

    let saved = saved_config(&daemon.dir, "ringing_volume = \"mute\"").await;
    assert!(saved.contains("[telephony]"), "the policy lives in config.toml:\n{saved}");
    assert!(saved.contains("talking_volume = \"lower\""), "{saved}");

    // An unknown action is refused instead of being stored silently.
    assert!(
        proxy.set_call_ringing_volume("shout").await.is_err(),
        "an unknown volume action must be rejected"
    );
    assert_eq!(proxy.call_ringing_volume().await.unwrap(), "mute");

    daemon.stop().await;
}

#[tokio::test]
async fn commands_round_trip_through_the_bus() {
    let Some(daemon) = Daemon::start("commands").await else {
        return;
    };
    let proxy = daemon.proxy().await;

    let defaults = proxy.commands().await.unwrap();
    assert!(!defaults.is_empty(), "a fresh installation offers the safe commands");

    let wanted = vec![
        ("say-hi".to_owned(), "Say hi".to_owned(), "notify-send hi".to_owned()),
        ("lock".to_owned(), "Lock".to_owned(), "loginctl lock-session".to_owned()),
    ];
    proxy.set_commands(wanted.clone()).await.unwrap();
    assert_eq!(proxy.commands().await.unwrap(), wanted);

    let saved = saved_config(&daemon.dir, "notify-send hi").await;
    assert!(saved.contains("notify-send hi"), "the commands are remembered:\n{saved}");

    daemon.stop().await;
}

#[tokio::test]
async fn the_object_manager_starts_with_no_devices() {
    let Some(daemon) = Daemon::start("objects").await else {
        return;
    };

    // The daemon object itself is a child of the manager's root, but no device
    // objects exist until a peer is found: the local device is described by
    // Daemon1 rather than by a Device1 object.
    let objects = daemon.object_manager().await.get_managed_objects().await.unwrap();
    let devices: Vec<_> = objects
        .keys()
        .map(|path| path.as_str())
        .filter(|path| path.starts_with(braid_dbus::DEVICE_PATH_PREFIX))
        .collect();
    assert!(devices.is_empty(), "unexpected devices: {devices:?}");

    daemon.stop().await;
}

#[tokio::test]
async fn local_audio_sinks_are_exposed_and_controllable() {
    let sinks = FakeSinks::new(vec![FakeSinks::speaker("speaker", 60)]);
    let Some(daemon) = Daemon::start_with_sinks("audio", Some(Arc::new(sinks.clone()))).await
    else {
        return;
    };

    let destination = daemon.connection.unique_name().expect("a unique name").to_string();
    let audio = AudioProxy::builder(&daemon.connection)
        .destination(destination)
        .path(braid_dbus::DAEMON_PATH)
        .cache_properties(CacheProperties::No)
        .build()
        .await
        .expect("the audio object is installed");

    let listed = audio.sinks().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(dictionary_text(&listed[0], "name").as_deref(), Some("speaker"));
    assert_eq!(dictionary_i64(&listed[0], "volume"), Some(60));
    assert_eq!(dictionary_bool(&listed[0], "enabled"), Some(true));

    audio.set_volume("speaker", 35).await.unwrap();
    audio.set_muted("speaker", true).await.unwrap();
    audio.set_default("speaker").await.unwrap();

    let state = sinks
        .wait_for_calls("the local sink to change", |state| {
            !state.volume_calls.is_empty()
                && !state.mute_calls.is_empty()
                && !state.default_calls.is_empty()
        })
        .await;
    assert_eq!(state.volume_calls, vec![("speaker".to_owned(), 35)]);
    assert_eq!(state.mute_calls, vec![("speaker".to_owned(), true)]);
    assert_eq!(state.default_calls, vec!["speaker".to_owned()]);

    // Re-publishing with no peers connected is a no-op, not an error.
    audio.request_sinks().await.unwrap();

    daemon.stop().await;
}
