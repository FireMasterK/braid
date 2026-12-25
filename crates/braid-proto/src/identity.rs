//! Identity packets and capability names.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use crate::error::{Error, Result};
use crate::packet::Packet;
use crate::validate::{sanitize_device_name, validate_device_id, validate_device_name};

/// The protocol version braid speaks.
///
/// Version 8 introduced a second identity exchange inside TLS, a mandatory
/// `timestamp` member on pairing packets, and the device id grammar that
/// [`validate_device_id`] enforces.
pub const PROTOCOL_VERSION: i32 = 8;

/// The packet type of an identity packet.
pub const IDENTITY_PACKET_TYPE: &str = "kdeconnect.identity";

/// Claimed device class. Free-form on the wire; used for the icon.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DeviceType(String);

impl DeviceType {
    /// A desktop or workstation.
    pub const DESKTOP: &'static str = "desktop";
    /// A laptop.
    pub const LAPTOP: &'static str = "laptop";
    /// A phone.
    pub const PHONE: &'static str = "phone";
    /// A tablet.
    pub const TABLET: &'static str = "tablet";
    /// A television.
    pub const TV: &'static str = "tv";

    /// Wrap a device type string.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The wire representation.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The symbolic icon for this type.
    ///
    /// The type is normalised to exactly five icons; anything unrecognised is
    /// shown as a computer.
    pub fn icon_name(&self) -> &'static str {
        match self.0.as_str() {
            Self::LAPTOP => "laptop-symbolic",
            Self::PHONE => "phone-symbolic",
            Self::TABLET => "tablet-symbolic",
            Self::TV => "tv-symbolic",
            _ => "computer-symbolic",
        }
    }

    /// Whether this is a handheld device, used to decide which plugins are
    /// interesting in the UI.
    pub fn is_handheld(&self) -> bool {
        matches!(self.0.as_str(), Self::PHONE | Self::TABLET)
    }
}

impl Default for DeviceType {
    fn default() -> Self {
        Self::new(Self::DESKTOP)
    }
}

impl std::fmt::Display for DeviceType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl Serialize for DeviceType {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for DeviceType {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        Ok(Self(String::deserialize(deserializer)?))
    }
}

/// Guess the local device type.
///
/// The SMBIOS chassis type in `/sys/class/dmi/id/chassis_type` decides between
/// laptop, tablet and desktop; anything we cannot read is a desktop.
pub fn local_device_type() -> DeviceType {
    let Ok(raw) = std::fs::read_to_string("/sys/class/dmi/id/chassis_type") else {
        return DeviceType::new(DeviceType::DESKTOP);
    };
    let Ok(code) = raw.trim().parse::<u32>() else {
        return DeviceType::new(DeviceType::DESKTOP);
    };
    match code {
        30 | 32 => DeviceType::new(DeviceType::TABLET),
        8 | 9 | 10 | 14 | 31 => DeviceType::new(DeviceType::LAPTOP),
        _ => DeviceType::new(DeviceType::DESKTOP),
    }
}

/// An identity packet body.
///
/// This is the only packet body braid models as a first-class struct, because
/// every connection begins and ends with one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Identity {
    /// Stable device id, unique per installation.
    pub device_id: String,
    /// Human readable device name, shown in the peer's UI.
    pub device_name: String,
    /// Device class.
    #[serde(default)]
    pub device_type: DeviceType,
    /// Protocol version.
    pub protocol_version: i32,
    /// Packet types we can handle.
    #[serde(default)]
    pub incoming_capabilities: Vec<String>,
    /// Packet types we may send.
    #[serde(default)]
    pub outgoing_capabilities: Vec<String>,
    /// TCP port the peer should connect to. Added by the LAN transport, so it
    /// is absent from the UDP broadcast that prompts the connection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tcp_port: Option<u16>,
}

impl Identity {
    /// Build an identity body.
    pub fn new(
        device_id: impl Into<String>,
        device_name: impl Into<String>,
        device_type: DeviceType,
        incoming: Vec<String>,
        outgoing: Vec<String>,
    ) -> Self {
        Self {
            device_id: device_id.into(),
            device_name: device_name.into(),
            device_type,
            protocol_version: PROTOCOL_VERSION,
            incoming_capabilities: incoming,
            outgoing_capabilities: outgoing,
            tcp_port: None,
        }
    }

    /// Wrap this body in an identity packet.
    pub fn to_packet(&self) -> Result<Packet> {
        let mut packet = Packet::from_serializable(IDENTITY_PACKET_TYPE, self)?;
        // The id of an identity packet is conventionally zero.
        packet.id = 0;
        Ok(packet)
    }

    /// Parse an identity packet body.
    pub fn from_packet(packet: &Packet) -> Result<Self> {
        if !packet.is(IDENTITY_PACKET_TYPE) {
            return Err(Error::FieldType {
                field: "type".into(),
                expected: IDENTITY_PACKET_TYPE,
                found: Box::leak(packet.packet_type.clone().into_boxed_str()),
            });
        }
        let mut identity: Identity = serde_json::from_value(Value::Object(packet.body.clone()))?;

        if !validate_device_id(&identity.device_id) {
            return Err(Error::InvalidDeviceId(identity.device_id));
        }
        if !validate_device_name(&identity.device_name) {
            let sanitized = sanitize_device_name(&identity.device_name);
            if !validate_device_name(&sanitized) {
                return Err(Error::InvalidDeviceName(identity.device_name));
            }
            identity.device_name = sanitized;
        }
        Ok(identity)
    }

    /// Validate that a second identity packet from the same peer is consistent
    /// with the first.
    ///
    /// Protocol v8 exchanges identities again inside TLS. A device id or
    /// protocol version that changed between the two exchanges means the peer
    /// is not who it claimed, so the channel must be abandoned.
    pub fn consistent_with(&self, other: &Identity) -> Result<()> {
        if self.protocol_version != other.protocol_version {
            return Err(Error::UnsupportedProtocolVersion(other.protocol_version));
        }
        if self.device_id != other.device_id {
            return Err(Error::InvalidDeviceId(other.device_id.clone()));
        }
        Ok(())
    }

    /// Whether the peer advertises a capability.
    pub fn supports(&self, packet_type: &str) -> bool {
        self.incoming_capabilities.iter().any(|c| c == packet_type)
    }
}

/// Every packet type braid knows about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Capability {
    /// `kdeconnect.pair`
    Pair,
    /// `kdeconnect.ping`
    Ping,
    /// `kdeconnect.battery`
    Battery,
    /// `kdeconnect.battery.request`
    BatteryRequest,
    /// `kdeconnect.clipboard`
    Clipboard,
    /// `kdeconnect.clipboard.connect`
    ClipboardConnect,
    /// `kdeconnect.clipboard.file`
    ClipboardFile,
    /// `kdeconnect.connectivity_report`
    ConnectivityReport,
    /// `kdeconnect.connectivity_report.request`
    ConnectivityReportRequest,
    /// `kdeconnect.contacts.request_all_uids_timestamps`
    ContactsRequestAllUidsTimestamps,
    /// `kdeconnect.contacts.request_vcards_by_uid`
    ContactsRequestVcardsByUid,
    /// `kdeconnect.contacts.response_uids_timestamps`
    ContactsResponseUidsTimestamps,
    /// `kdeconnect.contacts.response_vcards`
    ContactsResponseVcards,
    /// `kdeconnect.findmyphone.request`
    FindMyPhoneRequest,
    /// `kdeconnect.mousepad.echo`
    MousepadEcho,
    /// `kdeconnect.mousepad.keyboardstate`
    MousepadKeyboardState,
    /// `kdeconnect.mousepad.request`
    MousepadRequest,
    /// `kdeconnect.mpris`
    Mpris,
    /// `kdeconnect.mpris.request`
    MprisRequest,
    /// `kdeconnect.notification`
    Notification,
    /// `kdeconnect.notification.action`
    NotificationAction,
    /// `kdeconnect.notification.reply`
    NotificationReply,
    /// `kdeconnect.notification.request`
    NotificationRequest,
    /// `kdeconnect.presenter`
    Presenter,
    /// `kdeconnect.runcommand`
    RunCommand,
    /// `kdeconnect.runcommand.request`
    RunCommandRequest,
    /// `kdeconnect.sftp`
    Sftp,
    /// `kdeconnect.sftp.request`
    SftpRequest,
    /// `kdeconnect.share.request`
    ShareRequest,
    /// `kdeconnect.sms.messages`
    SmsMessages,
    /// `kdeconnect.sms.request`
    SmsRequest,
    /// `kdeconnect.sms.request_conversation`
    SmsRequestConversation,
    /// `kdeconnect.sms.request_conversations`
    SmsRequestConversations,
    /// `kdeconnect.systemvolume`
    SystemVolume,
    /// `kdeconnect.systemvolume.request`
    SystemVolumeRequest,
    /// `kdeconnect.telephony`
    Telephony,
    /// `kdeconnect.telephony.request`
    TelephonyRequest,
    /// `kdeconnect.telephony.request_mute`
    TelephonyRequestMute,
    /// `kdeconnect.lock`
    Lock,
    /// `kdeconnect.lock.request`
    LockRequest,
    /// `kdeconnect.digitizer.session`
    DigitizerSession,
    /// `kdeconnect.digitizer`
    Digitizer,
    /// `kdeconnect.shareinputdevices`
    ShareInputDevices,
    /// `kdeconnect.shareinputdevices.request`
    ShareInputDevicesRequest,
    /// `kdeconnect.sms.attachment_file`
    SmsAttachmentFile,
    /// `kdeconnect.sms.request_attachment`
    SmsRequestAttachment,
    /// `kdeconnect.runcommand.output`
    RunCommandOutput,
    /// `kdeconnect.share.request.update`
    ShareRequestUpdate,
    /// `kdeconnect.virtualmonitor`
    VirtualMonitor,
    /// `kdeconnect.virtualmonitor.request`
    VirtualMonitorRequest,
}

impl Capability {
    /// Every capability, in advertisement order.
    pub const ALL: &'static [Capability] = &[
        Capability::Pair,
        Capability::Ping,
        Capability::Battery,
        Capability::BatteryRequest,
        Capability::Clipboard,
        Capability::ClipboardConnect,
        Capability::ClipboardFile,
        Capability::ConnectivityReport,
        Capability::ConnectivityReportRequest,
        Capability::ContactsRequestAllUidsTimestamps,
        Capability::ContactsRequestVcardsByUid,
        Capability::ContactsResponseUidsTimestamps,
        Capability::ContactsResponseVcards,
        Capability::FindMyPhoneRequest,
        Capability::MousepadEcho,
        Capability::MousepadKeyboardState,
        Capability::MousepadRequest,
        Capability::Mpris,
        Capability::MprisRequest,
        Capability::Notification,
        Capability::NotificationAction,
        Capability::NotificationReply,
        Capability::NotificationRequest,
        Capability::Presenter,
        Capability::RunCommand,
        Capability::RunCommandRequest,
        Capability::Sftp,
        Capability::SftpRequest,
        Capability::ShareRequest,
        Capability::SmsMessages,
        Capability::SmsRequest,
        Capability::SmsRequestConversation,
        Capability::SmsRequestConversations,
        Capability::SystemVolume,
        Capability::SystemVolumeRequest,
        Capability::Telephony,
        Capability::TelephonyRequest,
        Capability::TelephonyRequestMute,
        Capability::Lock,
        Capability::LockRequest,
        Capability::DigitizerSession,
        Capability::Digitizer,
        Capability::ShareInputDevices,
        Capability::ShareInputDevicesRequest,
        Capability::SmsAttachmentFile,
        Capability::SmsRequestAttachment,
        Capability::RunCommandOutput,
        Capability::ShareRequestUpdate,
        Capability::VirtualMonitor,
        Capability::VirtualMonitorRequest,
    ];

    /// The wire name of this capability.
    pub const fn as_str(self) -> &'static str {
        match self {
            Capability::Pair => "kdeconnect.pair",
            Capability::Ping => "kdeconnect.ping",
            Capability::Battery => "kdeconnect.battery",
            Capability::BatteryRequest => "kdeconnect.battery.request",
            Capability::Clipboard => "kdeconnect.clipboard",
            Capability::ClipboardConnect => "kdeconnect.clipboard.connect",
            Capability::ClipboardFile => "kdeconnect.clipboard.file",
            Capability::ConnectivityReport => "kdeconnect.connectivity_report",
            Capability::ConnectivityReportRequest => "kdeconnect.connectivity_report.request",
            Capability::ContactsRequestAllUidsTimestamps => {
                "kdeconnect.contacts.request_all_uids_timestamps"
            }
            Capability::ContactsRequestVcardsByUid => "kdeconnect.contacts.request_vcards_by_uid",
            Capability::ContactsResponseUidsTimestamps => {
                "kdeconnect.contacts.response_uids_timestamps"
            }
            Capability::ContactsResponseVcards => "kdeconnect.contacts.response_vcards",
            Capability::FindMyPhoneRequest => "kdeconnect.findmyphone.request",
            Capability::MousepadEcho => "kdeconnect.mousepad.echo",
            Capability::MousepadKeyboardState => "kdeconnect.mousepad.keyboardstate",
            Capability::MousepadRequest => "kdeconnect.mousepad.request",
            Capability::Mpris => "kdeconnect.mpris",
            Capability::MprisRequest => "kdeconnect.mpris.request",
            Capability::Notification => "kdeconnect.notification",
            Capability::NotificationAction => "kdeconnect.notification.action",
            Capability::NotificationReply => "kdeconnect.notification.reply",
            Capability::NotificationRequest => "kdeconnect.notification.request",
            Capability::Presenter => "kdeconnect.presenter",
            Capability::RunCommand => "kdeconnect.runcommand",
            Capability::RunCommandRequest => "kdeconnect.runcommand.request",
            Capability::Sftp => "kdeconnect.sftp",
            Capability::SftpRequest => "kdeconnect.sftp.request",
            Capability::ShareRequest => "kdeconnect.share.request",
            Capability::SmsMessages => "kdeconnect.sms.messages",
            Capability::SmsRequest => "kdeconnect.sms.request",
            Capability::SmsRequestConversation => "kdeconnect.sms.request_conversation",
            Capability::SmsRequestConversations => "kdeconnect.sms.request_conversations",
            Capability::SystemVolume => "kdeconnect.systemvolume",
            Capability::SystemVolumeRequest => "kdeconnect.systemvolume.request",
            Capability::Telephony => "kdeconnect.telephony",
            Capability::TelephonyRequest => "kdeconnect.telephony.request",
            Capability::TelephonyRequestMute => "kdeconnect.telephony.request_mute",
            Capability::Lock => "kdeconnect.lock",
            Capability::LockRequest => "kdeconnect.lock.request",
            Capability::DigitizerSession => "kdeconnect.digitizer.session",
            Capability::Digitizer => "kdeconnect.digitizer",
            Capability::ShareInputDevices => "kdeconnect.shareinputdevices",
            Capability::ShareInputDevicesRequest => "kdeconnect.shareinputdevices.request",
            Capability::SmsAttachmentFile => "kdeconnect.sms.attachment_file",
            Capability::SmsRequestAttachment => "kdeconnect.sms.request_attachment",
            Capability::RunCommandOutput => "kdeconnect.runcommand.output",
            Capability::ShareRequestUpdate => "kdeconnect.share.request.update",
            Capability::VirtualMonitor => "kdeconnect.virtualmonitor",
            Capability::VirtualMonitorRequest => "kdeconnect.virtualmonitor.request",
        }
    }

    /// Look up a capability by its wire name.
    pub fn from_str_opt(value: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|c| c.as_str() == value)
    }

    /// Collect a set of capabilities as wire names.
    pub fn names(capabilities: &[Capability]) -> Vec<String> {
        capabilities.iter().map(|c| c.as_str().to_string()).collect()
    }
}

impl std::fmt::Display for Capability {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample() -> Identity {
        Identity::new(
            "9d5b2f1338c94a95ac5eefc0ad2b9d91",
            "workstation",
            DeviceType::new(DeviceType::DESKTOP),
            vec!["kdeconnect.ping".into()],
            vec!["kdeconnect.ping".into()],
        )
    }

    #[test]
    fn identity_round_trips_through_a_packet() {
        let identity = sample();
        let packet = identity.to_packet().unwrap();
        assert_eq!(packet.id, 0);
        assert_eq!(packet.packet_type, "kdeconnect.identity");
        assert_eq!(packet.get_i64("protocolVersion"), Some(8));
        assert_eq!(Identity::from_packet(&packet).unwrap(), identity);
    }

    #[test]
    fn identity_omits_tcp_port_when_absent() {
        let packet = sample().to_packet().unwrap();
        assert!(!packet.has("tcpPort"));

        let mut identity = sample();
        identity.tcp_port = Some(1716);
        let packet = identity.to_packet().unwrap();
        assert_eq!(packet.get_i64("tcpPort"), Some(1716));
    }

    #[test]
    fn sanitizes_bad_names_but_rejects_bad_ids() {
        let packet = Packet::parse(
            br#"{"id":0,"type":"kdeconnect.identity","body":{
              "deviceId":"9d5b2f1338c94a95ac5eefc0ad2b9d91",
              "deviceName":"my, phone!",
              "deviceType":"phone",
              "protocolVersion":8,
              "incomingCapabilities":[],
              "outgoingCapabilities":[]
            }}"#,
        )
        .unwrap();
        let identity = Identity::from_packet(&packet).unwrap();
        assert_eq!(identity.device_name, "my phone");

        let short_id = Packet::parse(
            br#"{"id":0,"type":"kdeconnect.identity","body":{
              "deviceId":"nope","deviceName":"x","deviceType":"phone","protocolVersion":8}}"#,
        )
        .unwrap();
        assert!(matches!(Identity::from_packet(&short_id), Err(Error::InvalidDeviceId(_))));
    }

    #[test]
    fn identity_requires_a_identity_type() {
        let packet = Packet::parse(br#"{"id":0,"type":"kdeconnect.ping","body":{}}"#).unwrap();
        assert!(Identity::from_packet(&packet).is_err());
    }

    #[test]
    fn capability_names_are_unique_and_round_trip() {
        let mut names: Vec<&str> = Capability::ALL.iter().map(|c| c.as_str()).collect();
        let count = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), count, "duplicate capability names");

        for capability in Capability::ALL {
            assert_eq!(Capability::from_str_opt(capability.as_str()), Some(*capability));
        }
        assert_eq!(Capability::from_str_opt("kdeconnect.nope"), None);
    }

    #[test]
    fn detects_capability_support() {
        let mut identity = sample();
        assert!(identity.supports("kdeconnect.ping"));
        assert!(!identity.supports("kdeconnect.sms.messages"));
        identity.incoming_capabilities = vec![];
        assert!(!identity.supports("kdeconnect.ping"));
    }

    #[test]
    fn consistency_checks_id_and_version() {
        let a = sample();
        assert!(a.consistent_with(&a).is_ok());

        let mut other = a.clone();
        other.protocol_version = 7;
        assert!(a.consistent_with(&other).is_err());

        let mut other = a.clone();
        other.device_id = "0123456789abcdef0123456789abcdef".into();
        assert!(a.consistent_with(&other).is_err());
    }

    #[test]
    fn device_type_icon_names() {
        assert_eq!(DeviceType::new("phone").icon_name(), "phone-symbolic");
        assert_eq!(DeviceType::new("laptop").icon_name(), "laptop-symbolic");
        assert_eq!(DeviceType::new("tablet").icon_name(), "tablet-symbolic");
        assert_eq!(DeviceType::new("tv").icon_name(), "tv-symbolic");
        assert_eq!(DeviceType::new("desktop").icon_name(), "computer-symbolic");
        assert_eq!(DeviceType::new("wat").icon_name(), "computer-symbolic");
        assert_eq!(DeviceType::default(), DeviceType::new("desktop"));
    }

    #[test]
    fn device_type_serializes_as_a_bare_string() {
        let value = serde_json::to_value(DeviceType::new("phone")).unwrap();
        assert_eq!(value, json!("phone"));
        assert_eq!(
            serde_json::from_value::<DeviceType>(json!("phone")).unwrap(),
            DeviceType::new("phone")
        );
    }
}
