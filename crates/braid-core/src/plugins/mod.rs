//! The protocol plugins.
//!
//! Each module implements one capability family. `register_enabled` is the
//! single place that maps a plugin id to its constructor, so a new plugin only
//! has to be added there and to this module list.

pub mod battery;
pub mod clipboard;
pub mod connectivity;
pub mod contacts;
pub mod digitizer;
pub mod findmyphone;
pub mod input;
pub mod lock;
pub mod mpris;
pub(crate) mod mpris_art;
pub mod notification;
pub mod ping;
pub mod runcommand;
pub mod sftp;
pub mod share;
pub mod shareinput;
pub mod sms;
pub mod systemvolume;
pub mod telephony;
pub mod virtualmonitor;

use crate::config::Config;
use crate::plugin::Plugin;
use crate::plugin_registry::PluginRegistry;

/// Add every plugin the configuration enables.
pub fn register_enabled(registry: &mut PluginRegistry, config: &Config) {
    register(registry, config, ping::PingPlugin);
    register(registry, config, battery::BatteryPlugin);
    register(registry, config, clipboard::ClipboardPlugin::new());
    register(registry, config, connectivity::ConnectivityPlugin);
    register(registry, config, findmyphone::FindMyPhonePlugin);
    register(registry, config, lock::LockPlugin::default());
    register(registry, config, share::SharePlugin);
    register(registry, config, shareinput::ShareInputPlugin::default());
    register(registry, config, digitizer::DigitizerPlugin::default());
    register(registry, config, notification::NotificationPlugin::new());
    register(registry, config, mpris::MprisPlugin::new());
    register(registry, config, runcommand::RunCommandPlugin::default());
    register(registry, config, systemvolume::SystemVolumePlugin::new());
    register(registry, config, input::MousepadPlugin);
    register(registry, config, input::PresenterPlugin::default());
    register(registry, config, sftp::SftpPlugin::new());
    register(registry, config, contacts::ContactsPlugin::new());
    register(registry, config, sms::SmsPlugin::default());
    register(registry, config, telephony::TelephonyPlugin::new());
    register(registry, config, virtualmonitor::VirtualMonitorPlugin::default());
}

fn register<P: Plugin + 'static>(registry: &mut PluginRegistry, config: &Config, plugin: P) {
    let metadata = plugin.metadata();
    let enabled = config.plugins.get(metadata.id).copied().unwrap_or(metadata.default_enabled);
    if enabled {
        registry.register(plugin);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_plugin_is_registered_by_default() {
        let config = Config {
            device: crate::config::DeviceConfig::generate(),
            config_dir: std::env::temp_dir().join("braid-plugins"),
            listen_port: crate::config::DEFAULT_LISTEN_PORT,
            plugins: Default::default(),
            commands: crate::services::default_commands(),
            discoverable: true,
            telephony: crate::config::TelephonyConfig::default(),
            telephony_overrides: Default::default(),
            clipboard: crate::config::ClipboardConfig::default(),
        };
        let registry = PluginRegistry::builtin(&config);
        let ids: Vec<&str> = registry.metadata().iter().map(|meta| meta.id).collect();
        for expected in [
            "ping",
            "battery",
            "clipboard",
            "connectivity_report",
            "findmyphone",
            "lock",
            "share",
            "shareinputdevices",
            "digitizer",
            "notification",
            "mpris",
            "runcommand",
            "systemvolume",
            "mousepad",
            "presenter",
            "sftp",
            "contacts",
            "sms",
            "telephony",
            "virtualmonitor",
        ] {
            assert!(ids.contains(&expected), "missing plugin {expected}");
        }
    }

    #[test]
    fn a_disabled_plugin_is_not_registered() {
        let mut config = Config {
            device: crate::config::DeviceConfig::generate(),
            config_dir: std::env::temp_dir().join("braid-plugins"),
            listen_port: crate::config::DEFAULT_LISTEN_PORT,
            plugins: Default::default(),
            commands: crate::services::default_commands(),
            discoverable: true,
            telephony: crate::config::TelephonyConfig::default(),
            telephony_overrides: Default::default(),
            clipboard: crate::config::ClipboardConfig::default(),
        };
        config.set_plugin_enabled("ping", false);
        let registry = PluginRegistry::builtin(&config);
        assert!(!registry.is_enabled("ping"));
        assert!(registry.is_enabled("battery"));
    }
}
