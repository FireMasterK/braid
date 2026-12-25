// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: Braid Developers

//! The braid GNOME Shell extension.
//!
//! The extension is a frontend, not a second daemon: it watches the daemon's
//! object tree, exposes the shell clipboard and message tray to it through
//! `dev.braid.Shell1`, and offers the quick settings menu. Nothing is read
//! from or written to the configuration files here.

import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import GObject from 'gi://GObject';
import St from 'gi://St';

import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import * as MessageTray from 'resource:///org/gnome/shell/ui/messageTray.js';
import * as PopupMenu from 'resource:///org/gnome/shell/ui/popupMenu.js';
import * as QuickSettings from 'resource:///org/gnome/shell/ui/quickSettings.js';
import {Extension, gettext as _, ngettext} from 'resource:///org/gnome/shell/extensions/extension.js';

import {ClipboardService} from './clipboard';
import {BraidClient} from './dbus';
import type {Device} from './dbus';
import {DeviceMenuItem} from './devices';
import {BraidNotificationService} from './notification';
import {PluginInterface, launchBraidApp, openUri, reportError} from './utils';

/**
 * The quick settings toggle: the menu button opens the device list, the toggle
 * itself switches discoverability.
 */
const BraidToggle = GObject.registerClass({
    GTypeName: 'BraidToggle',
}, class BraidToggle extends QuickSettings.QuickMenuToggle {
    declare private _extension: BraidExtension;

    // GJS hands the arguments of `new` to `_init` positionally, while the
    // shell's typings describe only the properties form. The catch-all
    // overload keeps this constructor assignable to the base type.
    override _init(extension: BraidExtension): void;
    override _init(...args: unknown[]): void;
    override _init(...args: unknown[]): void {
        const [extension] = args as [BraidExtension];

        super._init({
            title: _('Braid'),
            iconName: 'phone-symbolic',
            toggleMode: false,
            menuEnabled: true,
            menuButtonAccessibleName: _('Open the braid device menu'),
        });

        this._extension = extension;
        this.menu.setHeader('phone-symbolic', _('Braid'));
        this.connect('clicked', () => extension.toggleDiscoverable());
    }
});

/** The toggle instances `BraidToggle` produces. */
type BraidToggle = InstanceType<typeof BraidToggle>;

/**
 * The panel icon and the quick settings item.
 */
const BraidIndicator = GObject.registerClass({
    GTypeName: 'BraidIndicator',
}, class BraidIndicator extends QuickSettings.SystemIndicator {
    declare icon: St.Icon;
    declare toggle: BraidToggle;

    override _init(extension: BraidExtension): void;
    override _init(...args: unknown[]): void;
    override _init(...args: unknown[]): void {
        const [extension] = args as [BraidExtension];

        super._init();

        this.icon = this._addIndicator();
        this.icon.icon_name = 'phone-symbolic';

        this.toggle = new BraidToggle(extension);
        this.quickSettingsItems.push(this.toggle);
    }

    override destroy(): void {
        this.quickSettingsItems.forEach(item => item.destroy());
        this.quickSettingsItems = [];

        super.destroy();
    }
});

/** The indicator instances `BraidIndicator` produces. */
type BraidIndicator = InstanceType<typeof BraidIndicator>;

/** `FileReceived` carries the path braid wrote the file to. */
type FileReceived = [string];

/** Below or at this percentage a phone is reported as running low. */
const LOW_BATTERY = 15;

export default class BraidExtension extends Extension {
    settings: Gio.Settings | null = null;
    client: BraidClient | null = null;
    notifications: BraidNotificationService | null = null;
    clipboard: ClipboardService | null = null;

    private _deviceItems = new Map<string, DeviceMenuItem>();
    private _pairTokens = new Map<string, string>();
    private _callTokens = new Map<string, string>();
    private _pairStates = new Map<string, string>();
    private _callEvents = new Map<string, string>();
    private _batteryTokens = new Map<string, string>();
    private _batteryNotices = new Map<string, {low: boolean; full: boolean}>();
    private _emptyItem: PopupMenu.PopupMenuItem | null = null;
    private _updateId = 0;
    private _indicator: BraidIndicator | null = null;
    private _deviceSection: PopupMenu.PopupMenuSection | null = null;
    private _footerSection: PopupMenu.PopupMenuSection | null = null;
    private _clientIds: number[] = [];

    override enable(): void {
        this.settings = this.getSettings();
        this.client = new BraidClient();
        this.notifications = new BraidNotificationService(this);
        this.clipboard = new ClipboardService({notifications: this.notifications});
        this.clipboard.export();

        this._deviceItems = new Map();
        this._pairTokens = new Map();
        this._callTokens = new Map();
        this._pairStates = new Map();
        this._callEvents = new Map();
        this._batteryTokens = new Map();
        this._batteryNotices = new Map();
        this._emptyItem = null;
        this._updateId = 0;
        this._indicator = new BraidIndicator(this);
        this._deviceSection = new PopupMenu.PopupMenuSection();
        this._footerSection = new PopupMenu.PopupMenuSection();
        this._indicator.toggle.menu.addMenuItem(this._deviceSection);
        this._indicator.toggle.menu.addMenuItem(this._footerSection);
        this._clientIds = [
            this.client.connect('changed', () => this._scheduleUpdate()),
            this.client.connect('daemon-changed', () => this._scheduleUpdate()),
            this.client.connect('device-added', () => this._scheduleUpdate()),
            this.client.connect('device-removed', (_client, id) => this._onDeviceRemoved(id)),
            this.client.connect('device-changed', (_client, id) => this._onDeviceChanged(id)),
            this.client.connect('device-signal', (_client, id, iface, name, params) => {
                this._onDeviceSignal(id, iface, name, params);
            }),
        ];

        Main.panel.statusArea.quickSettings?.addExternalIndicator(this._indicator);
        this._rebuild();
    }

    override disable(): void {
        if (this._updateId !== 0) {
            GLib.source_remove(this._updateId);
            this._updateId = 0;
        }

        for (const id of this._clientIds ?? [])
            this.client?.disconnect(id);

        this._clientIds = [];

        for (const token of this._pairTokens.values())
            this.notifications?.withdraw(token);

        for (const token of this._callTokens.values())
            this.notifications?.withdraw(token);

        for (const token of this._batteryTokens.values())
            this.notifications?.withdraw(token);

        this._pairTokens.clear();
        this._callTokens.clear();
        this._batteryTokens.clear();
        this._batteryNotices.clear();
        this._pairStates.clear();
        this._callEvents.clear();
        this._deviceItems.clear();
        this._emptyItem?.destroy();
        this._emptyItem = null;

        this._indicator?.destroy();
        this._indicator = null;
        this._deviceSection = null;
        this._footerSection = null;
        this.clipboard?.destroy();
        this.clipboard = null;
        this.notifications?.destroy();
        this.notifications = null;
        this.client?.destroy();
        this.client = null;
        this.settings = null;
    }

    /** Flip the daemon's discoverability. */
    toggleDiscoverable(): void {
        if (!this.client?.available) {
            this.client?.start();
            return;
        }

        this.client.setDiscoverable(!this.client.discoverable)
            .catch(error => reportError(error, 'changing discoverability'));
    }

    private _scheduleUpdate(): void {
        if (this._updateId !== 0)
            return;

        this._updateId = GLib.idle_add(GLib.PRIORITY_DEFAULT_IDLE, () => {
            this._updateId = 0;
            this._rebuild();

            return GLib.SOURCE_REMOVE;
        });
    }

    private _rebuild(): void {
        this._syncStatus();
        this._syncDeviceItems();
        this._rebuildFooter();
    }

    private _syncStatus(): void {
        const indicator = this._indicator;
        const client = this.client;

        if (indicator === null || client === null)
            return;

        const available = client.available;
        const connected = client.connectedCount;
        const showIndicator = this.settings?.get_boolean('show-indicator') ?? false;

        indicator.icon.visible = showIndicator && available && connected > 0;
        indicator.toggle.checked = available && client.discoverable;
        // `phone-disabled-symbolic` is not part of the default icon theme, so a
        // disconnected toggle fell back to the missing-icon square.
        indicator.toggle.iconName = available ? 'phone-symbolic' : 'network-offline-symbolic';
        indicator.toggle.subtitle = this._statusText(available, connected);
        indicator.toggle.menuEnabled = true;
    }

    private _statusText(available: boolean, connected: number): string {
        if (!available)
            return _('Daemon is not running');

        if (connected === 0)
            return _('No devices connected');

        return ngettext('%d device connected', '%d devices connected', connected).format(connected);
    }

    private _syncDeviceItems(): void {
        const section = this._deviceSection;
        const client = this.client;

        if (section === null || client === null)
            return;

        // The menu is a shortcut to what works right now, so only paired
        // devices with a live transport belong in it. Pairing and offline
        // devices are handled from the Braid app, which lists everything.
        const devices = client.devices.filter(device => device.paired && device.connected);
        const seen = new Set<string>();

        for (const device of devices) {
            seen.add(device.id);

            const item = this._deviceItems.get(device.id);

            if (item !== undefined) {
                item.update();
                continue;
            }

            const created = new DeviceMenuItem(device, this);

            this._deviceItems.set(device.id, created);
            section.addMenuItem(created);
        }

        for (const [id, item] of this._deviceItems) {
            if (seen.has(id))
                continue;

            this._deviceItems.delete(id);
            item.destroy();
        }

        if (devices.length === 0) {
            const text = client.available
                ? _('No paired devices connected')
                : _('Waiting for the braid daemon…');

            if (this._emptyItem === null) {
                const item = new PopupMenu.PopupMenuItem(text);

                item.reactive = false;
                item.add_style_class_name('braid-empty-item');
                this._emptyItem = item;
                section.addMenuItem(item);
            } else {
                this._emptyItem.label.text = text;
            }
        } else if (this._emptyItem !== null) {
            this._emptyItem.destroy();
            this._emptyItem = null;
        }

        this._checkNotifications();
    }

    private _rebuildFooter(): void {
        const section = this._footerSection;
        const client = this.client;

        if (section === null || client === null)
            return;

        section.removeAll();

        if (client.available) {
            const discoverable = new PopupMenu.PopupSwitchMenuItem(
                _('Discoverable'), client.discoverable);

            discoverable.connect('toggled', (_item, state) => {
                client.setDiscoverable(state)
                    .catch(error => reportError(error, 'changing discoverability'));
            });
            section.addMenuItem(discoverable);
        } else {
            const start = new PopupMenu.PopupImageMenuItem(
                _('Start the braid daemon'), 'media-playback-start-symbolic');

            start.connect('activate', () => client.start());
            section.addMenuItem(start);
        }

        section.addMenuItem(new PopupMenu.PopupSeparatorMenuItem());

        const open = new PopupMenu.PopupImageMenuItem(
            _('Open Braid'), 'phone-symbolic');

        open.connect('activate', () => launchBraidApp([]));
        section.addMenuItem(open);

        const share = new PopupMenu.PopupImageMenuItem(
            _('Send Files…'), 'document-send-symbolic');

        share.connect('activate', () => launchBraidApp(['--share']));
        section.addMenuItem(share);

        const preferences = new PopupMenu.PopupImageMenuItem(
            _('Preferences'), 'preferences-system-symbolic');

        preferences.connect('activate', () => launchBraidApp(['--preferences']));
        section.addMenuItem(preferences);
    }

    private _onDeviceChanged(id: string): void {
        this._deviceItems.get(id)?.update();
        this._syncStatus();
        this._checkNotifications();
    }

    private _onDeviceRemoved(id: string): void {
        const item = this._deviceItems.get(id);

        if (item !== undefined) {
            this._deviceItems.delete(id);
            item.destroy();
        }

        this.notifications?.withdraw(this._pairTokens.get(id) ?? '');
        this.notifications?.withdraw(this._callTokens.get(id) ?? '');
        this._withdrawBattery(id);
        this._pairTokens.delete(id);
        this._callTokens.delete(id);
        this._pairStates.delete(id);
        this._callEvents.delete(id);
        this._batteryNotices.delete(id);
    }

    private _onDeviceSignal(id: string, iface: string, name: string, params: GLib.Variant): void {
        if (iface !== PluginInterface.share)
            return;

        // Progress says a transfer is moving; only the finished file has a
        // path to open, so the notification waits for `FileReceived`.
        if (name === 'FileReceived') {
            this._onFileReceived(id, params);
            return;
        }

        // Progress is not surfaced: a moving transfer is visible on the phone
        // and in the app, and one notification for the finished file is enough.
    }

    private _onFileReceived(id: string, params: GLib.Variant): void {
        if (!this.settings?.get_boolean('notify-transfers'))
            return;

        const [path] = params.deepUnpack() as FileReceived;
        const device = this.client?.getDevice(id) ?? null;
        const filename = GLib.path_get_basename(path);
        const folder = GLib.path_get_dirname(path);

        this.notifications?.notify({
            key: `transfer:${id}`,
            title: _('File received'),
            body: device === null
                ? filename
                : _('%s from %s').format(filename, device.name),
            iconName: 'document-save-symbolic',
            actions: [
                {
                    label: _('Open'),
                    callback: () => openUri(GLib.filename_to_uri(path, null)),
                },
                {
                    label: _('Show in Files'),
                    callback: () => openUri(GLib.filename_to_uri(folder, null)),
                },
            ],
        });
    }

    private _checkNotifications(): void {
        for (const device of this.client?.devices ?? []) {
            this._checkPairing(device);
            this._checkCall(device);
            this._checkBattery(device);
        }
    }

    private _checkPairing(device: Device): void {
        const state = device.pairState;
        const previous = this._pairStates.get(device.id);

        this._pairStates.set(device.id, state);

        if (state === 'incoming' && previous !== 'incoming') {
            if (!this.settings?.get_boolean('notify-pairing'))
                return;

            const token = this.notifications?.notify({
                key: `pair:${device.id}`,
                title: _('Pairing request'),
                body: _('%s wants to pair. Verification key: %s')
                    .format(device.name, device.verificationKey || '—'),
                iconName: device.iconName,
                resident: true,
                actions: [
                    {
                        label: _('Accept'),
                        callback: () => device.acceptPair()
                            .catch(error => reportError(error, 'accepting a pairing')),
                    },
                    {
                        label: _('Reject'),
                        callback: () => device.rejectPair()
                            .catch(error => reportError(error, 'rejecting a pairing')),
                    },
                ],
            });

            if (token === undefined)
                return;

            this.notifications?.withdraw(this._pairTokens.get(device.id) ?? '');
            this._pairTokens.set(device.id, token);
            return;
        }

        if (state !== 'incoming' && this._pairTokens.has(device.id)) {
            this.notifications?.withdraw(this._pairTokens.get(device.id) ?? '');
            this._pairTokens.delete(device.id);
        }
    }

    private _checkCall(device: Device): void {
        const event = device.telephonyEvent;
        const previous = this._callEvents.get(device.id);

        this._callEvents.set(device.id, event);

        if ((event === 'ringing' || event === 'talking') && previous !== event) {
            if (!this.settings?.get_boolean('notify-telephony'))
                return;

            // A caller the phone cannot resolve still has a number, and a
            // number beats the device name.
            const who = device.telephonyDisplayName || device.telephonyAddress;
            // The caller is the title and the call state is the body. Ringing
            // is urgent and offers Mute; a connected call is normal and has
            // no button.
            const ringing = event === 'ringing';
            const token = this.notifications?.notify({
                key: `call:${device.id}`,
                title: who === '' ? device.name : who,
                body: ringing ? _('Incoming call') : _('Ongoing call'),
                iconName: 'call-start-symbolic',
                iconData: device.telephonyThumbnail,
                urgency: ringing ? MessageTray.Urgency.CRITICAL : MessageTray.Urgency.NORMAL,
                resident: true,
                actions: ringing ? [{
                    label: _('Mute'),
                    callback: () => device.muteCall()
                        .catch(error => reportError(error, 'muting a call')),
                }] : [],
            });

            if (token === undefined)
                return;

            this.notifications?.withdraw(this._callTokens.get(device.id) ?? '');
            this._callTokens.set(device.id, token);
            return;
        }

        if (event !== 'ringing' && event !== 'talking' && this._callTokens.has(device.id)) {
            this.notifications?.withdraw(this._callTokens.get(device.id) ?? '');
            this._callTokens.delete(device.id);
        }
    }

    /**
     * Report a low or full battery, once per crossing.
     *
     * The phone sends a threshold event when it crosses one, and the charge
     * level alone is not enough: it is still low on the next reconnect, and a
     * notification for something the user already knows is noise. The event
     * says when to speak, the charge says when to withdraw.
     */
    private _checkBattery(device: Device): void {
        const charge = device.batteryCharge;

        if (charge < 0)
            return;

        const event = device.batteryThresholdEvent;
        const charging = device.charging;
        const state = this._batteryNotices.get(device.id) ?? {low: false, full: false};
        const enabled = this.settings?.get_boolean('notify-battery') ?? false;

        const low = !charging && (event === 1 || charge <= LOW_BATTERY);

        if (low && !state.low) {
            state.low = true;

            if (enabled) {
                const token = this.notifications?.notify({
                    key: `battery:${device.id}`,
                    title: _('%s: Battery is low').format(device.name),
                    body: _('%d%% remaining').format(charge),
                    iconName: 'battery-caution-symbolic',
                    urgency: MessageTray.Urgency.CRITICAL,
                    actions: [{
                        label: _('Ring'),
                        callback: () => device.ring(true)
                            .catch(error => reportError(error, 'ringing the device')),
                    }],
                });

                if (token !== undefined)
                    this._batteryTokens.set(`${device.id}|low`, token);
            }
        } else if (!low && state.low) {
            // Back above the threshold, or plugged in: the warning is stale.
            state.low = false;
            this._withdrawBattery(device.id, 'low');
        }

        if (charge >= 100 && !state.full) {
            state.full = true;

            if (enabled) {
                const token = this.notifications?.notify({
                    key: `battery:${device.id}`,
                    title: _('%s: Battery is full').format(device.name),
                    body: _('Fully charged'),
                    iconName: 'battery-full-charged-symbolic',
                });

                if (token !== undefined)
                    this._batteryTokens.set(`${device.id}|full`, token);
            }
        } else if (charge < 100 && state.full) {
            state.full = false;
            this._withdrawBattery(device.id, 'full');
        }

        this._batteryNotices.set(device.id, state);
    }

    /** Withdraw one or both of a device's battery notices. */
    private _withdrawBattery(id: string, kind?: 'low' | 'full'): void {
        for (const which of kind === undefined ? ['low', 'full'] : [kind]) {
            const key = `${id}|${which}`;
            const token = this._batteryTokens.get(key);

            if (token === undefined)
                continue;

            this.notifications?.withdraw(token);
            this._batteryTokens.delete(key);
        }
    }
}
