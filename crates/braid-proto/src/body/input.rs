//! Remote input: the mousepad and presenter plugins.

use serde::{Deserialize, Serialize};

/// `kdeconnect.mousepad.request` — a remote pointer or keyboard event.
///
/// The body is a union: exactly one of the pointer, key or special-key members
/// is set. `kdeconnect.mousepad.echo` reuses this exact shape — a peer echoes
/// back the same `key`, `specialKey`, `alt`, `ctrl` and `super` members it
/// received — so there is no separate echo type.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MousepadRequest {
    /// Relative horizontal movement, as a fraction of the screen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dx: Option<f64>,
    /// Relative vertical movement, as a fraction of the screen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dy: Option<f64>,

    /// A scroll event; `dx`/`dy` carry the direction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scroll: Option<bool>,
    /// Single left click.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub singleclick: Option<bool>,
    /// Double left click.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doubleclick: Option<bool>,
    /// Middle click.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub middleclick: Option<bool>,
    /// Right click.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rightclick: Option<bool>,
    /// Press and hold the left button, for drag-and-drop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub singlehold: Option<bool>,
    /// Release a held left button.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub singlerelease: Option<bool>,

    /// A printable character.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// A non-printable key, as a KDE Connect key code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub special_key: Option<i64>,

    /// Modifier state accompanying a key event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alt: Option<bool>,
    /// Control.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ctrl: Option<bool>,
    /// Shift.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shift: Option<bool>,
    /// Super/Meta. The wire name is `superKey`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub super_key: Option<bool>,
}

impl MousepadRequest {
    /// A relative pointer movement.
    pub fn pointer(dx: f64, dy: f64) -> Self {
        Self { dx: Some(dx), dy: Some(dy), ..Self::default() }
    }

    /// A scroll event.
    pub fn scroll(dx: f64, dy: f64) -> Self {
        Self { dx: Some(dx), dy: Some(dy), scroll: Some(true), ..Self::default() }
    }

    /// A click.
    pub fn click(kind: Click) -> Self {
        let mut request = Self::default();
        match kind {
            Click::Single => request.singleclick = Some(true),
            Click::Double => request.doubleclick = Some(true),
            Click::Middle => request.middleclick = Some(true),
            Click::Right => request.rightclick = Some(true),
        }
        request
    }

    /// A printable key press.
    pub fn key(character: impl Into<String>) -> Self {
        Self { key: Some(character.into()), ..Self::default() }
    }

    /// A special (non-printable) key press.
    pub fn special_key(code: i64) -> Self {
        Self { special_key: Some(code), ..Self::default() }
    }

    /// Attach a modifier bitmap.
    pub fn with_modifiers(mut self, alt: bool, ctrl: bool, shift: bool, super_key: bool) -> Self {
        if alt || ctrl || shift || super_key {
            self.alt = Some(alt);
            self.ctrl = Some(ctrl);
            self.shift = Some(shift);
            self.super_key = Some(super_key);
        }
        self
    }

    /// Whether any modifier is held.
    pub fn has_modifiers(&self) -> bool {
        self.alt.unwrap_or(false)
            || self.ctrl.unwrap_or(false)
            || self.shift.unwrap_or(false)
            || self.super_key.unwrap_or(false)
    }

    /// Whether this carries a pointer movement.
    pub fn is_movement(&self) -> bool {
        self.dx.is_some() && self.dy.is_some() && !self.scroll.unwrap_or(false)
    }
}

/// Which mouse button was clicked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Click {
    /// Left button, once.
    Single,
    /// Left button, twice.
    Double,
    /// Middle button.
    Middle,
    /// Right button.
    Right,
}

/// `kdeconnect.mousepad.keyboardstate` — whether the remote keyboard is open.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MousepadKeyboardState {
    /// `true` while the peer's remote-input dialog is open.
    #[serde(default)]
    pub state: bool,
}

impl MousepadKeyboardState {
    /// Build a state packet body.
    pub fn new(state: bool) -> Self {
        Self { state }
    }
}

/// `kdeconnect.presenter` — a laser-pointer or slide-advance event.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Presenter {
    /// Horizontal movement, as a fraction of the screen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dx: Option<f64>,
    /// Vertical movement, as a fraction of the screen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dy: Option<f64>,
    /// Stop showing the pointer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<bool>,
}

impl Presenter {
    /// A pointer movement.
    pub fn move_by(dx: f64, dy: f64) -> Self {
        Self { dx: Some(dx), dy: Some(dy), stop: None }
    }

    /// Hide the pointer.
    pub fn stop() -> Self {
        Self { dx: None, dy: None, stop: Some(true) }
    }

    /// Whether this hides the pointer.
    pub fn is_stop(&self) -> bool {
        self.stop.unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn movement_and_scroll_are_distinguishable() {
        let move_body = MousepadRequest::pointer(0.5, -0.25);
        let json = serde_json::to_value(&move_body).unwrap();
        assert_eq!(json, serde_json::json!({"dx": 0.5, "dy": -0.25}));
        assert!(move_body.is_movement());

        let scroll = MousepadRequest::scroll(0.0, 1.0);
        assert!(!scroll.is_movement());
        assert_eq!(serde_json::to_value(&scroll).unwrap()["scroll"], true);
    }

    #[test]
    fn super_key_uses_the_wire_spelling() {
        let request = MousepadRequest::key("a").with_modifiers(false, false, false, true);
        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(json["superKey"], true);
        assert!(json.get("super").is_none());
        assert!(request.has_modifiers());
    }

    #[test]
    fn unmodified_keys_omit_the_modifier_members() {
        let request = MousepadRequest::key("a").with_modifiers(false, false, false, false);
        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(json, serde_json::json!({"key": "a"}));
    }

    #[test]
    fn clicks_are_mutually_exclusive_members() {
        for (click, key) in [
            (Click::Single, "singleclick"),
            (Click::Double, "doubleclick"),
            (Click::Middle, "middleclick"),
            (Click::Right, "rightclick"),
        ] {
            let json = serde_json::to_value(MousepadRequest::click(click)).unwrap();
            assert_eq!(json[key], true, "click {key} missing");
            assert_eq!(json.as_object().unwrap().len(), 1);
        }
    }

    #[test]
    fn special_keys_are_integers() {
        assert_eq!(
            serde_json::to_value(MousepadRequest::special_key(22)).unwrap(),
            serde_json::json!({"specialKey": 22})
        );
        assert_eq!(
            serde_json::to_value(MousepadKeyboardState::new(true)).unwrap(),
            serde_json::json!({"state": true})
        );
    }

    #[test]
    fn presenter_stop_is_recognisable() {
        assert!(Presenter::stop().is_stop());
        assert!(!Presenter::move_by(0.1, 0.1).is_stop());
        assert_eq!(
            serde_json::to_value(Presenter::stop()).unwrap(),
            serde_json::json!({"stop": true})
        );
    }
}
