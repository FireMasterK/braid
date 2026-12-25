//! SMS conversations, cached in SQLite.
//!
//! The phone is the source of truth; braid stores what it has received so the
//! messaging window and the contact chooser keep working while disconnected.
//! Outgoing messages are written to the cache immediately and reconciled when
//! the phone echoes the thread back with its real thread id.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use braid_desktop::{Message, PENDING_MESSAGE_PREFIX, normalise_address};
use braid_proto::{
    Packet, SmsAddress, SmsAttachmentFile, SmsAttachmentUpload, SmsMessage, SmsMessages,
    SmsRequest, SmsRequestAttachment, SmsRequestConversation, SmsRequestConversations,
};
use tokio::sync::Mutex;

use crate::manager::ManagerEvent;
use crate::plugin::{Plugin, PluginContext, PluginMetadata};
use crate::transfer::{PayloadRequest, receive_file, unique_path};

static METADATA: PluginMetadata = PluginMetadata {
    id: "sms",
    name: "Messages",
    description: "Read and send SMS from the desktop.",
    incoming: &["kdeconnect.sms.messages", "kdeconnect.sms.attachment_file"],
    outgoing: &[
        "kdeconnect.sms.request",
        "kdeconnect.sms.request_conversations",
        "kdeconnect.sms.request_conversation",
        "kdeconnect.sms.request_attachment",
    ],
    default_enabled: true,
};

/// How long an MMS attachment may take to arrive.
const ATTACHMENT_TIMEOUT: Duration = Duration::from_secs(300);

/// The largest file that may be inlined into an outgoing send request.
///
/// Attachments are base64 encoded inside the JSON packet rather than sent as a
/// payload, so the packet has to stay a sensible size on the wire. Phones
/// themselves refuse multi-megabyte MMS parts.
const MAX_INLINE_ATTACHMENT: u64 = 8 * 1024 * 1024;

/// The largest MMS attachment accepted from a peer.
///
/// MMS parts are small, but a phone may send a full-resolution photo or a short
/// video; 128 MiB leaves room for both without letting a lying peer fill the
/// disk.
const MAX_ATTACHMENT_SIZE: u64 = 128 * 1024 * 1024;

/// How far apart a sent message and the phone's echo of it may be.
///
/// The desktop writes the message with its own clock and the phone reports it
/// with the time the carrier accepted it, so the two are close but never equal.
const SENT_MATCH_WINDOW_MS: i64 = 15 * 60 * 1000;

/// The id braid caches a phone message under.
///
/// The protocol carries no message id, so it is derived from what identifies a
/// message on the phone: its thread, timestamp, direction and content. The same
/// message arriving again — in a thread digest, in a re-fetched conversation or
/// after a reconnect — therefore updates its cached row instead of adding a
/// second copy next to it.
fn wire_id(
    thread: &str,
    date: i64,
    sent: bool,
    address: &str,
    body: &str,
    attachments: &str,
) -> String {
    // FNV-1a: short, stable across releases, and only ever compared for
    // equality, so a cryptographic hash would be wasted work.
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in body.bytes().chain([0]).chain(attachments.bytes()) {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let direction = if sent { 2 } else { 1 };
    format!("{thread}:{date}:{direction}:{}:{hash:016x}", normalise_address(address))
}

/// SMS sync.
#[derive(Debug, Default, Clone)]
pub struct SmsPlugin {
    /// Attachments downloaded from the phone, keyed by the identifier the
    /// message carried.
    attachments: Arc<Mutex<HashMap<String, PathBuf>>>,
}

impl SmsPlugin {
    /// Send a message to a number.
    ///
    /// The message enters the cache immediately, under a `pending:` id, so the
    /// conversation shows it even while the phone is out of reach. The phone's
    /// echo later replaces that row rather than duplicating the text.
    pub async fn send(&self, ctx: &PluginContext, address: String, body: String) -> Result<()> {
        self.send_with_attachments(ctx, vec![address], body, Vec::new()).await
    }

    /// Send a message with files attached to one or more recipients.
    ///
    /// Attachments travel inside the packet, base64 encoded, rather than as
    /// payloads; that is what the protocol's send request carries and what
    /// phones expect for an outgoing MMS.
    pub async fn send_with_attachments(
        &self,
        ctx: &PluginContext,
        addresses: Vec<String>,
        body: String,
        attachments: Vec<SmsAttachmentUpload>,
    ) -> Result<()> {
        let request = if addresses.len() == 1 && attachments.is_empty() {
            SmsRequest::send(addresses[0].clone(), body.clone())
        } else {
            let mut request = SmsRequest::send_v2(
                addresses.iter().map(|address| SmsAddress { address: address.clone() }).collect(),
                body.clone(),
            );
            if !attachments.is_empty() {
                request.attachments = Some(attachments);
            }
            request
        };
        ctx.send("kdeconnect.sms.request", &request).await?;

        // The optimistic copy is what makes the bubble appear immediately; the
        // phone's echo later replaces it.
        let address = addresses.into_iter().next().unwrap_or_default();
        let date = braid_proto::now_ms();
        let thread_id = ctx.services.store.ensure_conversation(&address, &address).await?;
        let message = Message {
            id: format!("{PENDING_MESSAGE_PREFIX}{}", crate::random::uuid_v4()),
            thread_id,
            address,
            body,
            date,
            sent: true,
            read: true,
            attachments: String::new(),
        };
        let thread_id = ctx.services.store.insert_message(&message).await?;
        ctx.emit(ManagerEvent::Sms {
            device_id: ctx.device_id().await,
            message: Box::new(Message { thread_id, ..message }),
        })
        .await;
        Ok(())
    }

    /// Read files from disk into the inline attachment shape the protocol uses.
    ///
    /// The send request carries the bytes base64 encoded in the packet, so the
    /// file type is guessed from the name and no payload transfer is involved.
    pub async fn attachments_from_paths<P: AsRef<std::path::Path>>(
        paths: &[P],
    ) -> Result<Vec<SmsAttachmentUpload>> {
        use base64::Engine as _;

        let mut attachments = Vec::with_capacity(paths.len());
        for path in paths {
            let path = path.as_ref();
            let metadata = tokio::fs::metadata(path)
                .await
                .with_context(|| format!("reading {}", path.display()))?;
            if metadata.len() > MAX_INLINE_ATTACHMENT {
                bail!(
                    "{} is {} bytes, larger than the {MAX_INLINE_ATTACHMENT} byte inline limit",
                    path.display(),
                    metadata.len()
                );
            }
            let bytes = tokio::fs::read(path)
                .await
                .with_context(|| format!("reading {}", path.display()))?;
            let filename = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "attachment".to_owned());
            let mime_type =
                mime_guess::from_path(path).first_or_octet_stream().essence_str().to_owned();
            attachments.push(SmsAttachmentUpload {
                file_name: Some(filename),
                base64_encoded_file: Some(base64::engine::general_purpose::STANDARD.encode(bytes)),
                mime_type: Some(mime_type),
            });
        }
        Ok(attachments)
    }

    /// Ask the phone for one MMS part.
    pub async fn request_attachment(
        &self,
        ctx: &PluginContext,
        part_id: i64,
        unique_identifier: String,
    ) -> Result<()> {
        let request = SmsRequestAttachment {
            part_id: Some(part_id),
            unique_identifier: Some(unique_identifier),
        };
        ctx.send("kdeconnect.sms.request_attachment", &request).await
    }

    /// Where a downloaded attachment was written, if it has arrived.
    pub async fn attachment(&self, unique_identifier: &str) -> Option<PathBuf> {
        self.attachments.lock().await.get(unique_identifier).cloned()
    }

    /// Download the payload announced by `kdeconnect.sms.attachment_file`.
    async fn receive_attachment(&self, ctx: &PluginContext, packet: Packet) -> Result<()> {
        let size = packet.payload_size();
        let port = packet.payload_port();
        let hash = packet.payload_hash().map(str::to_owned);
        let body: SmsAttachmentFile =
            serde_json::from_value(serde_json::Value::Object(packet.body))?;
        let filename = body.filename.unwrap_or_else(|| "attachment".to_owned());
        let Some(size) = size else {
            tracing::debug!(%filename, "an SMS attachment announced no size");
            return Ok(());
        };
        let Some(port) = port else {
            tracing::debug!(%filename, "an SMS attachment announced no port");
            return Ok(());
        };
        if size > MAX_ATTACHMENT_SIZE {
            tracing::warn!(%filename, size, "an SMS attachment is too large to accept");
            return Ok(());
        }
        let peer = ctx.peer_address().await?;
        let Some(certificate) = ctx.services.certificate() else {
            tracing::debug!("no certificate for payload transfers; skipping the attachment");
            return Ok(());
        };
        tokio::fs::create_dir_all(&ctx.services.downloads).await?;
        let destination = unique_path(&ctx.services.downloads, &filename);

        let stats = receive_file(
            PayloadRequest {
                peer,
                port,
                certificate: certificate.as_ref(),
                size: Some(size),
                timeout: ATTACHMENT_TIMEOUT,
            },
            &destination,
            hash.as_deref(),
            None,
        )
        .await?;

        let unique_identifier = filename.clone();
        self.attachments.lock().await.insert(unique_identifier.clone(), destination.clone());
        ctx.emit(ManagerEvent::SmsAttachment {
            device_id: ctx.device_id().await,
            unique_identifier,
            filename,
            path: destination.to_string_lossy().into_owned(),
            size: stats.bytes,
        })
        .await;
        Ok(())
    }

    /// Ask for the latest message in every thread.
    pub async fn request_conversations(&self, ctx: &PluginContext) -> Result<()> {
        ctx.send("kdeconnect.sms.request_conversations", &SmsRequestConversations::default()).await
    }

    /// Ask for one thread.
    ///
    /// Only the phone's numeric thread ids exist on the phone; a `local:` id
    /// belongs to a conversation braid created before the phone echoed it, and
    /// there is nothing to fetch for one.
    pub async fn request_conversation(&self, ctx: &PluginContext, thread_id: &str) -> Result<()> {
        let Ok(thread_id) = thread_id.parse::<i64>() else {
            tracing::debug!(thread_id, "a locally created thread has nothing to fetch");
            return Ok(());
        };
        ctx.send("kdeconnect.sms.request_conversation", &SmsRequestConversation { thread_id }).await
    }

    /// Cache one message the phone reported.
    ///
    /// The returned message is the row the cache actually holds, which is not
    /// always the one on the wire: the thread id can be adopted from a
    /// conversation started on the desktop, and a sent message can merge into
    /// the optimistic copy already shown.
    async fn cache_message(&self, ctx: &PluginContext, message: &SmsMessage) -> Option<Message> {
        let address = message.primary_address().unwrap_or("unknown").to_string();
        let thread = message.thread_id.map(|id| id.to_string()).unwrap_or_else(|| address.clone());

        if let Err(error) = ctx.services.store.ensure_conversation(&thread, &address).await {
            tracing::warn!(%error, "caching a conversation failed");
            return None;
        }
        if thread != address {
            // Merge the placeholder conversation created when the user sent the
            // first message to this number.
            let _ = ctx.services.store.adopt_thread_id(&address, &thread).await;
        }

        let attachments = message
            .attachments
            .as_ref()
            .map(|attachments| {
                attachments
                    .iter()
                    .map(|attachment| {
                        attachment
                            .unique_identifier
                            .clone()
                            .or_else(|| attachment.mime_type.clone())
                            .unwrap_or_default()
                    })
                    .filter(|id| !id.is_empty())
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .unwrap_or_default();

        let body = message.body.clone().unwrap_or_default();
        let date = message.date.unwrap_or(0);
        let sent = !message.is_incoming();
        let id = wire_id(&thread, date, sent, &address, &body, &attachments);
        let cached = Message {
            id,
            thread_id: thread,
            address,
            body,
            date,
            sent,
            read: message.read.unwrap_or(false),
            attachments,
        };

        if cached.sent {
            match ctx.services.store.confirm_sent(&cached, SENT_MATCH_WINDOW_MS).await {
                Ok(Some(stored)) => return Some(stored),
                Ok(None) => {}
                Err(error) => tracing::warn!(%error, "confirming a sent message failed"),
            }
        }

        match ctx.services.store.insert_message(&cached).await {
            Ok(thread_id) => Some(Message { thread_id, ..cached }),
            Err(error) => {
                tracing::warn!(%error, "caching a message failed");
                None
            }
        }
    }
}

#[async_trait]
impl Plugin for SmsPlugin {
    fn metadata(&self) -> &'static PluginMetadata {
        &METADATA
    }

    async fn on_connected(&self, ctx: &PluginContext) -> Result<()> {
        self.request_conversations(ctx).await
    }

    async fn handle(&self, ctx: &PluginContext, packet: Packet) -> Result<()> {
        if packet.is("kdeconnect.sms.attachment_file") {
            return self.receive_attachment(ctx, packet).await;
        }

        let messages: SmsMessages = serde_json::from_value(serde_json::Value::Object(packet.body))?;
        let device_id = ctx.device_id().await;

        for message in &messages.messages {
            let Some(stored) = self.cache_message(ctx, message).await else {
                continue;
            };
            ctx.emit(ManagerEvent::Sms { device_id: device_id.clone(), message: Box::new(stored) })
                .await;
        }
        Ok(())
    }
}

/// Version 2 addresses, exposed for the CLI's send command.
pub fn addresses(numbers: &[String]) -> Vec<SmsAddress> {
    numbers.iter().map(|address| SmsAddress { address: address.clone() }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn received_messages_enter_the_cache_and_the_event_stream() {
        let (ctx, _device, _packets, events) = crate::plugin::testing::context("sms").await;
        let packet = Packet::parse(
            br#"{"id":1,"type":"kdeconnect.sms.messages","body":{
                "version":2,
                "conversation_id":7,
                "messages":[{
                  "body":"hello","address":"+15550001","date":1700000000000,
                  "type":1,"read":false,"thread_id":7,"event":"text"
                }]}}"#,
        )
        .unwrap();

        SmsPlugin::default().handle(&ctx, packet).await.unwrap();

        let conversations = ctx.services.store.conversations().await.unwrap();
        assert_eq!(conversations.len(), 1);
        assert_eq!(conversations[0].thread_id, "7");
        assert_eq!(conversations[0].last_message, "hello");

        match events.recv().await.unwrap() {
            ManagerEvent::Sms { message, .. } => {
                assert_eq!(message.thread_id, "7");
                assert_eq!(message.address, "+15550001");
                assert_eq!(message.body, "hello");
                assert!(!message.sent, "an inbox message is not ours");
                assert!(!message.id.is_empty(), "the event carries the cached id");
            }
            other => panic!("unexpected event {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_phone_packet_with_integer_event_flags_is_cached() {
        // The phone writes `event` as a bitmask (`1` text, `3` text with
        // several recipients) and `read` as its 0/1 column. A parser that
        // expects names rejects the packet, and no conversation ever appears.
        let (ctx, _device, _packets, events) =
            crate::plugin::testing::context("sms-event-flags").await;
        let packet = Packet::parse(
            br#"{"id":1,"type":"kdeconnect.sms.messages","body":{
                "version":2,
                "messages":[{
                  "addresses":[{"address":"+15550001"}],
                  "body":"dinner at eight?",
                  "date":1700000000000,
                  "type":1,
                  "read":0,
                  "thread_id":7,
                  "_id":42,
                  "sub_id":1,
                  "event":3
                }]}}"#,
        )
        .unwrap();

        SmsPlugin::default().handle(&ctx, packet).await.unwrap();

        let conversations = ctx.services.store.conversations().await.unwrap();
        assert_eq!(conversations.len(), 1);
        assert_eq!(conversations[0].thread_id, "7");
        assert_eq!(conversations[0].address, "+15550001");
        assert_eq!(conversations[0].last_message, "dinner at eight?");

        match events.recv().await.unwrap() {
            ManagerEvent::Sms { message, .. } => {
                assert_eq!(message.address, "+15550001");
                assert!(!message.sent);
                assert!(!message.read, "0 means unread");
            }
            other => panic!("unexpected event {other:?}"),
        }
    }

    #[tokio::test]
    async fn re_receiving_a_thread_does_not_duplicate_its_messages() {
        // The phone repeats the last message of every thread on each digest, so
        // a cache keyed by a fresh id would grow a copy per reconnect.
        let (ctx, _device, _packets, events) = crate::plugin::testing::context("sms-dedupe").await;
        let packet = Packet::parse(
            br#"{"id":1,"type":"kdeconnect.sms.messages","body":{
                "version":2,
                "messages":[{
                  "body":"hello","address":"+15550001","date":1700000000000,
                  "type":1,"read":false,"thread_id":7,"event":"text"
                }]}}"#,
        )
        .unwrap();

        for _ in 0..3 {
            SmsPlugin::default().handle(&ctx, packet.clone()).await.unwrap();
            let _ = events.recv().await.unwrap();
        }

        let messages = ctx.services.store.messages("7", Default::default()).await.unwrap();
        assert_eq!(messages.len(), 1, "the same message stays one row");
        assert_eq!(messages[0].body, "hello");
    }

    #[tokio::test]
    async fn reading_a_thread_survives_a_refetch() {
        let (ctx, _device, _packets, _events) = crate::plugin::testing::context("sms-read").await;
        let packet = Packet::parse(
            br#"{"id":1,"type":"kdeconnect.sms.messages","body":{
                "version":2,
                "messages":[{
                  "body":"hello","address":"+15550001","date":1700000000000,
                  "type":1,"read":false,"thread_id":7,"event":"text"
                }]}}"#,
        )
        .unwrap();
        SmsPlugin::default().handle(&ctx, packet.clone()).await.unwrap();
        ctx.services.store.mark_read("7").await.unwrap();

        SmsPlugin::default().handle(&ctx, packet).await.unwrap();

        let conversations = ctx.services.store.conversations().await.unwrap();
        assert_eq!(conversations[0].unread, 0, "the phone's stale copy must not undo a read");
    }

    #[tokio::test]
    async fn outgoing_messages_are_cached_and_sent() {
        let (ctx, _device, packets, _events) = crate::plugin::testing::context("sms-send").await;
        SmsPlugin::default().send(&ctx, "+15550001".into(), "on my way".into()).await.unwrap();

        let packet = packets.recv().await.unwrap();
        assert_eq!(packet.packet_type, "kdeconnect.sms.request");
        assert_eq!(packet.get_str("phoneNumber"), Some("+15550001"));
        assert_eq!(packet.get_str("messageBody"), Some("on my way"));

        let conversations = ctx.services.store.conversations().await.unwrap();
        assert_eq!(conversations.len(), 1);
        assert_eq!(conversations[0].last_message, "on my way");
    }

    #[tokio::test]
    async fn the_phone_echo_confirms_an_optimistic_message() {
        // The desktop shows a sent message immediately; the phone then reports
        // it with its own timestamp. Both must end up as one row, dated when the
        // carrier accepted it.
        let (ctx, _device, packets, events) = crate::plugin::testing::context("sms-confirm").await;
        SmsPlugin::default().send(&ctx, "+15550001".into(), "on my way".into()).await.unwrap();
        let _request = packets.recv().await.unwrap();
        let _optimistic = events.recv().await.unwrap();

        // The phone's timestamp is only seconds after the desktop wrote the
        // optimistic copy, so stamp the echo with the current time.
        let date = braid_proto::now_ms() + 2_000;
        let echo = Packet::with_body(
            "kdeconnect.sms.messages",
            serde_json::json!({
                "version": 2,
                "messages": [{
                    "body": "on my way",
                    "address": "+15550001",
                    "date": date,
                    "type": 2,
                    "read": false,
                    "thread_id": 7,
                    "event": "text"
                }]
            })
            .as_object()
            .unwrap()
            .clone(),
        );
        SmsPlugin::default().handle(&ctx, echo).await.unwrap();

        let messages = ctx.services.store.messages("7", Default::default()).await.unwrap();
        assert_eq!(messages.len(), 1, "one text, one bubble");
        assert!(messages[0].sent);
        assert_eq!(messages[0].date, date, "the phone's timestamp wins");
    }

    #[tokio::test]
    async fn an_echo_without_an_optimistic_copy_is_cached_once() {
        // The message may have been sent from the phone's own messaging app, so
        // there is nothing to confirm and it still must not duplicate.
        let (ctx, _device, _packets, _events) =
            crate::plugin::testing::context("sms-echo-only").await;
        let echo = Packet::parse(
            br#"{"id":2,"type":"kdeconnect.sms.messages","body":{
                "version":2,
                "messages":[{
                  "body":"from the phone","address":"+15550001","date":1700000000000,
                  "type":2,"read":true,"thread_id":7,"event":"text"
                }]}}"#,
        )
        .unwrap();

        SmsPlugin::default().handle(&ctx, echo.clone()).await.unwrap();
        SmsPlugin::default().handle(&ctx, echo).await.unwrap();

        let messages = ctx.services.store.messages("7", Default::default()).await.unwrap();
        assert_eq!(messages.len(), 1);
        assert!(messages[0].sent);
    }

    #[tokio::test]
    async fn thread_requests_carry_the_thread_id() {
        let (ctx, _device, packets, _events) = crate::plugin::testing::context("sms-thread").await;
        SmsPlugin::default().request_conversation(&ctx, "42").await.unwrap();
        let packet = packets.recv().await.unwrap();
        assert_eq!(packet.packet_type, "kdeconnect.sms.request_conversation");
        assert_eq!(packet.get_i64("threadID"), Some(42));
    }

    #[tokio::test]
    async fn a_locally_named_thread_is_not_requested() {
        // A conversation braid created from an outgoing message has no phone
        // thread id yet, and there is nothing on the phone to fetch for one.
        let (ctx, _device, packets, _events) =
            crate::plugin::testing::context("sms-local-thread").await;
        SmsPlugin::default().request_conversation(&ctx, "local:+15550001").await.unwrap();
        assert!(packets.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_reply_lands_in_the_conversation_started_from_the_desktop() {
        // The first message was sent before the phone ever named the thread, so
        // its reply has to adopt the placeholder instead of creating a second
        // conversation with the same number.
        let (ctx, _device, packets, events) = crate::plugin::testing::context("sms-adopt").await;
        SmsPlugin::default().send(&ctx, "+15550001".into(), "on my way".into()).await.unwrap();
        let _sent = packets.recv().await.unwrap();
        let _optimistic = events.recv().await.unwrap();

        let packet = Packet::parse(
            br#"{"id":2,"type":"kdeconnect.sms.messages","body":{
                "version":2,
                "conversation_id":7,
                "messages":[{
                  "body":"see you","address":"+15550001","date":1700000001000,
                  "type":1,"read":false,"thread_id":7,"event":"text"
                }]}}"#,
        )
        .unwrap();
        SmsPlugin::default().handle(&ctx, packet).await.unwrap();

        let conversations = ctx.services.store.conversations().await.unwrap();
        assert_eq!(conversations.len(), 1, "one number is one conversation");
        assert_eq!(conversations[0].thread_id, "7", "the phone's id wins");

        match events.recv().await.unwrap() {
            ManagerEvent::Sms { message, .. } => {
                assert_eq!(message.thread_id, "7");
                assert_eq!(message.body, "see you");
            }
            other => panic!("unexpected event {other:?}"),
        }
    }

    #[tokio::test]
    async fn attachment_requests_carry_the_part_and_identifier() {
        let (ctx, _device, packets, _events) =
            crate::plugin::testing::context("sms-attachment-request").await;
        SmsPlugin::default().request_attachment(&ctx, 12, "part-12".into()).await.unwrap();

        let packet = packets.recv().await.unwrap();
        assert_eq!(packet.packet_type, "kdeconnect.sms.request_attachment");
        assert_eq!(packet.get_i64("part_id"), Some(12));
        assert_eq!(packet.get_str("unique_identifier"), Some("part-12"));
    }

    #[tokio::test]
    async fn sending_with_attachments_uses_a_version_2_request() {
        let (ctx, _device, packets, _events) =
            crate::plugin::testing::context("sms-send-attachments").await;
        let attachment = SmsAttachmentUpload {
            file_name: Some("photo.jpg".into()),
            base64_encoded_file: Some("aGVsbG8=".into()),
            mime_type: Some("image/jpeg".into()),
        };
        SmsPlugin::default()
            .send_with_attachments(&ctx, vec!["+15550001".into()], String::new(), vec![attachment])
            .await
            .unwrap();

        let packet = packets.recv().await.unwrap();
        assert_eq!(packet.packet_type, "kdeconnect.sms.request");
        assert_eq!(packet.get_i64("version"), Some(2));
        let attachments = packet.get("attachments").unwrap().as_array().unwrap();
        assert_eq!(attachments.len(), 1);
        assert_eq!(attachments[0].get("fileName"), Some(&serde_json::json!("photo.jpg")));
        assert_eq!(attachments[0].get("mimeType"), Some(&serde_json::json!("image/jpeg")));
        assert_eq!(attachments[0].get("base64EncodedFile"), Some(&serde_json::json!("aGVsbG8=")));
    }

    #[tokio::test]
    async fn a_file_is_read_and_base64_encoded_for_sending() {
        let directory =
            std::env::temp_dir().join(format!("braid-sms-attachment-{}", crate::random::uuid_v4()));
        tokio::fs::create_dir_all(&directory).await.unwrap();
        let path = directory.join("note.txt");
        tokio::fs::write(&path, b"hello").await.unwrap();

        let attachments = SmsPlugin::attachments_from_paths(&[path]).await.unwrap();
        assert_eq!(attachments.len(), 1);
        assert_eq!(attachments[0].file_name.as_deref(), Some("note.txt"));
        assert_eq!(attachments[0].mime_type.as_deref(), Some("text/plain"));
        assert_eq!(attachments[0].base64_encoded_file.as_deref(), Some("aGVsbG8="));

        tokio::fs::remove_dir_all(&directory).await.ok();
    }

    #[tokio::test]
    async fn an_attachment_without_a_payload_is_ignored() {
        let (ctx, _device, packets, _events) =
            crate::plugin::testing::context("sms-attachment-nopayload").await;
        let packet = Packet::with_body(
            "kdeconnect.sms.attachment_file",
            serde_json::json!({ "filename": "photo.jpg" }).as_object().unwrap().clone(),
        );
        SmsPlugin::default().handle(&ctx, packet).await.unwrap();
        assert!(packets.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_message_without_a_thread_uses_its_address() {
        let (ctx, _device, _packets, events) =
            crate::plugin::testing::context("sms-no-thread").await;
        let packet = Packet::parse(
            br#"{"id":1,"type":"kdeconnect.sms.messages","body":{
                "version":1,
                "messages":[{"body":"hi","address":"+15550001","date":1,"type":1}]}}"#,
        )
        .unwrap();

        SmsPlugin::default().handle(&ctx, packet).await.unwrap();

        match events.recv().await.unwrap() {
            ManagerEvent::Sms { message, .. } => assert_eq!(message.thread_id, "+15550001"),
            other => panic!("unexpected event {other:?}"),
        }
    }
}
