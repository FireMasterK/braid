// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: Braid Developers

//! A remote trackpad for the phone, in a modal dialog.
//!
//! The daemon already handles the opposite direction — the phone driving the
//! desktop — through Mutter's RemoteDesktop portal. This is the other way
//! round: the desktop points the phone, which is what the `mousepad` plugin's
//! outgoing `kdeconnect.mousepad.request` packets are for. Pointer motion is
//! coalesced on a 16 ms tick so a slow pointer does not become a packet flood.

import Clutter from 'gi://Clutter';
import GLib from 'gi://GLib';
import GObject from 'gi://GObject';
import St from 'gi://St';

import * as ModalDialog from 'resource:///org/gnome/shell/ui/modalDialog.js';
import {gettext as _} from 'resource:///org/gnome/shell/extensions/extension.js';

import type {Device} from './dbus';
import {reportError} from './utils';

const MOTION_INTERVAL_MS = 16;
const MOTION_SCALE = 1.6;

/** KDE Connect special key codes, matching `braid-proto/src/keymap.rs`. */
const SPECIAL_KEYS: readonly {label: string; code: number}[] = Object.freeze([
    {label: '⌫', code: 1},   // Backspace
    {label: '⇥', code: 2},   // Tab
    {label: '←', code: 4},   // Left
    {label: '↑', code: 5},   // Up
    {label: '→', code: 6},   // Right
    {label: '↓', code: 7},   // Down
    {label: '⇞', code: 8},   // Page Up
    {label: '⇟', code: 9},   // Page Down
    {label: '⏎', code: 12},  // Return
    {label: '⌦', code: 13},  // Delete
    {label: 'Esc', code: 14},// Escape
]);

interface TrackpadSignals extends GObject.SignalSignatures {
    'moved': (dx: number, dy: number) => void;
    'clicked': () => void;
    'scrolled': (dx: number, dy: number) => void;
}

/**
 * A touch area that reports pointer motion, clicks and scrolls.
 */
const Trackpad = GObject.registerClass({
    GTypeName: 'BraidTrackpad',
    Signals: {
        'moved': {param_types: [GObject.TYPE_DOUBLE, GObject.TYPE_DOUBLE]},
        'clicked': {},
        'scrolled': {param_types: [GObject.TYPE_DOUBLE, GObject.TYPE_DOUBLE]},
    },
}, class Trackpad extends St.Widget {
    declare connect: GObject.SignalMethods<this, TrackpadSignals>['connect'];
    declare emit: GObject.SignalMethods<this, TrackpadSignals>['emit'];

    override _init(): void {
        super._init({
            style_class: 'braid-trackpad',
            reactive: true,
            x_expand: true,
            y_expand: true,
            can_focus: true,
        });

        const pan = new Clutter.PanGesture();

        pan.set_begin_threshold(0);
        pan.connect('pan-update', () => {
            const delta = pan.get_delta_abs();

            this.emit('moved', delta.get_x() * MOTION_SCALE, delta.get_y() * MOTION_SCALE);
        });
        this.add_action(pan);

        const scroll = new Clutter.ScrollController({
            flags: Clutter.ScrollControllerFlags.PHYSICAL_DIRECTION,
        });

        scroll.connect('scroll', (_controller, _sprite, _source, dx, dy) => {
            this.emit('scrolled', dx, dy);
        });
        this.add_action(scroll);
        this.connect('button-release-event', (_actor, event) => {
            switch (event.get_button()) {
            case Clutter.BUTTON_PRIMARY:
                this.emit('clicked');
                return Clutter.EVENT_STOP;
            case Clutter.BUTTON_SECONDARY:
                this.emit('clicked');
                return Clutter.EVENT_STOP;
            default:
                return Clutter.EVENT_PROPAGATE;
            }
        });
    }
});

/** Show the remote trackpad for a device. */
export function showRemoteInputDialog(device: Device): void {
    const dialog = new ModalDialog.ModalDialog({styleClass: 'braid-remote-input'});
    const title = new St.Label({
        text: _('Remote input for %s').format(device.name),
        style_class: 'braid-dialog-title',
    });

    dialog.contentLayout.add_child(title);

    const pad = new Trackpad();
    const send = (body: Record<string, GLib.Variant>) => device.sendPointer(body)
        .catch(error => reportError(error, 'sending a remote input event'));

    let pendingX = 0;
    let pendingY = 0;
    let pendingId = 0;

    const flush = (): boolean => {
        pendingId = 0;

        if (pendingX === 0 && pendingY === 0)
            return GLib.SOURCE_REMOVE;

        send({
            dx: GLib.Variant.new_double(pendingX),
            dy: GLib.Variant.new_double(pendingY),
        });
        pendingX = 0;
        pendingY = 0;

        return GLib.SOURCE_REMOVE;
    };

    pad.connect('moved', (_pad, dx, dy) => {
        pendingX += dx;
        pendingY += dy;

        if (pendingId === 0)
            pendingId = GLib.timeout_add(GLib.PRIORITY_DEFAULT, MOTION_INTERVAL_MS, flush);
    });

    pad.connect('scrolled', (_pad, dx, dy) => {
        send({
            scroll: GLib.Variant.new_boolean(true),
            dx: GLib.Variant.new_double(dx),
            dy: GLib.Variant.new_double(dy),
        });
    });

    pad.connect('clicked', () => {
        send({singleclick: GLib.Variant.new_boolean(true)});
    });

    dialog.contentLayout.add_child(pad);

    const buttons = new St.BoxLayout({
        style_class: 'braid-key-row',
        x_expand: true,
    });

    const clickButton = (label: string, callback: () => void) => {
        const button = new St.Button({
            style_class: 'braid-key-button',
            label,
            can_focus: true,
        });

        button.connect('clicked', callback);
        buttons.add_child(button);
    };

    clickButton(_('Left click'), () => send({singleclick: GLib.Variant.new_boolean(true)}));
    clickButton(_('Right click'), () => send({rightclick: GLib.Variant.new_boolean(true)}));
    clickButton(_('Middle click'), () => send({middleclick: GLib.Variant.new_boolean(true)}));

    for (const key of SPECIAL_KEYS) {
        clickButton(key.label, () => {
            send({specialKey: GLib.Variant.new_int64(key.code)});
        });
    }

    dialog.contentLayout.add_child(buttons);

    const hint = new St.Label({
        text: _('Drag to move the pointer, scroll with two fingers, use the buttons for keys.'),
        style_class: 'braid-dialog-hint',
    });

    dialog.contentLayout.add_child(hint);
    dialog.addButton({label: _('Done'), action: () => dialog.close(), key: Clutter.KEY_Escape});
    dialog.connect('closed', () => {
        if (pendingId !== 0) {
            GLib.source_remove(pendingId);
            pendingId = 0;
        }
    });
    dialog.setInitialKeyFocus(pad);
    dialog.open();
}
