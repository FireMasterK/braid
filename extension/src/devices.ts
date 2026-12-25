// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: Braid Developers

//! The quick settings rows, one per device.
//!
//! A row shows the device name, its connection state and (optionally) its
//! battery, and opens a submenu of the actions that make sense for that
//! device's enabled plugins. Everything here is a thin shell over the D-Bus
//! methods in `dbus.ts`; nothing is reimplemented in JavaScript.

import Clutter from 'gi://Clutter';
import GLib from 'gi://GLib';
import GObject from 'gi://GObject';
import St from 'gi://St';

import * as PopupMenu from 'resource:///org/gnome/shell/ui/popupMenu.js';
import {gettext as _} from 'resource:///org/gnome/shell/extensions/extension.js';

import {AudioMenu} from './audio';
import type {Device} from './dbus';
import {MediaMenu} from './media';
import type BraidExtension from './extension';
import {showRemoteInputDialog} from './remote_input';
import {
    batteryIconName, deviceStatus, escapeMarkup, hasConnectivity, launchBraidApp,
    networkTypeIconName, openUri, reportError, setTooltip, signalStrengthIconName,
} from './utils';

const MOUNT_SETTLE_MS = 1200;

/**
 * One device in the quick settings menu.
 */
export const DeviceMenuItem = GObject.registerClass({
    GTypeName: 'BraidDeviceMenuItem',
}, class DeviceMenuItem extends PopupMenu.PopupSubMenuMenuItem {
    declare private _device: Device;
    declare private _extension: BraidExtension;
    declare private _statusLabel: St.Label;
    declare private _signal: St.BoxLayout;
    declare private _networkIcon: St.Icon;
    declare private _signalIcon: St.Icon;
    declare private _batteryIcon: St.Icon;
    declare private _actionsKey?: string;

    // GJS hands the arguments of `new` to `_init` positionally, while the
    // shell's typings describe only the properties form. The catch-all
    // overload keeps this constructor assignable to the base type.
    override _init(device: Device, extension: BraidExtension): void;
    override _init(...args: unknown[]): void;
    override _init(...args: unknown[]): void {
        const [device, extension] = args as [Device, BraidExtension];

        super._init(device.name, true);

        this._device = device;
        this._extension = extension;
        this._statusLabel = new St.Label({
            style_class: 'braid-device-status',
            y_expand: true,
            y_align: Clutter.ActorAlign.CENTER,
        });

        // The cellular report sits between the name and the status, so the row
        // reads `Phone  ▂▄▆  Connected · 55%`. It stays hidden until the phone
        // reports something, like the battery does.
        this._signal = new St.BoxLayout({
            style_class: 'braid-device-signal',
            y_align: Clutter.ActorAlign.CENTER,
        });
        this._networkIcon = new St.Icon({icon_size: 16, style_class: 'popup-menu-icon'});
        this._signalIcon = new St.Icon({icon_size: 16, style_class: 'popup-menu-icon'});
        this._signal.add_child(this._networkIcon);
        this._signal.add_child(this._signalIcon);
        this._signal.visible = false;

        this._batteryIcon = new St.Icon({
            icon_size: 16,
            style_class: 'braid-device-battery popup-menu-icon',
            y_align: Clutter.ActorAlign.CENTER,
            visible: false,
        });
        this.add_child(this._signal);
        this.set_child_above_sibling(this._signal, this.label);
        this.add_child(this._batteryIcon);
        this.set_child_above_sibling(this._batteryIcon, this._signal);
        this.add_child(this._statusLabel);
        this.set_child_above_sibling(this._statusLabel, this._batteryIcon);
        this._setIcon(device.iconName);
        this.add_style_class_name('braid-device-item');

        this.update();
    }

    /** The device this row belongs to. */
    get device(): Device {
        return this._device;
    }

    /** Refresh the label and the action list. */
    update(): void {
        const showBattery = this._extension.settings?.get_boolean('show-battery') ?? false;

        this.label.clutter_text.set_markup(`<b>${escapeMarkup(this._device.name)}</b>`);
        this._statusLabel.text = deviceStatus(this._device, showBattery);
        this._syncSignal();
        this._syncBattery(showBattery);
        this._setIcon(this._device.iconName);

        // Battery and audio-property changes arrive through the same signal.
        // Rebuilding the whole menu on each of them would tear down a slider
        // the user is dragging, so only structural changes rebuild.
        const key = this._actionSignature();

        if (key !== this._actionsKey) {
            this._actionsKey = key;
            this._buildActions();
        }
    }

    /** Show the phone's network type and signal, when it reported them. */
    private _syncSignal(): void {
        const networkType = this._device.networkType;
        const strength = this._device.signalStrength;
        const reported = this._device.connected
            && hasConnectivity(networkType, strength);

        this._signal.visible = reported;

        if (!reported)
            return;

        this._networkIcon.icon_name = networkTypeIconName(networkType);
        this._signalIcon.icon_name = signalStrengthIconName(strength);
        setTooltip(this._signal, networkType === '' ? _('Mobile network') : networkType);
    }

    /** Show a charge-level battery glyph, which gains a bolt while charging. */
    private _syncBattery(withBattery: boolean): void {
        const iconName = batteryIconName(this._device.batteryCharge, this._device.charging);

        this._batteryIcon.visible = withBattery && iconName !== null;

        if (iconName === null)
            return;

        this._batteryIcon.icon_name = iconName;
        setTooltip(this._batteryIcon, this._device.charging ? _('Charging') : _('On battery'));
    }

    private _setIcon(iconName: string): void {
        if (this.icon !== undefined)
            this.icon.icon_name = iconName;
    }

    private _actionSignature(): string {
        return JSON.stringify({
            connected: this._device.connected,
            pairState: this._device.pairState,
            plugins: this._device.plugins,
            commands: this._device.commands,
            folders: this._device.sftpFolders,
            mount: this._device.sftpMountPoint,
            call: this._device.telephonyEvent,
        });
    }

    private _buildActions(): void {
        const device = this._device;

        this.menu.removeAll();

        if (device.connected && device.pluginEnabled('ping'))
            this._addAction(_('Ping'), 'dialog-information-symbolic', () => device.sendPing());

        if (device.connected && device.pluginEnabled('findmyphone'))
            this._addAction(_('Ring Device'), 'alarm-symbolic', () => device.ring(false));

        // The same action the call notification offers, for when the
        // notification was dismissed or is out of reach. It silences the
        // phone's ringer: the protocol has no way to mute a connected call.
        if (device.connected
            && device.pluginEnabled('telephony')
            && device.telephonyEvent === 'ringing') {
            this._addAction(_('Mute Ring'), 'audio-volume-muted-symbolic', () => device.muteCall());
        }

        if (device.connected && device.pluginEnabled('share'))
            this._addAction(_('Send File…'), 'document-send-symbolic', () => {
                launchBraidApp(['--send-files', device.id]);
            });

        if (device.connected && device.pluginEnabled('clipboard'))
            this._addAction(_('Send Clipboard'), 'edit-copy-symbolic', () => this._sendClipboard());

        if (device.connected && device.pluginEnabled('sms')) {
            // Only names that ship with the icon theme, so a theme without
            // extras (the default Adwaita, for one) cannot render a blank.
            this._addAction(_('Messages'), 'user-available-symbolic', () => {
                launchBraidApp(['--device', device.id, '--messages']);
            });
            // Not an SMS: this goes to the phone's own share sheet, which is
            // what the share plugin is for. Messaging has its own entry above.
            this._addAction(_('Share Text…'), 'send-to-symbolic', () => {
                launchBraidApp(['--text', device.id]);
            });
        }

        if (device.connected && device.pluginEnabled('sftp'))
            this._addSftpMenu();

        if (device.connected && device.pluginEnabled('mpris'))
            this.menu.addMenuItem(new MediaMenu(device));

        if (device.connected && device.pluginEnabled('systemvolume'))
            this.menu.addMenuItem(new AudioMenu(device));

        if (device.connected && device.pluginEnabled('runcommand'))
            this._addCommandMenu();

        if (device.connected && device.pluginEnabled('mousepad'))
            this._addAction(_('Remote Input…'), 'input-mouse-symbolic', () => {
                showRemoteInputDialog(device);
            });

        this.menu.addMenuItem(new PopupMenu.PopupSeparatorMenuItem());
        this._addPairingActions();

        this._addAction(_('Device Settings…'), 'preferences-system-symbolic', () => {
            launchBraidApp(['--preferences', '--device', device.id]);
        });
    }

    private _addCommandMenu(): void {
        const commands = this._device.commands;
        const keys = Object.keys(commands);

        if (keys.length === 0) {
            // The phone may not have sent its list yet; asking again is
            // cheap and the property change rebuilds this menu.
            this._device.requestCommands()
                .catch(error => reportError(error, 'requesting commands'));

            return;
        }

        // A submenu inside the device submenu would close the device menu as
        // soon as this one opened, so commands live directly in the section.
        this.menu.addMenuItem(new PopupMenu.PopupSeparatorMenuItem(_('Run Command')));

        for (const key of keys) {
            const item = new PopupMenu.PopupMenuItem(`${commands[key]}`);

            item.connect('activate', () => {
                this._invoke(() => this._device.runCommand(key));
            });
            this.menu.addMenuItem(item);
        }

        this.menu.addMenuItem(new PopupMenu.PopupSeparatorMenuItem());
        const edit = new PopupMenu.PopupMenuItem(_('Edit Commands…'));

        edit.connect('activate', () => {
            this._invoke(() => {
                launchBraidApp(['--preferences', '--device', this._device.id, '--commands']);
            });
        });
        this.menu.addMenuItem(edit);
    }

    private _addSftpMenu(): void {
        const folders = this._device.sftpFolders;

        if (folders.length === 0) {
            this._addAction(_('Browse Files'), 'folder-symbolic', () => this._browseFiles());
            return;
        }

        // As with commands, the folder list is flat so opening it does not
        // replace the device submenu with a nested one.
        this.menu.addMenuItem(new PopupMenu.PopupSeparatorMenuItem(_('Browse Files')));

        for (const [name, path] of folders) {
            const item = new PopupMenu.PopupMenuItem(name);

            item.connect('activate', () => {
                this.menu.close();
                openUri(GLib.filename_to_uri(path, null));
            });
            this.menu.addMenuItem(item);
        }

        this.menu.addMenuItem(new PopupMenu.PopupSeparatorMenuItem());
        const unmount = new PopupMenu.PopupMenuItem(_('Unmount'));

        unmount.connect('activate', () => {
            this._invoke(() => this._device.unmountSftp());
        });
        this.menu.addMenuItem(unmount);
    }

    private _addPairingActions(): void {
        const state = this._device.pairState;

        switch (state) {
        case 'incoming':
            this._addAction(_('Accept Pairing'), 'object-select-symbolic', () => this._device.acceptPair());
            this._addAction(_('Reject Pairing'), 'window-close-symbolic', () => this._device.rejectPair());
            break;
        case 'requested':
            this._addAction(_('Cancel Pairing'), 'process-stop-symbolic', () => this._device.unpair());
            break;
        case 'paired':
            this._addAction(_('Unpair'), 'edit-delete-symbolic', () => this._device.unpair());
            break;
        case 'unpaired':
            this._addAction(_('Pair'), 'channel-secure-symbolic', () => this._device.pair());
            break;
        default:
            // A state the daemon adds later still offers the only action that
            // makes sense for a device we are not paired with.
            state satisfies never;
            this._addAction(_('Pair'), 'channel-secure-symbolic', () => this._device.pair());
            break;
        }
    }

    private _addAction(label: string, iconName: string, callback: () => unknown): void {
        const item = new PopupMenu.PopupImageMenuItem(label, iconName);

        item.connect('activate', () => {
            this._invoke(callback);
        });
        this.menu.addMenuItem(item);
    }

    private _invoke(callback: () => unknown): void {
        this.menu.close();

        Promise.resolve()
            .then(callback)
            .catch(error => reportError(error, 'running a braid device action'));
    }

    private _sendClipboard(): void {
        const clipboard = this._extension.clipboard;

        if (clipboard === null)
            return;

        clipboard.readText().then(text => {
            if (text === null || text === '')
                return null;

            return this._device.sendClipboard(text);
        }).catch(error => reportError(error, 'sending the clipboard'));
    }

    private _browseFiles(): void {
        const mountPoint = this._device.sftpMountPoint;

        if (mountPoint !== '') {
            openUri(GLib.filename_to_uri(mountPoint, null));
            return;
        }

        this._device.mountSftp().then(() => new Promise<void>(resolve => {
            GLib.timeout_add(GLib.PRIORITY_DEFAULT, MOUNT_SETTLE_MS, () => {
                resolve();
                return GLib.SOURCE_REMOVE;
            });
        })).then(() => {
            const path = this._device.sftpMountPoint;

            if (path !== '')
                openUri(GLib.filename_to_uri(path, null));
            else
                launchBraidApp(['--device', this._device.id, '--browse']);
        }).catch(error => reportError(error, 'mounting the phone filesystem'));
    }
});

/** The menu item instances `DeviceMenuItem` produces. */
export type DeviceMenuItem = InstanceType<typeof DeviceMenuItem>;
