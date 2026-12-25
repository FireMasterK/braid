//! The messaging window: conversations on the left, the thread on the right.
//!
//! The daemon keeps the cache; the window draws a thread straight from it and
//! then asks the phone for a fresh copy, so a conversation is readable
//! immediately and stays readable while the phone is offline. While the window
//! is open it follows `MessagesReceived` and refreshes the conversation list,
//! and a thread that is on screen is marked read.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;

use gtk::prelude::*;
use libadwaita as adw;
use libadwaita::prelude::*;

use crate::client::{Client, ContactInfo, ConversationInfo, MessageInfo, spawn};
use crate::ui;

/// A shared callback that draws a whole conversation.
type ThreadRenderer = Rc<dyn Fn(&[MessageInfo])>;

/// A shared callback that reloads the conversation list from the cache.
type Refresh = Rc<dyn Fn()>;

/// Open the messaging window.
pub fn present(client: &Client, device_hint: Option<String>, parent: Option<&gtk::Window>) {
    let devices = crate::runtime().block_on(client.devices()).unwrap_or_default();
    let device = device_hint
        .as_deref()
        .and_then(|id| devices.iter().find(|device| device.id == id).cloned())
        .or_else(|| devices.iter().find(|device| device.paired && device.connected).cloned())
        .or_else(|| devices.iter().find(|device| device.paired).cloned())
        .or_else(|| devices.first().cloned());

    let Some(device) = device else {
        ui::error_dialog(
            parent,
            "No phone to message",
            "Pair a phone with braid first; SMS conversations come from the phone.",
        );
        return;
    };

    let window =
        adw::Window::builder().title("Messages").default_width(900).default_height(640).build();
    window.set_transient_for(parent);
    window.set_application(ui::application().as_ref());

    let toolbar = adw::ToolbarView::new();
    let header = adw::HeaderBar::new();
    let title = adw::WindowTitle::new("Messages", &device.name);
    header.set_title_widget(Some(&title));

    // The button that starts a conversation with a contact or a bare number.
    let new_button = gtk::Button::from_icon_name("list-add-symbolic");
    new_button.set_tooltip_text(Some("New conversation"));
    new_button.add_css_class("flat");
    header.pack_start(&new_button);
    toolbar.add_top_bar(&header);

    let conversations = Rc::new(RefCell::new(Vec::<ConversationInfo>::new()));
    // Empty until a conversation is picked. The id is the cache's string so a
    // conversation the phone has not named yet can still be opened.
    let selected_thread = Rc::new(RefCell::new(String::new()));
    let selected_address = Rc::new(RefCell::new(String::new()));
    // A conversation started from a number has no thread id until the phone
    // answers, so the list must not snap back to the newest cached thread.
    let composing = Rc::new(Cell::new(false));
    let shown_ids = Rc::new(RefCell::new(HashSet::<String>::new()));

    let list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::Single)
        .css_classes(["navigation-sidebar"])
        .build();

    let left_scrolled = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .width_request(280)
        .child(&list)
        .build();

    let thread_title = gtk::Label::builder()
        .label("Choose a conversation")
        .xalign(0.0)
        .margin_top(12)
        .margin_bottom(12)
        .margin_start(18)
        .margin_end(18)
        .css_classes(["title-4"])
        .build();

    let thread = gtk::Box::new(gtk::Orientation::Vertical, 4);
    thread.set_margin_top(6);
    thread.set_margin_bottom(6);
    thread.set_margin_start(12);
    thread.set_margin_end(12);

    let thread_scrolled = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&thread)
        .build();

    let entry = gtk::Entry::builder()
        .placeholder_text("Message")
        .hexpand(true)
        .margin_top(10)
        .margin_bottom(12)
        .margin_start(12)
        .margin_end(6)
        .build();
    let send = gtk::Button::from_icon_name("mail-send-symbolic");
    send.set_tooltip_text(Some("Send"));
    send.add_css_class("suggested-action");
    send.set_margin_top(10);
    send.set_margin_bottom(12);
    send.set_margin_end(12);
    send.set_valign(gtk::Align::Center);

    let composer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    composer.append(&entry);
    composer.append(&send);

    let right = gtk::Box::new(gtk::Orientation::Vertical, 0);
    right.append(&thread_title);
    right.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    right.append(&thread_scrolled);
    right.append(&composer);

    let paned = gtk::Paned::builder()
        .orientation(gtk::Orientation::Horizontal)
        .start_child(&left_scrolled)
        .end_child(&right)
        .position(280)
        .wide_handle(true)
        .build();
    toolbar.set_content(Some(&paned));
    window.set_content(Some(&toolbar));
    window.present();

    // Empty the thread pane. The ids go too, so the same message can be drawn
    // again when another conversation is reopened.
    let clear_thread: Rc<dyn Fn()> = {
        let thread = thread.clone();
        let shown_ids = shown_ids.clone();

        Rc::new(move || {
            while let Some(child) = thread.first_child() {
                thread.remove(&child);
            }
            shown_ids.borrow_mut().clear();
        })
    };

    // Draw a batch of cached messages, oldest first.
    let show_thread: ThreadRenderer = {
        let thread = thread.clone();
        let shown_ids = shown_ids.clone();
        let thread_scrolled = thread_scrolled.clone();

        Rc::new(move |messages: &[MessageInfo]| {
            while let Some(child) = thread.first_child() {
                thread.remove(&child);
            }
            shown_ids.borrow_mut().clear();

            for message in messages {
                if !message.id.is_empty() && !shown_ids.borrow_mut().insert(message.id.clone()) {
                    continue;
                }
                thread.append(&ui::message_bubble(&message.body, message.sent, message.date));
            }

            let adjustment = thread_scrolled.vadjustment();
            glib::idle_add_local_once(move || adjustment.set_value(adjustment.upper()));
        })
    };

    // Append one live message, skipping ones already drawn from the cache.
    let append: Rc<dyn Fn(&MessageInfo)> = {
        let thread = thread.clone();
        let shown_ids = shown_ids.clone();
        let thread_scrolled = thread_scrolled.clone();

        Rc::new(move |message: &MessageInfo| {
            if !message.id.is_empty() && !shown_ids.borrow_mut().insert(message.id.clone()) {
                return;
            }

            thread.append(&ui::message_bubble(&message.body, message.sent, message.date));

            let adjustment = thread_scrolled.vadjustment();
            glib::idle_add_local_once(move || adjustment.set_value(adjustment.upper()));
        })
    };

    // The list is rebuilt from the cache after every message, so unread badges
    // and previews follow what the phone reported without a second signal.
    let refresh_slot: Rc<RefCell<Option<Refresh>>> = Rc::new(RefCell::new(None));

    let select: Rc<dyn Fn(ConversationInfo)> = {
        let client = client.clone();
        let device_id = device.id.clone();
        let selected_thread = selected_thread.clone();
        let selected_address = selected_address.clone();
        let composing = composing.clone();
        let thread_title = thread_title.clone();
        let clear_thread = clear_thread.clone();
        let show_thread = show_thread.clone();
        let refresh_slot = refresh_slot.clone();

        Rc::new(move |conversation: ConversationInfo| {
            selected_thread.replace(conversation.thread_id.clone());
            *selected_address.borrow_mut() = conversation.address.clone();
            composing.set(false);
            thread_title.set_label(&conversation.title());
            clear_thread();

            let thread_id = conversation.thread_id.clone();
            let thread_for_cache = thread_id.clone();

            // Cached history first: the window never shows a blank thread
            // while the phone is being asked.
            let client_for_cache = client.clone();
            let device_id_for_cache = device_id.clone();
            let selected = selected_thread.clone();
            let show = show_thread.clone();
            spawn(
                async move { client_for_cache.messages(&device_id_for_cache, &thread_for_cache).await },
                move |result| match result {
                    Ok(messages) => {
                        if *selected.borrow() == thread_id {
                            show(&messages);
                        }
                    }
                    Err(error) => crate::report(Err(error), "Reading the cached conversation"),
                },
            );

            let client_for_request = client.clone();
            let device_id_for_request = device_id.clone();
            let thread_for_request = conversation.thread_id.clone();
            spawn(
                async move {
                    client_for_request
                        .request_conversation(&device_id_for_request, &thread_for_request)
                        .await
                },
                |result| crate::report(result, "Loading the conversation"),
            );

            // Opening a conversation clears its badge on the desktop.
            let client_for_read = client.clone();
            let device_id_for_read = device_id.clone();
            let thread_for_read = conversation.thread_id;
            let refresh = refresh_slot.clone();
            spawn(
                async move {
                    client_for_read
                        .mark_conversation_read(&device_id_for_read, &thread_for_read)
                        .await
                },
                move |result| {
                    crate::report(result, "Marking the conversation read");
                    let refresh = refresh.borrow().clone();
                    if let Some(refresh) = refresh {
                        refresh();
                    }
                },
            );
        })
    };

    // Replace the conversation rows with `cached`, keeping the selected thread
    // selected and only auto-opening the first thread on the initial load.
    let render_list: Rc<dyn Fn(Vec<ConversationInfo>)> = {
        let list = list.clone();
        let conversations = conversations.clone();
        let selected_thread = selected_thread.clone();
        let selected_address = selected_address.clone();
        let composing = composing.clone();
        let thread_title = thread_title.clone();
        let select = select.clone();

        Rc::new(move |cached: Vec<ConversationInfo>| {
            while let Some(child) = list.first_child() {
                list.remove(&child);
            }

            for conversation in &cached {
                let preview = if conversation.last_message.is_empty() {
                    "No messages".to_owned()
                } else {
                    format!(
                        "{} · {}",
                        ui::format_time(conversation.last_date),
                        conversation.last_message
                    )
                };
                list.append(&ui::conversation_row(
                    &conversation.title(),
                    &preview,
                    conversation.unread,
                ));
            }

            *conversations.borrow_mut() = cached.clone();

            let selected = selected_thread.borrow().clone();
            if let Some((index, conversation)) =
                cached.iter().enumerate().find(|(_, conversation)| {
                    conversation.thread_id == selected && !selected.is_empty()
                })
            {
                if let Some(row) = list.row_at_index(i32::try_from(index).unwrap_or(i32::MAX)) {
                    list.select_row(Some(&row));
                }
                thread_title.set_label(&conversation.title());
                return;
            }

            // A conversation composed from a number has no thread id until the
            // daemon stores the message. As soon as the cache has a thread for
            // that number, adopt it so later messages land in this window.
            if composing.get() {
                let address = selected_address.borrow().clone();
                let adopted = cached
                    .iter()
                    .position(|conversation| same_number(&conversation.address, &address));

                if let Some(index) = adopted {
                    composing.set(false);
                    if let Some(conversation) = cached.get(index).cloned() {
                        if let Some(row) =
                            list.row_at_index(i32::try_from(index).unwrap_or(i32::MAX))
                        {
                            list.select_row(Some(&row));
                        }
                        select(conversation);
                    }
                    return;
                }
            }

            if let Some(first) = cached.first().cloned() {
                if let Some(row) = list.row_at_index(0) {
                    list.select_row(Some(&row));
                }
                select(first);
            }
        })
    };

    let refresh_list: Refresh = {
        let client = client.clone();
        let device_id = device.id.clone();
        let render_list = render_list.clone();

        Rc::new(move || {
            let client = client.clone();
            let device_id = device_id.clone();
            let render_list = render_list.clone();
            spawn(
                async move { client.conversations(&device_id).await },
                move |result| match result {
                    Ok(cached) => render_list(cached),
                    Err(error) => crate::report(Err(error), "Refreshing conversations"),
                },
            );
        })
    };

    *refresh_slot.borrow_mut() = Some(refresh_list.clone());

    let conversations_for_activation = conversations.clone();
    let select_for_activation = select.clone();
    list.connect_row_activated(move |_, row| {
        let index = usize::try_from(row.index()).unwrap_or(usize::MAX);
        if let Some(conversation) = conversations_for_activation.borrow().get(index) {
            select_for_activation(conversation.clone());
        }
    });

    // Ask the phone for a fresh thread list; the cached list comes first.
    {
        let client = client.clone();
        let device_id = device.id.clone();
        spawn(async move { client.request_threads(&device_id).await }, |result| {
            crate::report(result, "Refreshing conversations")
        });
    }

    refresh_list();

    // Start a conversation with an address picked in the new-message dialog.
    let start_new: Rc<dyn Fn(String, String)> = {
        let client = client.clone();
        let device_id = device.id.clone();
        let selected_thread = selected_thread.clone();
        let selected_address = selected_address.clone();
        let composing = composing.clone();
        let thread_title = thread_title.clone();
        let clear_thread = clear_thread.clone();
        let entry = entry.clone();
        let list = list.clone();

        Rc::new(move |address: String, name: String| {
            selected_thread.borrow_mut().clear();
            composing.set(true);
            *selected_address.borrow_mut() = address.clone();
            thread_title.set_label(if name.is_empty() { &address } else { &name });
            clear_thread();
            list.select_row(None::<&gtk::ListBoxRow>);
            entry.grab_focus();

            let client = client.clone();
            let device_id = device_id.clone();
            spawn(async move { client.request_threads(&device_id).await }, |result| {
                crate::report(result, "Looking for the conversation")
            });
        })
    };

    {
        let window = window.clone();
        let client = client.clone();
        let device_id = device.id.clone();
        let start_new = start_new.clone();
        new_button.connect_clicked(move |_| {
            new_conversation(&window, &client, &device_id, start_new.clone());
        });
    }

    // Follow messages for as long as the window lives.
    {
        let (sender, receiver) = crossfire::mpsc::unbounded_async();
        let sender = sender.into_async();
        let watcher_client = client.clone();
        let watcher_device = device.id.clone();

        crate::runtime().spawn(async move {
            if let Ok(messages) = watcher_client.watch_messages(&watcher_device).await {
                while let Ok(batch) = messages.recv().await {
                    if sender.send(batch).await.is_err() {
                        break;
                    }
                }
            }
        });

        let selected_thread = selected_thread.clone();
        let selected_address = selected_address.clone();
        let composing = composing.clone();
        let show_thread = show_thread.clone();
        let refresh_list = refresh_list.clone();
        let client = client.clone();
        let device_id = device.id.clone();

        glib::spawn_future_local(async move {
            while let Ok(batch) = receiver.recv().await {
                let mut touched_selected = false;

                for message in batch {
                    let selected = selected_thread.borrow().clone();
                    let same_thread = !selected.is_empty() && message.thread_id == selected;
                    // A message can be the first reply in a conversation that
                    // was started by number, before the phone's thread id was
                    // known. Adopt it instead of dropping the reply.
                    let same_address = selected.is_empty()
                        && !message.sent
                        && same_number(&message.address, &selected_address.borrow());

                    if same_thread || same_address {
                        if same_address {
                            selected_thread.replace(message.thread_id.clone());
                            composing.set(false);
                        }
                        touched_selected = true;
                    }
                }

                if touched_selected {
                    // The cache is the truth here, so the open thread is redrawn
                    // from it: the phone's echo of a message sent from this
                    // window replaces the optimistic copy instead of appearing
                    // next to it.
                    let client_for_thread = client.clone();
                    let device_for_thread = device_id.clone();
                    let thread_for_thread = selected_thread.borrow().clone();
                    let show = show_thread.clone();
                    spawn(
                        async move {
                            client_for_thread.messages(&device_for_thread, &thread_for_thread).await
                        },
                        move |result| match result {
                            Ok(messages) => show(&messages),
                            Err(error) => crate::report(Err(error), "Reading the conversation"),
                        },
                    );

                    let client_for_read = client.clone();
                    let device_for_read = device_id.clone();
                    let thread_for_read = selected_thread.borrow().clone();
                    let refresh = refresh_list.clone();
                    spawn(
                        async move {
                            client_for_read
                                .mark_conversation_read(&device_for_read, &thread_for_read)
                                .await
                        },
                        move |result| {
                            crate::report(result, "Marking the conversation read");
                            // Draw the badge again after the write, so the
                            // message that just arrived does not leave a
                            // stale unread count behind.
                            refresh();
                        },
                    );
                }

                refresh_list();
            }
        });
    }

    // Sending.
    {
        let client = client.clone();
        let device_id = device.id.clone();
        let selected_address = selected_address.clone();
        let append = append.clone();
        let entry_clone = entry.clone();
        let refresh_list = refresh_list.clone();

        let send_message = Rc::new(move || {
            let body = entry_clone.text().to_string();
            if body.trim().is_empty() {
                return;
            }

            let address = selected_address.borrow().clone();
            if address.is_empty() {
                return;
            }

            entry_clone.set_text("");
            let now = glib::DateTime::now_local()
                .ok()
                .and_then(|datetime| datetime.to_unix().checked_mul(1000))
                .unwrap_or_default();
            let message = MessageInfo {
                body: body.clone(),
                date: now,
                sent: true,
                address: address.clone(),
                ..MessageInfo::default()
            };
            append(&message);

            let client = client.clone();
            let device_id = device_id.clone();
            let refresh_list = refresh_list.clone();
            spawn(
                async move { client.send_sms(&device_id, &address, &body).await },
                move |result| {
                    crate::report(result, "Sending the message");
                    refresh_list();
                },
            );
        });

        let send_for_button = send_message.clone();
        send.connect_clicked(move |_| send_for_button());
        entry.connect_activate(move |_| send_message());
    }
}

/// Whether two phone numbers are the same one.
///
/// The number the user types and the number the phone reports differ in
/// punctuation, spacing and country-code prefix, so comparing the raw strings
/// would lose the first reply in a new conversation.
fn same_number(left: &str, right: &str) -> bool {
    fn digits(text: &str) -> String {
        text.chars().filter(char::is_ascii_digit).collect()
    }

    let left = digits(left);
    let right = digits(right);

    if left.is_empty() || right.is_empty() {
        return false;
    }

    left == right || left.ends_with(&right) || right.ends_with(&left)
}

/// The new-message dialog: pick a contact, or type a number.
fn new_conversation(
    parent: &adw::Window,
    client: &Client,
    device_id: &str,
    start: Rc<dyn Fn(String, String)>,
) {
    let dialog = adw::Dialog::new();
    dialog.set_title("New conversation");
    dialog.set_content_width(380);
    dialog.set_content_height(520);

    let toolbar = adw::ToolbarView::new();
    let header = adw::HeaderBar::new();
    let cancel = gtk::Button::with_label("Cancel");
    header.pack_start(&cancel);
    let begin = gtk::Button::with_label("Start");
    begin.add_css_class("suggested-action");
    begin.set_sensitive(false);
    header.pack_end(&begin);
    toolbar.add_top_bar(&header);

    let content = gtk::Box::new(gtk::Orientation::Vertical, 6);
    content.set_margin_top(12);
    content.set_margin_bottom(12);
    content.set_margin_start(12);
    content.set_margin_end(12);

    let address = gtk::Entry::builder()
        .placeholder_text("Phone number or contact")
        .activates_default(true)
        .build();
    content.append(&address);

    let contacts_list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .build();
    let contacts_scrolled = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&contacts_list)
        .build();
    content.append(&contacts_scrolled);
    toolbar.set_content(Some(&content));
    dialog.set_child(Some(&toolbar));

    let chosen_name = Rc::new(RefCell::new(String::new()));

    // Fill the list with one row per number, so multi-number contacts do not
    // hide any of their phones.
    let fill: Rc<dyn Fn(Vec<ContactInfo>)> = {
        let contacts_list = contacts_list.clone();
        let address = address.clone();
        let chosen_name = chosen_name.clone();

        Rc::new(move |contacts: Vec<ContactInfo>| {
            while let Some(child) = contacts_list.first_child() {
                contacts_list.remove(&child);
            }

            for contact in contacts {
                for number in contact.addresses {
                    let row = adw::ActionRow::builder()
                        .title(if contact.name.is_empty() {
                            number.clone()
                        } else {
                            contact.name.clone()
                        })
                        .subtitle(number.clone())
                        .activatable(true)
                        .build();
                    let icon = gtk::Image::from_icon_name("avatar-default-symbolic");
                    row.add_prefix(&icon);

                    let address = address.clone();
                    let chosen_name = chosen_name.clone();
                    let name = contact.name.clone();
                    row.connect_activated(move |_| {
                        address.set_text(&number);
                        *chosen_name.borrow_mut() = name.clone();
                    });

                    contacts_list.append(&row);
                }
            }
        })
    };

    // A contact row is only a shortcut; typing a number works without one.
    let start_for_button = start.clone();
    let address_for_button = address.clone();
    let chosen_for_button = chosen_name.clone();
    let dialog_for_button = dialog.clone();
    begin.connect_clicked(move |_| {
        let number = address_for_button.text().trim().to_owned();
        if number.is_empty() {
            return;
        }
        let name = chosen_for_button.borrow().clone();
        start_for_button(number, name);
        dialog_for_button.close();
    });

    let begin_for_entry = begin.clone();
    let chosen_for_entry = chosen_name.clone();
    address.connect_changed(move |entry| {
        begin_for_entry.set_sensitive(!entry.text().trim().is_empty());
        // Editing the number invalidates a contact picked a moment ago. A row
        // sets the text first and the name second, so picking still works.
        chosen_for_entry.borrow_mut().clear();
    });

    let dialog_for_cancel = dialog.clone();
    cancel.connect_clicked(move |_| {
        dialog_for_cancel.close();
    });

    // Cached contacts first, then ask the phone for a fresh address book.
    let load: Rc<dyn Fn()> = {
        let client = client.clone();
        let device_id = device_id.to_owned();
        let fill = fill.clone();

        Rc::new(move || {
            let client = client.clone();
            let device_id = device_id.clone();
            let fill = fill.clone();
            spawn(async move { client.contacts(&device_id).await }, move |result| match result {
                Ok(contacts) => fill(contacts),
                Err(error) => crate::report(Err(error), "Reading the contacts"),
            });
        })
    };

    load();
    {
        let client = client.clone();
        let device_id = device_id.to_owned();
        let load = load.clone();
        spawn(
            async move { client.refresh_contacts(&device_id).await },
            move |result| match result {
                Ok(()) => load(),
                Err(error) => crate::report(Err(error), "Refreshing the contacts"),
            },
        );
    }

    dialog.present(Some(parent));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_match_across_formatting() {
        assert!(same_number("+1 (555) 010-0100", "15550100100"));
        assert!(same_number("5550100100", "+15550100100"));
        assert!(!same_number("5550100100", "5550100101"));
        assert!(!same_number("", "5550100100"));
    }
}
