//! Connectivity reporting, find-my-phone, SFTP and remote commands.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Signal information for one cellular subscription.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SignalStrength {
    /// Carrier or network name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Radio access technology, e.g. `LTE`, `5G`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_type: Option<String>,
    /// Signal strength as a percentage, 0-100.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal_strength: Option<i64>,
}

/// `kdeconnect.connectivity_report` — cellular signal per subscription.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectivityReport {
    /// Signal information keyed by subscription id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub signal_strengths: BTreeMap<String, SignalStrength>,
}

impl ConnectivityReport {
    /// The strongest reported signal, which is all the indicator needs.
    ///
    /// The numerically lowest subscription id wins, so the choice is stable
    /// when a phone reports several SIMs.
    pub fn primary(&self) -> Option<&SignalStrength> {
        self.signal_strengths
            .iter()
            .min_by_key(|(id, _)| id.parse::<i64>().unwrap_or(i64::MAX))
            .map(|(_, strength)| strength)
    }
}

/// `kdeconnect.connectivity_report.request` — ask for the signal report.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectivityReportRequest {}

/// `kdeconnect.findmyphone.request` — ring the peer.
///
/// The body is normally empty; `silent` is tolerated because some peers
/// include it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FindMyPhoneRequest {
    /// Ring without sound, when the peer supports it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub silent: Option<bool>,
}

/// `kdeconnect.sftp` — how to reach the peer's filesystem.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Sftp {
    /// Port the peer's SFTP server listens on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// Username to mount with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// Password to mount with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    /// Starting path within the exported filesystem.
    ///
    /// Only a fallback: prefer [`Sftp::multi_paths`] when the peer sends it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Folders the peer shares, as absolute paths on the peer.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub multi_paths: Vec<String>,
    /// Names for [`Sftp::multi_paths`], in the same order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub path_names: Vec<String>,
    /// Host to connect to, when the peer overrides the channel address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ip: Option<String>,
    /// Set instead of the fields above when the peer cannot start a server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
}

impl Sftp {
    /// Whether the peer refused to start its SFTP server.
    pub fn is_error(&self) -> bool {
        self.error_message.is_some()
    }

    /// The `sftp://` URI to mount, given the channel's host.
    pub fn uri(&self, host: &str) -> String {
        self.uri_for(host, self.path.as_deref().unwrap_or(""))
    }

    /// The `sftp://` URI for one path on the peer.
    ///
    /// Mounting the server root uses `"/"`, which is what makes the paths in
    /// [`Sftp::multi_paths`] reachable when they live outside
    /// [`Sftp::path`].
    pub fn uri_for(&self, host: &str, path: &str) -> String {
        let host = self.ip.as_deref().unwrap_or(host);
        let user = self.user.as_deref().unwrap_or("");
        let port = self.port.unwrap_or(22);
        let path = path.strip_prefix('/').unwrap_or(path);
        if user.is_empty() {
            format!("sftp://{host}:{port}/{path}")
        } else {
            format!("sftp://{user}@{host}:{port}/{path}")
        }
    }
}

/// `kdeconnect.sftp.request` — ask the peer to start or stop its SFTP server.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SftpRequest {
    /// Ask for a mount point.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_browsing: Option<bool>,
    /// Ask for the mount to be torn down.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_browsing: Option<bool>,
}

impl SftpRequest {
    /// Ask the peer for a mount point.
    pub fn start() -> Self {
        Self { start_browsing: Some(true), stop_browsing: None }
    }

    /// Ask the peer to stop exporting.
    pub fn stop() -> Self {
        Self { start_browsing: None, stop_browsing: Some(true) }
    }
}

/// One entry in a remote command list.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandEntry {
    /// Display name.
    #[serde(default)]
    pub name: String,
    /// Shell command.
    #[serde(default)]
    pub command: String,
}

/// A command list, which the protocol carries either as a JSON object or as a
/// string holding that object's JSON.
///
/// Peers write the string form — the object serialized into a JSON string — but
/// accept both when reading, so braid does the same: it writes the string form
/// and parses either.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CommandList {
    /// A serialized JSON object.
    Encoded(String),
    /// An inline object.
    Structured(BTreeMap<String, CommandEntry>),
}

impl Default for CommandList {
    fn default() -> Self {
        CommandList::Structured(BTreeMap::new())
    }
}

impl CommandList {
    /// A list from a mapping.
    pub fn from_entries(entries: BTreeMap<String, CommandEntry>) -> Self {
        CommandList::Encoded(serde_json::to_string(&entries).unwrap_or_else(|_| "{}".to_string()))
    }

    /// The decoded entries.
    ///
    /// A peer that sends unparseable JSON yields an empty list rather than an
    /// error: a malformed command list must not take down the connection.
    pub fn entries(&self) -> BTreeMap<String, CommandEntry> {
        match self {
            CommandList::Structured(entries) => entries.clone(),
            CommandList::Encoded(encoded) => serde_json::from_str(encoded).unwrap_or_default(),
        }
    }

    /// Whether the list has no usable entries.
    pub fn is_empty(&self) -> bool {
        self.entries().is_empty()
    }
}

/// `kdeconnect.runcommand` — the peer's command list.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunCommandList {
    /// The commands.
    pub command_list: CommandList,
}

/// `kdeconnect.runcommand.request` — ask for the list, or run a command.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunCommandRequest {
    /// The command key to run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Ask for the command list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_command_list: Option<bool>,
    /// Ask the peer to prepare its command set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup: Option<bool>,
    /// Ask the peer to stop the commands it is running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<bool>,
}

impl RunCommandRequest {
    /// Ask the peer for its command list.
    pub fn list() -> Self {
        Self { request_command_list: Some(true), ..Self::default() }
    }

    /// Run a command by key.
    pub fn run(key: impl Into<String>) -> Self {
        Self { key: Some(key.into()), ..Self::default() }
    }

    /// Ask the peer to stop whatever it is running.
    pub fn stop() -> Self {
        Self { stop: Some(true), ..Self::default() }
    }
}

/// `kdeconnect.lock` — the peer's screen lock state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Lock {
    /// Whether the peer's screen is locked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_locked: Option<bool>,
}

/// `kdeconnect.lock.request` — ask for, or change, the peer's lock state.
///
/// A packet carries either `requestLocked` (ask for the current state) or
/// `setLocked` (lock or unlock), never both.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LockRequest {
    /// Ask the peer to report its state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_locked: Option<bool>,
    /// Ask the peer to lock (`true`) or unlock (`false`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub set_locked: Option<bool>,
}

impl LockRequest {
    /// Ask for the current state.
    pub fn state() -> Self {
        Self { request_locked: Some(true), set_locked: None }
    }

    /// Ask the peer to change its state.
    pub fn set(locked: bool) -> Self {
        Self { request_locked: None, set_locked: Some(locked) }
    }
}

/// `kdeconnect.digitizer.session` — start or stop a drawing tablet session.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DigitizerSession {
    /// `start` or `end`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    /// Width of the virtual tablet, in the sender's units.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<i64>,
    /// Height of the virtual tablet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<i64>,
    /// Horizontal resolution in pixels per millimetre.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution_x: Option<i64>,
    /// Vertical resolution in pixels per millimetre.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution_y: Option<i64>,
}

impl DigitizerSession {
    /// Whether this packet starts a session.
    pub fn is_start(&self) -> bool {
        self.action.as_deref() == Some("start")
    }

    /// Whether this packet ends a session.
    pub fn is_end(&self) -> bool {
        self.action.as_deref() == Some("end")
    }
}

/// `kdeconnect.digitizer` — one stylus or finger event.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DigitizerEvent {
    /// Whether the tool is in range.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<bool>,
    /// Whether the tool is touching the surface.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub touching: Option<bool>,
    /// `Pen` or `Rubber`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    /// Absolute X position.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x: Option<f64>,
    /// Absolute Y position.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y: Option<f64>,
    /// Pressure, 0.0 through 1.0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pressure: Option<f64>,
}

/// `kdeconnect.shareinputdevices` — the peer released the shared pointer.
///
/// The wire names keep the peer's original spelling: `releaseDeltax` and
/// `releaseDeltay`, with a lower-case axis letter.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ShareInputDevices {
    /// Horizontal distance from the edge the pointer entered at.
    #[serde(rename = "releaseDeltax", default, skip_serializing_if = "Option::is_none")]
    pub release_delta_x: Option<f64>,
    /// Vertical distance from the edge the pointer entered at.
    #[serde(rename = "releaseDeltay", default, skip_serializing_if = "Option::is_none")]
    pub release_delta_y: Option<f64>,
}

/// `kdeconnect.shareinputdevices.request` — the pointer crossed onto this device.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ShareInputDevicesRequest {
    /// The edge the pointer left through, as a Qt edge flag.
    #[serde(rename = "exitEdge", default, skip_serializing_if = "Option::is_none")]
    pub exit_edge: Option<i64>,
    /// Horizontal offset from the edge.
    #[serde(rename = "deltax", default, skip_serializing_if = "Option::is_none")]
    pub delta_x: Option<f64>,
    /// Vertical offset from the edge.
    #[serde(rename = "deltay", default, skip_serializing_if = "Option::is_none")]
    pub delta_y: Option<f64>,
}

/// `kdeconnect.runcommand.output` — a chunk of a running command's output.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunCommandOutput {
    /// The id of the `kdeconnect.runcommand.request` that started the command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<i64>,
    /// Marks the first packet of a run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_started: Option<bool>,
    /// The command line, sent with the first packet so the peer can show it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Marks a chunk of output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_output: Option<bool>,
    /// Lines written to standard output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdout: Option<Vec<String>>,
    /// Lines written to standard error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr: Option<Vec<String>>,
    /// Marks the final packet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_finished: Option<bool>,
    /// Whether the command exited successfully.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub success: Option<bool>,
    /// The process exit code, when it exited normally.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i64>,
}

/// `kdeconnect.virtualmonitor` — a peer's virtual monitor capabilities.
///
/// The capability flags keep the peer's snake-case spelling (`supports_rdp`,
/// `supports_virt_mon`); only the resolution list is camel-case-free.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct VirtualMonitor {
    /// Resolutions the peer can display, as `{resolution, scale}` objects.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolutions: Option<Vec<VirtualMonitorResolution>>,
    /// Whether the peer can act as an RDP client.
    #[serde(rename = "supports_rdp", default, skip_serializing_if = "Option::is_none")]
    pub supports_rdp: Option<bool>,
    /// Whether the peer can host a virtual monitor.
    #[serde(rename = "supports_virt_mon", default, skip_serializing_if = "Option::is_none")]
    pub supports_virt_mon: Option<bool>,
    /// Set when the peer could not start the monitor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<String>,
}

/// One resolution a virtual monitor can use.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct VirtualMonitorResolution {
    /// `WIDTHxHEIGHT`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<String>,
    /// Display scale factor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scale: Option<f64>,
}

/// `kdeconnect.virtualmonitor.request` — connection details for a virtual monitor.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VirtualMonitorRequest {
    /// `rdp` or `vnc`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    /// Username to connect with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// Password to connect with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    /// Port the server listens on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connectivity_picks_the_lowest_subscription() {
        let mut report = ConnectivityReport::default();
        report.signal_strengths.insert(
            "1".into(),
            SignalStrength {
                name: Some("Second".into()),
                network_type: Some("5G".into()),
                signal_strength: Some(90),
            },
        );
        report.signal_strengths.insert(
            "0".into(),
            SignalStrength {
                name: Some("First".into()),
                network_type: Some("LTE".into()),
                signal_strength: Some(40),
            },
        );
        let primary = report.primary().unwrap();
        assert_eq!(primary.name.as_deref(), Some("First"));
        assert_eq!(primary.signal_strength, Some(40));

        assert!(ConnectivityReport::default().primary().is_none());
    }

    #[test]
    fn connectivity_uses_camel_case_and_skips_empty_maps() {
        let mut report = ConnectivityReport::default();
        assert_eq!(serde_json::to_value(&report).unwrap(), serde_json::json!({}));

        report.signal_strengths.insert(
            "0".into(),
            SignalStrength {
                network_type: Some("LTE".into()),
                signal_strength: Some(50),
                ..SignalStrength::default()
            },
        );
        assert_eq!(
            serde_json::to_value(&report).unwrap(),
            serde_json::json!({"signalStrengths": {"0": {"networkType": "LTE", "signalStrength": 50}}})
        );
    }

    #[test]
    fn find_my_phone_has_an_empty_body_by_default() {
        assert_eq!(
            serde_json::to_value(FindMyPhoneRequest::default()).unwrap(),
            serde_json::json!({})
        );
        assert_eq!(
            serde_json::to_value(ConnectivityReportRequest::default()).unwrap(),
            serde_json::json!({})
        );
    }

    #[test]
    fn sftp_builds_a_uri_and_spots_errors() {
        let mut sftp = Sftp {
            port: Some(1739),
            user: Some("u".into()),
            password: Some("p".into()),
            path: Some("/sdcard".into()),
            ..Sftp::default()
        };
        assert_eq!(sftp.uri("10.0.0.5"), "sftp://u@10.0.0.5:1739/sdcard");
        assert!(!sftp.is_error());

        sftp.ip = Some("10.0.0.9".into());
        sftp.user = None;
        sftp.path = None;
        assert_eq!(sftp.uri("10.0.0.5"), "sftp://10.0.0.9:1739/");
        assert_eq!(sftp.uri_for("10.0.0.5", "/"), "sftp://10.0.0.9:1739/");
        assert_eq!(
            sftp.uri_for("10.0.0.5", "/storage/emulated/0"),
            "sftp://10.0.0.9:1739/storage/emulated/0"
        );

        sftp.error_message = Some("no".into());
        assert!(sftp.is_error());
    }

    #[test]
    fn sftp_shared_folders_use_camel_case() {
        let sftp: Sftp = serde_json::from_value(serde_json::json!({
            "port": 1739,
            "multiPaths": ["/storage/emulated/0", "/storage/0000-0000"],
            "pathNames": ["All files", "SD Card"],
        }))
        .unwrap();

        assert_eq!(sftp.multi_paths, ["/storage/emulated/0", "/storage/0000-0000"]);
        assert_eq!(sftp.path_names, ["All files", "SD Card"]);
        assert_eq!(
            serde_json::to_value(&sftp).unwrap()["multiPaths"],
            serde_json::json!(["/storage/emulated/0", "/storage/0000-0000"])
        );
    }

    #[test]
    fn sftp_requests_use_camel_case() {
        assert_eq!(
            serde_json::to_value(SftpRequest::start()).unwrap(),
            serde_json::json!({"startBrowsing": true})
        );
        assert_eq!(
            serde_json::to_value(SftpRequest::stop()).unwrap(),
            serde_json::json!({"stopBrowsing": true})
        );
    }

    #[test]
    fn command_lists_round_trip_through_the_string_form() {
        let mut entries = BTreeMap::new();
        entries.insert(
            "lock".to_string(),
            CommandEntry { name: "Lock".into(), command: "loginctl lock-session".into() },
        );

        let list = CommandList::from_entries(entries.clone());
        let RunCommandList { command_list } = RunCommandList { command_list: list.clone() };
        let json = serde_json::to_value(&RunCommandList { command_list }).unwrap();
        let encoded = json["commandList"].as_str().unwrap();
        assert!(encoded.contains("loginctl lock-session"));

        assert_eq!(list.entries(), entries);
        assert!(!list.is_empty());
        assert!(CommandList::from_entries(BTreeMap::new()).is_empty());
    }

    #[test]
    fn command_lists_accept_the_object_form() {
        let json = serde_json::json!({
            "commandList": {"a": {"name": "A", "command": "true"}}
        });
        let parsed: RunCommandList = serde_json::from_value(json).unwrap();
        assert_eq!(parsed.command_list.entries()["a"].command, "true");
    }

    #[test]
    fn unparseable_command_lists_yield_nothing() {
        let list = CommandList::Encoded("not json".into());
        assert!(list.is_empty());
        assert!(list.entries().is_empty());
    }

    #[test]
    fn run_command_request_shapes() {
        assert_eq!(
            serde_json::to_value(RunCommandRequest::list()).unwrap(),
            serde_json::json!({"requestCommandList": true})
        );
        assert_eq!(
            serde_json::to_value(RunCommandRequest::run("lock")).unwrap(),
            serde_json::json!({"key": "lock"})
        );
    }
}
