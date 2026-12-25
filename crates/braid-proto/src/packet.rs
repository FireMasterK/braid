//! The packet envelope.

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};

use crate::error::{Error, Result};

/// A packet body: an arbitrary JSON object.
pub type Body = Map<String, Value>;

/// Upper bound on a single JSON packet line.
///
/// The protocol has no framing-level length limit, but a peer that streams an
/// unbounded line would let a remote device exhaust memory. Real packets are a
/// few kilobytes at most (notification icons travel as payloads, not as body
/// members), so 1 MiB leaves generous headroom.
pub const MAX_PACKET_LINE: usize = 1024 * 1024;

/// A KDE Connect packet.
///
/// `payloadSize` and `payloadTransferInfo` are top-level members, not part of
/// `body`. [`Packet::payload`] also accepts them inside `body` for the benefit
/// of peers that put them there, but this type only ever writes them at the
/// top level.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Packet {
    /// Monotonic-ish message id. Peers send Unix milliseconds, so this is an
    /// `i64`; some peers send it as a JSON string.
    #[serde(deserialize_with = "de_flexible_i64", default)]
    pub id: i64,

    /// The packet type, e.g. `kdeconnect.ping`.
    #[serde(rename = "type")]
    pub packet_type: String,

    /// The packet body. Always serialized, even when empty.
    #[serde(default = "Body::new")]
    pub body: Body,

    /// Size of an accompanying payload, in bytes.
    ///
    /// A negative value, which some peers use to mean "unknown", parses as
    /// `None`: the receiver then streams until the sender closes the socket.
    #[serde(
        rename = "payloadSize",
        default,
        deserialize_with = "de_optional_size",
        skip_serializing_if = "Option::is_none"
    )]
    pub payload_size: Option<u64>,

    /// How to reach the payload: `{"port": 1739}` for the current protocol.
    #[serde(rename = "payloadTransferInfo", default, skip_serializing_if = "Option::is_none")]
    pub payload_transfer_info: Option<Value>,
}

impl Packet {
    /// Build a packet with an empty body.
    pub fn new(packet_type: impl Into<String>) -> Self {
        Self {
            id: crate::packet::now_ms(),
            packet_type: packet_type.into(),
            body: Body::new(),
            payload_size: None,
            payload_transfer_info: None,
        }
    }

    /// Build a packet with the given body.
    pub fn with_body(packet_type: impl Into<String>, body: Body) -> Self {
        Self { body, ..Self::new(packet_type) }
    }

    /// Build a packet from anything that serializes to a JSON object.
    pub fn from_serializable<T: Serialize>(
        packet_type: impl Into<String>,
        body: &T,
    ) -> Result<Self> {
        let value = serde_json::to_value(body)?;
        let body = match value {
            Value::Object(map) => map,
            other => {
                return Err(Error::FieldType {
                    field: "body".into(),
                    expected: "object",
                    found: json_kind(&other),
                });
            }
        };
        Ok(Self::with_body(packet_type, body))
    }

    /// The packet type.
    pub fn type_(&self) -> &str {
        &self.packet_type
    }

    /// Returns `true` when this packet is of `packet_type`.
    pub fn is(&self, packet_type: &str) -> bool {
        self.packet_type == packet_type
    }

    /// Insert a body member.
    pub fn set(&mut self, key: impl Into<String>, value: impl Into<Value>) -> &mut Self {
        self.body.insert(key.into(), value.into());
        self
    }

    /// Read a body member.
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.body.get(key)
    }

    /// Read a body member as a string.
    pub fn get_str(&self, key: &str) -> Option<&str> {
        self.body.get(key).and_then(Value::as_str)
    }

    /// Read a body member as an `i64`. Accepts numeric strings and floats.
    pub fn get_i64(&self, key: &str) -> Option<i64> {
        match self.body.get(key)? {
            Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
            Value::String(s) => s.parse().ok(),
            _ => None,
        }
    }

    /// Read a body member as a `u64`.
    pub fn get_u64(&self, key: &str) -> Option<u64> {
        self.get_i64(key).and_then(|v| u64::try_from(v).ok())
    }

    /// Read a body member as a `bool`. Accepts `0`/`1`.
    pub fn get_bool(&self, key: &str) -> Option<bool> {
        match self.body.get(key)? {
            Value::Bool(b) => Some(*b),
            Value::Number(n) => n.as_i64().map(|v| v != 0),
            _ => None,
        }
    }

    /// Returns `true` when the body contains `key` (even if it is `null`).
    pub fn has(&self, key: &str) -> bool {
        self.body.contains_key(key)
    }

    /// Require that a body member is present and non-null.
    pub fn require(&self, key: &str) -> Result<&Value> {
        match self.body.get(key) {
            Some(Value::Null) | None => {
                Err(Error::FieldType { field: key.into(), expected: "value", found: "missing" })
            }
            Some(value) => Ok(value),
        }
    }

    /// The declared payload size, looking at the top level first and then in
    /// `body` for peers that nest it.
    pub fn payload_size(&self) -> Option<u64> {
        self.payload_size.or_else(|| self.get_u64("payloadSize"))
    }

    /// The payload transfer info, looking at the top level first and then in
    /// `body`.
    pub fn payload_transfer_info(&self) -> Option<&Value> {
        self.payload_transfer_info.as_ref().or_else(|| self.body.get("payloadTransferInfo"))
    }

    /// The TCP port a payload can be fetched from or must be pushed to.
    pub fn payload_port(&self) -> Option<u16> {
        let info = self.payload_transfer_info()?;
        let port = info.get("port").and_then(|p| match p {
            Value::Number(n) => n.as_u64(),
            Value::String(s) => s.parse().ok(),
            _ => None,
        })?;
        u16::try_from(port).ok()
    }

    /// Returns `true` when this packet announces an accompanying payload.
    ///
    /// Both `payloadSize` and a non-empty `payloadTransferInfo` are required;
    /// either one alone is not a payload announcement.
    pub fn has_payload(&self) -> bool {
        let Some(info) = self.payload_transfer_info() else {
            return false;
        };
        let has_info = match info {
            Value::Object(map) => !map.is_empty(),
            _ => false,
        };
        self.payload_size().is_some() && has_info
    }

    /// Attach payload metadata to this packet.
    pub fn set_payload(&mut self, size: u64, port: u16) -> &mut Self {
        self.payload_size = Some(size);
        self.payload_transfer_info = Some(json!({ "port": port }));
        self
    }

    /// The `payloadHash` body member used by the share plugin for integrity.
    pub fn payload_hash(&self) -> Option<&str> {
        self.get_str("payloadHash")
    }

    /// Serialize as a single line with the protocol's trailing newline.
    pub fn to_line(&self) -> Result<String> {
        let mut line = serde_json::to_string(self)?;
        line.push('\n');
        Ok(line)
    }

    /// Same as [`Packet::to_line`] but returns bytes.
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        Ok(self.to_line()?.into_bytes())
    }

    /// Parse a packet from a line that may or may not carry a trailing newline.
    pub fn parse(line: &[u8]) -> Result<Self> {
        let trimmed = trim_ascii(line);
        if trimmed.len() > MAX_PACKET_LINE {
            return Err(Error::LineTooLong { actual: trimmed.len(), limit: MAX_PACKET_LINE });
        }
        let packet: Packet = serde_json::from_slice(trimmed)?;
        if packet.packet_type.is_empty() {
            return Err(Error::MissingType);
        }
        Ok(packet)
    }
}

impl std::fmt::Display for Packet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match serde_json::to_string(self) {
            Ok(json) => f.write_str(&json),
            Err(_) => f.write_str("<unserializable packet>"),
        }
    }
}

/// The current wall clock in milliseconds, in the form peers put in `id`.
pub fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or_default()
}

fn trim_ascii(mut bytes: &[u8]) -> &[u8] {
    while let [first, rest @ ..] = bytes {
        if first.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    while let [rest @ .., last] = bytes {
        if last.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

fn json_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// Parse `payloadSize`, treating a negative value as "no announced size".
///
/// Peers omit the member when they have no size, and some send `-1` to mean the
/// same thing, so it must not fail the whole packet.
fn de_optional_size<'de, D: Deserializer<'de>>(
    de: D,
) -> std::result::Result<Option<u64>, D::Error> {
    let value = Option::<Value>::deserialize(de)?;
    let size = match value {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Number(number)) => {
            number.as_i64().or_else(|| number.as_f64().map(|f| f as i64))
        }
        Some(Value::String(text)) => text.parse::<i64>().ok(),
        // Anything else is not a size at all; streaming is the safe reading.
        Some(_) => None,
    };
    Ok(size.and_then(|size| u64::try_from(size).ok()))
}

/// Accept an id sent as a number or as a string.
fn de_flexible_i64<'de, D: Deserializer<'de>>(de: D) -> std::result::Result<i64, D::Error> {
    use serde::de::Error as _;

    let value = Value::deserialize(de)?;
    match value {
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .ok_or_else(|| D::Error::custom("packet id is not a number")),
        Value::String(s) => s
            .parse::<i64>()
            .or_else(|_| s.parse::<f64>().map(|f| f as i64))
            .map_err(|_| D::Error::custom(format!("packet id {s:?} is not numeric"))),
        Value::Null => Ok(0),
        other => Err(D::Error::custom(format!(
            "packet id must be a number, found {}",
            json_kind(&other)
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_through_a_line() {
        let mut packet = Packet::new("kdeconnect.ping");
        packet.set("message", "hello");
        let line = packet.to_line().unwrap();
        assert!(line.ends_with('\n'));
        assert_eq!(line.matches('\n').count(), 1);

        let parsed = Packet::parse(line.as_bytes()).unwrap();
        assert_eq!(parsed.packet_type, "kdeconnect.ping");
        assert_eq!(parsed.get_str("message"), Some("hello"));
        assert_eq!(parsed.id, packet.id);
    }

    #[test]
    fn always_serializes_a_body() {
        let line = Packet::new("kdeconnect.ping").to_line().unwrap();
        assert!(line.contains("\"body\":{}"));
    }

    #[test]
    fn accepts_string_ids() {
        let parsed =
            Packet::parse(br#"{"id":"1700000000000","type":"kdeconnect.ping","body":{}}"#).unwrap();
        assert_eq!(parsed.id, 1_700_000_000_000);
    }

    #[test]
    fn payload_metadata_is_top_level_but_read_from_body_too() {
        let mut packet = Packet::new("kdeconnect.share.request");
        packet.set_payload(4096, 1739);
        let json: Value = serde_json::from_str(&packet.to_line().unwrap()).unwrap();
        assert_eq!(json["payloadSize"], 4096);
        assert_eq!(json["payloadTransferInfo"]["port"], 1739);
        assert!(json["body"].get("payloadSize").is_none());
        assert!(packet.has_payload());

        let nested = Packet::parse(
            br#"{"id":1,"type":"kdeconnect.share.request","body":{"payloadSize":10,"payloadTransferInfo":{"port":1740}}}"#,
        )
        .unwrap();
        assert_eq!(nested.payload_size(), Some(10));
        assert_eq!(nested.payload_port(), Some(1740));
        assert!(nested.has_payload());
    }

    #[test]
    fn payload_requires_transfer_info() {
        let packet = Packet::parse(
            br#"{"id":1,"type":"kdeconnect.share.request","body":{"payloadSize":10,"payloadTransferInfo":{}}}"#,
        )
        .unwrap();
        assert!(!packet.has_payload());
    }

    #[test]
    fn a_negative_payload_size_means_unknown() {
        let packet = Packet::parse(
            br#"{"id":1,"type":"kdeconnect.share.request","payloadSize":-1,"payloadTransferInfo":{"port":1739}}"#,
        )
        .unwrap();
        assert_eq!(packet.payload_size(), None);
        assert_eq!(packet.payload_port(), Some(1739));
    }

    #[test]
    fn rejects_oversized_lines() {
        let mut huge = Vec::from(&b"{\"id\":1,\"type\":\"kdeconnect.ping\",\"body\":{\"m\":\""[..]);
        huge.extend(std::iter::repeat_n(b'x', MAX_PACKET_LINE + 1));
        huge.extend_from_slice(b"\"}}");
        assert!(matches!(Packet::parse(&huge), Err(Error::LineTooLong { .. })));
    }

    #[test]
    fn requires_a_type() {
        assert!(matches!(Packet::parse(br#"{"id":1,"body":{}}"#), Err(Error::Json(_))));
        assert!(matches!(
            Packet::parse(br#"{"id":1,"type":"","body":{}}"#),
            Err(Error::MissingType)
        ));
    }
}
