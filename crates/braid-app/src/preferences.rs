//! The preferences window: identity, pairing, plugins and the commands phones
//! may run.

use std::cell::RefCell;
use std::rc::Rc;

use gtk::prelude::*;
use libadwaita as adw;
use libadwaita::prelude::*;

use crate::client::{Client, CommandInfo, spawn};
use crate::ui;

/// Open the preferences window.
///
/// `AdwPreferencesDialog` is the modern API, but a dialog presented without an
/// application window does not keep the process alive, and braid-app opens the
/// preferences on its own. The window form is used instead so closing it ends
/// the process; the deprecation is expected to be revisited when the
/// application grows a main window.
#[allow(deprecated)]
pub fn present(
    client: &Client,
    device_hint: Option<String>,
    show_commands: bool,
    parent: Option<&gtk::Window>,
) {
    let info = match crate::runtime().block_on(client.daemon_info()) {
        Ok(info) => info,
        Err(error) => {
            eprintln!("braid-app: daemon info failed: {error}");
            ui::error_dialog(parent, "Braid is not running", &error.to_string());
            return;
        }
    };

    let devices = crate::runtime().block_on(client.devices()).unwrap_or_default();

    let window = adw::PreferencesWindow::builder()
        .title("Braid Settings")
        .search_enabled(false)
        .default_width(700)
        .default_height(760)
        .build();
    window.set_transient_for(parent);
    window.set_application(ui::application().as_ref());

    let identity = identity_page(client, &info);
    let device_page = crate::devices::page(client, devices, device_hint.as_deref());
    let plugins = plugins_page(client, &info);
    let commands = commands_page(client, &info.commands);
    let about = about_page(client, &info);

    window.add(&identity);
    window.add(&device_page);
    window.add(&plugins);
    window.add(&commands);
    window.add(&about);

    if show_commands {
        window.set_visible_page(&commands);
    } else if device_hint.is_some() {
        // A request that names a device is about that device, so skip the
        // identity page rather than making the user find it.
        window.set_visible_page(&device_page);
    }

    eprintln!("braid-app: presenting preferences window");
    window.present();
    eprintln!("braid-app: visible={}", window.is_visible());
}

/// Identity, discovery and the facts peers see.
fn identity_page(client: &Client, info: &crate::client::DaemonInfo) -> adw::PreferencesPage {
    let page =
        adw::PreferencesPage::builder().title("This Device").icon_name("computer-symbolic").build();

    let group = adw::PreferencesGroup::builder().title("Identity").build();

    let name = adw::EntryRow::builder()
        .title("Device name")
        .text(&info.name)
        .show_apply_button(true)
        .build();
    let button = gtk::Button::with_label("Rename");
    button.add_css_class("flat");
    button.set_valign(gtk::Align::Center);
    name.add_suffix(&button);

    let apply_name = {
        let client = client.clone();
        let name = name.clone();
        let action = move || {
            let client = client.clone();
            let value = name.text().to_string();
            if value.trim().is_empty() {
                return;
            }

            spawn(async move { client.set_name(&value).await }, move |result| {
                if let Err(error) = result {
                    ui::error_dialog(None, "Could not rename this device", &error.to_string());
                }
            });
        };
        Rc::new(action)
    };

    let apply_for_button = apply_name.clone();
    button.connect_clicked(move |_| apply_for_button());
    name.connect_apply(move |_| apply_name());
    group.add(&name);

    let discoverable = adw::SwitchRow::builder()
        .title("Discoverable")
        .subtitle("Announce this device on the local network")
        .active(info.discoverable)
        .build();
    let client_for_discovery = client.clone();
    discoverable.connect_active_notify(move |row| {
        let active = row.is_active();
        let client = client_for_discovery.clone();
        spawn(async move { client.set_discoverable(active).await }, move |result| {
            if let Err(error) = result {
                ui::error_dialog(None, "Could not change discovery", &error.to_string());
            }
        });
    });
    group.add(&discoverable);

    page.add(&group);

    let details = adw::PreferencesGroup::builder().title("Details").build();
    details.add(&ui::value_row("Device id", &info.id));
    details.add(&ui::value_row("Device type", &info.device_type));
    details.add(&ui::value_row(
        "Protocol version",
        &format!("KDE Connect v{}", info.protocol_version),
    ));
    page.add(&details);

    page
}

/// Global plugin switches.
fn plugins_page(client: &Client, info: &crate::client::DaemonInfo) -> adw::PreferencesPage {
    let page = adw::PreferencesPage::builder()
        .title("Plugins")
        .icon_name("application-x-addon-symbolic")
        .build();
    let group = adw::PreferencesGroup::builder()
        .title("Plugins")
        .description("Changes apply to new connections; a connected phone learns about them the next time it connects.")
        .build();

    for plugin in &info.plugins {
        let row = adw::SwitchRow::builder()
            .title(&plugin.name)
            .subtitle(&plugin.description)
            .active(plugin.enabled)
            .build();

        let client = client.clone();
        let id = plugin.id.clone();
        row.connect_active_notify(move |row| {
            let enabled = row.is_active();
            let client = client.clone();
            let id = id.clone();

            spawn(async move { client.set_plugin_enabled(&id, enabled).await }, move |result| {
                if let Err(error) = result {
                    ui::error_dialog(None, "Could not change the plugin", &error.to_string());
                }
            });
        });

        group.add(&row);
    }

    page.add(&group);
    page.add(&clipboard_group(client, info.clipboard));
    page.add(&call_group(client, &info.calls));
    page
}

/// The volume choices offered for a call phase.
pub(crate) const VOLUME_ACTIONS: [(&str, &str); 4] = [
    ("nothing", "Leave the volume alone"),
    ("lower", "Lower it"),
    ("mute", "Mute it"),
    ("restore", "Restore what a previous call changed"),
];

/// Which call phase a volume row belongs to.
#[derive(Debug, Clone, Copy)]
enum CallPhase {
    Ringing,
    Talking,
}

/// The index of a volume action in [`VOLUME_ACTIONS`].
pub(crate) fn action_index(action: &str) -> u32 {
    VOLUME_ACTIONS.iter().position(|(key, _)| *key == action).unwrap_or(0) as u32
}

/// A row that picks what a call phase does to the output volume.
fn volume_row(client: &Client, phase: CallPhase, current: &str) -> adw::ComboRow {
    let labels: Vec<&str> = VOLUME_ACTIONS.iter().map(|(_, label)| *label).collect();
    let row = adw::ComboRow::builder()
        .title("Output volume")
        .model(&gtk::StringList::new(&labels))
        .selected(action_index(current))
        .build();
    let client = client.clone();

    row.connect_selected_notify(move |row| {
        let Some((action, _)) = VOLUME_ACTIONS.get(row.selected() as usize) else {
            return;
        };
        let action = (*action).to_owned();
        let client = client.clone();

        spawn(
            async move {
                match phase {
                    CallPhase::Ringing => client.set_call_ringing_volume(&action).await,
                    CallPhase::Talking => client.set_call_talking_volume(&action).await,
                }
            },
            move |result| {
                if let Err(error) = result {
                    ui::error_dialog(None, "Could not change the call volume", &error.to_string());
                }
            },
        );
    });

    row
}

/// Call behaviour, applied by the telephony plugin.
///
/// These are the defaults; a phone given its own policy in the device list
/// ignores them.
fn call_group(client: &Client, settings: &crate::client::CallSettings) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder()
        .title("Calls")
        .description(
            "What a phone call does to this computer's audio and media. Phones with \
             their own settings in the device list ignore these.",
        )
        .build();

    let ringing_volume = volume_row(client, CallPhase::Ringing, &settings.ringing_volume);
    ringing_volume.set_subtitle("While the phone is ringing");
    group.add(&ringing_volume);
    group.add(&call_switch_row(
        client,
        CallSwitch::RingingPause,
        "Pause media while ringing",
        "Stop local playback until the call ends.",
        settings.ringing_pause,
    ));
    let talking_volume = volume_row(client, CallPhase::Talking, &settings.talking_volume);
    talking_volume.set_subtitle("While a call is in progress");
    group.add(&talking_volume);
    group.add(&call_switch_row(
        client,
        CallSwitch::TalkingMicrophone,
        "Mute the microphone during a call",
        "The phone carries the call, so the computer's microphone can be silenced.",
        settings.talking_microphone,
    ));
    group.add(&call_switch_row(
        client,
        CallSwitch::TalkingPause,
        "Pause media during a call",
        "Resume the players braid paused when the call ends.",
        settings.talking_pause,
    ));

    group
}

/// Which call switch a row writes.
#[derive(Debug, Clone, Copy)]
enum CallSwitch {
    RingingPause,
    TalkingMicrophone,
    TalkingPause,
}

/// A on/off call setting, saved through the daemon.
fn call_switch_row(
    client: &Client,
    setting: CallSwitch,
    title: &str,
    subtitle: &str,
    active: bool,
) -> adw::SwitchRow {
    let row = adw::SwitchRow::builder().title(title).subtitle(subtitle).active(active).build();
    let client = client.clone();

    row.connect_active_notify(move |row| {
        let enabled = row.is_active();
        let client = client.clone();

        spawn(
            async move {
                match setting {
                    CallSwitch::RingingPause => client.set_call_ringing_pause(enabled).await,
                    CallSwitch::TalkingMicrophone => {
                        client.set_call_talking_microphone(enabled).await
                    }
                    CallSwitch::TalkingPause => client.set_call_talking_pause(enabled).await,
                }
            },
            move |result| {
                if let Err(error) = result {
                    ui::error_dialog(None, "Could not change the call setting", &error.to_string());
                }
            },
        );
    });

    row
}

/// Which way clipboard text is allowed to travel.
#[derive(Debug, Clone, Copy)]
enum ClipboardSetting {
    Send,
    Receive,
    SyncOnConnect,
    ShareFiles,
}

/// A switch for one clipboard direction, saved through the daemon.
fn clipboard_row(
    client: &Client,
    setting: ClipboardSetting,
    title: &str,
    subtitle: &str,
    active: bool,
) -> adw::SwitchRow {
    let row = adw::SwitchRow::builder().title(title).subtitle(subtitle).active(active).build();
    let client = client.clone();

    row.connect_active_notify(move |row| {
        let enabled = row.is_active();
        let client = client.clone();

        spawn(
            async move {
                match setting {
                    ClipboardSetting::Send => client.set_clipboard_send(enabled).await,
                    ClipboardSetting::Receive => client.set_clipboard_receive(enabled).await,
                    ClipboardSetting::SyncOnConnect => {
                        client.set_clipboard_sync_on_connect(enabled).await
                    }
                    ClipboardSetting::ShareFiles => client.set_clipboard_share_files(enabled).await,
                }
            },
            move |result| {
                if let Err(error) = result {
                    ui::error_dialog(
                        None,
                        "Could not change clipboard sharing",
                        &error.to_string(),
                    );
                }
            },
        );
    });

    row
}

/// Clipboard sharing, applied by the plugin whose switch sits above it.
fn clipboard_group(
    client: &Client,
    settings: crate::client::ClipboardSettings,
) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder()
        .title("Clipboard")
        .description(
            "What braid copies between this computer and your phone. Only used while \
             the Clipboard plugin is on.",
        )
        .build();

    group.add(&clipboard_row(
        client,
        ClipboardSetting::Send,
        "Share this computer's clipboard",
        "Send text copied here to connected phones.",
        settings.send,
    ));
    group.add(&clipboard_row(
        client,
        ClipboardSetting::Receive,
        "Accept the phone's clipboard",
        "Put text copied on the phone on this computer's clipboard.",
        settings.receive,
    ));
    group.add(&clipboard_row(
        client,
        ClipboardSetting::SyncOnConnect,
        "Sync when a phone connects",
        "Share the current clipboard as soon as a phone connects.",
        settings.sync_on_connect,
    ));
    group.add(&clipboard_row(
        client,
        ClipboardSetting::ShareFiles,
        "Share images and files",
        "Sync copied pictures and files, not just text.",
        settings.share_files,
    ));
    group.add(&clipboard_size_row(client, settings.max_file_size_mb));

    group
}

/// The size limit for clipboard images and files.
fn clipboard_size_row(client: &Client, megabytes: u32) -> adw::SpinRow {
    let adjustment = gtk::Adjustment::new(f64::from(megabytes.max(1)), 1.0, 1024.0, 1.0, 10.0, 0.0);
    let row = adw::SpinRow::builder()
        .title("Maximum size")
        .subtitle("Larger pictures and files are not shared.")
        .adjustment(&adjustment)
        .digits(0)
        .build();
    let client = client.clone();

    row.connect_value_notify(move |row| {
        let megabytes = row.value().round().max(1.0) as u32;
        let client = client.clone();

        spawn(async move { client.set_clipboard_max_file_size(megabytes).await }, move |result| {
            if let Err(error) = result {
                ui::error_dialog(
                    None,
                    "Could not change the clipboard size limit",
                    &error.to_string(),
                );
            }
        });
    });

    row
}

/// One editable command.
struct CommandEditor {
    name: adw::EntryRow,
    command: adw::EntryRow,
}

impl CommandEditor {
    fn value(&self) -> CommandInfo {
        CommandInfo {
            id: self.name.text().trim().to_lowercase().replace(' ', "-"),
            name: self.name.text().trim().to_string(),
            command: self.command.text().trim().to_string(),
        }
    }
}

/// The commands braid offers phones.
fn commands_page(client: &Client, commands: &[CommandInfo]) -> adw::PreferencesPage {
    let page = adw::PreferencesPage::builder()
        .title("Commands")
        .icon_name("utilities-terminal-symbolic")
        .build();

    let group = adw::PreferencesGroup::builder()
        .title("Commands offered to phones")
        .description("Phones with the run-command plugin can start these on this computer.")
        .build();

    let editors: Rc<RefCell<Vec<Rc<CommandEditor>>>> = Rc::new(RefCell::new(Vec::new()));

    let add = gtk::Button::from_icon_name("list-add-symbolic");
    add.set_tooltip_text(Some("Add a command"));
    add.add_css_class("flat");

    let save = gtk::Button::with_label("Save");
    save.add_css_class("suggested-action");

    let header = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    header.append(&save);
    header.append(&add);
    group.set_header_suffix(Some(&header));

    let append_editor: Rc<dyn Fn(CommandInfo)> = {
        let editors = editors.clone();
        let group = group.clone();
        Rc::new(move |command: CommandInfo| {
            let row = adw::ExpanderRow::builder()
                .title(if command.name.is_empty() { "New command" } else { &command.name })
                .subtitle(if command.command.is_empty() {
                    "No command yet"
                } else {
                    &command.command
                })
                .build();

            let name = adw::EntryRow::builder().title("Label").text(&command.name).build();
            let shell =
                adw::EntryRow::builder().title("Shell command").text(&command.command).build();

            row.add_row(&name);
            row.add_row(&shell);
            group.add(&row);

            let editor = Rc::new(CommandEditor { name: name.clone(), command: shell.clone() });
            editors.borrow_mut().push(editor);

            let row_for_title = row.clone();
            name.connect_changed(move |entry| {
                let text = entry.text();
                row_for_title.set_title(if text.is_empty() {
                    "New command"
                } else {
                    text.as_str()
                });
            });

            let row_for_subtitle = row.clone();
            shell.connect_changed(move |entry| {
                let text = entry.text();
                row_for_subtitle.set_subtitle(if text.is_empty() {
                    "No command yet"
                } else {
                    text.as_str()
                });
            });
        })
    };

    for command in commands {
        append_editor(command.clone());
    }

    let append_for_add = append_editor.clone();
    add.connect_clicked(move |_| {
        append_for_add(CommandInfo::default());
    });

    let client_for_save = client.clone();
    let editors_for_save = editors.clone();
    save.connect_clicked(move |button| {
        button.set_sensitive(false);

        let commands: Vec<CommandInfo> = editors_for_save
            .borrow()
            .iter()
            .map(|editor| editor.value())
            .filter(|command| !command.id.is_empty() && !command.command.is_empty())
            .collect();

        let client = client_for_save.clone();
        let button = button.clone();
        spawn(async move { client.set_commands(commands).await }, move |result| {
            button.set_sensitive(true);
            if let Err(error) = result {
                ui::error_dialog(None, "Could not save the commands", &error.to_string());
            }
        });
    });

    page.add(&group);

    page
}

/// Build metadata and links.
fn about_page(client: &Client, info: &crate::client::DaemonInfo) -> adw::PreferencesPage {
    let page =
        adw::PreferencesPage::builder().title("About").icon_name("help-about-symbolic").build();

    let group = adw::PreferencesGroup::builder().title("Braid").build();
    group.add(&ui::value_row("Version", env!("CARGO_PKG_VERSION")));
    group.add(&ui::value_row("Daemon", info.name.as_str()));

    let repository =
        gtk::LinkButton::with_label("https://github.com/FireMasterK/Braid", "Project page");
    let row = adw::ActionRow::builder().title("Source code").build();
    row.add_suffix(&repository);
    group.add(&row);

    let _ = client;
    page.add(&group);

    page
}
