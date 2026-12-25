//! SMS, contacts and telephony.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The SMS protocol version this implementation speaks.
///
/// Version 2 added multiple addresses per message, `forceSms` and `sub_id`.
/// Phones only implement version 1's `phoneNumber`/`messageBody`, so braid
/// sends version 1 by default and accepts both.
pub const SMS_VERSION: i64 = 2;

/// `kdeconnect.sms.messages` — a page of messages from one or more threads.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SmsMessages {
    /// The messages.
    #[serde(default)]
    pub messages: Vec<SmsMessage>,
    /// Version of the messages that follow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<i64>,
    /// Set when the messages all belong to one thread.
    #[serde(rename = "conversation_id", default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<i64>,
}

/// One SMS or MMS message.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SmsMessage {
    /// Message text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    /// Sender or recipient address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    /// Every address on the message, version 2 and later.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub addresses: Option<Vec<SmsAddress>>,
    /// Unix milliseconds. Peers write this as a number, some as a string.
    #[serde(default, deserialize_with = "de_i64ish", skip_serializing_if = "Option::is_none")]
    pub date: Option<i64>,
    /// 1 for received, 2 for sent.
    #[serde(
        rename = "type",
        default,
        deserialize_with = "de_i64ish",
        skip_serializing_if = "Option::is_none"
    )]
    pub message_type: Option<i64>,
    /// Whether the peer has read the message.
    ///
    /// The protocol calls for a boolean, but phones serialise the column it
    /// comes from as `0`/`1`, so both parse.
    #[serde(default, deserialize_with = "de_boolish", skip_serializing_if = "Option::is_none")]
    pub read: Option<bool>,
    /// Owning thread. The wire name is `thread_id`.
    #[serde(
        rename = "thread_id",
        default,
        deserialize_with = "de_i64ish",
        skip_serializing_if = "Option::is_none"
    )]
    pub thread_id: Option<i64>,
    /// MMS subject.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    /// Event flags: a bitwise-or, not a name.
    ///
    /// Phones send `1` for a text message and `3` for a text message with
    /// multiple recipients. A client that writes a name instead still parses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<SmsEvent>,
    /// MMS parts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachments: Option<Vec<SmsAttachment>>,
    /// Subscription (SIM) id. The wire name is `sub_id`.
    #[serde(
        rename = "sub_id",
        default,
        deserialize_with = "de_i64ish",
        skip_serializing_if = "Option::is_none"
    )]
    pub sub_id: Option<i64>,
    /// Display name of the subscription.
    #[serde(rename = "u_subscription_name", default, skip_serializing_if = "Option::is_none")]
    pub subscription_name: Option<String>,
}

impl SmsMessage {
    /// Whether the message came from the peer's phone rather than going to it.
    pub fn is_incoming(&self) -> bool {
        self.message_type.unwrap_or(1) == 1
    }

    /// The best address to reply to.
    ///
    /// A version 2 message carries a list, and the phone may put
    /// `insert-address-token` in it for a message it sent itself. That is a
    /// placeholder for the user's own number, not somewhere to reply to.
    pub fn primary_address(&self) -> Option<&str> {
        let usable = |address: &&str| {
            let address = address.trim();
            !address.is_empty() && address != INSERT_ADDRESS_TOKEN
        };
        self.address
            .as_deref()
            .filter(usable)
            .or_else(|| self.addresses.as_ref()?.iter().map(|a| a.address.as_str()).find(usable))
    }
}

/// The address a phone writes for its own number in a sent MMS.
const INSERT_ADDRESS_TOKEN: &str = "insert-address-token";

/// The event flags on a message.
///
/// Phones write a bitwise-or of flags, not a name: `1` marks a text message,
/// and `2` is set as well when the message has several recipients. Unknown
/// flags are preserved rather than rejected, so a newer phone still reaches the
/// desktop.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SmsEvent(i64);

impl SmsEvent {
    /// No known flag.
    pub const UNKNOWN: Self = Self(0);
    /// The message carries text in `body`.
    pub const TEXT_MESSAGE: Self = Self(0x1);
    /// The message has more than one recipient.
    pub const MULTI_TARGET: Self = Self(0x2);

    /// The flags as they travel on the wire.
    pub const fn bits(self) -> i64 {
        self.0
    }

    /// Whether every flag in `flag` is set.
    pub const fn contains(self, flag: Self) -> bool {
        self.0 & flag.0 == flag.0
    }
}

impl Serialize for SmsEvent {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_i64(self.0)
    }
}

impl<'de> Deserialize<'de> for SmsEvent {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match serde_json::Value::deserialize(deserializer)? {
            serde_json::Value::Number(number) => Ok(Self(number.as_i64().unwrap_or(0))),
            serde_json::Value::String(text) => {
                let text = text.trim().to_ascii_lowercase();
                if let Ok(bits) = text.parse::<i64>() {
                    return Ok(Self(bits));
                }
                Ok(match text.as_str() {
                    "text" | "text_message" | "sms" => Self::TEXT_MESSAGE,
                    "multi_target" | "multitarget" => Self::MULTI_TARGET,
                    _ => Self::UNKNOWN,
                })
            }
            // An absent or unrecognised flag is not a reason to drop a message.
            _ => Ok(Self::UNKNOWN),
        }
    }
}

/// An address attached to a version 2 message.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SmsAddress {
    /// The phone number or short code.
    #[serde(default)]
    pub address: String,
}

/// An MMS attachment reference.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SmsAttachment {
    /// Part index within the MMS.
    #[serde(rename = "part_id", default, skip_serializing_if = "Option::is_none")]
    pub part_id: Option<i64>,
    /// Content type.
    #[serde(rename = "mime_type", default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    /// Opaque identifier for fetching the part.
    #[serde(rename = "unique_identifier", default, skip_serializing_if = "Option::is_none")]
    pub unique_identifier: Option<String>,
}

/// `kdeconnect.sms.request` — send a message, or ask for more of a thread.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SmsRequest {
    /// The version 2 marker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<i64>,
    /// Version 1 recipient.
    #[serde(rename = "phoneNumber", default, skip_serializing_if = "Option::is_none")]
    pub phone_number: Option<String>,
    /// Version 2 recipients.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub addresses: Option<Vec<SmsAddress>>,
    /// The text to send.
    #[serde(rename = "messageBody", default, skip_serializing_if = "Option::is_none")]
    pub message_body: Option<String>,
    /// Send this as an SMS rather than letting the phone choose.
    #[serde(rename = "sendSms", default, skip_serializing_if = "Option::is_none")]
    pub send_sms: Option<bool>,
    /// Force the SMS transport even for long messages.
    #[serde(rename = "forceSms", default, skip_serializing_if = "Option::is_none")]
    pub force_sms: Option<bool>,
    /// Which SIM to send from.
    #[serde(rename = "sub_id", default, skip_serializing_if = "Option::is_none")]
    pub sub_id: Option<i64>,
    /// Ask for messages newer than this id.
    #[serde(rename = "message_id", default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<i64>,
    /// Ask for the last message of every thread.
    #[serde(rename = "requestConversations", default, skip_serializing_if = "Option::is_none")]
    pub request_conversations: Option<bool>,
    /// Files to attach to the message, base64 encoded in the packet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachments: Option<Vec<SmsAttachmentUpload>>,
}

/// One file attached to an outgoing message.
///
/// The protocol inlines the bytes rather than using a payload transfer, so an
/// MMS attachment travels inside the JSON packet.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmsAttachmentUpload {
    /// The file's name.
    #[serde(rename = "fileName", default, skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
    /// The file's bytes, base64 encoded.
    #[serde(rename = "base64EncodedFile", default, skip_serializing_if = "Option::is_none")]
    pub base64_encoded_file: Option<String>,
    /// The file's MIME type.
    #[serde(rename = "mimeType", default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
}

/// `kdeconnect.sms.request_attachment` — fetch one MMS part.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmsRequestAttachment {
    /// The part's id within the MMS.
    #[serde(rename = "part_id", default, skip_serializing_if = "Option::is_none")]
    pub part_id: Option<i64>,
    /// The opaque identifier the message carried.
    #[serde(rename = "unique_identifier", default, skip_serializing_if = "Option::is_none")]
    pub unique_identifier: Option<String>,
}

/// `kdeconnect.sms.attachment_file` — an MMS attachment, as a payload.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmsAttachmentFile {
    /// The file's name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
}

impl SmsRequest {
    /// A version 1 send, which every peer understands.
    pub fn send(phone_number: impl Into<String>, message_body: impl Into<String>) -> Self {
        Self {
            send_sms: Some(true),
            phone_number: Some(phone_number.into()),
            message_body: Some(message_body.into()),
            ..Self::default()
        }
    }

    /// A version 2 send, carrying every recipient explicitly.
    pub fn send_v2(addresses: Vec<SmsAddress>, message_body: impl Into<String>) -> Self {
        Self {
            version: Some(SMS_VERSION),
            send_sms: Some(true),
            addresses: Some(addresses),
            message_body: Some(message_body.into()),
            ..Self::default()
        }
    }

    /// Whether this request sends a message rather than fetching.
    pub fn is_send(&self) -> bool {
        self.send_sms.unwrap_or(false)
    }
}

/// `kdeconnect.sms.request_conversation` — fetch one thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SmsRequestConversation {
    /// The thread to fetch. The wire name is `threadID`.
    #[serde(rename = "threadID")]
    pub thread_id: i64,
}

/// `kdeconnect.sms.request_conversations` — fetch the latest message of each thread.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmsRequestConversations {
    /// Optional window over the thread list.
    #[serde(rename = "rangeStart", default, skip_serializing_if = "Option::is_none")]
    pub range_start: Option<i64>,
    /// Exclusive end of the window.
    #[serde(rename = "rangeEnd", default, skip_serializing_if = "Option::is_none")]
    pub range_end: Option<i64>,
}

/// `kdeconnect.contacts.request_vcards_by_uid` — fetch contacts by uid.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContactsRequestVcardsByUid {
    /// Contact uids to fetch.
    #[serde(default)]
    pub uids: Vec<String>,
}

/// `kdeconnect.contacts.response_uids_timestamps`.
///
/// Two wire shapes exist and both are in the wild:
///
/// * Phone peers send `uids` as an **array** of the current uids, with the
///   `uid -> timestamp` pairs as siblings at the top level of the body.
/// * The protocol specification describes `uids` as an **object** mapping uid
///   to timestamp.
///
/// Readers in the wild only handle the array form, so braid accepts both and
/// always writes the array form.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ContactsResponseUidsTimestamps {
    /// The uids the peer still holds, used to prune our cache.
    pub uids: Vec<String>,
    /// Timestamps keyed by uid, flattened into the body.
    #[serde(flatten)]
    pub timestamps: BTreeMap<String, i64>,
}

impl<'de> Deserialize<'de> for ContactsResponseUidsTimestamps {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde_json::{Map, Value};

        let body = Map::<String, Value>::deserialize(deserializer)?;
        let mut uids = Vec::new();
        let mut timestamps = BTreeMap::new();

        for (key, value) in body {
            match (key.as_str(), value) {
                ("uids", Value::Array(items)) => {
                    uids = items
                        .into_iter()
                        .filter_map(|item| item.as_str().map(str::to_owned))
                        .collect();
                }
                ("uids", Value::Object(entries)) => {
                    for (uid, timestamp) in entries {
                        if let Some(timestamp) = timestamp.as_i64() {
                            timestamps.insert(uid, timestamp);
                        }
                    }
                }
                ("uids", _) => {}
                (uid, Value::Number(number)) => {
                    if let Some(timestamp) = number.as_i64() {
                        timestamps.insert(uid.to_owned(), timestamp);
                    }
                }
                _ => {}
            }
        }

        if uids.is_empty() {
            uids = timestamps.keys().cloned().collect();
        }

        Ok(Self { uids, timestamps })
    }
}

impl ContactsResponseUidsTimestamps {
    /// Build from a uid to timestamp mapping.
    pub fn from_map(map: BTreeMap<String, i64>) -> Self {
        Self { uids: map.keys().cloned().collect(), timestamps: map }
    }

    /// The timestamp for a uid, if the peer reported one.
    pub fn timestamp(&self, uid: &str) -> Option<i64> {
        self.timestamps.get(uid).copied()
    }
}

/// `kdeconnect.contacts.response_vcards` — vCard data for a set of uids.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContactsResponseVcards {
    /// The uids the `vcards` correspond to, in order.
    #[serde(default)]
    pub uids: Vec<String>,
    /// Raw vCard payloads, base64 encoded.
    #[serde(default)]
    pub vcards: Vec<String>,
}

impl ContactsResponseVcards {
    /// Pair each uid with its vCard.
    pub fn pairs(&self) -> impl Iterator<Item = (&str, &str)> {
        self.uids.iter().map(String::as_str).zip(self.vcards.iter().map(String::as_str))
    }
}

/// `kdeconnect.contacts.request_all_uids_timestamps` — ask for the uid index.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContactsRequestAllUidsTimestamps {}

/// The kinds of call event a peer reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TelephonyEvent {
    /// The phone is ringing.
    Ringing,
    /// A call is in progress.
    Talking,
    /// A missed call.
    MissedCall,
    /// An SMS arrived, historically multiplexed onto this packet.
    Sms,
    /// Anything else.
    Unknown,
}

impl TelephonyEvent {
    /// The wire spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            TelephonyEvent::Ringing => "ringing",
            TelephonyEvent::Talking => "talking",
            TelephonyEvent::MissedCall => "missedCall",
            TelephonyEvent::Sms => "sms",
            TelephonyEvent::Unknown => "",
        }
    }

    /// Parse a wire spelling.
    pub fn from_str_opt(value: &str) -> Self {
        match value {
            "ringing" => TelephonyEvent::Ringing,
            "talking" => TelephonyEvent::Talking,
            "missedCall" => TelephonyEvent::MissedCall,
            "sms" => TelephonyEvent::Sms,
            _ => TelephonyEvent::Unknown,
        }
    }

    /// Whether this event starts a call notification.
    pub fn is_call_start(self) -> bool {
        matches!(self, TelephonyEvent::Ringing | TelephonyEvent::Talking)
    }
}

/// Decode an integer that peers write either as a number or as a string.
///
/// The SMS packet's own documentation shows `date` and `type` quoted, while
/// phones write them unquoted, so both spellings are in the wild. Rejecting the
/// packet over a quoted timestamp would lose the message entirely.
fn de_i64ish<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;

    match Option::<serde_json::Value>::deserialize(deserializer)? {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Number(number)) => Ok(Some(number.as_i64().unwrap_or(0))),
        Some(serde_json::Value::Bool(flag)) => Ok(Some(i64::from(flag))),
        Some(serde_json::Value::String(text)) => {
            let text = text.trim();
            if text.is_empty() {
                return Ok(None);
            }
            text.parse::<i64>()
                .map(Some)
                .map_err(|_| D::Error::custom(format!("unexpected integer value {text:?}")))
        }
        Some(other) => Err(D::Error::custom(format!("unexpected integer value {other}"))),
    }
}

/// Decode a flag that peers write either as a JSON boolean or as a string.
///
/// `kdeconnect.telephony` is the main place this matters: a boolean `isCancel`
/// is the norm, but some clients serialise it as `"true"`, and rejecting the
/// packet would leave the desktop quiet long after the call ended.
fn de_boolish<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;

    match Option::<serde_json::Value>::deserialize(deserializer)? {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Bool(flag)) => Ok(Some(flag)),
        Some(serde_json::Value::String(text)) => match text.to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Ok(Some(true)),
            "false" | "0" | "no" => Ok(Some(false)),
            other => Err(D::Error::custom(format!("unexpected boolean value {other:?}"))),
        },
        Some(serde_json::Value::Number(number)) => Ok(Some(number.as_i64().unwrap_or(0) != 0)),
        Some(other) => Err(D::Error::custom(format!("unexpected boolean value {other}"))),
    }
}

/// `kdeconnect.telephony` — a call event.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Telephony {
    /// The event kind, one of [`TelephonyEvent`].
    #[serde(default)]
    pub event: String,
    /// `true` when a previously announced call has ended.
    ///
    /// Peers disagree about the type: most send a JSON boolean, some send the
    /// string `"true"`. Both spellings parse.
    #[serde(default, deserialize_with = "de_boolish", skip_serializing_if = "Option::is_none")]
    pub is_cancel: Option<bool>,
    /// The other party's number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phone_number: Option<String>,
    /// The other party's name, when the phone could resolve it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contact_name: Option<String>,
    /// Base64 PNG thumbnail of the contact photo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phone_thumbnail: Option<String>,
}

impl Telephony {
    /// A call event.
    pub fn new(event: TelephonyEvent) -> Self {
        Self { event: event.as_str().to_string(), ..Self::default() }
    }

    /// The decoded event kind.
    pub fn kind(&self) -> TelephonyEvent {
        TelephonyEvent::from_str_opt(&self.event)
    }

    /// Whether this packet withdraws a call notification.
    pub fn is_cancellation(&self) -> bool {
        self.is_cancel.unwrap_or(false)
    }

    /// The best display name for the caller.
    pub fn display_name(&self) -> String {
        self.contact_name.clone().or_else(|| self.phone_number.clone()).unwrap_or_default()
    }

    /// A stable notification id: `event|sender`, so a repeated event for the
    /// same caller reuses one notification instead of stacking a new one.
    pub fn notification_id(&self) -> String {
        format!("{}|{}", self.event, self.display_name())
    }
}

/// `kdeconnect.telephony.request` — ask the peer for its call state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelephonyRequest {
    /// Always `true`.
    #[serde(default = "yes")]
    pub request: bool,
}

impl Default for TelephonyRequest {
    fn default() -> Self {
        Self { request: true }
    }
}

/// `kdeconnect.telephony.request_mute` — ask the peer to mute its microphone.
///
/// Peers send this packet with an empty body, so `mute` is omitted when it is
/// `None` and the packet type alone carries the meaning.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelephonyRequestMute {
    /// `true` to mute, `false` to unmute, `None` to send an empty body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mute: Option<bool>,
}

fn yes() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sms_send_uses_the_version_1_members() {
        let request = SmsRequest::send("+15551234", "hello");
        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"phoneNumber": "+15551234", "messageBody": "hello", "sendSms": true})
        );
        assert!(request.is_send());
    }

    #[test]
    fn sms_send_v2_carries_addresses() {
        let request = SmsRequest::send_v2(vec![SmsAddress { address: "+15551234".into() }], "hi");
        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(json["version"], 2);
        assert_eq!(json["addresses"][0]["address"], "+15551234");
    }

    #[test]
    fn sms_message_keeps_snake_case_wire_names() {
        let message = SmsMessage {
            body: Some("hi".into()),
            thread_id: Some(7),
            sub_id: Some(1),
            ..SmsMessage::default()
        };
        let json = serde_json::to_value(&message).unwrap();
        assert_eq!(json["thread_id"], 7);
        assert_eq!(json["sub_id"], 1);
        assert_eq!(json["body"], "hi");
        assert!(json.get("threadId").is_none());
    }

    #[test]
    fn conversation_requests_match_the_wire() {
        assert_eq!(
            serde_json::to_value(SmsRequestConversation { thread_id: 12 }).unwrap(),
            serde_json::json!({"threadID": 12})
        );
        assert_eq!(
            serde_json::to_value(SmsRequestConversations::default()).unwrap(),
            serde_json::json!({})
        );
    }

    #[test]
    fn message_address_prefers_the_singular_form() {
        let message = SmsMessage {
            address: Some("+1".into()),
            addresses: Some(vec![SmsAddress { address: "+2".into() }]),
            ..SmsMessage::default()
        };
        assert_eq!(message.primary_address(), Some("+1"));

        let message = SmsMessage {
            addresses: Some(vec![SmsAddress { address: "+2".into() }]),
            ..SmsMessage::default()
        };
        assert_eq!(message.primary_address(), Some("+2"));
        assert_eq!(SmsMessage::default().primary_address(), None);
    }

    #[test]
    fn incoming_messages_default_to_received() {
        assert!(SmsMessage::default().is_incoming());
        assert!(!SmsMessage { message_type: Some(2), ..SmsMessage::default() }.is_incoming());
    }

    #[test]
    fn a_phone_message_parses_its_integer_event_flags() {
        // The shape a paired phone actually sends: `event` is a bitmask of
        // flags, `read` is the phone's 0/1 column, and only `addresses` names the
        // other party. Treating `event` as a string rejected every one of these
        // packets, which is why conversations never reached the desktop.
        let packet: SmsMessages = serde_json::from_str(
            r#"{"version":2,"messages":[{
                "addresses":[{"address":"+15550001"}],
                "body":"hello",
                "date":1700000000000,
                "type":2,
                "read":1,
                "thread_id":7,
                "_id":42,
                "sub_id":1,
                "event":3
            }]}"#,
        )
        .unwrap();

        let message = &packet.messages[0];
        assert_eq!(message.body.as_deref(), Some("hello"));
        assert_eq!(message.date, Some(1_700_000_000_000));
        assert_eq!(message.message_type, Some(2));
        assert_eq!(message.read, Some(true), "1 means read");
        assert_eq!(message.thread_id, Some(7));
        assert_eq!(message.sub_id, Some(1));
        assert_eq!(message.primary_address(), Some("+15550001"));

        let event = message.event.expect("the event flags survive");
        assert!(event.contains(SmsEvent::TEXT_MESSAGE));
        assert!(event.contains(SmsEvent::MULTI_TARGET));
    }

    #[test]
    fn quoted_numbers_and_named_events_still_parse() {
        // The packet's own examples quote `date` and `type`, and a client that
        // names the event rather than numbering it should not lose the message.
        let message: SmsMessage = serde_json::from_str(
            r#"{"body":"hi","date":"1700000000000","type":"1","read":0,"thread_id":"9","event":"text"}"#,
        )
        .unwrap();
        assert_eq!(message.date, Some(1_700_000_000_000));
        assert_eq!(message.message_type, Some(1));
        assert_eq!(message.read, Some(false));
        assert_eq!(message.thread_id, Some(9));
        assert_eq!(message.event.map(SmsEvent::bits), Some(SmsEvent::TEXT_MESSAGE.bits()));

        // An unknown flag is preserved, not rejected.
        let message: SmsMessage = serde_json::from_str(r#"{"body":"hi","event":9}"#).unwrap();
        assert_eq!(message.event.map(SmsEvent::bits), Some(9));
    }

    #[test]
    fn the_insert_address_token_is_not_a_reply_address() {
        // A phone writes this placeholder for its own number in a sent MMS.
        let message = SmsMessage {
            addresses: Some(vec![
                SmsAddress { address: INSERT_ADDRESS_TOKEN.into() },
                SmsAddress { address: "+15550001".into() },
            ]),
            ..SmsMessage::default()
        };
        assert_eq!(message.primary_address(), Some("+15550001"));

        let only_token = SmsMessage {
            addresses: Some(vec![SmsAddress { address: INSERT_ADDRESS_TOKEN.into() }]),
            ..SmsMessage::default()
        };
        assert_eq!(only_token.primary_address(), None);
    }

    #[test]
    fn contact_responses_accept_both_wire_shapes() {
        // The shape phones send: an array of uids plus flattened pairs.
        let phone = serde_json::from_str::<ContactsResponseUidsTimestamps>(
            r#"{"uids":["a","b"],"a":100,"b":200}"#,
        )
        .unwrap();
        assert_eq!(phone.uids, vec!["a", "b"]);
        assert_eq!(phone.timestamp("b"), Some(200));

        // The specification shape: `uids` is the mapping itself.
        let spec =
            serde_json::from_str::<ContactsResponseUidsTimestamps>(r#"{"uids":{"a":100,"b":200}}"#)
                .unwrap();
        assert_eq!(spec.uids, vec!["a", "b"]);
        assert_eq!(spec.timestamp("a"), Some(100));

        // We always write the phone shape, which every peer accepts.
        let json = serde_json::to_value(&spec).unwrap();
        assert_eq!(json, serde_json::json!({"uids": ["a", "b"], "a": 100, "b": 200}));
    }

    #[test]
    fn vcard_pairs_line_up() {
        let response = ContactsResponseVcards {
            uids: vec!["a".into(), "b".into()],
            vcards: vec!["vca".into()],
        };
        let pairs: Vec<_> = response.pairs().collect();
        assert_eq!(pairs, vec![("a", "vca")]);
    }

    #[test]
    fn telephony_events_and_notification_ids() {
        assert!(TelephonyEvent::Ringing.is_call_start());
        assert!(!TelephonyEvent::MissedCall.is_call_start());
        assert_eq!(TelephonyEvent::from_str_opt("nope"), TelephonyEvent::Unknown);

        let mut call = Telephony::new(TelephonyEvent::Ringing);
        call.phone_number = Some("+15551234".into());
        assert_eq!(call.notification_id(), "ringing|+15551234");
        call.contact_name = Some("Alice".into());
        assert_eq!(call.notification_id(), "ringing|Alice");
        assert!(!call.is_cancellation());

        call.is_cancel = Some(true);
        assert!(call.is_cancellation());
    }

    #[test]
    fn telephony_accepts_a_string_is_cancel() {
        // Some peers write the flag as a string instead of a JSON boolean.
        let call: Telephony = serde_json::from_str(
            r#"{"event":"talking","isCancel":"true","phoneNumber":"+15550001"}"#,
        )
        .unwrap();
        assert!(call.is_cancellation());

        let call: Telephony =
            serde_json::from_str(r#"{"event":"talking","isCancel":"false"}"#).unwrap();
        assert!(!call.is_cancellation());

        // The boolean spelling, and an absent flag, still parse.
        let call: Telephony =
            serde_json::from_str(r#"{"event":"ringing","isCancel":true}"#).unwrap();
        assert!(call.is_cancellation());
        assert!(!Telephony::new(TelephonyEvent::Ringing).is_cancellation());

        // Serialisation always writes a real boolean.
        let json = serde_json::to_value(&call).unwrap();
        assert_eq!(json["isCancel"], serde_json::json!(true));
    }

    #[test]
    fn mute_request_can_send_an_empty_body() {
        assert_eq!(
            serde_json::to_value(TelephonyRequestMute::default()).unwrap(),
            serde_json::json!({})
        );
        assert_eq!(
            serde_json::to_value(TelephonyRequestMute { mute: Some(false) }).unwrap(),
            serde_json::json!({"mute": false})
        );
        assert_eq!(
            serde_json::to_value(TelephonyRequest::default()).unwrap(),
            serde_json::json!({"request": true})
        );
    }
}
