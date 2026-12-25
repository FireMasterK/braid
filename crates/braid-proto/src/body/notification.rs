//! Notification mirroring.

use serde::{Deserialize, Serialize};

/// An action button attached to a mirrored notification.
///
/// The protocol's own shape is a bare action name
/// (`"actions": ["Reply", "Mark read"]`), which peers echo back in
/// `kdeconnect.notification.action`. Some peers instead send an object with a
/// stable key and a translated label; both are accepted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum NotificationAction {
    /// `{"key": "...", "title": "..."}`
    Detailed {
        /// The action key echoed back in `kdeconnect.notification.action`.
        key: String,
        /// The button label.
        #[serde(alias = "action", alias = "label")]
        title: String,
    },
    /// A bare action name, the shape the protocol specifies.
    Key(String),
}

impl NotificationAction {
    /// The action key used on the wire.
    ///
    /// Peers that send bare names use the name as both key and label; for the
    /// object shape the label is the name the phone understands.
    pub fn key(&self) -> &str {
        match self {
            NotificationAction::Detailed { key, .. } => key,
            NotificationAction::Key(key) => key,
        }
    }

    /// The button label, falling back to the key.
    pub fn title(&self) -> &str {
        match self {
            NotificationAction::Detailed { title, .. } => title,
            NotificationAction::Key(key) => key,
        }
    }
}

/// One message in a conversation notification.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationMessage {
    /// Who wrote it.
    #[serde(default)]
    pub sender: String,
    /// What they wrote.
    #[serde(default)]
    pub content: String,
}

/// `kdeconnect.notification` — a mirrored notification.
///
/// The same type carries cancellations (`isCancel`), which is why every member
/// but `id` is optional.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Notification {
    /// Peer-assigned notification id.
    #[serde(default)]
    pub id: String,
    /// Application name, shown as the notification title on the desktop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_name: Option<String>,
    /// Notification title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Notification body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// One-line ticker text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ticker: Option<String>,
    /// Whether the peer allows the notification to be dismissed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_clearable: Option<bool>,
    /// `true` when this packet withdraws an existing notification.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_cancel: Option<bool>,
    /// Suppress any sound or popup for this notification.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub silent: Option<bool>,
    /// Send this to `kdeconnect.notification.reply` to reply inline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_reply_id: Option<String>,
    /// Timestamp string as formatted by the peer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time: Option<String>,
    /// Hash of an accompanying icon payload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload_hash: Option<String>,
    /// Whether an inline reply is possible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repliable: Option<bool>,
    /// Only show this once: a re-sent notification with a known id is skipped.
    ///
    /// Phones set this on notifications they replay after reconnecting, so a
    /// reconnect does not duplicate every notification already on screen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub only_once: Option<bool>,
    /// The conversation name, when the notification is a group chat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_name: Option<String>,
    /// The messages bundled into a conversation notification.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation: Option<Vec<ConversationMessage>>,
    /// Action buttons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actions: Option<Vec<NotificationAction>>,
}

impl Notification {
    /// Build a simple notification.
    pub fn new(
        id: impl Into<String>,
        app_name: impl Into<String>,
        title: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            app_name: Some(app_name.into()),
            title: Some(title.into()),
            ..Self::default()
        }
    }

    /// A cancellation for `id`.
    pub fn cancel(id: impl Into<String>) -> Self {
        Self { id: id.into(), is_cancel: Some(true), ..Self::default() }
    }

    /// Whether this packet withdraws a notification rather than showing one.
    pub fn is_cancellation(&self) -> bool {
        self.is_cancel.unwrap_or(false)
    }

    /// Whether the peer wants an inline reply for this notification.
    pub fn is_repliable(&self) -> bool {
        self.request_reply_id.is_some() || self.repliable.unwrap_or(false)
    }

    /// Whether a re-sent notification with a known id should be skipped.
    pub fn is_only_once(&self) -> bool {
        self.only_once.unwrap_or(false)
    }

    /// The action buttons, if any.
    pub fn actions(&self) -> &[NotificationAction] {
        self.actions.as_deref().unwrap_or_default()
    }

    /// The conversation as lines of `sender: content`, when the peer sent one.
    pub fn conversation_text(&self) -> Option<String> {
        let conversation = self.conversation.as_ref()?;
        if conversation.is_empty() {
            return None;
        }
        let lines: Vec<String> = conversation
            .iter()
            .map(|message| {
                if message.sender.is_empty() {
                    message.content.clone()
                } else {
                    format!("{}: {}", message.sender, message.content)
                }
            })
            .collect();
        Some(lines.join("\n"))
    }

    /// The body to show on the desktop.
    ///
    /// A conversation uses its messages in preference to `text`, because the
    /// latter is often just the most recent message. Everything else falls back
    /// through `text`, `ticker` and an empty string.
    pub fn body_text(&self) -> String {
        if let Some(conversation) = self.conversation_text() {
            return conversation;
        }
        if let Some(text) = &self.text {
            return text.clone();
        }
        self.ticker.clone().unwrap_or_default()
    }

    /// The text to show as the notification body.
    pub fn display_body(&self) -> String {
        let mut parts = Vec::new();
        if let Some(title) = &self.title {
            parts.push(title.as_str());
        }
        if let Some(text) = &self.text {
            parts.push(text.as_str());
        }
        if parts.is_empty() {
            return self.ticker.clone().unwrap_or_default();
        }
        parts.join(": ")
    }
}

/// `kdeconnect.notification.request` — ask for notifications, or dismiss one.
///
/// `{"request": true}` asks the peer to re-send all notifications. `{"cancel":
/// "<id>"}` asks the peer to dismiss one.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationRequest {
    /// Ask for every current notification.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<bool>,
    /// Dismiss this notification id on the peer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel: Option<String>,
}

impl NotificationRequest {
    /// Request every notification the peer is holding.
    pub fn all() -> Self {
        Self { request: Some(true), cancel: None }
    }

    /// Ask the peer to dismiss one notification.
    pub fn cancel(id: impl Into<String>) -> Self {
        Self { request: None, cancel: Some(id.into()) }
    }
}

/// `kdeconnect.notification.reply` — an inline reply to a notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationReply {
    /// The `requestReplyId` from the original notification.
    pub request_reply_id: String,
    /// The text the user typed.
    pub message: String,
}

impl NotificationReply {
    /// An inline reply.
    pub fn new(request_reply_id: impl Into<String>, message: impl Into<String>) -> Self {
        Self { request_reply_id: request_reply_id.into(), message: message.into() }
    }
}

/// `kdeconnect.notification.action` — a press of an action button.
///
/// The wire shape is `{"key": "<notification id>", "action": "<action name>"}`.
/// `id` is kept as an optional alias for peers (and older braid builds) that
/// put the notification id there instead.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationActionInvoke {
    /// The notification id, as the protocol's `key` member.
    pub key: String,
    /// The action name from the original notification's `actions`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub action: String,
    /// The notification id, for peers that send it as `id` rather than `key`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

impl NotificationActionInvoke {
    /// Invoke an action on a notification.
    pub fn new(id: impl Into<String>, action: impl Into<String>) -> Self {
        Self { key: id.into(), action: action.into(), id: None }
    }

    /// The notification the action belongs to.
    pub fn notification_id(&self) -> &str {
        self.id.as_deref().unwrap_or(&self.key)
    }

    /// The action name to send back to the peer.
    pub fn action_name(&self) -> &str {
        if self.action.is_empty() { &self.key } else { &self.action }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notifications_omit_absent_members() {
        let json = serde_json::to_value(Notification::new("1", "Signal", "Alice")).unwrap();
        assert_eq!(json, serde_json::json!({"id": "1", "appName": "Signal", "title": "Alice"}));
    }

    #[test]
    fn cancellations_are_recognisable() {
        let json = serde_json::to_value(Notification::cancel("42")).unwrap();
        assert_eq!(json, serde_json::json!({"id": "42", "isCancel": true}));
        assert!(Notification::cancel("42").is_cancellation());
        assert!(!Notification::new("1", "a", "b").is_cancellation());
    }

    #[test]
    fn accepts_both_action_shapes() {
        let detailed: NotificationAction =
            serde_json::from_value(serde_json::json!({"key": "k", "title": "Reply"})).unwrap();
        assert_eq!(detailed.key(), "k");
        assert_eq!(detailed.title(), "Reply");

        let bare: NotificationAction = serde_json::from_value(serde_json::json!("k")).unwrap();
        assert_eq!(bare.key(), "k");
        assert_eq!(bare.title(), "k");
    }

    #[test]
    fn repliable_is_inferred_from_the_reply_id() {
        let mut notification = Notification::new("1", "a", "b");
        assert!(!notification.is_repliable());
        notification.request_reply_id = Some("r".into());
        assert!(notification.is_repliable());
    }

    #[test]
    fn display_body_joins_title_and_text() {
        let mut notification = Notification::new("1", "app", "Title");
        notification.text = Some("Body".into());
        assert_eq!(notification.display_body(), "Title: Body");

        notification.title = None;
        assert_eq!(notification.display_body(), "Body");

        notification.text = None;
        notification.ticker = Some("tick".into());
        assert_eq!(notification.display_body(), "tick");
    }

    #[test]
    fn requests_use_disjoint_members() {
        assert_eq!(
            serde_json::to_value(NotificationRequest::all()).unwrap(),
            serde_json::json!({"request": true})
        );
        assert_eq!(
            serde_json::to_value(NotificationRequest::cancel("x")).unwrap(),
            serde_json::json!({"cancel": "x"})
        );
    }

    #[test]
    fn reply_and_action_use_camel_case() {
        assert_eq!(
            serde_json::to_value(NotificationReply::new("r", "hi")).unwrap(),
            serde_json::json!({"requestReplyId": "r", "message": "hi"})
        );
        assert_eq!(
            serde_json::to_value(NotificationActionInvoke::new("1", "Open")).unwrap(),
            serde_json::json!({"key": "1", "action": "Open"})
        );
    }

    #[test]
    fn action_packets_use_the_notification_id_as_key() {
        let packet: NotificationActionInvoke =
            serde_json::from_value(serde_json::json!({"key": "42", "action": "Open"})).unwrap();
        assert_eq!(packet.notification_id(), "42");
        assert_eq!(packet.action_name(), "Open");

        // Older braid builds and some peers put the action in `key` and the
        // notification in `id`.
        let legacy: NotificationActionInvoke =
            serde_json::from_value(serde_json::json!({"key": "Open", "id": "42"})).unwrap();
        assert_eq!(legacy.notification_id(), "42");
        assert_eq!(legacy.action_name(), "Open");
    }

    #[test]
    fn parses_the_full_protocol_shape() {
        let notification: Notification = serde_json::from_value(serde_json::json!({
            "id": "0|com.example|1|null|10",
            "appName": "Messages",
            "title": "Alice",
            "text": "See you at six",
            "ticker": "Alice: See you at six",
            "isClearable": true,
            "silent": true,
            "requestReplyId": "reply-1",
            "time": "1631436143331",
            "onlyOnce": true,
            "groupName": "Weekend",
            "payloadHash": "d97f60d052bf11d1e88821e04fff0007",
            "actions": ["Reply", "Mark read"],
            "conversation": [
                {"sender": "Alice", "content": "Hi"},
                {"sender": "Alice", "content": "See you at six"}
            ]
        }))
        .unwrap();

        assert_eq!(notification.app_name.as_deref(), Some("Messages"));
        assert!(notification.is_only_once());
        assert_eq!(notification.group_name.as_deref(), Some("Weekend"));
        assert_eq!(notification.actions().len(), 2);
        assert_eq!(notification.actions()[0].key(), "Reply");
        assert_eq!(notification.actions()[1].title(), "Mark read");
        assert_eq!(notification.body_text(), "Alice: Hi\nAlice: See you at six");
    }

    #[test]
    fn body_falls_back_from_conversation_to_text_to_ticker() {
        let mut notification = Notification::new("1", "app", "Title");
        notification.ticker = Some("tick".into());
        assert_eq!(notification.body_text(), "tick");

        notification.text = Some("Body".into());
        assert_eq!(notification.body_text(), "Body");

        notification.conversation =
            Some(vec![ConversationMessage { sender: "Alice".into(), content: "hello".into() }]);
        assert_eq!(notification.body_text(), "Alice: hello");
    }
}
