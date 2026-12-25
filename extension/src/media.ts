// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: Braid Developers

//! The multimedia section for one device.
//!
//! The daemon exports the phone's players on `dev.braid.Plugin.Mpris1`; this
//! module puts transport buttons next to each one. The daemon owns the
//! protocol, so every button is a `Control` call and nothing is stateful here:
//! a player the phone stops advertising simply disappears on the next rebuild.
//!
//! Like the audio section, this is added directly to the device submenu rather
//! than as a nested submenu.

import St from 'gi://St';

import * as PopupMenu from 'resource:///org/gnome/shell/ui/popupMenu.js';
import {gettext as _} from 'resource:///org/gnome/shell/extensions/extension.js';

import type {Device} from './dbus';
import {reportError} from './utils';

/**
 * The controls every remote player is expected to accept.
 *
 * The action strings are the wire spellings the daemon dispatches, and the
 * labels are thunks because `gettext` resolves the calling extension from the
 * stack, which is not registered until its module has finished evaluating.
 */
const TRANSPORT: [string, string, () => string][] = [
    ['Previous', 'media-skip-backward-symbolic', () => _('Previous')],
    ['Play', 'media-playback-start-symbolic', () => _('Play')],
    ['Pause', 'media-playback-pause-symbolic', () => _('Pause')],
    ['Next', 'media-skip-forward-symbolic', () => _('Next')],
];

/**
 * One phone's media players, with transport buttons.
 */
export class MediaMenu extends PopupMenu.PopupMenuSection {
    private _device: Device;
    private _players: string[];
    private _empty: boolean;
    private _requested: boolean;
    private _deviceId: number;

    constructor(device: Device) {
        super();

        this._device = device;
        this._players = [];
        this._empty = false;
        this._requested = false;
        this._deviceId = device.connect('changed', () => this.update());

        this.connect('open-state-changed', (_section, open) => {
            if (open)
                this.update();
        });

        this.update();
    }

    /** Rebuild the player rows when the phone's list changes. */
    update(): void {
        const players = this._device.mediaPlayers;

        if (players.length === 0) {
            // The phone may not have sent its list yet; asking again is cheap
            // and the property change brings us back here.
            if (!this._requested) {
                this._requested = true;
                this._device.requestPlayers().catch(error => {
                    reportError(error, 'requesting the phone media players');
                });
            }

            if (!this._empty) {
                this._empty = true;
                this._players = [];
                this._clear();
                const empty = new PopupMenu.PopupMenuItem(_('No players reported'));

                empty.setSensitive(false);
                this.addMenuItem(empty);
            }

            return;
        }

        this._empty = false;

        if (players.length === this._players.length
            && players.every((player, index) => player === this._players[index]))
            return;

        this._clear();
        this._players = players;

        for (const player of players)
            this._addPlayer(player);
    }

    /** Clear the rows and restore the section heading. */
    private _clear(): void {
        this.removeAll();
        this.addMenuItem(new PopupMenu.PopupSeparatorMenuItem(_('Multimedia Control')));
    }

    private _addPlayer(player: string): void {
        // The peer sends full MPRIS names; the last segment is the name users
        // recognise ("spotify", not "org.mpris.MediaPlayer2.spotify").
        const segments = player.split('.');
        const title = segments[segments.length - 1] ?? player;
        const label = new PopupMenu.PopupMenuItem(title);

        label.setSensitive(false);
        this.addMenuItem(label);

        const item = new PopupMenu.PopupBaseMenuItem({reactive: false});
        const box = new St.BoxLayout({
            x_expand: true,
            style_class: 'braid-media-row',
        });

        for (const [action, iconName, label] of TRANSPORT) {
            const button = new St.Button({
                style_class: 'button',
                child: new St.Icon({icon_name: iconName}),
                accessible_name: `${label()}: ${title}`,
            });

            button.connect('clicked', () => {
                this._device.controlPlayer(player, action).catch(error => {
                    reportError(error, `controlling ${player}`);
                });
            });
            box.add_child(button);
        }

        item.add_child(box);
        this.addMenuItem(item);
    }

    override destroy(): void {
        if (this._deviceId !== 0) {
            this._device.disconnect(this._deviceId);
            this._deviceId = 0;
        }

        this._players = [];
        super.destroy();
    }
}
