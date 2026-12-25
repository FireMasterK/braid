//! KDE Connect packet envelope, framing and payload typing.
//!
//! This crate is deliberately free of I/O so it can be exhaustively unit
//! tested. The wire format is:
//!
//! ```text
//! {"id": 1234567890, "type": "kdeconnect.ping", "body": {...}}\n
//! ```
//!
//! `payloadSize` and `payloadTransferInfo` are top-level members (they are
//! *not* inside `body`). Reading falls back to `body` because some peers put
//! them there, but we only ever write them at the top level.

mod body;
mod error;
mod framing;
mod identity;
mod keymap;
mod packet;
mod validate;

pub use body::*;
pub use error::{Error, Result};
pub use framing::{LineDecoder, encode};
pub use identity::{
    Capability, DeviceType, IDENTITY_PACKET_TYPE, Identity, PROTOCOL_VERSION, local_device_type,
};
pub use keymap::{
    InputEvent, MAX_SPECIAL_KEY, Modifiers, PointerButton, evdev_for_special_key, keysym_for_char,
    keysym_for_special_key,
};
pub use packet::{Body, MAX_PACKET_LINE, Packet, now_ms};
pub use validate::{sanitize_device_name, validate_device_id, validate_device_name};
