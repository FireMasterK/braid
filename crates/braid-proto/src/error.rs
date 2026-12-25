//! Errors raised while decoding the wire protocol.

/// Result alias for protocol decoding.
pub type Result<T> = std::result::Result<T, Error>;

/// Something went wrong decoding or validating a KDE Connect packet.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The packet line was not valid JSON, or did not match the envelope.
    #[error("malformed packet: {0}")]
    Json(#[from] serde_json::Error),

    /// The packet arrived without a `type` member.
    #[error("packet is missing the \"type\" member")]
    MissingType,

    /// The packet line exceeded the configured maximum length.
    #[error("packet line of {actual} bytes exceeds the {limit} byte limit")]
    LineTooLong { actual: usize, limit: usize },

    /// A `payloadTransferInfo` member was missing or malformed.
    #[error("packet declares a payload but has no usable payloadTransferInfo")]
    MalformedPayloadTransferInfo,

    /// A device id did not match the KDE Connect grammar.
    #[error("invalid device id {0:?}: expected 32-38 characters of [A-Za-z0-9_-]")]
    InvalidDeviceId(String),

    /// A device name was empty or only whitespace after sanitising.
    #[error("invalid device name {0:?}")]
    InvalidDeviceName(String),

    /// An identity packet carried a protocol version we cannot speak.
    #[error("unsupported protocol version {0}")]
    UnsupportedProtocolVersion(i32),

    /// A field with an expected JSON type had a different one.
    #[error("field {field:?} expected {expected}, found {found}")]
    FieldType { field: String, expected: &'static str, found: &'static str },
}
