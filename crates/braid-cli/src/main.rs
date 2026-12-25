//! `braid` — the command line client.
//!
//! Every command is one D-Bus call, so the CLI is also the quickest way to
//! check what the daemon sees while debugging the protocol.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use braid_dbus::names;
use braid_dbus::proxy::{
    DaemonProxy, DeviceProxy, FindMyPhoneProxy, MprisProxy, PingProxy, RunCommandProxy, SftpProxy,
    ShareProxy, SmsProxy,
};
use clap::{Parser, Subcommand};
use zbus::Connection;
use zbus::OwnedVariant;

/// Talk to the braid daemon.
#[derive(Debug, Parser)]
#[command(name = "braid", version, about = "Control the braid KDE Connect daemon")]
struct Args {
    /// Print machine-readable JSON where the command supports it.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// This installation's identity.
    Id,
    /// Rename this installation.
    Rename {
        /// The new name.
        name: String,
    },
    /// List known devices.
    Devices,
    /// Ask the network for devices.
    Discover {
        /// An address to announce to, instead of the broadcast address.
        address: Option<String>,
    },
    /// Pair with a device.
    Pair {
        /// Device id, or a unique part of its name.
        device: String,
    },
    /// Forget a pairing.
    Unpair {
        /// Device id, or a unique part of its name.
        device: String,
    },
    /// Accept a pairing request.
    Accept {
        /// Device id, or a unique part of its name.
        device: String,
    },
    /// Refuse a pairing request.
    Reject {
        /// Device id, or a unique part of its name.
        device: String,
    },
    /// Send a ping.
    Ping {
        /// Device id, or a unique part of its name.
        device: String,
        /// Text to show on the phone.
        #[arg(default_value = "Ping from braid")]
        message: String,
    },
    /// Ring a phone.
    Ring {
        /// Device id, or a unique part of its name.
        device: String,
        /// Ring at media volume instead of alarm volume.
        #[arg(long)]
        silent: bool,
    },
    /// Send files to a device.
    Share {
        /// Device id, or a unique part of its name.
        device: String,
        /// Files to send.
        #[arg(required = true)]
        files: Vec<String>,
    },
    /// Send text to a device.
    Text {
        /// Device id, or a unique part of its name.
        device: String,
        /// The text.
        text: String,
    },
    /// List the commands a phone offers.
    Commands {
        /// Device id, or a unique part of its name.
        device: String,
        /// Run one of the commands, by id.
        #[arg(long)]
        run: Option<String>,
        /// Ask the phone for a fresh list first.
        #[arg(long)]
        refresh: bool,
    },
    /// List a phone's messages.
    Sms {
        /// Device id, or a unique part of its name.
        device: String,
        /// Send instead of listing.
        #[arg(long)]
        send: Option<String>,
        /// Recipient address, with `--send`.
        #[arg(long)]
        to: Option<String>,
        /// Ask the phone for fresh conversations first.
        #[arg(long)]
        refresh: bool,
    },
    /// Mount a phone's filesystem.
    Mount {
        /// Device id, or a unique part of its name.
        device: String,
    },
    /// Unmount a phone's filesystem.
    Unmount {
        /// Device id, or a unique part of its name.
        device: String,
    },
    /// List the plugins this build offers.
    Plugins,
    /// Turn a plugin on or off.
    Plugin {
        /// Plugin id, as `braid plugins` prints it.
        plugin: String,
        /// `on` or `off`.
        state: String,
    },
    /// Show a phone's media players.
    Players {
        /// Device id, or a unique part of its name.
        device: String,
    },
    /// Follow manager events until interrupted.
    Watch,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "braid=warn".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let args = Args::parse();
    let connection = Connection::session().await.context("connecting to the session bus")?;
    let daemon = DaemonProxy::new(&connection).await.context(
        "the braid daemon is not running (start it with `systemctl --user start braidd`)",
    )?;

    match args.command {
        Command::Id => {
            let id = daemon.id().await?;
            let name = daemon.name().await?;
            let device_type = daemon.device_type().await?;
            let protocol = daemon.protocol_version().await?;
            if args.json {
                println!(
                    "{}",
                    serde_json::json!({
                        "id": id,
                        "name": name,
                        "type": device_type,
                        "protocol_version": protocol,
                    })
                );
            } else {
                println!("{name}");
                println!("  id       {id}");
                println!("  type     {device_type}");
                println!("  protocol {protocol}");
            }
        }
        Command::Rename { name } => {
            daemon.set_name_method(&name).await?;
            println!("Renamed to {name}.");
        }
        Command::Devices => print_devices(&connection, args.json).await?,
        Command::Discover { address } => {
            daemon.broadcast(address.as_deref().unwrap_or("")).await?;
            println!("Announced braid on the local network.");
        }
        Command::Pair { device } => {
            let device = resolve(&connection, &device).await?;
            device.pair().await?;
            println!("Pairing request sent to {}.", device.name().await?);
        }
        Command::Unpair { device } => {
            let device = resolve(&connection, &device).await?;
            let name = device.name().await?;
            device.unpair().await?;
            println!("Unpaired {name}.");
        }
        Command::Accept { device } => {
            let device = resolve(&connection, &device).await?;
            let name = device.name().await?;
            device.accept_pair().await?;
            println!("Accepted {name}.");
        }
        Command::Reject { device } => {
            let device = resolve(&connection, &device).await?;
            let name = device.name().await?;
            device.reject_pair().await?;
            println!("Rejected {name}.");
        }
        Command::Ping { device, message } => {
            let device = resolve(&connection, &device).await?;
            let name = device.name().await?;
            let proxy = PingProxy::builder(&connection).path(device.inner().path()).build().await?;
            proxy.send(&message).await?;
            println!("Pinged {name}.");
        }
        Command::Ring { device, silent } => {
            let device = resolve(&connection, &device).await?;
            let name = device.name().await?;
            let proxy =
                FindMyPhoneProxy::builder(&connection).path(device.inner().path()).build().await?;
            proxy.ring(silent).await?;
            println!("Ringing {name}.");
        }
        Command::Share { device, files } => {
            let device = resolve(&connection, &device).await?;
            let name = device.name().await?;
            let proxy =
                ShareProxy::builder(&connection).path(device.inner().path()).build().await?;
            let uris: Vec<String> = files
                .iter()
                .map(|path| {
                    if path.contains("://") {
                        path.clone()
                    } else {
                        format!("file://{}", absolute(path))
                    }
                })
                .collect();
            let refs: Vec<&str> = uris.iter().map(String::as_str).collect();
            proxy.share_files(&refs).await?;
            println!("Sending {} file(s) to {name}.", files.len());
        }
        Command::Text { device, text } => {
            let device = resolve(&connection, &device).await?;
            let name = device.name().await?;
            let proxy =
                ShareProxy::builder(&connection).path(device.inner().path()).build().await?;
            proxy.share_text(&text).await?;
            println!("Sent the text to {name}.");
        }
        Command::Commands { device, run, refresh } => {
            let device = resolve(&connection, &device).await?;
            let name = device.name().await?;
            let proxy =
                RunCommandProxy::builder(&connection).path(device.inner().path()).build().await?;

            if let Some(key) = run {
                proxy.run(&key).await?;
                println!("Ran {key} on {name}.");
            } else {
                if refresh {
                    proxy.request_commands().await?;
                    tokio::time::sleep(Duration::from_millis(400)).await;
                }
                let commands = proxy.commands().await?;
                if commands.is_empty() {
                    println!("{name} offers no commands.");
                } else {
                    let mut commands: Vec<(String, String)> = commands.into_iter().collect();
                    commands.sort_by(|left, right| left.1.cmp(&right.1));
                    for (key, label) in commands {
                        println!("{key:<24} {label}");
                    }
                }
            }
        }
        Command::Sms { device, send, to, refresh } => {
            let device = resolve(&connection, &device).await?;
            let name = device.name().await?;
            let proxy = SmsProxy::builder(&connection).path(device.inner().path()).build().await?;

            if let Some(body) = send {
                let to = to.context("--send needs --to <address>")?;
                proxy.send(&[to.as_str()], &body, 0).await?;
                println!("Sent the message to {to}.");
            } else {
                if refresh {
                    proxy.request_threads().await?;
                    tokio::time::sleep(Duration::from_millis(600)).await;
                }
                let conversations = proxy.conversations().await?;
                if conversations.is_empty() {
                    println!("No conversations cached for {name}.");
                } else {
                    for conversation in conversations {
                        let title = prop::<String>(&conversation, "name")
                            .filter(|name| !name.is_empty())
                            .or_else(|| prop(&conversation, "address"))
                            .unwrap_or_default();
                        let thread = prop::<String>(&conversation, "thread_id").unwrap_or_default();
                        let preview: String =
                            prop(&conversation, "last_message").unwrap_or_default();
                        println!("{thread:>6}  {title:<24} {preview}");
                    }
                }
            }
        }
        Command::Mount { device } => {
            let device = resolve(&connection, &device).await?;
            let proxy = SftpProxy::builder(&connection).path(device.inner().path()).build().await?;
            proxy.mount().await?;
            println!("Mounted at {}.", proxy.mount_point().await?);
            for (name, path) in proxy.folders().await? {
                println!("  {name}: {path}");
            }
        }
        Command::Unmount { device } => {
            let device = resolve(&connection, &device).await?;
            let proxy = SftpProxy::builder(&connection).path(device.inner().path()).build().await?;
            proxy.unmount().await?;
            println!("Unmounted.");
        }
        Command::Plugins => {
            for (id, name, description, enabled) in daemon.available_plugins().await? {
                let state = if enabled { "on " } else { "off" };
                println!("[{state}] {id:<20} {name} — {description}");
            }
        }
        Command::Plugin { plugin, state } => {
            let enabled = match state.as_str() {
                "on" | "enable" | "true" => true,
                "off" | "disable" | "false" => false,
                other => bail!("expected `on` or `off`, not {other:?}"),
            };
            daemon.set_plugin_enabled(&plugin, enabled).await?;
            println!("{} {}.", if enabled { "Enabled" } else { "Disabled" }, plugin);
        }
        Command::Players { device } => {
            let device = resolve(&connection, &device).await?;
            let name = device.name().await?;
            let proxy = MprisProxy::builder(&connection)
                .path(device.inner().path())
                .cache_properties(zbus::proxy::CacheProperties::No)
                .build()
                .await?;
            proxy.request_player_list().await?;

            // The list comes back as a `kdeconnect.mpris` packet, not as a
            // return value, so poll for long enough for a round trip.
            let mut players = Vec::new();
            for _ in 0..15 {
                tokio::time::sleep(Duration::from_millis(100)).await;
                players = proxy.players().await?;
                if !players.is_empty() {
                    break;
                }
            }

            if players.is_empty() {
                println!("No media players on {name}.");
            } else {
                for player in players {
                    println!("{player}");
                }
            }
        }
        Command::Watch => watch(&connection).await?,
    }

    Ok(())
}

/// List devices, with or without JSON.
async fn print_devices(connection: &Connection, json: bool) -> Result<()> {
    let devices = summaries(connection).await?;

    if json {
        let devices: Vec<serde_json::Value> = devices
            .iter()
            .map(|device| {
                serde_json::json!({
                    "id": device.id,
                    "name": device.name,
                    "type": device.device_type,
                    "connected": device.connected,
                    "paired": device.paired,
                    "pair_state": device.pair_state,
                    "verification_key": device.verification_key,
                })
            })
            .collect();
        println!("{}", serde_json::Value::Array(devices));
        return Ok(());
    }

    if devices.is_empty() {
        println!("No devices. Pair a phone from the GNOME Quick Settings menu.");
        return Ok(());
    }

    println!("{:<28} {:<20} {:<10} BATTERY", "NAME", "ID", "STATE");
    for device in devices {
        let state = if device.paired {
            if device.connected { "connected" } else { "paired" }
        } else if device.pair_state == "incoming" {
            "request"
        } else {
            "unpaired"
        };
        let battery = device.battery.map_or_else(|| "-".to_owned(), |charge| format!("{charge}%"));
        println!("{:<28} {:<20} {:<10} {}", truncate(&device.name, 27), device.id, state, battery);
    }

    Ok(())
}

/// A device as the CLI prints it.
struct Summary {
    id: String,
    name: String,
    device_type: String,
    connected: bool,
    paired: bool,
    pair_state: String,
    verification_key: String,
    battery: Option<i32>,
}

/// Every device the daemon exports.
async fn summaries(connection: &Connection) -> Result<Vec<Summary>> {
    let manager = zbus::fdo::ObjectManagerProxy::builder(connection)
        .destination(names::BUS_NAME)
        .path(names::OBJECT_PATH_ROOT)
        .build()
        .await?;
    let objects = manager.get_managed_objects().await?;
    let mut devices = Vec::new();

    for (path, interfaces) in objects {
        if names::device_id_from_path(path.as_str()).is_none() {
            continue;
        }

        let mut device = None;
        let mut battery = None;
        for (interface, props) in &interfaces {
            match interface.as_str() {
                names::DEVICE_INTERFACE => device = Some(props),
                "dev.braid.Plugin.Battery1" => battery = prop(props, "Charge"),
                _ => {}
            }
        }
        let Some(device) = device else {
            continue;
        };

        devices.push(Summary {
            id: prop(device, "Id").unwrap_or_default(),
            name: prop(device, "Name").unwrap_or_default(),
            device_type: prop(device, "Type").unwrap_or_default(),
            connected: prop(device, "Connected").unwrap_or_default(),
            paired: prop(device, "Paired").unwrap_or_default(),
            pair_state: prop(device, "PairState").unwrap_or_else(|| "unpaired".to_owned()),
            verification_key: prop(device, "VerificationKey").unwrap_or_default(),
            battery,
        });
    }

    devices.sort_by(|left, right| {
        right.connected.cmp(&left.connected).then_with(|| left.name.cmp(&right.name))
    });

    Ok(devices)
}

/// Resolve a device id or name prefix to its proxy.
async fn resolve(connection: &Connection, needle: &str) -> Result<DeviceProxy<'static>> {
    let devices = summaries(connection).await?;
    let lower = needle.to_lowercase();
    let matches: Vec<&Summary> = devices
        .iter()
        .filter(|device| {
            device.id == needle
                || device.name.to_lowercase() == lower
                || device.id.starts_with(needle)
                || device.name.to_lowercase().starts_with(&lower)
        })
        .collect();

    let device = match matches.as_slice() {
        [] => bail!("no device matches {needle:?}; run `braid devices`"),
        [device] => *device,
        many => bail!(
            "{needle:?} matches {} devices: {}",
            many.len(),
            many.iter().map(|device| device.name.as_str()).collect::<Vec<_>>().join(", ")
        ),
    };

    Ok(DeviceProxy::builder(connection).path(names::device_path(&device.id)).build().await?)
}

/// Follow manager events and print them.
async fn watch(connection: &Connection) -> Result<()> {
    use futures::StreamExt;

    let daemon = DaemonProxy::new(connection).await?;
    let mut changes = daemon.receive_devices_changed().await;
    println!("Watching. Press Ctrl-C to stop.");

    loop {
        tokio::select! {
            change = changes.next() => {
                if change.is_none() {
                    break;
                }
                for device in summaries(connection).await? {
                    println!("{}  {}  {}", device.name, device.id, device.pair_state);
                }
            }
            _ = tokio::signal::ctrl_c() => break,
        }
    }

    Ok(())
}

/// Read a property out of a variant dictionary.
fn prop<T>(props: &HashMap<String, OwnedVariant>, key: &str) -> Option<T>
where
    T: TryFrom<OwnedVariant>,
{
    props.get(key).and_then(|value| T::try_from(value.clone()).ok())
}

/// Make a path absolute without resolving it.
fn absolute(path: &str) -> String {
    if path.starts_with('/') {
        path.to_owned()
    } else {
        std::env::current_dir()
            .map(|directory| directory.join(path).to_string_lossy().into_owned())
            .unwrap_or_else(|_| path.to_owned())
    }
}

/// Shorten a name for a fixed-width column.
fn truncate(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_owned();
    }

    let mut truncated: String = text.chars().take(width.saturating_sub(1)).collect();
    truncated.push('…');
    truncated
}
