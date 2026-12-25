//! The Devices page: the live list of phones the daemon knows about.
//!
//! The daemon is the only writer, so this page never decides anything itself.
//! It polls the object tree while it is on screen — one `GetManagedObjects`
//! call returns every property a row draws on, which is cheaper than
//! subscribing to a dozen `PropertiesChanged` signals and much harder to get
//! wrong. Rows are updated in place when their device keeps its position, so an
//! expanded row stays expanded and the scroll position holds.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk::prelude::*;
use libadwaita as adw;
use libadwaita::prelude::*;

use crate::client::{Client, DeviceSummary};
use crate::ui;

/// How often the page asks the daemon for a fresh snapshot, in seconds.
const REFRESH_SECONDS: u32 = 2;

/// Build the Devices page.
///
/// `focus` names a device to open straight away, which is how
/// `braid-app --preferences --device <id>` puts the caller on the phone they
/// clicked instead of at the top of the list.
pub fn page(
    client: &Client,
    devices: Vec<DeviceSummary>,
    focus: Option<&str>,
) -> adw::PreferencesPage {
    let page = adw::PreferencesPage::builder().title("Devices").icon_name("phone-symbolic").build();
    let group = adw::PreferencesGroup::builder().title("Known devices").build();

    let refresh = gtk::Button::from_icon_name("view-refresh-symbolic");
    refresh.set_tooltip_text(Some("Announce this device and look for phones again"));
    refresh.add_css_class("flat");
    group.set_header_suffix(Some(&refresh));

    let list = Rc::new(DeviceList::new(client.clone(), &group));
    page.add(&group);
    list.render(devices);

    if let Some(id) = focus {
        list.focus(id);
    }

    let for_button = list.clone();
    refresh.connect_clicked(move |_| for_button.discover());

    // Poll only while the page is on screen: an unmapped page costs nothing,
    // and the list is fresh again as soon as the user switches to it.
    let weak_list = Rc::downgrade(&list);
    let weak_page = page.downgrade();
    glib::timeout_add_seconds_local(REFRESH_SECONDS, move || {
        let (Some(list), Some(page)) = (weak_list.upgrade(), weak_page.upgrade()) else {
            return glib::ControlFlow::Break;
        };

        if page.is_mapped() {
            list.reload_quietly();
        }

        glib::ControlFlow::Continue
    });

    page
}

/// The rows of one `AdwPreferencesGroup`, kept in sync with the daemon.
struct DeviceList {
    client: Client,
    group: adw::PreferencesGroup,
    rows: RefCell<Vec<Rc<DeviceRow>>>,
    /// Shown instead of the rows when no device is known yet.
    placeholder: RefCell<Option<adw::ActionRow>>,
    /// Set once the group is destroyed, so a late reply cannot touch it.
    destroyed: Rc<Cell<bool>>,
    /// Whether a request is already in flight.
    busy: Cell<bool>,
}

impl DeviceList {
    fn new(client: Client, group: &adw::PreferencesGroup) -> Self {
        let destroyed = Rc::new(Cell::new(false));
        let flag = destroyed.clone();
        group.connect_destroy(move |_| flag.set(true));

        Self {
            client,
            group: group.clone(),
            rows: RefCell::new(Vec::new()),
            placeholder: RefCell::new(None),
            destroyed,
            busy: Cell::new(false),
        }
    }

    /// Expand one device's row, so a caller that named a device lands on it.
    fn focus(&self, id: &str) {
        let rows = self.rows.borrow();

        if let Some(row) = rows.iter().find(|row| row.id == id) {
            row.widget.set_expanded(true);
            row.widget.grab_focus();
        }
    }

    /// Announce ourselves on the network, then show whatever the daemon knows.
    fn discover(self: &Rc<Self>) {
        if self.destroyed.get() {
            return;
        }

        let client = self.client.clone();
        crate::client::spawn(async move { client.broadcast().await }, move |result| {
            if let Err(error) = result {
                ui::error_dialog(None, "Could not announce this device", &error.to_string());
            }
        });

        self.reload();
    }

    /// Fetch a snapshot, reporting failures to the user.
    fn reload(self: &Rc<Self>) {
        self.fetch(|list, result| match result {
            Ok(devices) => list.render(devices),
            Err(error) => ui::error_dialog(None, "Cannot list devices", &error.to_string()),
        });
    }

    /// Fetch a snapshot, ignoring failures: a poll must not open dialogs when
    /// the daemon stops or the bus hiccups.
    fn reload_quietly(self: &Rc<Self>) {
        self.fetch(|list, result| {
            if let Ok(devices) = result {
                list.render(devices);
            }
        });
    }

    /// Ask the daemon for every device, then run `on_done` on the main thread.
    fn fetch(
        self: &Rc<Self>,
        on_done: impl FnOnce(&Self, anyhow::Result<Vec<DeviceSummary>>) + 'static,
    ) {
        if self.busy.replace(true) || self.destroyed.get() {
            return;
        }

        let client = self.client.clone();
        let list = Rc::clone(self);
        crate::client::spawn(async move { client.devices().await }, move |result| {
            list.busy.set(false);
            on_done(&list, result);
        });
    }

    /// Show a snapshot, reusing rows that are still in the same position.
    fn render(&self, devices: Vec<DeviceSummary>) {
        if self.destroyed.get() {
            return;
        }

        let mut rows = self.rows.borrow_mut();

        if devices.is_empty() {
            for row in rows.drain(..) {
                self.group.remove(&row.widget);
            }
            self.show_placeholder(true);
            return;
        }
        self.show_placeholder(false);

        let same_order = rows.len() == devices.len()
            && rows.iter().zip(&devices).all(|(row, device)| row.id == device.id);

        if same_order {
            for (row, device) in rows.iter().zip(devices) {
                row.show(&self.client, &device);
            }

            return;
        }

        self.rebuild(&mut rows, devices);
    }

    /// Replace every row with a freshly built one, keeping what was expanded.
    fn rebuild(&self, rows: &mut Vec<Rc<DeviceRow>>, devices: Vec<DeviceSummary>) {
        let expanded: Vec<String> =
            rows.iter().filter(|row| row.widget.is_expanded()).map(|row| row.id.clone()).collect();

        for row in rows.drain(..) {
            self.group.remove(&row.widget);
        }

        for device in devices {
            let row = Rc::new(DeviceRow::new(&device));
            row.show(&self.client, &device);
            row.widget.set_expanded(expanded.contains(&device.id));
            self.group.add(&row.widget);
            rows.push(row);
        }
    }

    /// Insert or drop the "no devices yet" row.
    fn show_placeholder(&self, visible: bool) {
        let mut placeholder = self.placeholder.borrow_mut();

        match (visible, placeholder.as_ref()) {
            (true, None) => {
                let row = adw::ActionRow::builder()
                    .title("No devices yet")
                    .subtitle(
                        "Make sure the phone is on the same network and has KDE Connect installed.",
                    )
                    .build();
                self.group.add(&row);
                *placeholder = Some(row);
            }
            (false, Some(row)) => {
                self.group.remove(row);
                *placeholder = None;
            }
            _ => {}
        }
    }
}

/// One device: a name, a status line, its buttons and its details.
struct DeviceRow {
    /// Device id this row shows.
    id: String,
    /// The snapshot the row currently reflects.
    summary: RefCell<DeviceSummary>,
    widget: adw::ExpanderRow,
    /// State-dependent buttons on the right edge.
    actions: gtk::Box,
    /// Detail rows inside the expander.
    details: RefCell<Vec<adw::ActionRow>>,
}

impl DeviceRow {
    fn new(device: &DeviceSummary) -> Self {
        let widget = adw::ExpanderRow::new();

        let icon = gtk::Image::from_icon_name(&device.icon_name);
        icon.set_pixel_size(24);
        widget.add_prefix(&icon);

        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        actions.set_valign(gtk::Align::Center);
        widget.add_suffix(&actions);

        Self {
            id: device.id.clone(),
            summary: RefCell::new(DeviceSummary::default()),
            widget,
            actions,
            details: RefCell::new(Vec::new()),
        }
    }

    /// Bring the row up to date with a snapshot, doing nothing when it has not
    /// changed.
    fn show(&self, client: &Client, device: &DeviceSummary) {
        if *self.summary.borrow() == *device {
            return;
        }

        self.widget.set_title(if device.name.is_empty() { &device.id } else { &device.name });
        self.widget.set_subtitle(&device.status());
        self.fill_actions(client, device);
        self.fill_details(device);

        *self.summary.borrow_mut() = device.clone();
    }

    /// The buttons that make sense right now.
    fn fill_actions(&self, client: &Client, device: &DeviceSummary) {
        while let Some(child) = self.actions.first_child() {
            self.actions.remove(&child);
        }

        match device.pair_state.as_str() {
            "incoming" => self.add_pair_decision(client, device),
            "requested" => self.add_cancel_pairing(client, device),
            _ if device.paired => self.add_unpair(client, device),
            _ => self.add_pair(client, device),
        }

        if device.paired {
            // Reading and writing messages is the reason most people open the
            // device in the first place, so it gets a button of its own; the
            // rest lives behind the overflow menu.
            // Icon names have to be ones the theme actually ships: a name that
            // only exists in some third-party icon themes renders as a broken
            // icon under Adwaita, which is the default on GNOME.
            let messages = icon_button("user-available-symbolic", "Messages");
            let (client_for_messages, id) = (client.clone(), device.id.clone());
            messages.connect_clicked(move |_| {
                crate::messages::present(&client_for_messages, Some(id.clone()), None);
            });
            self.actions.append(&messages);

            let text = icon_button("send-to-symbolic", "Share text with the phone");
            let (client_for_text, id, name) =
                (client.clone(), device.id.clone(), device.name.clone());
            text.connect_clicked(move |_| {
                crate::dialogs::send_text(&client_for_text, &id, &name, None);
            });
            self.actions.append(&text);

            self.add_more(client, device);
        }

        // A Mute button only makes sense while a call is actually active, and
        // it is the same action the notifications offer.
        if device.paired
            && device.connected
            && matches!(device.telephony_event.as_str(), "ringing" | "talking")
        {
            let mute = icon_button("audio-volume-muted-symbolic", "Mute the call");
            let client_for_mute = client.clone();
            let id = device.id.clone();
            mute.connect_clicked(move |_| {
                let client = client_for_mute.clone();
                let id = id.clone();
                crate::client::spawn(async move { client.mute_call(&id).await }, move |result| {
                    crate::report(result, "Muting the call")
                });
            });
            self.actions.append(&mute);
        }

        if device.paired && device.connected {
            let ping = icon_button("alarm-symbolic", "Ping");
            let client_for_ping = client.clone();
            let id = device.id.clone();
            ping.connect_clicked(move |_| {
                let client = client_for_ping.clone();
                let id = id.clone();
                crate::client::spawn(
                    async move { client.ping(&id, "Ping from braid").await },
                    move |result| crate::report(result, "Sending a ping"),
                );
            });
            self.actions.append(&ping);
        }
    }

    /// The actions that do not fit on the row, behind an overflow menu.
    ///
    /// A popover keeps every entry one click away without turning the row into
    /// a strip of a dozen unlabelled icons.
    fn add_more(&self, client: &Client, device: &DeviceSummary) {
        let menu = gtk::MenuButton::new();
        menu.set_icon_name("open-menu-symbolic");
        menu.set_tooltip_text(Some("More actions"));
        menu.add_css_class("flat");

        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.set_margin_top(6);
        content.set_margin_bottom(6);
        content.set_margin_start(6);
        content.set_margin_end(6);

        let popover = gtk::Popover::new();
        popover.set_has_arrow(true);
        popover.set_child(Some(&content));
        menu.set_popover(Some(&popover));

        let id = device.id.clone();
        let name = device.name.clone();

        {
            let (client, id, name) = (client.clone(), id.clone(), name.clone());
            let button = menu_item("document-send-symbolic", "Send files…");
            let popover = popover.clone();
            button.connect_clicked(move |_| {
                popover.popdown();
                crate::dialogs::send_files(&client, &id, &name, None);
            });
            content.append(&button);
        }

        {
            let (client, id) = (client.clone(), id.clone());
            let button = menu_item("folder-remote-symbolic", "Browse files");
            let popover = popover.clone();
            button.connect_clicked(move |_| {
                popover.popdown();
                crate::dialogs::browse(&client, &id, None);
            });
            content.append(&button);
        }

        {
            let (client, id) = (client.clone(), id.clone());
            let button = menu_item("input-keyboard-symbolic", "Remote input");
            let popover = popover.clone();
            button.connect_clicked(move |_| {
                popover.popdown();
                crate::dialogs::remote_input(&client, &id, None);
            });
            content.append(&button);
        }

        {
            let (client, id, name) = (client.clone(), id.clone(), name.clone());
            let button = menu_item("utilities-terminal-symbolic", "Commands on the phone");
            let popover = popover.clone();
            button.connect_clicked(move |_| {
                popover.popdown();
                crate::dialogs::phone_commands(&client, &id, &name, None);
            });
            content.append(&button);
        }

        if device.connected {
            // Ringing only works with a live connection.
            let (client, id) = (client.clone(), id.clone());
            let button = menu_item("preferences-system-notifications-symbolic", "Ring the phone");
            let popover = popover.clone();
            button.connect_clicked(move |_| {
                popover.popdown();
                crate::dialogs::ring(&client, &id, None);
            });
            content.append(&button);
        }

        {
            // The dialog needs the defaults as a fallback; they come from the
            // daemon like every other setting.
            let defaults = crate::runtime()
                .block_on(client.daemon_info())
                .map(|info| info.calls)
                .unwrap_or_default();
            let (client, id) = (client.clone(), id.clone());
            let button = menu_item("preferences-system-symbolic", "Call settings");
            let popover = popover.clone();
            button.connect_clicked(move |_| {
                popover.popdown();
                crate::dialogs::call_settings(&client, &id, &name, &defaults, None);
            });
            content.append(&button);
        }

        self.actions.append(&menu);
    }

    fn add_pair(&self, client: &Client, device: &DeviceSummary) {
        let pair = gtk::Button::with_label("Pair");
        pair.add_css_class("suggested-action");

        let client_for_pair = client.clone();
        let id = device.id.clone();
        pair.connect_clicked(move |_| {
            let client = client_for_pair.clone();
            let id = id.clone();
            crate::client::spawn(async move { client.pair(&id).await }, move |result| {
                crate::report(result, "Pairing")
            });
        });

        self.actions.append(&pair);
    }

    /// Accept and reject, for a request the phone started.
    fn add_pair_decision(&self, client: &Client, device: &DeviceSummary) {
        let accept = gtk::Button::with_label("Accept");
        accept.add_css_class("suggested-action");
        let id = device.id.clone();
        let client_for_accept = client.clone();
        accept.connect_clicked(move |_| {
            let client = client_for_accept.clone();
            let id = id.clone();
            crate::client::spawn(async move { client.accept_pair(&id).await }, move |result| {
                crate::report(result, "Accepting the pairing")
            });
        });

        let reject = gtk::Button::with_label("Reject");
        let id = device.id.clone();
        let client_for_reject = client.clone();
        reject.connect_clicked(move |_| {
            let client = client_for_reject.clone();
            let id = id.clone();
            crate::client::spawn(async move { client.reject_pair(&id).await }, move |result| {
                crate::report(result, "Rejecting the pairing")
            });
        });

        self.actions.append(&accept);
        self.actions.append(&reject);
    }

    /// Withdraw a request we started, which the daemon models as `Unpair`.
    fn add_cancel_pairing(&self, client: &Client, device: &DeviceSummary) {
        let cancel = gtk::Button::with_label("Cancel");
        let client_for_cancel = client.clone();
        let id = device.id.clone();
        cancel.connect_clicked(move |_| {
            let client = client_for_cancel.clone();
            let id = id.clone();
            crate::client::spawn(async move { client.unpair(&id).await }, move |result| {
                crate::report(result, "Cancelling the pairing")
            });
        });

        self.actions.append(&cancel);
    }

    fn add_unpair(&self, client: &Client, device: &DeviceSummary) {
        let unpair = gtk::Button::with_label("Unpair");
        unpair.add_css_class("destructive-action");

        let client_for_unpair = client.clone();
        let id = device.id.clone();
        let name = device.name.clone();
        unpair.connect_clicked(move |_| {
            let client = client_for_unpair.clone();
            let id = id.clone();
            let name = name.clone();
            ui::confirm(
                None,
                "Unpair this device?",
                &format!("{name} will have to pair with braid again before it can connect."),
                "Unpair",
                true,
                move || {
                    let client = client.clone();
                    let id = id.clone();
                    crate::client::spawn(async move { client.unpair(&id).await }, move |result| {
                        crate::report(result, "Unpairing")
                    });
                },
            );
        });

        self.actions.append(&unpair);
    }

    /// The rows inside the expander, including the pairing key when there is one.
    fn fill_details(&self, device: &DeviceSummary) {
        let mut details = self.details.borrow_mut();

        for row in details.drain(..) {
            self.widget.remove(&row);
        }

        if let Some(key) = device.pairing_key().filter(|_| device.is_pairing()) {
            let row = adw::ActionRow::builder()
                .title("Pairing key")
                .subtitle("Check that the phone shows the same key before you accept")
                .build();
            let label = gtk::Label::builder()
                .label(key)
                .selectable(true)
                .css_classes(["title-2", "monospace"])
                .build();
            row.add_suffix(&label);
            self.widget.add_row(&row);
            details.push(row);
        }

        let type_row = ui::value_row("Type", &device.device_type);
        self.widget.add_row(&type_row);
        details.push(type_row);

        if let Some(network) = device.network_status() {
            let value = if device.subscription_name.is_empty() {
                network
            } else {
                format!("{network} · {}", device.subscription_name)
            };
            let network_row = ui::value_row("Network", &value);
            self.widget.add_row(&network_row);
            details.push(network_row);
        }

        let id_row = ui::value_row("Device id", &device.id);
        self.widget.add_row(&id_row);
        details.push(id_row);
    }
}

/// One labelled entry in an overflow menu.
fn menu_item(icon: &str, label: &str) -> gtk::Button {
    let content = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    content.append(&gtk::Image::from_icon_name(icon));
    content.append(&gtk::Label::builder().label(label).xalign(0.0).build());

    let button = gtk::Button::builder().child(&content).build();
    button.add_css_class("flat");
    button.set_halign(gtk::Align::Fill);

    button
}

/// An icon-only flat button with a tooltip.
fn icon_button(icon: &str, tooltip: &str) -> gtk::Button {
    let button = gtk::Button::from_icon_name(icon);
    button.set_tooltip_text(Some(tooltip));
    button.add_css_class("flat");

    button
}
