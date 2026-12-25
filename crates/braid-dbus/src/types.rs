//! The shapes braid puts on the bus.
//!
//! Where `data/dev.braid.Daemon.xml` declares `a{sv}`, the keys are the Rust
//! field names of the struct being described, so a consumer can map a
//! dictionary straight onto the store's types without a second vocabulary.
//! Values that are absent (an unknown contact name, for instance) are left out
//! rather than sent as null, which is how the extension tells "empty" from
//! "not known yet".

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use braid_core::plugins::runcommand::CommandRun;
use braid_core::plugins::systemvolume::RemoteSink;
use braid_desktop::{Contact, Conversation, Message, Sink};
use zbus::{OwnedVariant, Variant};

/// One `a{sv}` dictionary.
pub type Properties = HashMap<String, OwnedVariant>;

/// An owned value, built through [`Variant`].
///
/// `OwnedVariant` implements `From` only for the basic types, so text, lists and
/// dictionaries are converted through `Variant` and copied into owned storage.
pub fn owned<T>(value: T) -> OwnedVariant
where
    T: Into<Variant<'static>>,
{
    value.into().try_into().expect("the value owns everything it refers to")
}

/// A string property.
pub fn text(value: &str) -> OwnedVariant {
    owned(value.to_owned())
}

/// A device type's icon name, from the Adwaita icon set.
pub fn icon_name(device_type: &str) -> &'static str {
    match device_type {
        "phone" => "phone-symbolic",
        "tablet" => "tablet-symbolic",
        "laptop" => "laptop-symbolic",
        "desktop" => "computer-symbolic",
        "tv" => "tv-symbolic",
        _ => "phone-symbolic",
    }
}

/// A contact, as `dev.braid.Plugin.Contacts1.Contacts` reports it.
pub fn contact_properties(contact: &Contact) -> Properties {
    let mut properties = Properties::new();
    properties.insert("uid".into(), text(&contact.uid));
    properties.insert("name".into(), text(&contact.name));
    properties.insert("addresses".into(), owned(contact.addresses.clone()));
    if !contact.vcard.is_empty() {
        properties.insert("vcard".into(), text(&contact.vcard));
    }
    properties
}

/// A conversation, as `dev.braid.Plugin.Sms1.Conversations` reports it.
pub fn conversation_properties(conversation: &Conversation) -> Properties {
    let mut properties = Properties::new();
    properties.insert("thread_id".into(), text(&conversation.thread_id));
    properties.insert("address".into(), text(&conversation.address));
    if let Some(name) = &conversation.name {
        properties.insert("name".into(), text(name));
    }
    properties.insert("last_message".into(), text(&conversation.last_message));
    properties.insert("last_date".into(), conversation.last_date.into());
    properties.insert("unread".into(), i64::from(conversation.unread).into());
    properties
}

/// One message, as `dev.braid.Plugin.Sms1.MessagesReceived` reports it.
pub fn message_properties(message: &Message) -> Properties {
    let mut properties = Properties::new();
    properties.insert("id".into(), text(&message.id));
    properties.insert("thread_id".into(), text(&message.thread_id));
    properties.insert("address".into(), text(&message.address));
    properties.insert("body".into(), text(&message.body));
    properties.insert("date".into(), message.date.into());
    properties.insert("sent".into(), message.sent.into());
    properties.insert("read".into(), message.read.into());
    if !message.attachments.is_empty() {
        properties.insert("attachments".into(), text(&message.attachments));
    }
    properties
}

/// One command run, as `dev.braid.Plugin.RunCommand1.Output` reports it.
pub fn run_properties(run: &CommandRun) -> Properties {
    let mut properties = Properties::new();
    properties.insert("id".into(), run.id.into());
    properties.insert("command".into(), text(&run.command));
    properties.insert("running".into(), run.running.into());
    if let Some(success) = run.success {
        properties.insert("success".into(), success.into());
    }
    if let Some(exit_code) = run.exit_code {
        properties.insert("exit_code".into(), exit_code.into());
    }
    let lines: Vec<(String, String)> =
        run.lines.iter().map(|line| (line.stream.clone(), line.line.clone())).collect();
    properties.insert("lines".into(), owned(lines));
    properties
}

/// An audio sink, as `dev.braid.Plugin.SystemVolume1.Sinks` reports it.
pub fn sink_properties(sink: &Sink) -> Properties {
    let mut properties = Properties::new();
    properties.insert("name".into(), text(&sink.name));
    properties.insert("description".into(), text(&sink.description));
    properties.insert("volume".into(), sink.volume.into());
    properties.insert("muted".into(), sink.muted.into());
    properties.insert("enabled".into(), sink.enabled.into());
    properties
}

/// A phone's audio sink, as `dev.braid.Plugin.SystemVolume1.Sinks` reports it.
///
/// The wire keeps raw volume and `maxVolume`; clients get the percentage, the
/// same way local sinks are exposed.
pub fn remote_sink_properties(sink: &RemoteSink) -> Properties {
    let mut properties = Properties::new();
    properties.insert("name".into(), text(&sink.name));
    properties.insert("description".into(), text(&sink.description));
    properties.insert("volume".into(), sink.volume_percent().into());
    properties.insert("muted".into(), sink.muted.into());
    properties.insert("enabled".into(), sink.enabled.into());
    properties
}

/// Turn `file://` URIs, or plain paths, into paths for the share plugin.
///
/// A remote URI (`smb://…`) is refused rather than silently ignored, so the
/// caller learns that braid only shares local files.
pub fn file_paths(uris: &[String]) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::with_capacity(uris.len());
    for uri in uris {
        if let Some(rest) = uri.strip_prefix("file://") {
            paths.push(PathBuf::from(percent_decode(rest)));
        } else if uri.contains("://") {
            bail!("{uri} is not a local file");
        } else {
            paths.push(PathBuf::from(uri));
        }
    }
    Ok(paths)
}

/// Decode the `%20`-style escapes a `file://` URI uses.
///
/// Only the escapes a file manager produces are handled; a stray `%` is kept
/// verbatim, because a real path may contain one.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let Ok(byte) = u8::from_str_radix(&text[index + 1..index + 3], 16)
        {
            decoded.push(byte);
            index += 3;
            continue;
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    String::from_utf8(decoded).unwrap_or_else(|_| text.to_owned())
}

/// Require a player name, which control requests need but list requests do not.
pub fn player_required(player: &str) -> Result<&str> {
    if player.is_empty() {
        bail!("a player name is required");
    }
    Ok(player)
}

/// One `file://` URI as a path.
pub fn local_path(uri: &str) -> Result<PathBuf> {
    let mut paths = file_paths(&[uri.to_owned()])?;
    paths.pop().context("no path in the URI")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contacts_use_the_store_field_names() {
        let contact = Contact {
            uid: "uid-1".into(),
            name: "Ada Lovelace".into(),
            addresses: vec!["+15550100".into()],
            vcard: String::new(),
        };
        let properties = contact_properties(&contact);
        assert_eq!(properties["name"], text("Ada Lovelace"));
        assert!(!properties.contains_key("vcard"), "an empty vCard is left out");
    }

    #[test]
    fn conversations_leave_out_unknown_names() {
        let conversation = Conversation {
            thread_id: "7".into(),
            address: "+15550100".into(),
            last_message: "hello".into(),
            last_date: 1_000,
            ..Conversation::default()
        };
        let properties = conversation_properties(&conversation);
        assert_eq!(properties["thread_id"], text("7"));
        assert!(!properties.contains_key("name"));
        assert_eq!(properties["unread"], 0i64.into());
    }

    #[test]
    fn sinks_report_every_field() {
        let sink = Sink {
            name: "alsa_output".into(),
            description: "Built-in audio".into(),
            volume: 40,
            muted: true,
            enabled: false,
        };
        let properties = sink_properties(&sink);
        assert_eq!(properties["volume"], 40i64.into());
        assert_eq!(properties["muted"], true.into());
        assert_eq!(properties["enabled"], false.into());
    }

    #[test]
    fn file_uris_become_paths() {
        let paths =
            file_paths(&["file:///home/user/My%20File.txt".into(), "/tmp/other.bin".into()])
                .unwrap();
        assert_eq!(
            paths,
            vec![PathBuf::from("/home/user/My File.txt"), PathBuf::from("/tmp/other.bin")]
        );
    }

    #[test]
    fn remote_uris_are_refused() {
        assert!(file_paths(&["smb://server/share".into()]).is_err());
        assert_eq!(local_path("file:///tmp/a%25b").unwrap(), PathBuf::from("/tmp/a%b"));
    }

    #[test]
    fn icons_cover_every_device_type() {
        assert_eq!(icon_name("phone"), "phone-symbolic");
        assert_eq!(icon_name("toaster"), "phone-symbolic");
    }
}
