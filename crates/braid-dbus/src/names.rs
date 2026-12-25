//! Names this project puts on the session bus.
//!
//! Everything the daemon exports lives under `/dev/braid/`, so the extension,
//! the application and the CLI can discover it from one well-known name
//! without a configuration file in between.

/// The daemon's well-known bus name.
pub const BUS_NAME: &str = "dev.braid.Daemon";

/// Where the daemon exports `dev.braid.Daemon1`.
pub const DAEMON_PATH: &str = "/dev/braid/Daemon";

/// Prefix of every device object, which is `/dev/braid/device/<device id>`.
pub const DEVICE_PATH_PREFIX: &str = "/dev/braid/device/";

/// The root of the object tree, for `ObjectManager` clients.
pub const OBJECT_PATH_ROOT: &str = "/dev/braid";

/// The bus name the GNOME Shell extension claims.
pub const SHELL_BUS_NAME: &str = "dev.braid.Shell";

/// Where the Shell extension exports `dev.braid.Shell1`.
pub const SHELL_PATH: &str = "/dev/braid/Shell";

/// The configuration interface, as declared in `data/dev.braid.Daemon.xml`.
pub const DAEMON_INTERFACE: &str = "dev.braid.Daemon1";
/// The per-device interface.
pub const DEVICE_INTERFACE: &str = "dev.braid.Device1";
/// The interface the GNOME Shell extension exports.
pub const SHELL_INTERFACE: &str = "dev.braid.Shell1";

/// The object path for a device.
pub fn device_path(device_id: &str) -> String {
    format!("{DEVICE_PATH_PREFIX}{device_id}")
}

/// The device id in an object path, when the path names a device.
pub fn device_id_from_path(path: &str) -> Option<&str> {
    path.strip_prefix(DEVICE_PATH_PREFIX).filter(|id| !id.is_empty() && !id.contains('/'))
}

/// The D-Bus interface a plugin is exported under.
///
/// Plugin ids are the protocol capability family (`systemvolume`), interface
/// names are the public API (`SystemVolume1`). Presenter events ride on the
/// mousepad interface, exactly as they do on the wire.
pub fn plugin_interface(plugin_id: &str) -> Option<&'static str> {
    Some(match plugin_id {
        "ping" => "dev.braid.Plugin.Ping1",
        "battery" => "dev.braid.Plugin.Battery1",
        "share" => "dev.braid.Plugin.Share1",
        "shareinputdevices" => "dev.braid.Plugin.ShareInputDevices1",
        "digitizer" => "dev.braid.Plugin.Digitizer1",
        "clipboard" => "dev.braid.Plugin.Clipboard1",
        "notification" => "dev.braid.Plugin.Notifications1",
        "findmyphone" => "dev.braid.Plugin.FindMyPhone1",
        "lock" => "dev.braid.Plugin.Lock1",
        "mpris" => "dev.braid.Plugin.Mpris1",
        "runcommand" => "dev.braid.Plugin.RunCommand1",
        "systemvolume" => "dev.braid.Plugin.SystemVolume1",
        "connectivity_report" => "dev.braid.Plugin.Connectivity1",
        "mousepad" | "presenter" => "dev.braid.Plugin.Mousepad1",
        "sftp" => "dev.braid.Plugin.Sftp1",
        "contacts" => "dev.braid.Plugin.Contacts1",
        "sms" => "dev.braid.Plugin.Sms1",
        "telephony" => "dev.braid.Plugin.Telephony1",
        "virtualmonitor" => "dev.braid.Plugin.VirtualMonitor1",
        _ => return None,
    })
}

/// The plugin id an interface name belongs to.
pub fn plugin_id_for_interface(interface: &str) -> Option<&'static str> {
    Some(match interface {
        "dev.braid.Plugin.Ping1" => "ping",
        "dev.braid.Plugin.Battery1" => "battery",
        "dev.braid.Plugin.Share1" => "share",
        "dev.braid.Plugin.ShareInputDevices1" => "shareinputdevices",
        "dev.braid.Plugin.Digitizer1" => "digitizer",
        "dev.braid.Plugin.Clipboard1" => "clipboard",
        "dev.braid.Plugin.Notifications1" => "notification",
        "dev.braid.Plugin.FindMyPhone1" => "findmyphone",
        "dev.braid.Plugin.Lock1" => "lock",
        "dev.braid.Plugin.Mpris1" => "mpris",
        "dev.braid.Plugin.RunCommand1" => "runcommand",
        "dev.braid.Plugin.SystemVolume1" => "systemvolume",
        "dev.braid.Plugin.Connectivity1" => "connectivity_report",
        "dev.braid.Plugin.Mousepad1" => "mousepad",
        "dev.braid.Plugin.Sftp1" => "sftp",
        "dev.braid.Plugin.Contacts1" => "contacts",
        "dev.braid.Plugin.Sms1" => "sms",
        "dev.braid.Plugin.Telephony1" => "telephony",
        "dev.braid.Plugin.VirtualMonitor1" => "virtualmonitor",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_paths_round_trip() {
        let id = "0123456789abcdef0123456789abcdef";
        let path = device_path(id);
        assert_eq!(path, "/dev/braid/device/0123456789abcdef0123456789abcdef");
        assert_eq!(device_id_from_path(&path), Some(id));
        assert_eq!(device_id_from_path("/dev/braid/Daemon"), None);
        assert_eq!(device_id_from_path(DEVICE_PATH_PREFIX), None);
    }

    #[test]
    fn every_plugin_maps_to_one_interface() {
        for id in [
            "ping",
            "battery",
            "share",
            "shareinputdevices",
            "clipboard",
            "notification",
            "findmyphone",
            "lock",
            "mpris",
            "runcommand",
            "systemvolume",
            "connectivity_report",
            "mousepad",
            "presenter",
            "sftp",
            "contacts",
            "sms",
            "telephony",
        ] {
            let interface = plugin_interface(id).unwrap_or_else(|| panic!("no interface for {id}"));
            let back = plugin_id_for_interface(interface)
                .unwrap_or_else(|| panic!("no plugin for {interface}"));
            // Presenter events ride on the mousepad interface, as on the wire.
            assert!(
                back == id || (id == "presenter" && back == "mousepad"),
                "{id} mapped to {interface} which maps back to {back}"
            );
        }
    }
}
