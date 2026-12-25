#! /usr/bin/env python3
"""Send files to a paired phone from Nautilus.

The extension reads the daemon's object tree over D-Bus, so it lists exactly
the devices braid knows about and only offers connected, paired ones. The send
itself is a `braid share` invocation, which keeps the extension free of any
protocol logic.

Install with `just install` (see the Justfile): the file lands in
`$XDG_DATA_HOME/nautilus-python/extensions/`.
"""

import os

import gi

# nautilus-python loads the Nautilus namespace before importing extensions, so
# this pin has to match the typelib of the running shell: 4.1 on Nautilus 51+,
# 4.0 on older releases. A mismatched pin raises ValueError and Nautilus then
# silently drops the extension.
for _nautilus_version in ("4.1", "4.0"):
    try:
        gi.require_version("Nautilus", _nautilus_version)
        break
    except ValueError:
        continue
gi.require_version("Gtk", "4.0")

from gi.repository import Gio, GLib, GObject, Nautilus  # noqa: E402

BUS_NAME = "dev.braid.Daemon"
OBJECT_PATH = "/dev/braid"
DEVICE_INTERFACE = "dev.braid.Device1"

# Keep launched processes alive long enough for them to exec.
_PROCESSES = []


def _managed_objects():
    """The daemon's object tree, or an empty dict when it is not running."""
    try:
        bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
        proxy = Gio.DBusProxy.new_sync(
            bus,
            Gio.DBusProxyFlags.DO_NOT_AUTO_START,
            None,
            BUS_NAME,
            OBJECT_PATH,
            "org.freedesktop.DBus.ObjectManager",
            None,
        )
        result = proxy.call_sync(
            "GetManagedObjects",
            None,
            Gio.DBusCallFlags.NONE,
            1000,
            None,
        )
        unpacked = result.unpack()
        if isinstance(unpacked, tuple):
            unpacked = unpacked[0]
        return unpacked or {}
    except GLib.Error:
        return {}


def connected_devices():
    """Paired and connected devices, as (id, name) pairs."""
    devices = []

    for path, interfaces in _managed_objects().items():
        if not str(path).startswith(OBJECT_PATH + "/device/"):
            continue

        properties = interfaces.get(DEVICE_INTERFACE)
        if not properties:
            continue

        paired = bool(properties.get("Paired", False))
        connected = bool(properties.get("Connected", False))
        if not (paired and connected):
            continue

        identifier = str(properties.get("Id", ""))
        name = str(properties.get("Name", identifier))
        if identifier:
            devices.append((identifier, name))

    devices.sort(key=lambda device: device[1].lower())
    return devices


def _launch(device_id, uris):
    """Send the URIs, preferring the CLI and falling back to the GTK app."""
    braid = _which("braid")
    if braid:
        argv = [braid, "share", device_id, *uris]
    else:
        app = _which("braid-app")
        if not app:
            return
        argv = [app, "--share", *uris, "--device", device_id]

    try:
        _PROCESSES.append(Gio.Subprocess.new(argv, Gio.SubprocessFlags.NONE))
    except GLib.Error:
        pass


def _which(name):
    """Where a braid binary lives, preferring a per-user install.

    A development build lands in ``~/.local/bin``, which is not on most
    distributions' default ``PATH``; without this a stale distribution package
    in ``/usr/bin`` would be launched instead, and the two do not speak the
    same protocol version.
    """
    user_install = os.path.expanduser(os.path.join("~", ".local", "bin", name))
    if os.access(user_install, os.X_OK):
        return user_install

    for directory in os.environ.get("PATH", "").split(os.pathsep):
        candidate = os.path.join(directory, name)
        if os.access(candidate, os.X_OK):
            return candidate
    return None


class BraidExtension(GObject.GObject, Nautilus.MenuProvider):
    """The "Send to device" menu."""

    def get_file_items(self, *args):
        # Nautilus 43+ passes just the files; older versions pass window, files.
        files = args[-1] if args else []
        uris = [file.get_uri() for file in files if file.get_uri()]
        if not uris:
            return []

        devices = connected_devices()
        if not devices:
            return []

        menu = Nautilus.Menu.new()
        for device_id, name in devices:
            item = Nautilus.MenuItem(
                name=f"Braid::send::{device_id}",
                label=f"Send to {name}",
                tip=f"Send the selection to {name} with braid",
            )
            item.connect("activate", self._send, device_id, uris)
            menu.append_item(item)

        parent = Nautilus.MenuItem(
            name="Braid::send-to",
            label="Send to Device",
            tip="Send the selection to a paired phone with braid",
        )
        parent.set_submenu(menu)
        return [parent]

    def get_background_items(self, *args):
        # Nothing to send when the background is clicked.
        return []

    def _send(self, _item, device_id, uris):
        _launch(device_id, list(uris))
