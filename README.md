# Braid

Braid integrates your phone with your GNOME desktop over the local network using
the KDE Connect protocol. It pairs a phone with a Linux desktop, then keeps
files, notifications, messages, media and input in sync without a cloud
account.

## Features

- Share files and URLs in both directions, with progress and destination
  picked by the receiving device.
- Mirror phone notifications on the desktop, with inline replies and actions;
  desktop notifications can also be mirrored to the phone.
- Sync the clipboard as text, images or files, including an optional sync when
  a device connects.
- Read and send SMS, browse contacts, and cache conversations locally for
  offline browsing.
- Control phone media playback from MPRIS players on the desktop and control
  desktop players from the phone.
- Use the phone as a remote trackpad, keyboard, presenter or drawing tablet.
- Mount the phone's filesystem over SSHFS and browse its files from the
  desktop; send files from the Nautilus context menu.
- Ring a phone, mute or quiet the desktop for calls, report battery and
  connectivity, control system volume, lock or unlock the session, and offer
  run-command shortcuts defined on the phone.
- Native GNOME Shell integration for notifications, clipboard access, quick
  settings, call notifications and the device menu.

Some features depend on the phone app and which plugins it offers or permits.

## Components

| Component | Description |
| --- | --- |
| `braidd` | Session daemon: transport, trust store, pairing, plugins and the D-Bus API (`dev.braid.Daemon`). |
| `braid` | Command line client for status, discovery, pairing, sharing, SMS, media and plugins. |
| `braid-app` | GTK4/libadwaita companion application for preferences, pairing, sharing, messages and call settings. |
| `extension/` | TypeScript GNOME Shell extension (`braid@braid.dev`). |
| `nautilus/` | Nautilus Python extension that adds a "Send to phone" action. |
| `data/` | Desktop entry, AppStream metadata, D-Bus/systemd units, firewalld definition and icons. |

The Rust workspace is split into `braid-proto` (wire protocol), `braid-desktop`
(Linux desktop integrations), `braid-core` (transport, trust, pairing and
plugins), `braid-dbus` (D-Bus service and proxies), `braidd`, `braid-cli` and
`braid-app`.

## Requirements

- Linux with GNOME Shell 51 (the Shell extension targets GNOME 51)
- GTK 4.18 or newer and libadwaita 1.7 or newer
- Rust 1.95 or newer, a C toolchain, `pkg-config`, `cmake` and `perl`
- Bun 1.4 or newer to build the Shell extension
- `gnome-extensions` and `glib-compile-schemas` for packaging/installing the
  Shell extension
- Optional at runtime: `sshfs` and `fusermount` for filesystem mounting,
  `pactl` for system volume, `xdg-open` for opening shared content, and
  Nautilus with `nautilus-python` support for the file-manager menu

## Build

```sh
cargo build --workspace

cd extension
bun install --frozen-lockfile
bun run build
cd ..
```

## Install

The `Justfile` builds and installs the Rust binaries, D-Bus activation files,
systemd user unit, desktop entry, metadata, icons, firewalld definition and
Nautilus extension into user-local directories, then packs the Shell extension:

```sh
just install
gnome-extensions install --force dist/braid@braid.dev.shell-extension.zip
gnome-extensions enable braid@braid.dev
```

By default files go under `~/.local`; see the variables at the top of the
`Justfile` to override destination directories. Log out and back in if GNOME
does not pick up the newly installed extension immediately. The daemon is
D-Bus activated and can also be started with:

```sh
systemctl --user daemon-reload
systemctl --user start braidd.service
```

To pack the Shell extension without installing everything:

```sh
just pack-extension
```

## Pairing

1. Make sure the phone and the computer are on the same local network.
2. Install a KDE Connect-compatible app on the phone and allow the plugins you
   want to use.
3. Open the Braid preferences window (`braid-app --preferences`), or run
   `braid discover`, then pair from the app or CLI.
4. Accept the pairing prompt on the phone, or run `braid accept <device>` when
   the phone initiated the request. Verify the pairing with `braid devices`.

Braid listens for discovery on UDP 1716 and connections/payloads on TCP
1716-1764. Allow those ports in your firewall if necessary; a firewalld service
definition is provided in `data/braid-firewalld.xml`.

Configuration, device identity, certificates, trusted devices and the local
message cache live under `$XDG_CONFIG_HOME/braid` (default `~/.config/braid`).
Received downloads go under `~/Downloads/braid` by default.

## Command line

```sh
braid id                         # show this device's identity
braid devices                    # list known devices
braid discover                   # announce and look for devices on the network
braid pair <device>              # request pairing
braid ping <device> "hello"      # send a ping
braid share <device> ./file.pdf  # send files
braid text <device> "https://example.com"
braid sms <device>               # list conversations
braid sms <device> --send "Hello" --to "+15550100"
braid ring <device>              # ring the phone
braid mount <device>             # mount the phone's filesystem
braid players <device>           # list the phone's media players
braid plugins                    # list available plugins
braid watch                      # follow daemon events
```

`<device>` may be a device id or a unique part of the device name. Use
`--json` for machine-readable output on supported commands.

## Development

Run formatting, linting and tests:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Some D-Bus, MPRIS and notification integration tests skip when no session bus
is available. Run them against a private bus with:

```sh
dbus-run-session -- cargo test --workspace
```

Extension checks:

```sh
cd extension
bun install --frozen-lockfile
bun run typecheck
bun run build
cd ..
```

Validate desktop and AppStream metadata:

```sh
mkdir -p /tmp/braid-validate/bin /tmp/braid-validate/libexec
sh data/expand-templates.sh /tmp/braid-validate/libexec /tmp/braid-validate/bin
desktop-file-validate data/dev.braid.BraidApp.desktop
appstreamcli validate --no-net data/dev.braid.BraidApp.metainfo.xml
```

CI runs formatting, clippy, the test suite under `dbus-run-session`, metadata
validation, the extension typecheck/build and extension packaging.

## License

Braid is licensed under the GNU General Public License v3.0 or later. See
[`LICENSE`](LICENSE).
