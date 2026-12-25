// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: Braid Developers

//! The audio-output section for one device.
//!
//! The daemon exports the phone's sinks on `dev.braid.Plugin.SystemVolume1`;
//! this module turns them into a slider, a mute button and a "use as default"
//! action. Rows are keyed by sink name and updated in place, because the
//! device's `changed` signal also fires for battery and connectivity updates.
//!
//! The section is added directly to the device submenu rather than being a
//! nested submenu: the shell closes the previously open submenu whenever a
//! submenu opens, so a submenu inside a submenu closes the device menu.

import Clutter from 'gi://Clutter';
import GLib from 'gi://GLib';
import St from 'gi://St';

import * as PopupMenu from 'resource:///org/gnome/shell/ui/popupMenu.js';
import {Slider} from 'resource:///org/gnome/shell/ui/slider.js';
import {gettext as _} from 'resource:///org/gnome/shell/extensions/extension.js';

import type {Device, Sink} from './dbus';
import {reportError} from './utils';

/** How long to wait after a slider move before writing the volume. */
const VOLUME_DEBOUNCE_MS = 150;

/** The widgets of one sink, kept so updates land in place. */
interface AudioRow {
    name: string;
    label: St.Label;
    slider: Slider;
    mute: St.Button;
    useDefault: St.Button;
    updating: boolean;
    dragging: boolean;
    timer: number;
}

/**
 * One phone's output sinks.
 */
export class AudioMenu extends PopupMenu.PopupMenuSection {
    private _device: Device;
    private _rows: Map<string, AudioRow | null>;
    private _requested: boolean;
    private _deviceId: number;

    constructor(device: Device) {
        super();

        this._device = device;
        this._rows = new Map();
        this._requested = false;
        this._deviceId = device.connect('changed', () => this.update());

        this.connect('open-state-changed', (_section, open) => {
            if (open)
                this.update();
        });

        this.update();
    }

    /** Refresh every row from the daemon's cached sink list. */
    update(): void {
        const sinks = this._device.sinks ?? [];

        if (sinks.length === 0) {
            if (!this._requested) {
                this._requested = true;
                this._device.requestSinks().catch(error => {
                    reportError(error, 'requesting the phone audio outputs');
                });
            }

            if (!this._rows.has('')) {
                this._clear();
                const empty = new PopupMenu.PopupMenuItem(_('No audio outputs reported'));

                empty.setSensitive(false);
                this.addMenuItem(empty);
                this._rows.set('', null);
            }

            return;
        }

        const names = sinks.map(sink => sink.name ?? '');
        const existing = [...this._rows.keys()].filter(name => name !== '');

        if (existing.length !== names.length || existing.some(name => !names.includes(name))) {
            this._clear();
            for (const sink of sinks)
                this._addRow(sink);
            return;
        }

        for (const sink of sinks)
            this._updateRow(sink);
    }

    /** Clear the rows and restore the section heading. */
    private _clear(): void {
        for (const row of this._rows.values()) {
            if (row?.timer)
                GLib.source_remove(row.timer);
        }

        this.removeAll();
        this._rows.clear();
        this.addMenuItem(new PopupMenu.PopupSeparatorMenuItem(_('Audio Outputs')));
    }

    private _addRow(sink: Sink): void {
        const name = sink.name ?? '';
        const description = sink.description ?? name;
        const item = new PopupMenu.PopupBaseMenuItem({reactive: false});
        const box = new St.BoxLayout({
            x_expand: true,
            style_class: 'braid-audio-row',
        });

        const label = new St.Label({
            text: description,
            x_expand: true,
            y_align: Clutter.ActorAlign.CENTER,
        });
        const slider = new Slider(0);

        slider.x_expand = true;
        slider.accessible_name = `${description} volume`;

        const mute = new St.Button({
            style_class: 'button',
            child: new St.Icon({icon_name: 'audio-volume-high-symbolic'}),
            accessible_name: _('Mute'),
        });
        const useDefault = new St.Button({
            style_class: 'button',
            child: new St.Icon({icon_name: 'object-select-symbolic'}),
            accessible_name: _('Use as default output'),
        });

        box.add_child(label);
        box.add_child(slider);
        box.add_child(mute);
        box.add_child(useDefault);
        item.add_child(box);
        this.addMenuItem(item);

        const row: AudioRow = {
            name,
            label,
            slider,
            mute,
            useDefault,
            updating: false,
            dragging: false,
            timer: 0,
        };

        this._rows.set(name, row);

        slider.connect('drag-begin', () => {
            row.dragging = true;
        });
        slider.connect('drag-end', () => {
            row.dragging = false;
            this._sendVolume(row);
        });
        slider.connect('notify::value', () => {
            if (row.updating || row.dragging)
                return;

            if (row.timer !== 0)
                GLib.source_remove(row.timer);

            row.timer = GLib.timeout_add(GLib.PRIORITY_DEFAULT, VOLUME_DEBOUNCE_MS, () => {
                row.timer = 0;
                this._sendVolume(row);
                return GLib.SOURCE_REMOVE;
            });
        });

        mute.connect('clicked', () => {
            const current = this._sink(name);

            this._device.setSinkMuted(name, !(current?.muted ?? false)).catch(error => {
                reportError(error, 'muting a phone audio output');
            });
        });
        useDefault.connect('clicked', () => {
            this._device.setSinkDefault(name).catch(error => {
                reportError(error, 'making a phone audio output the default');
            });
        });

        this._updateRow(sink);
    }

    private _updateRow(sink: Sink): void {
        const row = this._rows.get(sink.name ?? '');

        if (row === undefined || row === null)
            return;

        const description = sink.description || sink.name || '';

        row.label.text = description;
        (row.mute.child as St.Icon).icon_name = sink.muted
            ? 'audio-volume-muted-symbolic'
            : 'audio-volume-high-symbolic';
        row.mute.accessible_name = sink.muted ? _('Unmute') : _('Mute');
        row.useDefault.opacity = sink.enabled ? 255 : 128;

        if (!row.dragging && !row.updating) {
            row.updating = true;
            const value = Math.min(Math.max((sink.volume ?? 0) / 100, 0), 1);

            if (Math.abs(row.slider.value - value) > 0.01)
                row.slider.value = value;
            row.updating = false;
        }
    }

    private _sink(name: string): Sink | undefined {
        return (this._device.sinks ?? []).find(sink => sink.name === name);
    }

    private _sendVolume(row: AudioRow): void {
        const volume = Math.round(row.slider.value * 100);

        this._device.setSinkVolume(row.name, volume).catch(error => {
            reportError(error, 'setting a phone audio output volume');
        });
    }

    override destroy(): void {
        if (this._deviceId !== 0) {
            this._device.disconnect(this._deviceId);
            this._deviceId = 0;
        }

        for (const row of this._rows.values()) {
            if (row?.timer)
                GLib.source_remove(row.timer);
        }

        this._rows.clear();
        super.destroy();
    }
}
