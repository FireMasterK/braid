//! Local storage for mirrored contacts and SMS conversations.
//!
//! The phone is the source of truth; this database is a cache so the app and
//! the CLI can browse contacts and threads without a round trip. Schema changes
//! are applied idempotently on open, and stored phone numbers are normalised so
//! `+1 555 0100`, `+15550100` and `15550100` all resolve to the same thread.
//!
//! Storage is a pure-Rust SQLite-format engine: it reads and writes ordinary
//! SQLite files with the same dialect, but needs no C toolchain and speaks
//! async natively.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

use anyhow::{Context, Result};
use tokio::sync::Mutex;
use turso::{Builder, Connection, Database, IntoParams, Row, params};

/// A contact mirrored from the phone.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Contact {
    /// The uid the phone assigns.
    pub uid: String,
    /// Display name.
    pub name: String,
    /// Every phone number the contact has.
    pub addresses: Vec<String>,
    /// The raw vCard, kept so the app can show details we do not index.
    pub vcard: String,
}

/// Prefix of an outgoing message that only exists locally.
///
/// The message is shown as soon as the user sends it; the phone later reports
/// the same message with its own timestamp, and [`Store::confirm_sent`] moves
/// this row onto that identity so the text is not shown twice.
pub const PENDING_MESSAGE_PREFIX: &str = "pending:";

/// One message in a conversation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Message {
    /// Stable identifier.
    pub id: String,
    /// Owning conversation.
    pub thread_id: String,
    /// Sender or recipient.
    pub address: String,
    /// Message text.
    pub body: String,
    /// Unix milliseconds.
    pub date: i64,
    /// Whether braid sent it.
    pub sent: bool,
    /// Whether the peer reported it read.
    pub read: bool,
    /// MMS attachment identifiers, comma separated.
    pub attachments: String,
}

/// A conversation summary, as shown in the messaging window's thread list.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Conversation {
    /// Conversation identifier, matching the phone's thread id when known.
    pub thread_id: String,
    /// The other party's number.
    pub address: String,
    /// Contact name, when the number is known.
    pub name: Option<String>,
    /// Text of the most recent message.
    pub last_message: String,
    /// Unix milliseconds of the most recent message.
    pub last_date: i64,
    /// Unread messages, sender side only.
    pub unread: u32,
}

/// A range of messages, matching `kdeconnect.sms.messages` request fields.
#[derive(Debug, Clone, Copy, Default)]
pub struct MessageRange {
    /// Only messages at or after this timestamp.
    pub range_start: i64,
    /// Only messages at or before this timestamp.
    pub range_end: i64,
    /// Maximum number of messages.
    pub limit: u32,
}

/// SQLite-format contacts and SMS cache.
pub struct Store {
    /// Kept alive for the connection's sake: it owns the pager and the
    /// connection pool, so dropping it would invalidate `connection` below.
    _database: Database,
    /// One statement at a time, in arrival order: the cache is small and
    /// contention comes from a handful of plugins, not from throughput.
    connection: Mutex<Connection>,
}

impl fmt::Debug for Store {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Store").finish_non_exhaustive()
    }
}

impl Store {
    /// Open or create the database file.
    pub async fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await.ok();
        }
        let path = path.to_str().context("the database path is not valid UTF-8")?;
        let database =
            Builder::new_local(path).build().await.with_context(|| format!("opening {path}"))?;
        Self::from_database(database).await
    }

    /// An in-memory store, used by tests and by `--ephemeral` runs.
    pub async fn in_memory() -> Result<Self> {
        let database = Builder::new_local(":memory:")
            .build()
            .await
            .context("opening an in-memory database")?;
        Self::from_database(database).await
    }

    async fn from_database(database: Database) -> Result<Self> {
        let connection = database.connect().context("claiming a connection")?;
        // WAL lets a reader run beside the writer; the file it leaves behind is
        // ordinary SQLite, so `sqlite3` can inspect a braid cache directly.
        connection.pragma_update("journal_mode", "WAL").await.ok();
        connection.pragma_update("foreign_keys", "ON").await.context("enabling foreign keys")?;
        connection.execute_batch(SCHEMA).await.context("applying the braid schema")?;
        Ok(Self { _database: database, connection: Mutex::new(connection) })
    }

    /// Run a query that returns at most one row and read it, if there is one.
    async fn query_one<T>(
        &self,
        sql: &str,
        params: impl IntoParams,
        read: impl FnOnce(&Row) -> Result<T>,
    ) -> Result<Option<T>> {
        let connection = self.connection.lock().await;
        let mut rows = connection.query(sql, params).await?;
        match rows.next().await? {
            Some(row) => Ok(Some(read(&row)?)),
            None => Ok(None),
        }
    }

    /// Replace the contact cache with a freshly mirrored set.
    ///
    /// The phone sends the whole address book at once, so a full replacement
    /// keeps deletions in sync.
    pub async fn replace_contacts(&self, contacts: &[Contact]) -> Result<()> {
        let connection = self.connection.lock().await;
        let transaction = connection.unchecked_transaction().await?;
        transaction.execute("DELETE FROM contact_addresses", ()).await?;
        transaction.execute("DELETE FROM contacts", ()).await?;
        for contact in contacts {
            transaction
                .execute(
                    "INSERT INTO contacts (uid, name, vcard) VALUES (?1, ?2, ?3)
                     ON CONFLICT(uid) DO UPDATE SET name = excluded.name, vcard = excluded.vcard",
                    params![contact.uid.as_str(), contact.name.as_str(), contact.vcard.as_str()],
                )
                .await?;
            for address in &contact.addresses {
                transaction
                    .execute(
                        "INSERT OR IGNORE INTO contact_addresses (uid, address) VALUES (?1, ?2)",
                        params![contact.uid.as_str(), normalise_address(address)],
                    )
                    .await?;
            }
        }
        transaction.commit().await?;
        Ok(())
    }

    /// Every cached contact, ordered by name.
    pub async fn contacts(&self) -> Result<Vec<Contact>> {
        let connection = self.connection.lock().await;
        let mut rows = connection
            .query("SELECT uid, name, vcard FROM contacts ORDER BY name COLLATE NOCASE", ())
            .await?;
        let mut contacts = Vec::new();
        while let Some(row) = rows.next().await? {
            contacts.push(Contact {
                uid: row.get(0)?,
                name: row.get(1)?,
                vcard: row.get(2)?,
                addresses: Vec::new(),
            });
        }
        drop(rows);

        for contact in &mut contacts {
            let mut rows = connection
                .query(
                    "SELECT address FROM contact_addresses WHERE uid = ?1 ORDER BY address",
                    params![contact.uid.as_str()],
                )
                .await?;
            while let Some(row) = rows.next().await? {
                contact.addresses.push(row.get(0)?);
            }
        }
        Ok(contacts)
    }

    /// Resolve a phone number to a contact name.
    pub async fn contact_name(&self, address: &str) -> Result<Option<String>> {
        self.query_one(
            "SELECT contacts.name FROM contact_addresses
             JOIN contacts ON contacts.uid = contact_addresses.uid
             WHERE contact_addresses.address = ?1",
            params![normalise_address(address)],
            |row| Ok(row.get(0)?),
        )
        .await
    }

    /// Store an incoming message, creating its conversation if needed.
    ///
    /// Returns the thread id it landed in.
    ///
    /// A message whose id is already cached is updated rather than duplicated,
    /// and its read flag never regresses: opening a conversation on the desktop
    /// must not be undone by the phone resending an older copy of the thread.
    pub async fn insert_message(&self, message: &Message) -> Result<String> {
        let address = normalise_address(&message.address);
        let thread_id = self.ensure_conversation(&message.thread_id, &address).await?;

        let connection = self.connection.lock().await;
        connection
            .execute(
                "INSERT INTO messages (id, thread_id, address, body, date, sent, read, attachments)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(id) DO UPDATE SET
                     body = excluded.body,
                     date = excluded.date,
                     read = CASE WHEN messages.read > excluded.read
                                 THEN messages.read ELSE excluded.read END,
                     attachments = excluded.attachments",
                params![
                    message.id.as_str(),
                    thread_id.as_str(),
                    address.as_str(),
                    message.body.as_str(),
                    message.date,
                    i64::from(message.sent),
                    i64::from(message.read),
                    message.attachments.as_str()
                ],
            )
            .await?;
        Ok(thread_id)
    }

    /// Move an optimistic outgoing message onto the phone's identity.
    ///
    /// A message sent from the desktop is written to the cache immediately, but
    /// the phone only reveals its own timestamp and body when it reports the
    /// thread back. Without this step that echo would appear as a second copy
    /// of the same text. The newest still-pending message with the same address
    /// and body inside `window_ms` is adopted instead, and `None` means there
    /// was nothing to adopt.
    pub async fn confirm_sent(&self, message: &Message, window_ms: i64) -> Result<Option<Message>> {
        let address = normalise_address(&message.address);
        let pending: Option<(String, String)> = self
            .query_one(
                "SELECT id, thread_id FROM messages
                 WHERE address = ?1 AND body = ?2 AND sent = 1
                   AND SUBSTR(id, 1, 8) = 'pending:'
                   AND date BETWEEN ?3 AND ?4
                 ORDER BY date DESC LIMIT 1",
                params![
                    address.as_str(),
                    message.body.as_str(),
                    message.date - window_ms,
                    message.date + window_ms
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .await?;
        let Some((pending_id, thread_id)) = pending else {
            return Ok(None);
        };

        let connection = self.connection.lock().await;
        // A thread fetched twice leaves the already-confirmed row behind; the
        // pending one replaces it so there is still exactly one message.
        connection
            .execute("DELETE FROM messages WHERE id = ?1", params![message.id.as_str()])
            .await?;
        connection
            .execute(
                "UPDATE messages
                 SET id = ?1, date = ?2, read = ?3, attachments = ?4
                 WHERE id = ?5",
                params![
                    message.id.as_str(),
                    message.date,
                    i64::from(message.read),
                    message.attachments.as_str(),
                    pending_id.as_str()
                ],
            )
            .await?;

        Ok(Some(Message { thread_id, ..message.clone() }))
    }

    /// Find or create the conversation for `address`.
    ///
    /// The phone's numeric thread id wins when we have one, so later requests
    /// addressed by `thread_id` keep working.
    pub async fn ensure_conversation(&self, thread_id: &str, address: &str) -> Result<String> {
        let address = normalise_address(address);
        if !thread_id.is_empty() {
            let existing = self
                .query_one(
                    "SELECT thread_id FROM conversations WHERE thread_id = ?1",
                    params![thread_id],
                    |row| Ok(row.get(0)?),
                )
                .await?;
            if let Some(existing) = existing {
                return Ok(existing);
            }
        }

        let existing = self
            .query_one(
                "SELECT thread_id FROM conversations WHERE address = ?1",
                params![address.as_str()],
                |row| Ok(row.get(0)?),
            )
            .await?;
        if let Some(existing) = existing {
            return Ok(existing);
        }

        let generated =
            if thread_id.is_empty() { format!("local:{address}") } else { thread_id.to_owned() };
        let connection = self.connection.lock().await;
        connection
            .execute(
                "INSERT INTO conversations (thread_id, address) VALUES (?1, ?2)",
                params![generated.as_str(), address.as_str()],
            )
            .await?;
        Ok(generated)
    }

    /// Conversations with their most recent message, newest first.
    pub async fn conversations(&self) -> Result<Vec<Conversation>> {
        let connection = self.connection.lock().await;
        let mut rows = connection
            .query(
                "SELECT c.thread_id, c.address, ct.name,
                        COALESCE(m.body, ''), COALESCE(m.date, 0),
                        (SELECT COUNT(*) FROM messages um
                          WHERE um.thread_id = c.thread_id AND um.sent = 0 AND um.read = 0)
                 FROM conversations c
                 LEFT JOIN contacts ct ON ct.name = (
                     SELECT contacts.name FROM contact_addresses
                     JOIN contacts ON contacts.uid = contact_addresses.uid
                     WHERE contact_addresses.address = c.address LIMIT 1)
                 LEFT JOIN messages m ON m.id = (
                     SELECT id FROM messages WHERE thread_id = c.thread_id
                     ORDER BY date DESC, id DESC LIMIT 1)
                 ORDER BY COALESCE(m.date, 0) DESC, c.thread_id",
                (),
            )
            .await?;

        let mut conversations = Vec::new();
        while let Some(row) = rows.next().await? {
            conversations.push(Conversation {
                thread_id: row.get(0)?,
                address: row.get(1)?,
                name: row.get(2)?,
                last_message: row.get(3)?,
                last_date: row.get(4)?,
                unread: u32::try_from(row.get::<i64>(5)?).unwrap_or_default(),
            });
        }
        Ok(conversations)
    }

    /// Messages in a conversation, oldest first.
    pub async fn messages(&self, thread_id: &str, range: MessageRange) -> Result<Vec<Message>> {
        let limit = if range.limit == 0 { 100 } else { range.limit };
        let connection = self.connection.lock().await;
        let mut rows = connection
            .query(
                "SELECT id, thread_id, address, body, date, sent, read, attachments
                 FROM messages
                 WHERE thread_id = ?1 AND date >= ?2 AND date <= ?3
                 ORDER BY date, id
                 LIMIT ?4",
                params![
                    thread_id,
                    range.range_start,
                    if range.range_end == 0 { i64::MAX } else { range.range_end },
                    i64::from(limit)
                ],
            )
            .await?;

        let mut messages = Vec::new();
        while let Some(row) = rows.next().await? {
            messages.push(Message {
                id: row.get(0)?,
                thread_id: row.get(1)?,
                address: row.get(2)?,
                body: row.get(3)?,
                date: row.get(4)?,
                sent: row.get::<i64>(5)? != 0,
                read: row.get::<i64>(6)? != 0,
                attachments: row.get(7)?,
            });
        }
        Ok(messages)
    }

    /// The newest messages in a conversation, oldest first.
    ///
    /// [`Self::messages`] applies its limit to the oldest end, which is right
    /// for a range query that walks forward in time. A conversation view wants
    /// the other end: the messages the user last exchanged, however long the
    /// thread has grown.
    pub async fn recent_messages(&self, thread_id: &str, limit: u32) -> Result<Vec<Message>> {
        let limit = if limit == 0 { 100 } else { limit };
        let connection = self.connection.lock().await;
        let mut rows = connection
            .query(
                "SELECT id, thread_id, address, body, date, sent, read, attachments
                 FROM messages
                 WHERE thread_id = ?1
                 ORDER BY date DESC, id DESC
                 LIMIT ?2",
                params![thread_id, i64::from(limit)],
            )
            .await?;

        let mut messages = Vec::new();
        while let Some(row) = rows.next().await? {
            messages.push(message_from_row(&row)?);
        }
        messages.reverse();
        Ok(messages)
    }

    /// Mark every received message in a conversation as read.
    pub async fn mark_read(&self, thread_id: &str) -> Result<()> {
        let connection = self.connection.lock().await;
        connection
            .execute(
                "UPDATE messages SET read = 1 WHERE thread_id = ?1 AND sent = 0",
                params![thread_id],
            )
            .await?;
        Ok(())
    }

    /// Rename a conversation, used when the phone reports a new thread id.
    ///
    /// The messages follow because `messages.thread_id` declares
    /// `ON UPDATE CASCADE`.
    pub async fn adopt_thread_id(&self, address: &str, thread_id: &str) -> Result<()> {
        if thread_id.is_empty() {
            return Ok(());
        }
        let address = normalise_address(address);
        let connection = self.connection.lock().await;
        connection
            .execute(
                "UPDATE conversations SET thread_id = ?1 WHERE address = ?2",
                params![thread_id, address.as_str()],
            )
            .await?;
        Ok(())
    }
}

/// Apply a vCard set as the contact cache.
///
/// `vcards` are base64 encoded on the wire; callers decode before calling.
pub fn contacts_from_vcards(pairs: &[(String, String)]) -> Vec<Contact> {
    pairs
        .iter()
        .map(|(uid, vcard)| {
            let mut contact = parse_vcard(vcard);
            contact.uid.clone_from(uid);
            if contact.name.is_empty() {
                contact.name.clone_from(uid);
            }
            contact.vcard.clone_from(vcard);
            contact
        })
        .collect()
}

/// Extract the display name and phone numbers from one vCard.
///
/// Only the parts braid shows in a thread list are parsed; the raw text is kept
/// alongside so nothing is lost.
pub fn parse_vcard(vcard: &str) -> Contact {
    let mut contact = Contact { vcard: vcard.to_owned(), ..Contact::default() };

    for line in unfold_lines(vcard) {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.split(';').next().unwrap_or(name).to_uppercase();
        match name.as_str() {
            "FN" => contact.name = unescape_value(value),
            "N" if contact.name.is_empty() => {
                // `N:Family;Given;Additional;Prefix;Suffix`
                let parts: Vec<&str> = value.split(';').collect();
                let given = parts.get(1).copied().unwrap_or_default().trim();
                let family = parts.first().copied().unwrap_or_default().trim();
                let full = format!("{given} {family}").trim().to_owned();
                if !full.is_empty() {
                    contact.name = unescape_value(&full);
                }
            }
            "TEL" => {
                let number = unescape_value(value);
                if !number.is_empty() && !contact.addresses.contains(&number) {
                    contact.addresses.push(number);
                }
            }
            _ => {}
        }
    }

    contact
}

/// Join continuation lines, per RFC 6350 folding rules.
fn unfold_lines(vcard: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for raw in vcard.split("\r\n").flat_map(|line| line.split('\n')) {
        if let Some(rest) = raw.strip_prefix(' ').or_else(|| raw.strip_prefix('\t'))
            && let Some(last) = lines.last_mut()
        {
            last.push_str(rest);
            continue;
        }
        lines.push(raw.to_owned());
    }
    lines.retain(|line| !line.trim().is_empty());
    lines
}

fn unescape_value(value: &str) -> String {
    value.trim().replace("\\n", "\n").replace("\\,", ",").replace("\\;", ";").replace("\\\\", "\\")
}

/// Read one message out of a row selected with the message columns.
fn message_from_row(row: &Row) -> turso::Result<Message> {
    Ok(Message {
        id: row.get(0)?,
        thread_id: row.get(1)?,
        address: row.get(2)?,
        body: row.get(3)?,
        date: row.get(4)?,
        sent: row.get::<i64>(5)? != 0,
        read: row.get::<i64>(6)? != 0,
        attachments: row.get(7)?,
    })
}

/// Normalise a phone number so the same party always maps to one conversation.
///
/// Keeps a leading `+` (which carries the country code) and strips every other
/// separator, so `+1 (555) 010-0` and `+15550100` match.
pub fn normalise_address(address: &str) -> String {
    let trimmed = address.trim();
    let (prefix, rest) = match trimmed.strip_prefix('+') {
        Some(rest) => ("+", rest),
        None => ("", trimmed),
    };
    let digits: String = rest.chars().filter(char::is_ascii_digit).collect();
    if digits.is_empty() { trimmed.to_owned() } else { format!("{prefix}{digits}") }
}

/// Group contacts by name, used by the app's contact chooser.
pub fn index_by_name(contacts: &[Contact]) -> BTreeMap<String, Vec<String>> {
    let mut index: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for contact in contacts {
        index
            .entry(contact.name.clone())
            .or_default()
            .extend(contact.addresses.iter().map(|address| normalise_address(address)));
    }
    index
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS contacts (
    uid   TEXT PRIMARY KEY,
    name  TEXT NOT NULL,
    vcard TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS contact_addresses (
    uid     TEXT NOT NULL REFERENCES contacts(uid) ON DELETE CASCADE,
    address TEXT NOT NULL,
    PRIMARY KEY (uid, address)
);
CREATE INDEX IF NOT EXISTS contact_addresses_by_address ON contact_addresses(address);

CREATE TABLE IF NOT EXISTS conversations (
    thread_id TEXT PRIMARY KEY,
    address   TEXT NOT NULL UNIQUE
);

CREATE TABLE IF NOT EXISTS messages (
    id          TEXT PRIMARY KEY,
    -- `ON UPDATE CASCADE` is what lets `adopt_thread_id` rename a conversation
    -- once the phone reveals its own thread id, without orphaning messages.
    thread_id   TEXT NOT NULL REFERENCES conversations(thread_id) ON UPDATE CASCADE ON DELETE CASCADE,
    address     TEXT NOT NULL,
    body        TEXT NOT NULL,
    date        INTEGER NOT NULL,
    sent        INTEGER NOT NULL,
    read        INTEGER NOT NULL,
    attachments TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS messages_by_thread ON messages(thread_id, date);
"#;

#[cfg(test)]
mod tests {
    use super::*;

    const VCARD: &str = "BEGIN:VCARD\r\nVERSION:2.1\r\nFN:Ada Lovelace\r\nTEL;TYPE=CELL:+1 555 0100\r\nTEL;TYPE=HOME:+1 555 0101\r\nEND:VCARD\r\n";

    fn message(id: &str, thread: &str, address: &str, date: i64, sent: bool) -> Message {
        Message {
            id: id.into(),
            thread_id: thread.into(),
            address: address.into(),
            body: format!("body {id}"),
            date,
            sent,
            read: false,
            attachments: String::new(),
        }
    }

    #[test]
    fn parses_a_vcard() {
        let contact = parse_vcard(VCARD);
        assert_eq!(contact.name, "Ada Lovelace");
        assert_eq!(contact.addresses, vec!["+1 555 0100", "+1 555 0101"]);
    }

    #[test]
    fn falls_back_to_structured_name() {
        let contact = parse_vcard("BEGIN:VCARD\nN:Lovelace;Ada;;;\nTEL:5550100\nEND:VCARD\n");
        assert_eq!(contact.name, "Ada Lovelace");
        assert_eq!(contact.addresses, vec!["5550100"]);
    }

    #[test]
    fn unfolds_folded_lines() {
        // Folding splits a long line after a space, which is kept; the CRLF and
        // the leading space of the continuation are removed (RFC 6350 §3.2).
        let contact = parse_vcard("BEGIN:VCARD\nFN:Ada \n Lovelace\nEND:VCARD\n");
        assert_eq!(contact.name, "Ada Lovelace");
        let contact = parse_vcard("BEGIN:VCARD\nFN:Ada\n Lovelace\nEND:VCARD\n");
        assert_eq!(contact.name, "AdaLovelace");
    }

    #[test]
    fn vcards_without_a_name_use_the_uid() {
        let contacts = contacts_from_vcards(&[(
            "uid-1".into(),
            "BEGIN:VCARD\nTEL:5550100\nEND:VCARD\n".into(),
        )]);
        assert_eq!(contacts[0].name, "uid-1");
        assert_eq!(contacts[0].uid, "uid-1");
    }

    #[test]
    fn normalises_addresses() {
        assert_eq!(normalise_address("+1 (555) 010-0"), "+15550100");
        assert_eq!(normalise_address(" 5550100 "), "5550100");
        assert_eq!(normalise_address("+1 555 0100"), "+15550100");
        assert_eq!(normalise_address("support"), "support");
    }

    #[tokio::test]
    async fn contact_cache_can_be_replaced_and_queried() {
        let store = Store::in_memory().await.unwrap();
        store
            .replace_contacts(&contacts_from_vcards(&[("uid-1".into(), VCARD.into())]))
            .await
            .unwrap();
        assert_eq!(store.contacts().await.unwrap().len(), 1);
        assert_eq!(store.contact_name("+15550100").await.unwrap().as_deref(), Some("Ada Lovelace"));
        assert_eq!(store.contact_name("+1999").await.unwrap(), None);

        // A second set with no contacts clears the cache, matching the phone.
        store.replace_contacts(&[]).await.unwrap();
        assert!(store.contacts().await.unwrap().is_empty());
        assert_eq!(store.contact_name("+15550100").await.unwrap(), None);
    }

    #[tokio::test]
    async fn conversations_track_the_latest_message_and_unread_count() {
        let store = Store::in_memory().await.unwrap();
        store.insert_message(&message("m1", "7", "+15550100", 1_000, false)).await.unwrap();
        store.insert_message(&message("m2", "7", "+15550100", 2_000, true)).await.unwrap();
        store.insert_message(&message("m3", "7", "+15550100", 3_000, false)).await.unwrap();

        let conversations = store.conversations().await.unwrap();
        assert_eq!(conversations.len(), 1);
        assert_eq!(conversations[0].thread_id, "7");
        assert_eq!(conversations[0].last_message, "body m3");
        assert_eq!(conversations[0].last_date, 3_000);
        assert_eq!(conversations[0].unread, 2);

        store.mark_read("7").await.unwrap();
        assert_eq!(store.conversations().await.unwrap()[0].unread, 0);
    }

    #[tokio::test]
    async fn messages_respect_the_requested_range_and_limit() {
        let store = Store::in_memory().await.unwrap();
        for (id, date) in [("m1", 1_000), ("m2", 2_000), ("m3", 3_000)] {
            store.insert_message(&message(id, "7", "+15550100", date, false)).await.unwrap();
        }

        let all = store.messages("7", MessageRange::default()).await.unwrap();
        assert_eq!(all.len(), 3);

        let ranged = store
            .messages("7", MessageRange { range_start: 2_000, range_end: 3_000, limit: 1 })
            .await
            .unwrap();
        assert_eq!(ranged.len(), 1);
        assert_eq!(ranged[0].id, "m2");
    }

    #[tokio::test]
    async fn recent_messages_take_the_newest_end_of_a_thread() {
        let store = Store::in_memory().await.unwrap();
        for (id, date) in [("m1", 1_000), ("m2", 2_000), ("m3", 3_000)] {
            store.insert_message(&message(id, "7", "+15550100", date, false)).await.unwrap();
        }

        let recent = store.recent_messages("7", 2).await.unwrap();
        assert_eq!(
            recent.iter().map(|message| message.id.as_str()).collect::<Vec<_>>(),
            ["m2", "m3"]
        );
    }

    #[tokio::test]
    async fn a_conversation_is_matched_by_address_when_the_thread_id_changes() {
        let store = Store::in_memory().await.unwrap();
        store.insert_message(&message("m1", "", "+1 555 0100", 1_000, false)).await.unwrap();
        let thread =
            store.insert_message(&message("m2", "42", "+15550100", 2_000, false)).await.unwrap();
        assert_eq!(thread, "local:+15550100");
        assert_eq!(store.conversations().await.unwrap().len(), 1);

        // Once the phone reveals its own thread id we adopt it, so later
        // requests for thread 42 resolve. The messages follow the rename.
        store.adopt_thread_id("+15550100", "42").await.unwrap();
        let conversations = store.conversations().await.unwrap();
        assert_eq!(conversations[0].thread_id, "42");
        assert_eq!(store.messages("42", MessageRange::default()).await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn reinserting_a_message_updates_it_in_place() {
        let store = Store::in_memory().await.unwrap();
        store.insert_message(&message("m1", "7", "+15550100", 1_000, false)).await.unwrap();
        let mut updated = message("m1", "7", "+15550100", 1_500, false);
        updated.body = "edited".into();
        store.insert_message(&updated).await.unwrap();

        let messages = store.messages("7", MessageRange::default()).await.unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].body, "edited");
        assert_eq!(messages[0].date, 1_500);
    }

    #[tokio::test]
    async fn a_refetch_does_not_undo_a_read() {
        let store = Store::in_memory().await.unwrap();
        store.insert_message(&message("m1", "7", "+15550100", 1_000, false)).await.unwrap();
        store.mark_read("7").await.unwrap();

        // The phone's copy still says unread; the desktop read it already.
        store.insert_message(&message("m1", "7", "+15550100", 1_000, false)).await.unwrap();

        assert_eq!(store.conversations().await.unwrap()[0].unread, 0);
    }

    #[tokio::test]
    async fn a_sent_message_is_confirmed_by_the_phones_echo() {
        let store = Store::in_memory().await.unwrap();
        let mut optimistic = message("pending:1", "+15550100", "+15550100", 10_000, true);
        optimistic.body = "on my way".into();
        store.insert_message(&optimistic).await.unwrap();
        // The plugin resolves the phone's thread before confirming the echo.
        store.ensure_conversation("7", "+15550100").await.unwrap();
        store.adopt_thread_id("+15550100", "7").await.unwrap();

        let echo = Message {
            id: "7:10400:2:+15550100:abc".into(),
            thread_id: "7".into(),
            address: "+1 555 0100".into(),
            body: "on my way".into(),
            date: 10_400,
            sent: true,
            read: true,
            attachments: String::new(),
        };
        let confirmed = store.confirm_sent(&echo, 60_000).await.unwrap().expect("adopted");
        assert_eq!(confirmed.thread_id, "7");
        assert_eq!(confirmed.date, 10_400);

        let messages = store.messages("7", MessageRange::default()).await.unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].id, echo.id);
    }

    #[tokio::test]
    async fn an_echo_outside_the_window_stays_a_separate_message() {
        let store = Store::in_memory().await.unwrap();
        let mut optimistic = message("pending:1", "+15550100", "+15550100", 10_000, true);
        optimistic.body = "on my way".into();
        store.insert_message(&optimistic).await.unwrap();

        let echo = Message {
            id: "7:999999:2:+15550100:abc".into(),
            thread_id: "7".into(),
            address: "+15550100".into(),
            body: "on my way".into(),
            date: 999_999,
            sent: true,
            read: true,
            attachments: String::new(),
        };
        assert!(store.confirm_sent(&echo, 60_000).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn missing_contact_addresses_do_not_create_names() {
        let store = Store::in_memory().await.unwrap();
        store.insert_message(&message("m1", "7", "+15550100", 1_000, false)).await.unwrap();
        let conversations = store.conversations().await.unwrap();
        assert_eq!(conversations[0].name, None);
    }

    #[test]
    fn contacts_are_indexed_by_name() {
        let contacts = contacts_from_vcards(&[("uid-1".into(), VCARD.into())]);
        let index = index_by_name(&contacts);
        assert_eq!(index["Ada Lovelace"], vec!["+15550100", "+15550101"]);
    }

    #[tokio::test]
    async fn store_opens_on_disk_and_persists() {
        let dir = std::env::temp_dir().join(format!("braid-sms-{}", std::process::id()));
        let path = dir.join("sms.sqlite");
        {
            let store = Store::open(&path).await.unwrap();
            store.insert_message(&message("m1", "7", "+15550100", 1_000, false)).await.unwrap();
        }
        {
            let store = Store::open(&path).await.unwrap();
            assert_eq!(store.conversations().await.unwrap().len(), 1);
        }
        std::fs::remove_dir_all(&dir).ok();
    }
}
