//! The braid companion application.
//!
//! A thin GTK4/libadwaita frontend over the session bus: it pairs devices,
//! toggles plugins, edits the commands phones may run, reads and sends SMS,
//! shares files, and gives the phone a remote trackpad. Every mutation goes to
//! the daemon, which owns the configuration, the certificates and the network.

mod client;
mod devices;
mod dialogs;
mod messages;
mod preferences;
mod ui;

use std::sync::OnceLock;

use anyhow::Result;
use clap::Parser;
use gtk::prelude::*;
use libadwaita as adw;

use crate::client::Client;

/// What the launcher asked for.
#[derive(Debug, Clone, Default, Parser)]
#[command(name = "braid-app", version, about = "Braid's companion application")]
pub struct Args {
    /// Open the preferences window.
    #[arg(long)]
    pub preferences: bool,
    /// Open the messaging window.
    #[arg(long)]
    pub messages: bool,
    /// Open the remote-input dialog for this device.
    #[arg(long, value_name = "DEVICE")]
    pub remote_input: Option<String>,
    /// Write a text message to a number on this device.
    #[arg(long, value_name = "DEVICE")]
    pub text: Option<String>,
    /// Choose files on this computer and send them to this device.
    #[arg(long, value_name = "DEVICE")]
    pub send_files: Option<String>,
    /// Ring this device (the find-my-phone dialog).
    #[arg(long, value_name = "DEVICE")]
    pub ring: Option<String>,
    /// Send files (or URLs) to a device.
    #[arg(long, value_name = "URI")]
    pub share: Vec<String>,
    /// Open a device's filesystem, mounting it when needed.
    #[arg(long, value_name = "DEVICE")]
    pub browse: Option<String>,
    /// Preselect a device for the window being opened.
    #[arg(long, value_name = "DEVICE")]
    pub device: Option<String>,
    /// Open the command editor.
    #[arg(long)]
    pub commands: bool,
}

static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();

/// The Tokio runtime shared by every D-Bus call.
///
/// One runtime rather than one per call keeps zbus's connection pool warm and
/// makes ordering easy to reason about.
pub fn runtime() -> &'static tokio::runtime::Runtime {
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("braid-app")
            .build()
            .expect("the Tokio runtime starts")
    })
}

fn main() -> glib::ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "braid=info".into()),
        )
        .init();

    let args = Args::parse();
    let application = adw::Application::builder()
        .application_id("dev.braid.BraidApp")
        .flags(gio::ApplicationFlags::HANDLES_OPEN)
        .build();

    application.connect_activate(move |application| {
        eprintln!("braid-app: activate");
        present(application, args.clone());
    });

    application.connect_open(move |application, files, _hint| {
        let uris: Vec<String> = files.iter().map(|file| String::from(file.uri())).collect();
        let args = Args {
            preferences: false,
            messages: false,
            remote_input: None,
            text: None,
            send_files: None,
            ring: None,
            share: uris,
            browse: None,
            device: None,
            commands: false,
        };

        share_files(application, args);
    });

    // Every option is ours; letting GApplication parse them would reject
    // the flags before `Args` ever sees them.
    application.run_with_args::<&str>(&["braid-app"])
}

/// Route the command line to one window.
fn present(application: &adw::Application, args: Args) {
    install_css();

    if !args.share.is_empty() {
        share_files(application, args);
        return;
    }

    let window = active_window(application);
    let client = connect();
    eprintln!("braid-app: connected");

    if let Some(device_id) = args.text.clone() {
        let name = device_name(&client, &device_id);
        dialogs::send_text(&client, &device_id, &name, window.as_ref());
        return;
    }

    if let Some(device_id) = args.send_files.clone() {
        let name = device_name(&client, &device_id);
        dialogs::send_files(&client, &device_id, &name, window.as_ref());
        return;
    }

    if let Some(device_id) = args.remote_input.clone() {
        dialogs::remote_input(&client, &device_id, window.as_ref());
        return;
    }

    if let Some(device_id) = args.ring.clone() {
        dialogs::ring(&client, &device_id, window.as_ref());
        return;
    }

    if let Some(device_id) = args.browse.clone() {
        dialogs::browse(&client, &device_id, window.as_ref());
        return;
    }

    if args.messages {
        messages::present(&client, args.device.clone(), window.as_ref());
        return;
    }

    preferences::present(&client, args.device.clone(), args.commands, window.as_ref());
}

/// The name a device is known by, or its id when it is not in the list.
fn device_name(client: &Client, device_id: &str) -> String {
    crate::runtime()
        .block_on(client.devices())
        .unwrap_or_default()
        .into_iter()
        .find(|device| device.id == device_id)
        .map(|device| device.name)
        .unwrap_or_else(|| device_id.to_owned())
}

/// Ask which device should receive files, then send them.
fn share_files(application: &adw::Application, args: Args) {
    let window = active_window(application);
    let client = connect();
    eprintln!("braid-app: connected");

    dialogs::share(&client, args.device.clone(), args.share.clone(), window.as_ref());
}

/// The window a dialog should be modal to, if any.
fn active_window(application: &adw::Application) -> Option<gtk::Window> {
    application.active_window()
}

/// The stylesheet for the pieces libadwaita does not already style.
const CSS: &str = "
.braid-trackpad {
    background-color: alpha(currentColor, 0.08);
    border-radius: 18px;
}

.braid-sent {
    background-color: alpha(@accent_bg_color, 0.25);
}

.braid-received {
    background-color: alpha(currentColor, 0.06);
}

.badge {
    background-color: @accent_bg_color;
    color: @accent_fg_color;
    border-radius: 999px;
    padding: 0 6px;
    font-size: 0.8em;
    font-weight: bold;
}
";

/// Load the application stylesheet once.
fn install_css() {
    static INSTALLED: std::sync::Once = std::sync::Once::new();
    INSTALLED.call_once(|| {
        let provider = gtk::CssProvider::new();
        provider.load_from_string(CSS);
        if let Some(display) = gtk::gdk::Display::default() {
            gtk::style_context_add_provider_for_display(
                &display,
                &provider,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
        }
    });
}

/// Connect to the bus and make sure the daemon is running.
fn connect() -> Client {
    let client = runtime().block_on(Client::connect()).expect("the session bus is reachable");

    if let Err(error) = runtime().block_on(client.start()) {
        ui::toast_error(&format!("The braid daemon is not running: {error}"));
    }

    client
}

/// Keep an error from being silently dropped in a background task.
pub fn report(error: Result<()>, context: &str) {
    if let Err(error) = error {
        eprintln!("braid-app: {context}: {error}");

        match version_mismatch(&error) {
            Some(hint) => ui::toast_error(&format!("{context}: {hint}")),
            None => ui::toast_error(&format!("{context}: {error}")),
        }
    }
}

/// A plain-language explanation when the app and the daemon are different builds.
///
/// The daemon rejects a well-formed call with a D-Bus type error when the two
/// sides disagree about a signature, which happens when either one was updated
/// without the other: the app then sends a thread id as a number while the
/// daemon expects a string, for example. The raw error names every type but
/// neither side, so it reads as a bug in the feature being used; naming the
/// cause points the user at the one thing that fixes it.
fn version_mismatch(error: &anyhow::Error) -> Option<&'static str> {
    let text = format!("{error:#}");

    text.contains("Signature mismatch")
        .then_some("braid-app and braidd are different builds; reinstall both from the same source")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_signature_mismatch_names_the_mismatched_binaries() {
        let error = anyhow::anyhow!(
            "org.freedesktop.zbus.Error: Signature mismatch: got `x`, expected `s`"
        );

        assert!(version_mismatch(&error).is_some());
    }

    #[test]
    fn an_unrelated_error_is_reported_verbatim() {
        assert!(version_mismatch(&anyhow::anyhow!("No such device")).is_none());
    }
}
