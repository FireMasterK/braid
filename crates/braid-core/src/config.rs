//! On-disk configuration: this device's identity and plugin settings.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::services::LocalCommand;

/// The KDE Connect protocol version braid speaks.
pub const PROTOCOL_VERSION: i32 = 8;

/// UDP port used for discovery broadcasts, fixed by the protocol.
pub const DISCOVERY_PORT: u16 = 1716;

/// First port used for payload transfers.
pub const TRANSFER_PORT_START: u16 = 1739;

/// Last port used for payload transfers.
pub const TRANSFER_PORT_END: u16 = 1764;

/// The default TCP listener port.
pub const DEFAULT_LISTEN_PORT: u16 = 1716;

/// The kind of device braid is running on, as advertised to peers.
///
/// Serialised as a bare string rather than a serde enum because `toml` refuses
/// to serialize externally tagged enums as scalar values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DeviceKind {
    /// A phone.
    Phone,
    /// A tablet.
    Tablet,
    /// A laptop.
    Laptop,
    /// A desktop.
    #[default]
    Desktop,
}

impl DeviceKind {
    /// The wire value used in the identity packet's `deviceType` field.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Phone => "phone",
            Self::Tablet => "tablet",
            Self::Laptop => "laptop",
            Self::Desktop => "desktop",
        }
    }

    /// Parse a wire value, defaulting to desktop.
    pub fn from_str_opt(value: &str) -> Self {
        match value {
            "phone" => Self::Phone,
            "tablet" => Self::Tablet,
            "laptop" => Self::Laptop,
            _ => Self::Desktop,
        }
    }
}

impl std::fmt::Display for DeviceKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for DeviceKind {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for DeviceKind {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Ok(Self::from_str_opt(&value))
    }
}

/// This device's identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceConfig {
    /// 32 hexadecimal characters, unique per installation.
    pub id: String,
    /// The name shown to other devices.
    pub name: String,
    /// The kind of device.
    #[serde(default)]
    pub kind: DeviceKind,
}

impl DeviceConfig {
    /// Generate a fresh identity with a random id.
    pub fn generate() -> Self {
        let id = crate::random::uuid_v4().simple().to_string();
        Self { id, name: hostname(), kind: DeviceKind::Desktop }
    }

    /// Validate the identity before it is written to disk.
    pub fn validate(&self) -> Result<()> {
        if !braid_proto::validate_device_id(&self.id) {
            anyhow::bail!("invalid device id {:?}", self.id);
        }
        if !braid_proto::validate_device_name(&self.name) {
            anyhow::bail!("invalid device name {:?}", self.name);
        }
        Ok(())
    }
}

/// What to do with the desktop's output volume when a call event starts.
///
/// The same action type covers both call phases: `ringing_volume` while the
/// phone rings and `talking_volume` once the call is answered.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VolumeAction {
    /// Leave the volume alone.
    #[default]
    Nothing,
    /// Lower it to a quiet level, remembering the previous level.
    Lower,
    /// Mute it, remembering that a call muted it.
    Mute,
    /// Put back whatever a previous event changed.
    Restore,
}

impl VolumeAction {
    /// The name used on the wire, in `config.toml` and on the bus.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Nothing => "nothing",
            Self::Lower => "lower",
            Self::Mute => "mute",
            Self::Restore => "restore",
        }
    }

    /// Parse [`Self::as_str`], accepting the spellings a user may type.
    pub fn from_wire(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "nothing" | "none" | "ignore" => Some(Self::Nothing),
            "lower" | "lowered" | "quiet" => Some(Self::Lower),
            "mute" | "muted" => Some(Self::Mute),
            "restore" | "reset" => Some(Self::Restore),
            _ => None,
        }
    }
}

/// How a call should affect desktop media and audio.
///
/// The defaults lower the volume while ringing, then mute the speakers and
/// microphone, pause media and mute the microphone once the call is answered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TelephonyConfig {
    /// What to do with the output volume while the phone is ringing.
    pub ringing_volume: VolumeAction,
    /// Whether to pause local media while the phone is ringing.
    pub ringing_pause: bool,
    /// What to do with the output volume while a call is in progress.
    pub talking_volume: VolumeAction,
    /// Whether to mute the microphone while a call is in progress.
    pub talking_microphone: bool,
    /// Whether to pause local media while a call is in progress.
    pub talking_pause: bool,
}

impl Default for TelephonyConfig {
    fn default() -> Self {
        Self {
            ringing_volume: VolumeAction::Lower,
            ringing_pause: false,
            talking_volume: VolumeAction::Mute,
            talking_microphone: true,
            talking_pause: true,
        }
    }
}

/// The call policy that applies to each device.
///
/// A phone without an override follows the global section, so one change in the
/// preferences applies everywhere until a single phone is given its own policy.
/// Per-device policies matter because a work phone and a personal one rarely
/// want the same treatment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CallPolicies {
    global: TelephonyConfig,
    overrides: BTreeMap<String, TelephonyConfig>,
}

impl CallPolicies {
    /// The policy built from configuration.
    pub fn new(global: TelephonyConfig, overrides: BTreeMap<String, TelephonyConfig>) -> Self {
        Self { global, overrides }
    }

    /// The policy every phone without an override follows.
    pub fn global(&self) -> &TelephonyConfig {
        &self.global
    }

    /// The policy one phone follows.
    pub fn for_device(&self, device_id: &str) -> TelephonyConfig {
        self.overrides.get(device_id).cloned().unwrap_or_else(|| self.global.clone())
    }

    /// The override for one phone, when it has one.
    pub fn override_for(&self, device_id: &str) -> Option<&TelephonyConfig> {
        self.overrides.get(device_id)
    }

    /// Replace the default policy.
    pub fn set_global(&mut self, config: TelephonyConfig) {
        self.global = config;
    }

    /// Give one phone its own policy, or drop it back to the default.
    pub fn set_device(&mut self, device_id: &str, config: Option<TelephonyConfig>) {
        match config {
            Some(config) => {
                self.overrides.insert(device_id.to_owned(), config);
            }
            None => {
                self.overrides.remove(device_id);
            }
        }
    }
}

/// Which direction clipboard text flows between this desktop and a phone.
///
/// Sending and receiving are separate switches, so a desktop can push its
/// clipboard without also pulling the phone's. Braid keeps them next to the
/// plugin switch because the plugin is shared by every phone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClipboardConfig {
    /// Send text copied on this desktop to connected phones.
    pub send: bool,
    /// Put text a phone copied onto this desktop's clipboard.
    pub receive: bool,
    /// Share the clipboard as soon as a phone connects, so both sides start
    /// from the same content instead of waiting for the next copy.
    pub sync_on_connect: bool,
    /// Share copied images and files, not just text.
    pub share_files: bool,
    /// Largest image or file sent or accepted, in megabytes.
    ///
    /// 50 MB by default, a ceiling compatible with clipboard peers.
    pub max_file_size_mb: u32,
}

impl Default for ClipboardConfig {
    fn default() -> Self {
        // Synchronisation is the point of the plugin, so a fresh installation
        // shares in both directions. `sync_on_connect` only matters while
        // `send` is on.
        Self {
            send: true,
            receive: true,
            sync_on_connect: true,
            share_files: true,
            max_file_size_mb: 50,
        }
    }
}

/// Everything braid reads from or writes to `~/.config/braid`.
#[derive(Debug, Clone)]
pub struct Config {
    /// This device's identity.
    pub device: DeviceConfig,
    /// Directory holding `config.toml`, certificates and trusted devices.
    pub config_dir: PathBuf,
    /// TCP port the listener binds.
    pub listen_port: u16,
    /// Per-plugin enabled flags, keyed by plugin id.
    pub plugins: BTreeMap<String, bool>,
    /// Commands the `runcommand` plugin offers to peers.
    pub commands: Vec<LocalCommand>,
    /// Whether braid announces itself on the network. Incoming connections are
    /// still accepted while this is off.
    pub discoverable: bool,
    /// How calls affect desktop media and audio.
    pub telephony: TelephonyConfig,
    /// Call policies for phones that should not follow [`Self::telephony`],
    /// keyed by device id.
    pub telephony_overrides: BTreeMap<String, TelephonyConfig>,
    /// How clipboard text is shared with phones.
    pub clipboard: ClipboardConfig,
}

/// The serialised form of `config.toml`.
#[derive(Debug, Serialize, Deserialize)]
struct ConfigFile {
    device: DeviceConfig,
    #[serde(default = "default_listen_port")]
    listen_port: u16,
    #[serde(default)]
    plugins: BTreeMap<String, bool>,
    #[serde(default = "crate::services::default_commands")]
    commands: Vec<LocalCommand>,
    #[serde(default = "default_discoverable")]
    discoverable: bool,
    #[serde(default)]
    telephony: TelephonyConfig,
    #[serde(default)]
    telephony_overrides: BTreeMap<String, TelephonyConfig>,
    #[serde(default)]
    clipboard: ClipboardConfig,
}

fn default_discoverable() -> bool {
    true
}

fn default_listen_port() -> u16 {
    DEFAULT_LISTEN_PORT
}

impl Default for ConfigFile {
    fn default() -> Self {
        Self {
            device: DeviceConfig::generate(),
            listen_port: DEFAULT_LISTEN_PORT,
            plugins: BTreeMap::new(),
            commands: crate::services::default_commands(),
            discoverable: true,
            telephony: TelephonyConfig::default(),
            telephony_overrides: BTreeMap::new(),
            clipboard: ClipboardConfig::default(),
        }
    }
}

impl Config {
    /// Load `config.toml`, creating it (and this device's identity) on first run.
    pub async fn load_or_create() -> Result<Self> {
        Self::load_or_create_in(config_dir()).await
    }

    /// Load configuration from `dir`, creating it when missing.
    ///
    /// Tests pass a temporary directory here; the default is
    /// `$XDG_CONFIG_HOME/braid`.
    pub async fn load_or_create_in(dir: impl Into<PathBuf>) -> Result<Self> {
        let config_dir = dir.into();
        let path = config_dir.join("config.toml");

        let file = match tokio::fs::read_to_string(&path).await {
            Ok(contents) => toml::from_str::<ConfigFile>(&contents)
                .with_context(|| format!("parsing {}", path.display()))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => ConfigFile::default(),
            Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
        };

        // A hand-edited file can hold an id the wire protocol rejects; repairing
        // it here keeps every later validation simple.
        let mut file = file;
        if file.device.validate().is_err() {
            tracing::warn!("repairing an invalid device identity in {}", path.display());
            file.device = DeviceConfig::generate();
        }

        let config = Self {
            device: file.device,
            config_dir,
            listen_port: file.listen_port,
            plugins: file.plugins,
            commands: file.commands,
            discoverable: file.discoverable,
            telephony: file.telephony,
            telephony_overrides: file.telephony_overrides,
            clipboard: file.clipboard,
        };
        config.save().await?;
        Ok(config)
    }

    /// Write `config.toml` back to disk.
    pub async fn save(&self) -> Result<()> {
        tokio::fs::create_dir_all(&self.config_dir)
            .await
            .with_context(|| format!("creating {}", self.config_dir.display()))?;

        let file = ConfigFile {
            device: self.device.clone(),
            listen_port: self.listen_port,
            plugins: self.plugins.clone(),
            commands: self.commands.clone(),
            discoverable: self.discoverable,
            telephony: self.telephony.clone(),
            telephony_overrides: self.telephony_overrides.clone(),
            clipboard: self.clipboard.clone(),
        };
        let contents = toml::to_string_pretty(&file)?;
        let path = self.config_dir.join("config.toml");

        // Write to a sibling then rename, so a crash cannot leave a truncated
        // file that would regenerate the device id and break every pairing.
        let temporary = self.config_dir.join("config.toml.tmp");
        tokio::fs::write(&temporary, contents).await?;
        tokio::fs::rename(&temporary, &path).await?;
        Ok(())
    }

    /// This device's id.
    pub fn device_id(&self) -> &str {
        &self.device.id
    }

    /// The plugin's enabled flag, defaulting to enabled.
    pub fn plugin_enabled(&self, id: &str) -> bool {
        self.plugins.get(id).copied().unwrap_or(true)
    }

    /// Turn a plugin on or off.
    pub fn set_plugin_enabled(&mut self, id: &str, enabled: bool) {
        self.plugins.insert(id.to_owned(), enabled);
    }

    /// The call policy each device follows.
    pub fn call_policies(&self) -> CallPolicies {
        CallPolicies::new(self.telephony.clone(), self.telephony_overrides.clone())
    }

    /// Replace the default call policy, used by every phone without an
    /// override.
    pub fn set_call_policy(&mut self, config: TelephonyConfig) {
        self.telephony = config;
    }

    /// Give one phone its own call policy, or drop it when `config` is `None`.
    pub fn set_call_policy_for(&mut self, device_id: &str, config: Option<TelephonyConfig>) {
        match config {
            Some(config) => {
                self.telephony_overrides.insert(device_id.to_owned(), config);
            }
            None => {
                self.telephony_overrides.remove(device_id);
            }
        }
    }

    /// Path of this device's certificate.
    pub fn certificate_path(&self) -> PathBuf {
        self.config_dir.join("certificate.pem")
    }

    /// Path of this device's private key. The file mode is `0600`.
    pub fn private_key_path(&self) -> PathBuf {
        self.config_dir.join("private_key.pem")
    }

    /// Directory holding one TOML file per trusted device.
    pub fn devices_dir(&self) -> PathBuf {
        self.config_dir.join("devices")
    }

    /// Path of the contacts and SMS database.
    pub fn database_path(&self) -> PathBuf {
        self.config_dir.join("messages.sqlite")
    }

    /// Path of the SFTP mountpoint root.
    pub fn mounts_dir(&self) -> PathBuf {
        self.config_dir.join("mounts")
    }

    /// Path of the directory incoming payloads are written to.
    pub fn download_dir(&self) -> PathBuf {
        dirs::download_dir()
            .or_else(|| dirs::home_dir().map(|home| home.join("Downloads")))
            .unwrap_or_else(|| self.config_dir.join("downloads"))
    }
}

/// `$XDG_CONFIG_HOME/braid`, falling back to `~/.config/braid`.
pub fn config_dir() -> PathBuf {
    dirs::config_dir()
        .or_else(|| dirs::home_dir().map(|home| home.join(".config")))
        .unwrap_or_else(|| PathBuf::from(".config"))
        .join("braid")
}

/// `$XDG_RUNTIME_DIR/braid`, used for sockets and lock files.
pub fn runtime_dir() -> PathBuf {
    dirs::runtime_dir().unwrap_or_else(std::env::temp_dir).join("braid")
}

/// The machine's hostname, or `Braid` when it cannot be determined.
pub fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .or_else(|_| std::fs::read_to_string("/etc/hostname"))
        .map(|name| name.trim().to_string())
        .ok()
        .filter(|name| !name.is_empty())
        .map(|name| braid_proto::sanitize_device_name(&name))
        .unwrap_or_else(|| "Braid".to_string())
}

/// Whether `dir` is inside braid's own configuration directory.
pub fn is_under_config(dir: &Path) -> bool {
    dir.starts_with(config_dir())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn creates_a_config_with_a_valid_identity() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::load_or_create_in(dir.path()).await.unwrap();
        config.device.validate().unwrap();
        assert_eq!(config.device.id.len(), 32);
        assert!(config.device.id.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(config.listen_port, DEFAULT_LISTEN_PORT);
        assert!(config.plugin_enabled("ping"));
    }

    #[tokio::test]
    async fn reloading_keeps_the_same_identity() {
        let dir = tempfile::tempdir().unwrap();
        let first = Config::load_or_create_in(dir.path()).await.unwrap();

        let mut second = Config::load_or_create_in(dir.path()).await.unwrap();
        assert_eq!(first.device.id, second.device.id);

        second.set_plugin_enabled("ping", false);
        second.save().await.unwrap();

        let third = Config::load_or_create_in(dir.path()).await.unwrap();
        assert_eq!(third.device.id, first.device.id);
        assert!(!third.plugin_enabled("ping"));
        assert!(third.plugin_enabled("battery"));
    }

    #[tokio::test]
    async fn repairs_an_invalid_device_id() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            "[device]\nid = \"nope\"\nname = \"bad\"\nkind = \"desktop\"\n",
        )
        .unwrap();

        let config = Config::load_or_create_in(dir.path()).await.unwrap();
        assert_eq!(config.device.id.len(), 32);
        config.device.validate().unwrap();
    }

    #[tokio::test]
    async fn per_device_call_policies_survive_a_reload() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::load_or_create_in(dir.path()).await.unwrap();
        assert_eq!(config.call_policies().for_device("phone-a"), TelephonyConfig::default());

        let custom = TelephonyConfig {
            ringing_volume: VolumeAction::Mute,
            ringing_pause: true,
            talking_volume: VolumeAction::Lower,
            talking_microphone: false,
            talking_pause: false,
        };
        config.set_call_policy_for("phone-b", Some(custom.clone()));
        config.save().await.unwrap();

        let reloaded = Config::load_or_create_in(dir.path()).await.unwrap();
        let policies = reloaded.call_policies();
        assert_eq!(policies.for_device("phone-a"), TelephonyConfig::default());
        assert_eq!(policies.for_device("phone-b"), custom);
        assert_eq!(policies.global(), &TelephonyConfig::default());

        // Dropping the override falls back to the default.
        let mut reloaded = reloaded;
        reloaded.set_call_policy_for("phone-b", None);
        reloaded.save().await.unwrap();

        let cleared = Config::load_or_create_in(dir.path()).await.unwrap();
        assert_eq!(cleared.call_policies().for_device("phone-b"), TelephonyConfig::default());
        assert!(cleared.call_policies().override_for("phone-b").is_none());
    }

    #[test]
    fn volume_actions_round_trip_through_the_wire() {
        for action in
            [VolumeAction::Nothing, VolumeAction::Lower, VolumeAction::Mute, VolumeAction::Restore]
        {
            assert_eq!(VolumeAction::from_wire(action.as_str()), Some(action));
        }
        assert_eq!(VolumeAction::from_wire("MUTE"), Some(VolumeAction::Mute));
        assert_eq!(VolumeAction::from_wire("nonsense"), None);
    }

    #[derive(Debug, Serialize, Deserialize, PartialEq)]
    struct Wrapper {
        kind: DeviceKind,
    }

    #[test]
    fn device_kinds_round_trip() {
        for kind in [DeviceKind::Phone, DeviceKind::Tablet, DeviceKind::Laptop, DeviceKind::Desktop]
        {
            let encoded = toml::to_string(&Wrapper { kind }).unwrap();
            assert_eq!(encoded.trim(), format!("kind = \"{}\"", kind.as_str()));
            let decoded: Wrapper = toml::from_str(&encoded).unwrap();
            assert_eq!(kind, decoded.kind);
        }
    }

    #[test]
    fn unknown_device_kinds_fall_back_to_desktop() {
        let wrapper: Wrapper = toml::from_str("kind = \"toaster\"").unwrap();
        assert_eq!(wrapper.kind, DeviceKind::Desktop);
    }

    #[test]
    fn telephony_defaults() {
        let telephony = TelephonyConfig::default();
        assert_eq!(telephony.ringing_volume, VolumeAction::Lower);
        assert!(!telephony.ringing_pause);
        assert_eq!(telephony.talking_volume, VolumeAction::Mute);
        assert!(telephony.talking_microphone);
        assert!(telephony.talking_pause);
    }

    #[tokio::test]
    async fn a_partial_telephony_section_keeps_the_other_defaults() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            "[device]\nid = \"0123456789abcdef0123456789abcdef\"\nname = \"host\"\n\n[telephony]\nringing_pause = true\n",
        )
        .unwrap();

        let config = Config::load_or_create_in(dir.path()).await.unwrap();
        assert!(config.telephony.ringing_pause);
        // Members the file did not mention still keep their defaults.
        assert_eq!(config.telephony.ringing_volume, VolumeAction::Lower);
        assert_eq!(config.telephony.talking_volume, VolumeAction::Mute);
        assert!(config.telephony.talking_pause);
    }

    #[test]
    fn clipboard_sync_is_on_by_default() {
        let clipboard = ClipboardConfig::default();
        assert!(clipboard.send);
        assert!(clipboard.receive);
        assert!(clipboard.sync_on_connect);
    }

    #[tokio::test]
    async fn a_partial_clipboard_section_keeps_the_other_defaults() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            "[device]\nid = \"0123456789abcdef0123456789abcdef\"\nname = \"host\"\n\n[clipboard]\nreceive = false\n",
        )
        .unwrap();

        let config = Config::load_or_create_in(dir.path()).await.unwrap();
        assert!(!config.clipboard.receive);
        assert!(config.clipboard.send);
        assert!(config.clipboard.sync_on_connect);
    }

    #[tokio::test]
    async fn clipboard_settings_survive_a_reload() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::load_or_create_in(dir.path()).await.unwrap();
        config.clipboard = ClipboardConfig {
            send: true,
            receive: false,
            sync_on_connect: false,
            ..Default::default()
        };
        config.save().await.unwrap();

        let reloaded = Config::load_or_create_in(dir.path()).await.unwrap();
        assert_eq!(reloaded.clipboard, config.clipboard);
    }

    #[test]
    fn volume_actions_use_lowercase_spellings() {
        assert_eq!(serde_json::to_value(VolumeAction::Lower).unwrap(), serde_json::json!("lower"));
        assert_eq!(serde_json::to_value(VolumeAction::Mute).unwrap(), serde_json::json!("mute"));
        assert_eq!(
            serde_json::to_value(VolumeAction::Nothing).unwrap(),
            serde_json::json!("nothing")
        );
        assert_eq!(
            serde_json::from_value::<VolumeAction>(serde_json::json!("restore")).unwrap(),
            VolumeAction::Restore
        );
    }

    #[test]
    fn hostname_is_never_empty() {
        assert!(!hostname().is_empty());
    }
}
