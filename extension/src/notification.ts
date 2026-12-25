// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: Braid Developers

//! Notifications in the shell's message tray.
//!
//! Two things land here. First, the daemon asks the shell to show a phone
//! notification through `dev.braid.Shell1.ShowNotification`, which lets a
//! repliable notification open an entry in the dialog and answer with
//! `dev.braid.Plugin.Notifications1.Reply`. Second, the extension itself
//! reports pairing requests, calls and finished transfers, because those are
//! facts about the local session rather than the phone.

import Clutter from 'gi://Clutter';
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import GObject from 'gi://GObject';
import St from 'gi://St';

import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import * as MessageTray from 'resource:///org/gnome/shell/ui/messageTray.js';
import * as ModalDialog from 'resource:///org/gnome/shell/ui/modalDialog.js';
import {gettext as _} from 'resource:///org/gnome/shell/extensions/extension.js';

import type {Device} from './dbus';
import type BraidExtension from './extension';
import {launchBraidApp, reportError} from './utils';

const SOURCE_ICON = 'phone-symbolic';

/** A notification the daemon sends over `ShowNotification`. */
export interface ExternalNotification {
    device?: string;
    app?: string;
    title?: string;
    body?: string;
    /** Flat `[key, label, key, label, …]` pairs. */
    actions?: string[];
    replyId?: string;
    remoteId?: string;
    silent?: boolean;
    clearable?: boolean;
    urgency?: number;
    icon?: string;
    time?: string;
}

/** A button on a notification the extension raises itself. */
export interface NotificationAction {
    label: string;
    callback: () => void;
}

/** A notification the extension raises itself. */
export interface NotificationRequest {
    key: string;
    title: string;
    body?: string;
    iconName?: string;
    /** Base64 image to use instead of the themed icon, e.g. a caller's photo. */
    iconData?: string;
    urgency?: MessageTray.Urgency;
    resident?: boolean;
    actions?: NotificationAction[];
}

/**
 * A message tray source. Opening it points the user at the companion app.
 */
const BraidSource = GObject.registerClass({
    GTypeName: 'BraidSource',
}, class BraidSource extends MessageTray.Source {
    override _init(title: string, iconName?: string): void {
        super._init({title, iconName: iconName ?? SOURCE_ICON});
    }

    override open(): void {
        launchBraidApp(['--messages']);
    }
});

/**
 * Shows, tracks and withdraws shell notifications.
 */
export class BraidNotificationService {
    private readonly _extension: BraidExtension;
    private readonly _sources: Map<string, MessageTray.Source>;
    private readonly _notifications: Map<string, MessageTray.Notification>;
    private readonly _withdrawing: WeakSet<MessageTray.Notification>;
    private _counter = 0;
    // Set once the extension is disabled. A D-Bus call can still arrive while
    // the exported object is being unowned, and adding a notification to a
    // source that has already been destroyed raises from GObject.
    private _destroyed = false;

    constructor(extension: BraidExtension) {
        this._extension = extension;
        this._sources = new Map();
        this._notifications = new Map();
        this._withdrawing = new WeakSet();
        this._counter = 0;
    }

    /**
     * One source per device for the extension's own notifications, and one per
     * app and device for the daemon's, so the tray groups them sensibly.
     */
    source(key: string, title: string, iconName?: string): MessageTray.Source {
        const existing = this._sources.get(key);

        if (existing !== undefined) {
            existing.title = title;
            existing.iconName = iconName ?? SOURCE_ICON;

            return existing;
        }

        const source = new BraidSource(title, iconName);

        Main.messageTray.add(source);
        this._sources.set(key, source);

        return source;
    }

    /**
     * Show the `ShowNotification` dictionary the daemon sends.
     *
     * Returns the token to pass back to `WithdrawNotification`.
     */
    showExternal(request: ExternalNotification): string {
        if (this._destroyed)
            return '';

        const deviceId = `${request.device ?? ''}`;
        const device = this._extension.client?.getDevice(deviceId) ?? null;
        const appName = `${request.app ?? device?.name ?? _('Braid')}`;
        const title = `${request.title ?? appName}`;
        const body = `${request.body ?? ''}`;
        const remoteId = `${request.remoteId ?? ''}`;
        const replyId = `${request.replyId ?? ''}`;
        const silent = Boolean(request.silent);
        const clearable = request.clearable !== false;
        const urgency = Number(request.urgency ?? (silent ? 0 : 1));
        const iconPath = `${request.icon ?? ''}`;
        const time = `${request.time ?? ''}`;
        // One source per app per device, the way GNOME groups desktop
        // notifications; the app is then visible as the source title instead
        // of being swallowed by the device name.
        const sourceKey = `device:${deviceId}:${appName}`;
        const iconName = device?.iconName ?? SOURCE_ICON;

        const source = this.source(sourceKey, appName, iconName);
        const token = remoteId !== '' && deviceId !== ''
            ? `${deviceId}|${remoteId}`
            : `braid-${++this._counter}`;

        // A phone updates a notification by re-sending the same id; replace
        // the old copy instead of stacking a second one.
        this.withdraw(token);

        const notification = new MessageTray.Notification({
            source,
            title,
            body,
            gicon: this._icon(iconPath, iconName),
            urgency: urgency >= 2
                ? MessageTray.Urgency.CRITICAL
                : (urgency <= 0 ? MessageTray.Urgency.LOW : MessageTray.Urgency.NORMAL),
            isTransient: !clearable,
        });

        // Phone text is plain text; the Shell would otherwise interpret any
        // `<` in a message as Pango markup.
        notification.useBodyMarkup = false;

        // The protocol's `silent` flag is the only sound information a phone
        // sends. Play the shell's usual instant-message sound unless the phone
        // asked for quiet; the tray still honours the desktop's own
        // "notification sound" setting before playing anything.
        if (!silent)
            notification.sound = new MessageTray.Sound(null, 'message-new-instant');

        const seconds = Number.parseInt(time, 10);

        if (Number.isFinite(seconds) && seconds > 0) {
            try {
                notification.datetime = GLib.DateTime.new_from_unix_local(
                    Math.floor(seconds / 1000));
            } catch (error) {
                reportError(error, 'setting a notification timestamp');
            }
        }

        const actions = Array.isArray(request.actions) ? request.actions : [];

        for (let i = 0; i + 1 < actions.length; i += 2) {
            const key = `${actions[i]}`;
            const label = `${actions[i + 1]}`;

            notification.addAction(label, () => {
                device?.invokeNotificationAction(remoteId, key)
                    .catch(error => reportError(error, 'invoking a notification action'));
            });
        }

        if (replyId !== '' && device !== null) {
            notification.resident = true;
            notification.addAction(_('Reply'), () => {
                this.promptReply(device, replyId);
            });
        }

        if (actions.length > 0)
            notification.resident = true;

        // Tell the phone when the user dismisses the notification, so its
        // notification shade does not keep a stale entry. Withdrawals we make
        // ourselves are marked first and stay silent, and a local expiry is
        // not a dismissal: the phone may still be holding the notification.
        notification.connect('destroy', (_notification, reason) => {
            if (this._withdrawing.has(notification))
                return;

            if (reason !== MessageTray.NotificationDestroyedReason.DISMISSED)
                return;

            if (!clearable || remoteId === '' || device === null)
                return;

            device.dismissNotification(remoteId)
                .catch(error => reportError(error, 'dismissing a mirrored notification'));
        });

        this._track(token, notification);
        source.addNotification(notification);

        return token;
    }

    /** Show a notification the extension raises itself. */
    notify(request: NotificationRequest): string {
        if (this._destroyed)
            return '';

        const {key, title, body, iconName, iconData, urgency, resident = false, actions = []} =
            request;
        const source = this.source(key, title, iconName);
        const notification = new MessageTray.Notification({
            source,
            title,
            body,
            gicon: this._gicon(iconData, iconName),
            urgency: urgency ?? MessageTray.Urgency.NORMAL,
            isTransient: !resident && actions.length === 0,
        });

        notification.resident = resident || actions.length > 0;

        for (const action of actions)
            notification.addAction(action.label, () => action.callback());

        const token = `braid-${++this._counter}`;

        this._track(token, notification);
        source.addNotification(notification);

        return token;
    }

    /**
     * A themed icon, or the base64 image when the peer sent one.
     *
     * A corrupt image falls back to the themed icon rather than raising: a
     * call must never be hidden because its contact photo is unreadable.
     */
    private _gicon(iconData: string | undefined, iconName: string | undefined): Gio.Icon {
        const fallback = new Gio.ThemedIcon({name: iconName ?? SOURCE_ICON});

        if (iconData === undefined || iconData === '')
            return fallback;

        try {
            const bytes = GLib.base64_decode(iconData);

            if (bytes.length === 0)
                return fallback;

            return new Gio.BytesIcon({bytes: new GLib.Bytes(bytes)});
        } catch (error) {
            reportError(error, 'decoding a contact photo');
            return fallback;
        }
    }

    /** Withdraw a notification by the token `showExternal` or `notify` returned. */
    withdraw(token: string): void {
        const notification = this._notifications.get(token);

        if (notification === undefined)
            return;

        this._notifications.delete(token);
        this._withdrawing.add(notification);
        notification.destroy(MessageTray.NotificationDestroyedReason.DISMISSED);
    }

    /** Ask the user for an inline reply and send it to the phone. */
    promptReply(device: Device, requestReplyId: string): void {
        const dialog = new ModalDialog.ModalDialog({styleClass: 'braid-reply-dialog'});
        const entry = new St.Entry({
            hint_text: _('Type a message'),
            can_focus: true,
            x_expand: true,
        });

        dialog.contentLayout.add_child(new St.Label({
            text: _('Reply to %s').format(device.name),
            style_class: 'braid-reply-prompt',
        }));
        dialog.contentLayout.add_child(entry);

        const send = () => {
            const message = entry.text;

            if (message === '') {
                dialog.close();
                return;
            }

            entry.text = '';
            device.replyNotification(requestReplyId, message)
                .catch(error => reportError(error, 'sending a notification reply'));
            dialog.close();
        };

        dialog.addButton({label: _('Cancel'), action: () => dialog.close(), key: Clutter.KEY_Escape});
        dialog.addButton({label: _('Send'), action: send, default: true});
        entry.clutter_text.connect('activate', send);
        dialog.setInitialKeyFocus(entry);
        dialog.open();
    }

    /** Destroy every source and notification. */
    destroy(): void {
        this._destroyed = true;

        const sources = [...this._sources.values()];

        // Clear the lookup table first: a late notification must not be added
        // to a source that is about to be destroyed.
        this._sources.clear();

        for (const token of [...this._notifications.keys()])
            this.withdraw(token);

        for (const source of sources)
            source.destroy(MessageTray.NotificationDestroyedReason.SOURCE_CLOSED);
    }

    /** A file icon when the phone sent one, otherwise a themed icon. */
    private _icon(iconPath: string, iconName: string): Gio.Icon {
        if (iconPath !== '') {
            try {
                const file = Gio.File.new_for_path(iconPath);

                if (file.query_exists(null))
                    return new Gio.FileIcon({file});
            } catch (error) {
                reportError(error, 'loading a notification icon');
            }
        }

        return new Gio.ThemedIcon({name: iconName});
    }

    private _track(token: string, notification: MessageTray.Notification): void {
        this._notifications.set(token, notification);
        notification.connect('destroy', () => {
            this._notifications.delete(token);
        });
    }
}
