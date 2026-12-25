//! Small widgets and dialogs shared by the application's windows.

use std::cell::RefCell;
use std::rc::Rc;

use libadwaita as adw;
use libadwaita::prelude::*;

/// The callback a confirmation dialog runs when the user accepts.
type AcceptCallback = Rc<RefCell<Option<Box<dyn FnOnce()>>>>;

/// Show a modal error.
pub fn error_dialog(parent: Option<&gtk::Window>, heading: &str, body: &str) {
    present_alert(parent, "dialog-error-symbolic", heading, body);
}

/// Show an informational dialog.
pub fn info_dialog(parent: Option<&gtk::Window>, heading: &str, body: &str) {
    present_alert(parent, "dialog-information-symbolic", heading, body);
}

/// Present an alert, or a status window when there is nothing to attach it to.
///
/// An `AdwDialog` with no parent is not backed by an application window, so the
/// process would exit as soon as `present()` returns. Dialogs opened straight
/// from the launcher therefore get their own small window.
fn present_alert(parent: Option<&gtk::Window>, icon: &str, heading: &str, body: &str) {
    let dialog = adw::AlertDialog::builder().heading(heading).body(body).build();
    dialog.add_response("close", "Close");
    dialog.set_default_response(Some("close"));
    dialog.set_close_response("close");

    if let Some(parent) = parent {
        dialog.present(Some(parent));
        return;
    }

    let Some(application) = application() else {
        return;
    };

    let window = adw::ApplicationWindow::builder()
        .application(&application)
        .title(heading)
        .default_width(480)
        .default_height(320)
        .build();
    let status =
        adw::StatusPage::builder().icon_name(icon).title(heading).description(body).build();
    window.set_content(Some(&status));
    window.present();
}

/// Show an error with no parent window.
pub fn toast_error(message: &str) {
    error_dialog(None, "Something went wrong", message);
}

/// Ask before doing something that is hard to undo.
pub fn confirm(
    parent: Option<&gtk::Window>,
    heading: &str,
    body: &str,
    accept_label: &str,
    destructive: bool,
    on_accept: impl FnOnce() + 'static,
) {
    let dialog = adw::AlertDialog::builder().heading(heading).body(body).build();
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("accept", accept_label);
    dialog.set_default_response(Some("accept"));
    dialog.set_close_response("cancel");
    if destructive {
        dialog.set_response_appearance("accept", adw::ResponseAppearance::Destructive);
    }

    let on_accept: AcceptCallback = Rc::new(RefCell::new(Some(Box::new(on_accept))));
    dialog.connect_response(None, move |_, response| {
        if response == "accept"
            && let Some(callback) = on_accept.borrow_mut().take()
        {
            callback();
        }
    });

    dialog.present(parent);
}

/// The GtkApplication this process is running under.
///
/// `gtk::Application::default()` resolves to `Default::default()` and creates a
/// fresh application object, which is not the one holding the main loop.
pub fn application() -> Option<gtk::Application> {
    gio::Application::default().and_then(|application| application.downcast().ok())
}

/// A formatting of a millisecond timestamp for lists.
pub fn format_time(milliseconds: i64) -> String {
    if milliseconds <= 0 {
        return String::new();
    }

    let Ok(datetime) = glib::DateTime::from_unix_local(milliseconds / 1000) else {
        return String::new();
    };

    let now = glib::DateTime::now_local().unwrap_or_else(|_| datetime.clone());
    let same_day = now.format("%Y-%m-%d").ok() == datetime.format("%Y-%m-%d").ok();

    if same_day {
        datetime.format("%H:%M").unwrap_or_default().to_string()
    } else {
        datetime.format("%b %e").unwrap_or_default().to_string()
    }
}

/// A sidebar row for a conversation.
pub fn conversation_row(title: &str, subtitle: &str, unread: i64) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    let boxed = gtk::Box::new(gtk::Orientation::Vertical, 2);
    boxed.set_margin_top(8);
    boxed.set_margin_bottom(8);
    boxed.set_margin_start(12);
    boxed.set_margin_end(12);

    let header = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let label = gtk::Label::builder()
        .label(title)
        .xalign(0.0)
        .hexpand(true)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .build();
    header.append(&label);

    if unread > 0 {
        let badge = gtk::Label::builder().label(unread.to_string()).css_classes(["badge"]).build();
        header.append(&badge);
    }

    let preview = gtk::Label::builder()
        .label(subtitle)
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .css_classes(["dim-label"])
        .build();

    boxed.append(&header);
    boxed.append(&preview);
    row.set_child(Some(&boxed));
    row
}

/// A chat bubble for one message.
pub fn message_bubble(text: &str, sent: bool, timestamp: i64) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    row.set_margin_top(2);
    row.set_margin_bottom(2);

    let bubble = gtk::Box::new(gtk::Orientation::Vertical, 2);
    bubble.set_margin_start(12);
    bubble.set_margin_end(12);
    bubble.set_margin_top(6);
    bubble.set_margin_bottom(6);
    bubble.add_css_class("card");
    bubble.add_css_class(if sent { "braid-sent" } else { "braid-received" });

    let body = gtk::Label::builder().label(text).wrap(true).selectable(true).xalign(0.0).build();
    let time = gtk::Label::builder()
        .label(format_time(timestamp))
        .xalign(if sent { 1.0 } else { 0.0 })
        .css_classes(["caption", "dim-label"])
        .build();

    bubble.append(&body);
    bubble.append(&time);

    if sent {
        let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        row.append(&spacer);
        row.append(&bubble);
    } else {
        row.append(&bubble);
        let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        row.append(&spacer);
    }

    row
}

/// A labelled, non-editable value, for the about page.
pub fn value_row(title: &str, value: &str) -> adw::ActionRow {
    let row =
        adw::ActionRow::builder().title(title).subtitle(value).subtitle_selectable(true).build();
    row.add_css_class("property");

    row
}
