// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: Braid Developers

//! Small helpers shared by the extension modules.

import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import type St from 'gi://St';

import type {Device} from './dbus';

/** A plain dictionary, the shape an `a{sv}` arrives in once unpacked. */
export type Dict = Record<string, unknown>;

// Bus names and object paths, matching `braid-dbus/src/names.rs`.
export const BUS_NAME = 'dev.braid.Daemon';
export const SHELL_BUS_NAME = 'dev.braid.Shell';
export const ROOT_PATH = '/dev/braid';
export const DAEMON_PATH = '/dev/braid/Daemon';
export const SHELL_PATH = '/dev/braid/Shell';
export const DEVICE_PATH_PREFIX = '/dev/braid/device/';

export const DAEMON_INTERFACE = 'dev.braid.Daemon1';
export const DEVICE_INTERFACE = 'dev.braid.Device1';
export const SHELL_INTERFACE = 'dev.braid.Shell1';
export const PROPERTIES_INTERFACE = 'org.freedesktop.DBus.Properties';
export const OBJECT_MANAGER_INTERFACE = 'org.freedesktop.DBus.ObjectManager';

// Plugin interfaces, matching `braid-dbus/src/names.rs::plugin_interface`.
export const PluginInterface = Object.freeze({
    ping: 'dev.braid.Plugin.Ping1',
    battery: 'dev.braid.Plugin.Battery1',
    share: 'dev.braid.Plugin.Share1',
    shareinputdevices: 'dev.braid.Plugin.ShareInputDevices1',
    digitizer: 'dev.braid.Plugin.Digitizer1',
    clipboard: 'dev.braid.Plugin.Clipboard1',
    notification: 'dev.braid.Plugin.Notifications1',
    findmyphone: 'dev.braid.Plugin.FindMyPhone1',
    lock: 'dev.braid.Plugin.Lock1',
    mpris: 'dev.braid.Plugin.Mpris1',
    runcommand: 'dev.braid.Plugin.RunCommand1',
    systemvolume: 'dev.braid.Plugin.SystemVolume1',
    connectivity_report: 'dev.braid.Plugin.Connectivity1',
    mousepad: 'dev.braid.Plugin.Mousepad1',
    presenter: 'dev.braid.Plugin.Mousepad1',
    sftp: 'dev.braid.Plugin.Sftp1',
    contacts: 'dev.braid.Plugin.Contacts1',
    sms: 'dev.braid.Plugin.Sms1',
    telephony: 'dev.braid.Plugin.Telephony1',
    virtualmonitor: 'dev.braid.Plugin.VirtualMonitor1',
});

/** The plugin ids the daemon knows about. */
export type PluginId = keyof typeof PluginInterface;

/**
 * Report a caught error through the shell log.
 *
 * `catch` binds `unknown` under strict mode; GJS takes any exception object,
 * so this is the one place that narrowing happens.
 */
export function reportError(error: unknown, context: string): void {
    logError(error as Error, context);
}

/** Unwrap a `GLib.Variant` when it is one, otherwise pass the value through. */
export function unpack(value: unknown): unknown {
    if (value instanceof GLib.Variant)
        return value.deepUnpack();

    return value;
}

/** Unwrap every value of a dictionary. */
export function unpackDict(dict: Dict | null | undefined): Dict {
    const result: Dict = {};

    for (const [key, value] of Object.entries(dict ?? {}))
        result[key] = unpack(value);

    return result;
}

/**
 * The device id encoded in a `/dev/braid/device/<id>` object path.
 *
 * Returns `null` for any other path, including a nested one.
 */
export function deviceIdFromPath(path: string): string | null {
    if (!path.startsWith(DEVICE_PATH_PREFIX))
        return null;

    const id = path.slice(DEVICE_PATH_PREFIX.length);

    return id === '' || id.includes('/') ? null : id;
}

/** A symbolic icon for a KDE Connect device type. */
export function deviceIconName(type: string): string {
    switch (type) {
    case 'phone':
        return 'phone-symbolic';
    case 'tablet':
        return 'tablet-symbolic';
    case 'desktop':
    case 'laptop':
        return 'computer-symbolic';
    default:
        return 'computer-symbolic';
    }
}

/**
 * A symbolic icon for a cellular network type.
 *
 * Phones report the radio access technology as free text (`LTE`, `UMTS`, …),
 * and the icon set has one glyph per generation rather than per technology.
 */
export function networkTypeIconName(networkType: string): string {
    switch (networkType.toUpperCase()) {
    case 'GSM':
    case 'CDMA':
    case 'IDEN':
        return 'network-cellular-2g-symbolic';
    case 'EDGE':
        return 'network-cellular-edge-symbolic';
    case 'GPRS':
        return 'network-cellular-gprs-symbolic';
    case 'UMTS':
    case 'CDMA2000':
        return 'network-cellular-3g-symbolic';
    case 'HSPA':
    case 'HSPA+':
    case 'HSDPA':
    case 'HSUPA':
        return 'network-cellular-hspa-symbolic';
    case 'LTE':
    case '4G':
        return 'network-cellular-4g-symbolic';
    case 'NR':
    case '5G':
        return 'network-cellular-5g-symbolic';
    default:
        return 'network-cellular-symbolic';
    }
}

/**
 * A symbolic icon for the phone's signal strength.
 *
 * Phones report four bars (`0` none to `4` great); a percentage is also
 * accepted so a report in either unit still lands on a sensible icon.
 */
export function signalStrengthIconName(strength: number): string {
    if (strength < 0)
        return 'network-cellular-offline-symbolic';

    const level = strength > 4 ? Math.ceil((strength / 100) * 4) : Math.round(strength);

    switch (level) {
    case 0:
        return 'network-cellular-signal-none-symbolic';
    case 1:
        return 'network-cellular-signal-weak-symbolic';
    case 2:
        return 'network-cellular-signal-ok-symbolic';
    case 3:
        return 'network-cellular-signal-good-symbolic';
    default:
        return 'network-cellular-signal-excellent-symbolic';
    }
}

/** Whether a device row has a connectivity report worth drawing. */
export function hasConnectivity(networkType: string, strength: number): boolean {
    return networkType !== '' || strength > 0;
}

/**
 * Give an actor a tooltip.
 *
 * The shell grew `set_tooltip_text` in 46, but the published GIR typings still
 * describe the older actor API, so the call is typed once here rather than cast
 * at every use. The optional call keeps older shells from throwing.
 */
export function setTooltip(actor: St.Widget, text: string): void {
    (actor as unknown as {set_tooltip_text?: (text: string) => void}).set_tooltip_text?.(text);
}

/**
 * A battery percentage turned into a symbolic battery icon.
 *
 * Returns `null` when the charge is unknown, which is a negative number.
 */
export function batteryIconName(charge: unknown, charging: boolean): string | null {
    if (typeof charge !== 'number' || charge < 0)
        return null;

    const level = Math.min(100, Math.max(0, Math.round(charge / 10) * 10));

    if (charging) {
        // Charging glyphs exist for every level but full, which uses "charged".
        return level === 100
            ? 'battery-level-100-charged-symbolic'
            : `battery-level-${level}-charging-symbolic`;
    }

    return `battery-level-${level}-symbolic`;
}

/**
 * The status line for one device.
 *
 * The pairing key is part of it because that is what the user compares on both
 * screens, so it belongs where it is visible while the menu is open, not
 * behind a submenu.
 */
export function deviceStatus(device: Device, withBattery: boolean): string {
    const parts: string[] = [];

    if (device.pairState === 'incoming')
        parts.push('Pairing requested');
    else if (device.pairState === 'requested')
        parts.push('Pairing…');
    else if (device.paired)
        parts.push(device.connected ? 'Connected' : 'Paired');
    else
        parts.push(device.connected ? 'Connected' : 'Not paired');

    if (device.pairState === 'incoming' || device.pairState === 'requested') {
        const key = device.verificationKey;

        if (key !== '')
            parts.push(`key ${key}`);
    }

    const call = callStatus(device);

    if (call !== null)
        parts.push(call);

    if (withBattery && typeof device.batteryCharge === 'number' && device.batteryCharge >= 0)
        parts.push(`${device.batteryCharge}%`);

    return parts.join(' · ');
}

/**
 * A live call, as one short phrase, or `null` when the phone is idle.
 *
 * The number is the fallback because a caller the phone cannot match to a
 * contact has no name, and an unnamed incoming call is not useful.
 */
export function callStatus(device: Device): string | null {
    let state: string;

    switch (device.telephonyEvent) {
    case 'ringing':
        state = 'Incoming call';
        break;
    case 'talking':
        state = 'In call';
        break;
    default:
        return null;
    }

    const who = device.telephonyDisplayName || device.telephonyAddress;

    return who === '' ? state : `${state} · ${who}`;
}

/** Escape text for use as Pango markup. */
export function escapeMarkup(text: string | null | undefined): string {
    return `${text ?? ''}`
        .replaceAll('&', '&amp;')
        .replaceAll('<', '&lt;')
        .replaceAll('>', '&gt;');
}

/**
 * Where `braid-app` lives, or `null` when it is not installed.
 *
 * A per-user install wins over whatever is on `PATH`. A development build is
 * installed into `~/.local/bin`, which is not on most distributions' default
 * `PATH`, so a stale distribution package in `/usr/bin` would otherwise be
 * launched instead. The two speak different protocol versions, and the
 * mismatch only shows up as an error in the window the user just opened.
 */
export function braidAppPath(): string | null {
    const userInstall = GLib.build_filenamev([GLib.get_home_dir(), '.local', 'bin', 'braid-app']);

    if (GLib.file_test(userInstall, GLib.FileTest.IS_EXECUTABLE))
        return userInstall;

    return GLib.find_program_in_path('braid-app');
}

/**
 * Launch the companion application.
 *
 * Returns whether a process was started; a missing binary is reported in the
 * log and is not an error the caller has to handle.
 */
export function launchBraidApp(args: string[] = []): boolean {
    const binary = braidAppPath();

    if (binary === null) {
        log('braid: braid-app is not installed');
        return false;
    }

    try {
        const launcher = new Gio.SubprocessLauncher({
            flags: Gio.SubprocessFlags.STDOUT_SILENCE | Gio.SubprocessFlags.STDERR_SILENCE,
        });
        launcher.spawnv([binary, ...args]);
        return true;
    } catch (error) {
        reportError(error, 'launching braid-app');

        return false;
    }
}

/** Open a URI with the default application. */
export function openUri(uri: string): void {
    try {
        Gio.AppInfo.launch_default_for_uri(uri, null);
    } catch (error) {
        reportError(error, `opening ${uri}`);
    }
}

