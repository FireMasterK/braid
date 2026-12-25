//! `braidd`: braid's session daemon.
//!
//! The daemon owns the KDE Connect transport, the trust store and every plugin,
//! and publishes the result on the session bus as `dev.braid.Daemon`. Everything
//! else in the project — the Shell extension, the GTK application and the CLI —
//! is a client of that one name.
//!
//! The clipboard bridge is fixed before the manager is built, because the
//! clipboard plugin reads through it as soon as a peer connects. On Wayland only
//! the Shell extension can read the clipboard, so braid always borrows
//! `dev.braid.Shell`. Whether that name is owned *right now* is deliberately not
//! consulted: the extension can be enabled, restarted or started after the
//! daemon, and a bridge chosen at startup would stay wrong for the life of the
//! process.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use braid_core::services::DesktopServices;
use braid_core::{ClipboardContent, Config, DeviceManager, ManagerCommand, ManagerHandle};
use braid_dbus::names;
use braid_dbus::proxy::{ShellClipboard, ShellProxy};
use braid_dbus::service::{self, DaemonState};
use braid_desktop::{MessageStore, MprisEvent, MprisWatcher, PactlSinks, SinkEvent, SinkWatcher};
use clap::Parser;
use futures::StreamExt;
use tokio::signal::unix::{SignalKind, signal};
use tracing_subscriber::EnvFilter;
use zbus::Connection;

#[derive(Debug, Parser)]
#[command(
    name = "braidd",
    version,
    about = "Braid's session daemon: KDE Connect for GNOME",
    long_about = None
)]
struct Args {
    /// Read and write configuration in this directory instead of
    /// `$XDG_CONFIG_HOME/braid`.
    #[arg(long, value_name = "DIR")]
    config_dir: Option<PathBuf>,

    /// Keep contacts and messages in memory. Nothing is written to disk, which
    /// is what the integration tests want.
    #[arg(long)]
    ephemeral: bool,

    /// Take over the bus name from a daemon that is already running.
    #[arg(long)]
    replace: bool,

    /// Log more: `-v` for debug, `-vv` for trace.
    #[arg(short, long, action = clap::ArgAction::Count)]
    verbose: u8,
}

fn main() -> Result<()> {
    let args = Args::parse();
    init_tracing(args.verbose);

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("braidd")
        .build()
        .context("starting the asynchronous runtime")?;
    runtime.block_on(run(args))
}

/// Send logs to stderr; systemd captures them in the user journal.
fn init_tracing(verbosity: u8) {
    let default = match verbosity {
        0 => "braidd=info,braid_core=info,braid_dbus=info",
        1 => "braidd=debug,braid_core=debug,braid_dbus=debug,braid_desktop=debug",
        _ => "debug",
    };
    // `RUST_LOG` wins, so a bug report can ask for one module at trace level
    // without rebuilding.
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_writer(std::io::stderr)
        .init();
}

async fn run(args: Args) -> Result<()> {
    let config = match &args.config_dir {
        Some(dir) => Config::load_or_create_in(dir.clone()).await,
        None => Config::load_or_create().await,
    }
    .context("loading the configuration")?;
    tracing::info!(
        device = %config.device.id,
        name = %config.device.name,
        "starting braid"
    );

    // The bus connection comes first: the clipboard bridge is built from it, and
    // that has to be settled before the manager starts reading. The name is
    // claimed only once every object is exported, so an activation client cannot
    // call into a half-built daemon.
    let connection = Connection::session().await.context("connecting to the session bus")?;

    let downloads =
        dirs::download_dir().unwrap_or_else(|| config.config_dir.join("downloads")).join("braid");
    tokio::fs::create_dir_all(&downloads)
        .await
        .with_context(|| format!("creating {}", downloads.display()))?;

    let mut services = DesktopServices::null(downloads).await?.connect_desktop().await;
    services = services.with_commands(config.commands.clone());
    services = services.with_mount_root(prepared_mount_root().await);
    services = services.with_clipboard_config(config.clipboard.clone());
    services = services.with_call_policies(config.call_policies());
    services = services.with_clipboard_cache(braid_core::services::clipboard_cache_dir());
    services = services.with_clipboard_outbox(braid_core::services::clipboard_outbox_dir());
    services = services.with_session_lock(braid_desktop::session_lock().await);
    services = services.with_tablet(braid_desktop::UinputTablet::open());
    services = services.with_screensaver(braid_desktop::screensaver_inhibitor().await);
    braid_core::services::reset_clipboard_dir(&services.clipboard_cache)
        .await
        .context("preparing the clipboard cache")?;
    braid_core::services::reset_clipboard_dir(&services.clipboard_outbox)
        .await
        .context("preparing the clipboard outbox")?;

    if args.ephemeral {
        tracing::info!("running with an in-memory message store");
    } else {
        let path = config.config_dir.join("messages.db");
        let store = MessageStore::open(&path)
            .await
            .with_context(|| format!("opening {}", path.display()))?;
        services = services.with_store(store);
    }

    // The Shell extension is the only thing that can read the clipboard on
    // Wayland, so its bridge is installed unconditionally. Gating it on the name
    // being owned at this instant froze one startup race into a permanent
    // failure: GNOME starts the extension after the session bus, and a daemon
    // started by the systemd unit usually wins that race. A call that finds no
    // owner fails on its own and starts working the moment the extension claims
    // the name, which is what the signal stream below relies on anyway.
    let shell_running = shell_is_running(&connection).await;
    if !shell_running {
        tracing::info!(
            "dev.braid.Shell is not running yet; clipboard reads will work once it claims the name"
        );
    }
    let outbox = services.clipboard_outbox.clone();
    services = services.with_clipboard(Arc::new(ShellClipboard::new(connection.clone(), outbox)));
    // The extension shows calls and pairing requests itself. Telling the
    // plugins avoids a second copy through the notification daemon, and the
    // watcher keeps that true if the extension starts or stops later.
    let shell_notifications = Arc::new(AtomicBool::new(shell_running));
    services = services.with_shell_notifications(shell_notifications.clone());
    tokio::spawn(watch_shell_presence(connection.clone(), shell_notifications.clone()));

    // Phone notifications go through the Shell's message tray when it is
    // available (it can carry inline replies) and the freedesktop server
    // otherwise. The bridge is installed before the manager because plugins
    // start using it as soon as a peer connects.
    let desktop_notifications = match braid_dbus::DesktopNotifications::new(
        connection.clone(),
        shell_notifications,
    )
    .await
    {
        Ok(bridge) => Some(Arc::new(bridge)),
        Err(error) => {
            tracing::debug!(%error, "the notification bridge is unavailable");
            None
        }
    };
    if let Some(bridge) = desktop_notifications.as_ref() {
        services = services.with_notification_bridge(bridge.clone());
    }

    let (manager, handle) =
        DeviceManager::start(config, services).await.context("starting the device manager")?;

    // Local sink changes have to reach the phone, or its volume sliders stay
    // where they were when it last asked.
    if PactlSinks::available().await {
        let watcher = SinkWatcher::spawn(PactlSinks::new());
        tokio::spawn(mirror_audio(watcher, handle.clone()));
    } else {
        tracing::info!("pactl is unavailable; audio volume changes will not be mirrored to phones");
    }

    if let Some(bridge) = desktop_notifications {
        tokio::spawn(forward_notification_calls(bridge, handle.clone()));
    }

    // The libnotify fallback carries a Mute button on call notifications. The
    // server only reports its own id, so the telephony plugin is asked which
    // device owns the notification before the command goes out.
    match braid_dbus::watch_call_actions(connection.clone()).await {
        Ok(actions) => {
            tokio::spawn(route_call_actions(actions, handle.clone()));
        }
        Err(error) => tracing::debug!(%error, "call notification actions are unavailable"),
    }

    let state = DaemonState::new(handle.clone());
    service::install(&connection, state.clone()).await.context("exporting the D-Bus objects")?;
    claim_name(&connection, args.replace).await?;

    // Local clipboard changes have to reach the phone. The extension only
    // reports that the owner changed (it cannot know the sharing policy), so
    // the daemon reads the text through the same bridge the plugin writes to.
    tokio::spawn(mirror_clipboard(connection.clone(), handle.clone(), state.clone()));

    // Local notifications have to reach the phone, or its notification shade
    // keeps stale entries after the desktop has dismissed them.
    match braid_desktop::NotificationMonitor::start().await {
        Ok(monitor) => {
            tokio::spawn(mirror_notifications(monitor, handle.clone()));
        }
        Err(error) => {
            tracing::info!(%error, "desktop notifications will not be mirrored to phones");
        }
    }

    // Local playback changes have to reach the phone, or its remote control
    // stays on the track it saw when it connected.
    if handle.services().mpris.is_some() {
        let manager = handle.clone();
        let watcher = MprisWatcher::spawn(connection.clone());
        tokio::spawn(mirror_media(watcher, manager));
    }

    // Both halves run until they fail or the session ends. The manager is the
    // one that matters: when it stops, the objects it describes would be stale,
    // so the bus side is dropped with it.
    let bus = tokio::spawn(service::run(connection.clone(), state));
    let devices = tokio::spawn(manager.run());

    tokio::select! {
        result = devices => finish("the device manager", result),
        result = bus => finish("the bus listener", result),
        () = shutdown_signal() => {
            tracing::info!("shutting down");
            Ok(())
        }
    }
}

/// Keep `shell` in step with the extension's ownership of its bus name.
///
/// A single check at startup is not enough: GNOME may enable or restart the
/// extension while the daemon runs, and a stale `false` would make braid raise
/// a duplicate, non-actionable call notification next to the extension's.
async fn watch_shell_presence(connection: Connection, shell: Arc<AtomicBool>) {
    let Ok(dbus) = zbus::fdo::DBusProxy::new(&connection).await else {
        return;
    };
    let Ok(mut changes) = dbus.receive_name_owner_changed().await else {
        return;
    };
    let Ok(name) = zbus::names::BusName::try_from(names::SHELL_BUS_NAME) else {
        return;
    };
    // Subscribe first, then read: a change between the startup check and the
    // subscription would otherwise be missed in both directions.
    if let Ok(present) = dbus.name_has_owner(name).await {
        shell.store(present, Ordering::Relaxed);
    }
    while let Some(signal) = changes.next().await {
        let Ok(args) = signal.args() else {
            continue;
        };
        if args.name().as_str() != names::SHELL_BUS_NAME {
            continue;
        }
        shell.store(args.new_owner().is_some(), Ordering::Relaxed);
    }
}

/// How long to wait before trying to attach to the Shell extension again.
const CLIPBOARD_RETRY: Duration = Duration::from_secs(5);

/// Turn local clipboard changes into packets for every connected phone.
///
/// The Shell extension owns the clipboard, so it reports owner changes rather
/// than the text; the daemon decides whether the policy allows sharing it and
/// reads it through the same bridge the clipboard plugin uses. The signal
/// stream follows the extension's bus name, so enabling or restarting it later
/// needs no resubscription.
///
/// The clipboard is also published once as soon as the stream is attached. That
/// is what recovers a copy made while the two were apart — during daemon start,
/// an extension restart or the retry below — instead of losing it. Publishing
/// the same content twice is a no-op, so the replay cannot echo anything back.
async fn mirror_clipboard(connection: Connection, manager: ManagerHandle, state: Arc<DaemonState>) {
    loop {
        let proxy = match ShellProxy::builder(&connection).build().await {
            Ok(proxy) => proxy,
            Err(error) => {
                tracing::debug!(%error, "cannot watch the Shell clipboard yet");
                tokio::time::sleep(CLIPBOARD_RETRY).await;
                continue;
            }
        };

        let mut changes = match proxy.receive_clipboard_owner_changed().await {
            Ok(changes) => changes,
            Err(error) => {
                tracing::debug!(%error, "cannot watch the Shell clipboard yet");
                tokio::time::sleep(CLIPBOARD_RETRY).await;
                continue;
            }
        };

        if !publish_current_clipboard(&manager, &state).await {
            return;
        }

        while let Some(signal) = changes.next().await {
            let Ok(args) = signal.args() else {
                continue;
            };
            // A write of our own (a file the phone copied) also changes the
            // owner; the extension tags those, and they must not go back.
            if *args.owner() != "local" {
                continue;
            }

            if !publish_current_clipboard(&manager, &state).await {
                return;
            }
        }

        // The stream only ends with the bus connection, so there is nothing
        // left to watch.
        tracing::debug!("the clipboard watcher stopped");
        return;
    }
}

/// Read the clipboard and hand it to the manager.
///
/// Returns `false` once the manager has stopped, so the caller can stop watching.
async fn publish_current_clipboard(manager: &ManagerHandle, state: &DaemonState) -> bool {
    let policy = manager.services().clipboard_config();
    if !policy.send {
        return true;
    }
    let max_bytes = u64::from(policy.max_file_size_mb).saturating_mul(1024 * 1024);

    let content = match manager.services().clipboard.read_content(max_bytes).await {
        Ok(Some(content)) => content,
        Ok(None) => return true,
        Err(error) => {
            tracing::debug!(%error, "reading the clipboard failed");
            return true;
        }
    };
    if matches!(&content, ClipboardContent::Text(text) if text.is_empty()) {
        return true;
    }

    state.touch_clipboard();
    if manager.command(ManagerCommand::PublishClipboard(content)).await.is_err() {
        tracing::debug!("the manager stopped; no longer mirroring the clipboard");
        return false;
    }
    true
}

/// Turn local MPRIS changes into `kdeconnect.mpris` packets for every phone.
async fn mirror_media(mut watcher: MprisWatcher, manager: ManagerHandle) {
    while let Some(event) = watcher.recv().await {
        let command = match event {
            MprisEvent::Players(players) => ManagerCommand::PublishMprisPlayers(players),
            MprisEvent::Player(state) => {
                ManagerCommand::PublishMpris { state: Box::new(state.to_proto()) }
            }
        };
        if manager.command(command).await.is_err() {
            tracing::debug!("the manager stopped; no longer mirroring media players");
            return;
        }
    }
    tracing::debug!("the MPRIS watcher stopped");
}

/// Turn local sink changes into `kdeconnect.systemvolume` packets for every
/// phone that understands them.
async fn mirror_audio(mut watcher: SinkWatcher, manager: ManagerHandle) {
    while let Some(event) = watcher.recv().await {
        let command = match event {
            SinkEvent::List(sinks) => ManagerCommand::PublishSinkList(sinks),
            SinkEvent::Changed(sink) => ManagerCommand::PublishSinkUpdate(sink),
        };
        if manager.command(command).await.is_err() {
            tracing::debug!("the manager stopped; no longer mirroring audio sinks");
            return;
        }
    }
    tracing::debug!("the audio sink watcher stopped");
}

/// Turn local notification changes into packets for every connected phone.
async fn mirror_notifications(
    mut monitor: braid_desktop::NotificationMonitor,
    manager: ManagerHandle,
) {
    use braid_desktop::MonitorEvent;

    while let Some(event) = monitor.next().await {
        let command = match event {
            MonitorEvent::Added(notification) => {
                ManagerCommand::PublishNotification(Box::new(notification))
            }
            MonitorEvent::Removed { id } => ManagerCommand::WithdrawNotification(id),
        };
        if manager.command(command).await.is_err() {
            tracing::debug!("the manager stopped; no longer mirroring notifications");
            return;
        }
    }
    tracing::debug!("the notification monitor stopped");
}

/// Route a notification action or dismissal back to the phone.
async fn forward_notification_calls(
    bridge: Arc<braid_dbus::DesktopNotifications>,
    manager: ManagerHandle,
) {
    use braid_dbus::NotificationCall;

    while let Some(call) = bridge.next_call().await {
        let command = match call {
            NotificationCall::Action { device_id, remote_id, action } => {
                ManagerCommand::InvokeNotificationAction { device_id, id: remote_id, key: action }
            }
            NotificationCall::Dismiss { device_id, remote_id } => {
                ManagerCommand::DismissNotification { device_id, id: remote_id }
            }
        };
        if manager.command(command).await.is_err() {
            tracing::debug!("the manager stopped; no longer routing notification calls");
            return;
        }
    }
}

/// Send a Mute command when the user presses the button on a call
/// notification that braid raised itself.
///
/// Only the telephony plugin knows which device a local notification id
/// belongs to, and only the manager can send a packet, so the lookup goes
/// through both.
async fn route_call_actions(
    mut actions: tokio::sync::mpsc::UnboundedReceiver<(u32, String)>,
    manager: ManagerHandle,
) {
    use braid_core::plugins::telephony::{MUTE_ACTION, TelephonyPlugin};

    while let Some((id, action)) = actions.recv().await {
        if action != MUTE_ACTION {
            continue;
        }
        let Some(telephony) = manager.registry().get::<TelephonyPlugin>("telephony") else {
            continue;
        };
        let Some(device_id) = telephony.device_for_local_notification(id).await else {
            // The notification was not a call, or the call has ended.
            continue;
        };
        if manager.command(ManagerCommand::MuteCall(device_id)).await.is_err() {
            tracing::debug!("the manager stopped; no longer routing call actions");
            return;
        }
    }
}

/// Claim the daemon's bus name.
///
/// D-Bus activation runs the binary with no arguments, and the bus waits for
/// this name to appear before returning from the call that activated us. It is
/// claimed after the objects exist, because a client that sees the name
/// immediately introspects the tree.
///
/// `DoNotQueue` makes a second daemon fail fast instead of waiting for the
/// first to exit; `--replace` explicitly takes the name over.
async fn claim_name(connection: &Connection, replace: bool) -> Result<()> {
    let mut flags = zbus::fdo::RequestNameFlags::DO_NOT_QUEUE;
    if replace {
        flags |= zbus::fdo::RequestNameFlags::REPLACE_EXISTING;
    }
    match connection.request_name_with_flags(names::BUS_NAME, flags).await {
        Ok(_) => Ok(()),
        Err(error) => {
            Err(error).with_context(|| format!("claiming {} on the session bus", names::BUS_NAME))
        }
    }
}

/// Whether the Shell extension has claimed its name.
///
/// A missing Shell is normal — a headless session, or a session where the
/// extension is disabled — so a failure here only costs clipboard reading and
/// makes braid show its own call notifications.
async fn shell_is_running(connection: &Connection) -> bool {
    let Ok(dbus) = zbus::fdo::DBusProxy::new(connection).await else {
        return false;
    };
    let Ok(name) = zbus::names::BusName::try_from(names::SHELL_BUS_NAME) else {
        return false;
    };
    dbus.name_has_owner(name).await.unwrap_or(false)
}

/// `$XDG_RUNTIME_DIR/braid/mounts`, where the SFTP plugin puts phone
/// filesystems.
async fn prepared_mount_root() -> PathBuf {
    let root = braid_core::config::runtime_dir().join("mounts");
    if let Err(error) = tokio::fs::create_dir_all(&root).await {
        tracing::debug!(%error, path = %root.display(), "creating the mount root failed");
    }
    root
}

/// SIGTERM or SIGINT, whichever arrives first.
///
/// SIGTERM is what systemd sends; Ctrl-C is what a developer sends. Both should
/// end the daemon cleanly, so mounts and sockets are released.
async fn shutdown_signal() {
    let mut terminate = match signal(SignalKind::terminate()) {
        Ok(signal) => signal,
        Err(error) => {
            tracing::debug!(%error, "SIGTERM handling unavailable");
            let _ = tokio::signal::ctrl_c().await;
            return;
        }
    };
    tokio::select! {
        _ = terminate.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
}

/// Turn a joined task into the daemon's result.
fn finish(what: &str, result: Result<Result<()>, tokio::task::JoinError>) -> Result<()> {
    match result {
        Ok(Ok(())) => {
            tracing::info!("{what} stopped");
            Ok(())
        }
        Ok(Err(error)) => Err(error).with_context(|| format!("{what} failed")),
        Err(error) => Err(error).with_context(|| format!("{what} panicked")),
    }
}
