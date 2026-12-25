//! Braid's D-Bus API.

pub mod names;
pub mod notifications;
pub mod proxy;
pub mod service;
pub mod types;

pub use names::*;
pub use notifications::{DesktopNotifications, NotificationCall, watch_call_actions};
