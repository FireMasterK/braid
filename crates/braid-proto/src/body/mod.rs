//! Typed packet bodies.
//!
//! Every struct here maps onto one packet type's `body` object. Fields are
//! optional unless the protocol makes them mandatory, because peers differ in
//! which members they send; the KDE Connect spec is the tie-breaker when peers
//! disagree.

mod basic;
mod battery;
mod clipboard;
mod input;
mod media;
mod misc;
mod notification;
mod share;
mod text;

pub use basic::*;
pub use battery::*;
pub use clipboard::*;
pub use input::*;
pub use media::*;
pub use misc::*;
pub use notification::*;
pub use share::*;
pub use text::*;
