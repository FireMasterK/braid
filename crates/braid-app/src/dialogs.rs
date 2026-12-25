//! Modal dialogs: the device chooser, sharing, ringing, browsing files and the
//! remote trackpad.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use gtk::prelude::*;
use libadwaita as adw;
use libadwaita::prelude::*;
use zbus::OwnedVariant;

use crate::client::{Client, DeviceSummary, spawn};
use crate::ui;

/// The callback a device chooser calls with the chosen device.
type ChosenDevice = Rc<RefCell<Option<Box<dyn Fn(DeviceSummary)>>>>;

/// Build a dialog window with a header bar and a toolbar view.
fn dialog(
    parent: Option<&gtk::Window>,
    title: &str,
    width: i32,
    height: i32,
) -> (adw::Window, adw::ToolbarView) {
    let window = adw::Window::builder()
        .title(title)
        .default_width(width)
        .default_height(height)
        .modal(true)
        .build();
    window.set_transient_for(parent);

    window.set_application(crate::ui::application().as_ref());

    let toolbar = adw::ToolbarView::new();
    let header = adw::HeaderBar::new();
    toolbar.add_top_bar(&header);
    window.set_content(Some(&toolbar));

    (window, toolbar)
}

/// Ask which device an action applies to.
pub fn choose_device(
    client: &Client,
    parent: Option<&gtk::Window>,
    heading: &str,
    online_only: bool,
    on_choose: impl Fn(DeviceSummary) + 'static,
) {
    let (window, toolbar) = dialog(parent, heading, 400, 480);
    let spinner = gtk::Spinner::new();
    spinner.set_size_request(32, 32);
    spinner.set_halign(gtk::Align::Center);
    spinner.set_valign(gtk::Align::Center);
    spinner.start();
    toolbar.set_content(Some(&spinner));
    window.present();

    let client = client.clone();
    spawn(async move { client.devices().await }, move |devices| {
        let devices = match devices {
            Ok(devices) => devices,
            Err(error) => {
                window.close();
                ui::error_dialog(None, "Cannot list devices", &error.to_string());
                return;
            }
        };

        let devices: Vec<DeviceSummary> =
            devices.into_iter().filter(|device| !online_only || device.connected).collect();

        if devices.is_empty() {
            let status = adw::StatusPage::builder()
                .icon_name("network-offline-symbolic")
                .title("No devices")
                .description(if online_only {
                    "No connected device is available. Pair a phone first."
                } else {
                    "Pair a phone from the preferences window first."
                })
                .build();
            toolbar.set_content(Some(&status));
            return;
        }

        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .build();
        let choices: Rc<Vec<DeviceSummary>> = Rc::new(devices);
        let on_choose: ChosenDevice = Rc::new(RefCell::new(Some(Box::new(on_choose))));

        for (index, device) in choices.iter().enumerate() {
            let row = adw::ActionRow::builder()
                .title(if device.name.is_empty() { &device.id } else { &device.name })
                .subtitle(device.status())
                .activatable(true)
                .build();

            let icon = gtk::Image::from_icon_name(&device.icon_name);
            icon.set_pixel_size(24);
            row.add_prefix(&icon);

            let button = gtk::Button::with_label("Choose");
            button.add_css_class("flat");
            button.set_valign(gtk::Align::Center);
            row.add_suffix(&button);
            row.set_activatable_widget(Some(&button));

            let choices = choices.clone();
            let on_choose = on_choose.clone();
            let window_clone = window.clone();
            button.connect_clicked(move |_| {
                if let Some(device) = choices.get(index) {
                    window_clone.close();
                    if let Some(callback) = on_choose.borrow_mut().take() {
                        callback(device.clone());
                    }
                }
            });

            list.append(&row);
        }

        let clamp = adw::Clamp::builder()
            .maximum_size(600)
            .margin_top(12)
            .margin_bottom(12)
            .margin_start(12)
            .margin_end(12)
            .child(&list)
            .build();
        let scrolled = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&clamp)
            .build();
        toolbar.set_content(Some(&scrolled));
    });
}

/// Send files (or URLs) to a device, asking which one when needed.
pub fn share(
    client: &Client,
    device_id: Option<String>,
    uris: Vec<String>,
    parent: Option<&gtk::Window>,
) {
    if uris.is_empty() {
        return;
    }

    match device_id {
        Some(device_id) => send_to(client, device_id, uris),
        None => {
            let chooser = client.clone();
            let sender = client.clone();
            choose_device(&chooser, parent, "Send to device", true, move |device| {
                send_to(&sender, device.id, uris.clone());
            });
        }
    }
}

/// Pick files and send them to one device.
///
/// Files are chosen through the portal-backed file dialog, so the picker looks
/// native on every desktop, and the selected names go straight to the share
/// plugin without a second confirmation.
pub fn send_files(client: &Client, device_id: &str, name: &str, parent: Option<&gtk::Window>) {
    let dialog =
        gtk::FileDialog::builder().title(format!("Send files to {name}")).modal(true).build();
    let filter = gtk::FileFilter::new();
    filter.set_name(Some("All files"));
    filter.add_pattern("*");
    let filters = gtk::gio::ListStore::new::<gtk::FileFilter>();
    filters.append(&filter);
    dialog.set_filters(Some(&filters));

    let client = client.clone();
    let device_id = device_id.to_owned();
    let target = device_id.clone();
    let parent = parent.cloned();

    dialog.open_multiple(parent.as_ref(), gtk::gio::Cancellable::NONE, move |result| {
        let Ok(files) = result else {
            // A cancelled picker is not an error worth reporting.
            return;
        };

        let mut uris = Vec::new();

        for index in 0..files.n_items() {
            let Some(file) =
                files.item(index).and_then(|file| file.downcast::<gtk::gio::File>().ok())
            else {
                continue;
            };
            let uri = file.uri().to_string();

            if !uri.is_empty() {
                uris.push(uri);
            }
        }

        if uris.is_empty() {
            return;
        }

        let client = client.clone();
        let target = target.clone();
        spawn(async move { client.share_files(&target, &uris).await }, move |result| {
            crate::report(result, &format!("Sending files to {device_id}"))
        });
    });
}

/// Send the URIs, choosing the share method from what they are.
fn send_to(client: &Client, device_id: String, uris: Vec<String>) {
    let client = client.clone();
    let target = device_id.clone();
    let payload = uris.clone();

    spawn(
        async move {
            let only_urls =
                payload.iter().all(|uri| uri.starts_with("http://") || uri.starts_with("https://"));
            if only_urls {
                for uri in &payload {
                    client.share_url(&target, uri).await?;
                }
            } else {
                client.share_files(&target, &payload).await?;
            }

            Ok::<_, anyhow::Error>(())
        },
        move |result| match result {
            Ok(()) => ui::info_dialog(
                None,
                "Sent",
                &format!("{} item(s) sent to {device_id}.", uris.len()),
            ),
            Err(error) => ui::error_dialog(None, "Could not send", &error.to_string()),
        },
    );
}

/// Ring a phone, with an option for a silent ring.
pub fn ring(client: &Client, device_id: &str, parent: Option<&gtk::Window>) {
    let (window, toolbar) = dialog(parent, "Ring phone", 360, -1);
    let content = gtk::Box::new(gtk::Orientation::Vertical, 18);
    content.set_margin_top(24);
    content.set_margin_bottom(24);
    content.set_margin_start(24);
    content.set_margin_end(24);

    let explanation = gtk::Label::builder()
        .label("The phone rings at full volume, even when it is silenced.")
        .wrap(true)
        .css_classes(["dim-label"])
        .build();
    content.append(&explanation);

    let silent = adw::SwitchRow::builder()
        .title("Ring silently")
        .subtitle("Play the ringtone at the phone's media volume instead")
        .build();

    let button = gtk::Button::with_label("Ring");
    button.add_css_class("suggested-action");
    button.add_css_class("pill");
    button.set_halign(gtk::Align::Center);
    content.append(&button);

    let group = adw::PreferencesGroup::new();
    group.add(&silent);
    content.append(&group);

    toolbar.set_content(Some(&content));
    window.present();

    let client = client.clone();
    let device_id = device_id.to_owned();
    button.connect_clicked(move |button| {
        button.set_sensitive(false);
        let client = client.clone();
        let device_id = device_id.clone();
        let silent = silent.is_active();
        let window = window.clone();

        spawn(async move { client.ring(&device_id, silent).await }, move |result| {
            window.close();
            if let Err(error) = result {
                ui::error_dialog(None, "Could not ring the phone", &error.to_string());
            }
        });
    });
}

/// Mount the phone's filesystem and offer to open it.
pub fn browse(client: &Client, device_id: &str, parent: Option<&gtk::Window>) {
    let (window, toolbar) = dialog(parent, "Files on phone", 420, -1);
    let content = gtk::Box::new(gtk::Orientation::Vertical, 18);
    content.set_margin_top(24);
    content.set_margin_bottom(24);
    content.set_margin_start(24);
    content.set_margin_end(24);

    let status = adw::StatusPage::builder()
        .icon_name("folder-remote-symbolic")
        .title("Browse the phone")
        .description(
            "The phone's storage is mounted over SFTP, so the files open in any application.",
        )
        .build();

    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    buttons.set_halign(gtk::Align::Center);

    let mount = gtk::Button::with_label("Mount");
    mount.add_css_class("suggested-action");
    let unmount = gtk::Button::with_label("Unmount");
    let open = gtk::Button::with_label("Open");
    open.set_sensitive(false);

    let folder_heading = gtk::Label::new(Some("Shared folders"));
    folder_heading.set_xalign(0.0);
    folder_heading.add_css_class("heading");
    folder_heading.set_visible(false);

    let folder_list = gtk::Box::new(gtk::Orientation::Vertical, 6);
    folder_list.set_halign(gtk::Align::Fill);

    buttons.append(&mount);
    buttons.append(&open);
    buttons.append(&unmount);
    content.append(&status);
    content.append(&folder_heading);
    content.append(&folder_list);
    content.append(&buttons);
    toolbar.set_content(Some(&content));
    window.present();

    let refresh = {
        let client = client.clone();
        let device_id = device_id.to_owned();
        let status = status.clone();
        let open = open.clone();
        let window = window.clone();
        let folder_heading = folder_heading.clone();
        let folder_list = folder_list.clone();
        move || {
            let client = client.clone();
            let device_id = device_id.clone();
            let status = status.clone();
            let open = open.clone();
            let window = window.clone();
            let folder_heading = folder_heading.clone();
            let folder_list = folder_list.clone();

            spawn(
                async move { client.sftp_status(&device_id).await },
                move |result| match result {
                    Ok(state) => {
                        open.set_sensitive(state.mounted && !state.mount_point.is_empty());
                        status.set_description(Some(&if state.mounted {
                            format!("Mounted at {}", state.mount_point)
                        } else {
                            "The phone's storage is not mounted.".to_owned()
                        }));

                        while let Some(child) = folder_list.first_child() {
                            folder_list.remove(&child);
                        }
                        folder_heading.set_visible(!state.folders.is_empty());
                        for (name, path) in state.folders {
                            let button = gtk::Button::with_label(&name);
                            button.add_css_class("flat");
                            button.set_halign(gtk::Align::Fill);
                            button.set_tooltip_text(Some(&path));
                            let window = window.clone();
                            button.connect_clicked(move |_| open_path(&window, &path));
                            folder_list.append(&button);
                        }
                    }
                    Err(error) => status.set_description(Some(&error.to_string())),
                },
            );
        }
    };
    refresh();

    let refresh_for_mount = refresh.clone();
    let client_for_mount = client.clone();
    let device_id_for_mount = device_id.to_owned();
    let window_for_mount = window.clone();
    mount.connect_clicked(move |button| {
        button.set_sensitive(false);
        let button = button.clone();
        let client = client_for_mount.clone();
        let device_id = device_id_for_mount.clone();
        let refresh = refresh_for_mount.clone();
        let window = window_for_mount.clone();

        spawn(async move { client.mount_sftp(&device_id).await }, move |result| {
            if let Err(error) = result {
                window.close();
                ui::error_dialog(None, "Could not mount the phone", &error.to_string());
            } else {
                button.set_sensitive(true);
                refresh();
            }
        });
    });

    let refresh_for_unmount = refresh.clone();
    let client_for_unmount = client.clone();
    let device_id_for_unmount = device_id.to_owned();
    let window_for_unmount = window.clone();
    unmount.connect_clicked(move |button| {
        button.set_sensitive(false);
        let button = button.clone();
        let client = client_for_unmount.clone();
        let device_id = device_id_for_unmount.clone();
        let refresh = refresh_for_unmount.clone();
        let window = window_for_unmount.clone();

        spawn(async move { client.unmount_sftp(&device_id).await }, move |result| {
            button.set_sensitive(true);
            if let Err(error) = result {
                window.close();
                ui::error_dialog(None, "Could not unmount the phone", &error.to_string());
            } else {
                refresh();
            }
        });
    });

    let client_for_open = client.clone();
    let device_id_for_open = device_id.to_owned();
    let window_for_open = window.clone();
    open.connect_clicked(move |_| {
        let client = client_for_open.clone();
        let device_id = device_id_for_open.clone();
        let window = window_for_open.clone();

        spawn(async move { client.sftp_status(&device_id).await }, move |result| match result {
            Ok(state) if state.mounted && !state.mount_point.is_empty() => {
                open_path(&window, &state.mount_point);
            }
            Ok(_) => ui::error_dialog(None, "Not mounted", "Mount the phone first."),
            Err(error) => ui::error_dialog(None, "Could not open the phone", &error.to_string()),
        });
    });
}

/// Open a local path in the default file manager.
fn open_path(window: &adw::Window, path: &str) {
    let file = gio::File::for_path(path);
    let launcher = gtk::FileLauncher::new(Some(&file));
    launcher.launch(Some(window), gio::Cancellable::NONE, |result| {
        if let Err(error) = result {
            ui::error_dialog(None, "Could not open the folder", &error.to_string());
        }
    });
}

/// Send a line of text or a URL to the phone.
pub fn send_text(
    client: &Client,
    device_id: &str,
    device_name: &str,
    parent: Option<&gtk::Window>,
) {
    let (window, toolbar) = dialog(parent, "Send text", 460, -1);
    let content = gtk::Box::new(gtk::Orientation::Vertical, 18);
    content.set_margin_top(24);
    content.set_margin_bottom(24);
    content.set_margin_start(24);
    content.set_margin_end(24);

    let explanation = gtk::Label::builder()
        .label(format!("The phone's share sheet opens with this text from {device_name}."))
        .wrap(true)
        .css_classes(["dim-label"])
        .build();

    let entry =
        gtk::Entry::builder().placeholder_text("Text or URL").activates_default(true).build();
    let send = gtk::Button::with_label("Send");
    send.add_css_class("suggested-action");
    send.add_css_class("pill");
    send.set_halign(gtk::Align::End);
    window.set_default_widget(Some(&send));

    content.append(&explanation);
    content.append(&entry);
    content.append(&send);
    toolbar.set_content(Some(&content));
    window.present();
    entry.grab_focus();

    let client = client.clone();
    let device_id = device_id.to_owned();
    send.connect_clicked(move |button| {
        let text = entry.text().to_string();
        if text.trim().is_empty() {
            return;
        }

        button.set_sensitive(false);
        let client = client.clone();
        let device_id = device_id.clone();
        let window = window.clone();

        spawn(async move { client.share_text(&device_id, &text).await }, move |result| {
            window.close();
            if let Err(error) = result {
                ui::error_dialog(None, "Could not send the text", &error.to_string());
            }
        });
    });
}

/// One phone's call policy: what its calls do to this computer.
///
/// The rows show the effective policy. Changing one gives the phone a policy of
/// its own; "Use the default settings" drops it and follows the defaults on the
/// Plugins page again.
pub fn call_settings(
    client: &Client,
    device_id: &str,
    device_name: &str,
    default: &crate::client::CallSettings,
    parent: Option<&gtk::Window>,
) {
    let (window, toolbar) = dialog(parent, "Call settings", 480, -1);

    let settings = crate::runtime()
        .block_on(client.call_settings(device_id))
        .unwrap_or_else(|_| default.clone());

    let group = adw::PreferencesGroup::builder()
        .title(format!("{device_name} calls"))
        .description(
            "What calls from this phone do to this computer. A phone with its own policy \
             ignores the defaults on the Plugins page.",
        )
        .build();

    let state = Rc::new(RefCell::new(settings));
    let labels: Vec<&str> =
        crate::preferences::VOLUME_ACTIONS.iter().map(|(_, label)| *label).collect();

    // Every row saves the whole policy: the daemon stores it as one unit, and a
    // partial write would race the other rows.
    let save: Rc<dyn Fn()> = {
        let client = client.clone();
        let device_id = device_id.to_owned();
        let state = state.clone();
        Rc::new(move || {
            let client = client.clone();
            let device_id = device_id.clone();
            let settings = state.borrow().clone();
            spawn(
                async move { client.set_device_call_settings(&device_id, &settings).await },
                move |result| {
                    if let Err(error) = result {
                        ui::error_dialog(
                            None,
                            "Could not save the call settings",
                            &error.to_string(),
                        );
                    }
                },
            );
        })
    };

    let ringing_volume = adw::ComboRow::builder()
        .title("Ringing volume")
        .subtitle("What the phone's ring does to the output volume")
        .model(&gtk::StringList::new(&labels))
        .selected(crate::preferences::action_index(&state.borrow().ringing_volume))
        .build();
    {
        let state = state.clone();
        let save = save.clone();
        ringing_volume.connect_selected_notify(move |row| {
            let Some((action, _)) = crate::preferences::VOLUME_ACTIONS.get(row.selected() as usize)
            else {
                return;
            };
            state.borrow_mut().ringing_volume = (*action).to_owned();
            save();
        });
    }
    group.add(&ringing_volume);

    let ringing_pause = adw::SwitchRow::builder()
        .title("Pause media while ringing")
        .subtitle("Stop local playback until the call ends")
        .active(state.borrow().ringing_pause)
        .build();
    {
        let state = state.clone();
        let save = save.clone();
        ringing_pause.connect_active_notify(move |row| {
            state.borrow_mut().ringing_pause = row.is_active();
            save();
        });
    }
    group.add(&ringing_pause);

    let talking_volume = adw::ComboRow::builder()
        .title("Call volume")
        .subtitle("What an answered call does to the output volume")
        .model(&gtk::StringList::new(&labels))
        .selected(crate::preferences::action_index(&state.borrow().talking_volume))
        .build();
    {
        let state = state.clone();
        let save = save.clone();
        talking_volume.connect_selected_notify(move |row| {
            let Some((action, _)) = crate::preferences::VOLUME_ACTIONS.get(row.selected() as usize)
            else {
                return;
            };
            state.borrow_mut().talking_volume = (*action).to_owned();
            save();
        });
    }
    group.add(&talking_volume);

    let talking_microphone = adw::SwitchRow::builder()
        .title("Mute the microphone during a call")
        .subtitle("The phone carries the call, so the computer can stay silent")
        .active(state.borrow().talking_microphone)
        .build();
    {
        let state = state.clone();
        let save = save.clone();
        talking_microphone.connect_active_notify(move |row| {
            state.borrow_mut().talking_microphone = row.is_active();
            save();
        });
    }
    group.add(&talking_microphone);

    let talking_pause = adw::SwitchRow::builder()
        .title("Pause media during a call")
        .subtitle("Resume the players braid paused when the call ends")
        .active(state.borrow().talking_pause)
        .build();
    {
        let state = state.clone();
        let save = save.clone();
        talking_pause.connect_active_notify(move |row| {
            state.borrow_mut().talking_pause = row.is_active();
            save();
        });
    }
    group.add(&talking_pause);

    let reset = gtk::Button::with_label("Use the default settings");
    reset.add_css_class("pill");
    reset.set_halign(gtk::Align::Center);
    reset.set_margin_top(12);
    {
        let client = client.clone();
        let device_id = device_id.to_owned();
        let window = window.clone();
        reset.connect_clicked(move |_| {
            let client = client.clone();
            let device_id = device_id.clone();
            let window = window.clone();
            spawn(
                async move { client.reset_device_call_settings(&device_id).await },
                move |result| match result {
                    Ok(()) => window.close(),
                    Err(error) => ui::error_dialog(
                        None,
                        "Could not reset the call settings",
                        &error.to_string(),
                    ),
                },
            );
        });
    }

    let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
    content.set_margin_top(12);
    content.set_margin_bottom(24);
    content.set_margin_start(12);
    content.set_margin_end(12);
    content.append(&group);
    content.append(&reset);

    let clamp = adw::Clamp::builder()
        .maximum_size(600)
        .margin_top(12)
        .margin_bottom(12)
        .margin_start(12)
        .margin_end(12)
        .child(&content)
        .build();
    let scrolled = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&clamp)
        .build();

    toolbar.set_content(Some(&scrolled));
    window.present();
}

/// List the commands a phone offers, and run one.
pub fn phone_commands(
    client: &Client,
    device_id: &str,
    device_name: &str,
    parent: Option<&gtk::Window>,
) {
    let (window, toolbar) = dialog(parent, "Commands", 440, 520);
    let group = adw::PreferencesGroup::builder()
        .title(format!("Commands on {device_name}"))
        .description("These are defined in KDE Connect on the phone.")
        .build();
    let rows: Rc<std::cell::RefCell<Vec<gtk::Widget>>> =
        Rc::new(std::cell::RefCell::new(Vec::new()));

    let refresh = gtk::Button::from_icon_name("view-refresh-symbolic");
    refresh.add_css_class("flat");
    refresh.set_tooltip_text(Some("Ask the phone again"));
    group.set_header_suffix(Some(&refresh));

    let clamp = adw::Clamp::builder()
        .maximum_size(600)
        .margin_top(12)
        .margin_bottom(12)
        .margin_start(12)
        .margin_end(12)
        .child(&group)
        .build();
    let scrolled = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&clamp)
        .build();
    toolbar.set_content(Some(&scrolled));
    window.present();

    let reload: Rc<dyn Fn(bool)> = {
        let client = client.clone();
        let device_id = device_id.to_owned();
        let group = group.clone();

        Rc::new(move |ask: bool| {
            let client_for_load = client.clone();
            let client_for_run = client.clone();
            let device_id_for_load = device_id.clone();
            let device_id_for_run = device_id.clone();
            let group = group.clone();
            let rows = rows.clone();
            let window = window.clone();

            spawn(
                async move {
                    if ask {
                        let _ = client_for_load.request_phone_commands(&device_id_for_load).await;
                        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                    }
                    client_for_load.phone_commands(&device_id_for_load).await
                },
                move |commands| {
                    for row in rows.borrow_mut().drain(..) {
                        group.remove(&row);
                    }

                    match commands {
                        Ok(commands) if commands.is_empty() => {
                            let row = adw::ActionRow::builder()
                                .title("No commands")
                                .subtitle("Add commands in KDE Connect on the phone.")
                                .build();
                            group.add(&row);
                            rows.borrow_mut().push(row.upcast());
                        }
                        Ok(commands) => {
                            for (key, label) in commands {
                                let row =
                                    adw::ActionRow::builder().title(&label).subtitle(&key).build();
                                let run = gtk::Button::with_label("Run");
                                run.add_css_class("flat");
                                run.set_valign(gtk::Align::Center);
                                row.add_suffix(&run);

                                let client = client_for_run.clone();
                                let device_id = device_id_for_run.clone();
                                let key_for_run = key.clone();
                                let window = window.clone();
                                run.connect_clicked(move |_| {
                                    let client = client.clone();
                                    let device_id = device_id.clone();
                                    let key = key_for_run.clone();
                                    let window = window.clone();
                                    spawn(
                                        async move { client.run_phone_command(&device_id, &key).await },
                                        move |result| {
                                            if let Err(error) = result {
                                                ui::error_dialog(
                                                    Some(window.upcast_ref()),
                                                    "Could not run the command",
                                                    &error.to_string(),
                                                );
                                            }
                                        },
                                    );
                                });

                                group.add(&row);
                                rows.borrow_mut().push(row.upcast());
                            }
                        }
                        Err(error) => ui::error_dialog(
                            Some(window.upcast_ref()),
                            "Cannot read the phone's commands",
                            &error.to_string(),
                        ),
                    }
                },
            );
        })
    };

    reload(true);
    let reload_for_button = reload;
    refresh.connect_clicked(move |_| reload_for_button(true));
}

/// The trackpad window.
pub fn remote_input(client: &Client, device_id: &str, parent: Option<&gtk::Window>) {
    let (window, toolbar) = dialog(parent, "Remote input", 380, 560);
    let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
    content.set_margin_top(18);
    content.set_margin_bottom(18);
    content.set_margin_start(18);
    content.set_margin_end(18);

    let trackpad = gtk::DrawingArea::builder()
        .vexpand(true)
        .height_request(260)
        .css_classes(["braid-trackpad"])
        .build();
    trackpad.set_draw_func(|_, cr, width, height| {
        let _ = (cr, width, height);
    });

    let hint = gtk::Label::builder()
        .label("Drag to move the pointer · tap for a click")
        .css_classes(["caption", "dim-label"])
        .build();
    let overlay = gtk::Overlay::builder().child(&trackpad).build();
    overlay.add_overlay(&hint);
    hint.set_halign(gtk::Align::Center);
    hint.set_valign(gtk::Align::End);
    hint.set_margin_bottom(10);
    content.append(&overlay);

    let drag = gtk::GestureDrag::new();
    let previous = Rc::new(Cell::new((0.0_f64, 0.0_f64)));
    let begin_previous = previous.clone();
    drag.connect_drag_begin(move |_, _, _| begin_previous.set((0.0, 0.0)));

    let client_for_drag = client.clone();
    let device_for_drag = device_id.to_owned();
    let update_previous = previous.clone();
    let area_for_drag = trackpad.clone();
    drag.connect_drag_update(move |_, offset_x, offset_y| {
        let (last_x, last_y) = update_previous.get();
        update_previous.set((offset_x, offset_y));

        let width = f64::from(area_for_drag.width().max(1));
        let height = f64::from(area_for_drag.height().max(1));
        let dx = (offset_x - last_x) / width;
        let dy = (offset_y - last_y) / height;
        if dx == 0.0 && dy == 0.0 {
            return;
        }

        let mut event = HashMap::new();
        event.insert("dx".to_owned(), OwnedVariant::from(dx));
        event.insert("dy".to_owned(), OwnedVariant::from(dy));

        let client = client_for_drag.clone();
        let device = device_for_drag.clone();
        spawn(async move { client.send_pointer(&device, event).await }, |result| {
            crate::report(result, "Sending pointer movement");
        });
    });
    trackpad.add_controller(drag);

    let tap = gtk::GestureClick::new();
    let client_for_tap = client.clone();
    let device_for_tap = device_id.to_owned();
    tap.connect_released(move |gesture, presses, _, _| {
        gesture.set_state(gtk::EventSequenceState::Claimed);
        let mut event = HashMap::new();
        match presses {
            2 => {
                event.insert("doubleclick".to_owned(), OwnedVariant::from(true));
            }
            _ => {
                event.insert("singleclick".to_owned(), OwnedVariant::from(true));
            }
        }

        let client = client_for_tap.clone();
        let device = device_for_tap.clone();
        spawn(async move { client.send_pointer(&device, event).await }, |result| {
            crate::report(result, "Sending click");
        });
    });
    trackpad.add_controller(tap);

    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    buttons.set_homogeneous(true);
    for (label, field) in
        [("Left", "singleclick"), ("Right", "rightclick"), ("Middle", "middleclick")]
    {
        let button = gtk::Button::with_label(label);
        button.set_hexpand(true);
        let client = client.clone();
        let device = device_id.to_owned();
        button.connect_clicked(move |_| {
            let mut event = HashMap::new();
            event.insert(field.to_owned(), OwnedVariant::from(true));

            let client = client.clone();
            let device = device.clone();
            spawn(async move { client.send_pointer(&device, event).await }, |result| {
                crate::report(result, "Sending click");
            });
        });
        buttons.append(&button);
    }
    content.append(&buttons);

    let scroll = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    scroll.set_homogeneous(true);
    for (label, dx, dy) in [
        ("Scroll up", 0.0, -1.0),
        ("Scroll down", 0.0, 1.0),
        ("Scroll left", -1.0, 0.0),
        ("Scroll right", 1.0, 0.0),
    ] {
        let button = gtk::Button::with_label(label);
        button.set_hexpand(true);
        let client = client.clone();
        let device = device_id.to_owned();
        button.connect_clicked(move |_| {
            let mut event = HashMap::new();
            event.insert("scroll".to_owned(), OwnedVariant::from(true));
            event.insert("dx".to_owned(), OwnedVariant::from(dx));
            event.insert("dy".to_owned(), OwnedVariant::from(dy));

            let client = client.clone();
            let device = device.clone();
            spawn(async move { client.send_pointer(&device, event).await }, |result| {
                crate::report(result, "Scrolling");
            });
        });
        scroll.append(&button);
    }
    content.append(&scroll);

    let keys = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    keys.set_homogeneous(true);
    for (label, code) in [("Back", 1_i64), ("Tab", 2), ("Enter", 12), ("Esc", 14), ("Del", 13)] {
        let button = gtk::Button::with_label(label);
        button.set_hexpand(true);
        let client = client.clone();
        let device = device_id.to_owned();
        button.connect_clicked(move |_| {
            let client = client.clone();
            let device = device.clone();
            spawn(async move { client.send_special_key(&device, code).await }, |result| {
                crate::report(result, "Sending key");
            });
        });
        keys.append(&button);
    }
    content.append(&keys);

    let entry =
        gtk::Entry::builder().placeholder_text("Type on the phone, then press Enter").build();
    content.append(&entry);

    let client_for_entry = client.clone();
    let device_for_entry = device_id.to_owned();
    entry.connect_activate(move |entry| {
        let text = entry.text().to_string();
        entry.set_text("");
        if text.is_empty() {
            return;
        }

        let client = client_for_entry.clone();
        let device = device_for_entry.clone();
        spawn(
            async move {
                client.send_keyboard_state(&device, true).await?;
                for character in text.chars() {
                    client.send_key(&device, &character.to_string()).await?;
                    tokio::time::sleep(std::time::Duration::from_millis(12)).await;
                }
                client.send_key(&device, "\n").await?;

                Ok::<_, anyhow::Error>(())
            },
            |result| crate::report(result, "Typing on the phone"),
        );
    });

    toolbar.set_content(Some(&content));
    window.present();

    let client = client.clone();
    let device = device_id.to_owned();
    window.connect_close_request(move |_| {
        let client = client.clone();
        let device = device.clone();
        spawn(async move { client.send_keyboard_state(&device, false).await }, |_| {});
        glib::Propagation::Proceed
    });
}
