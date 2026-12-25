// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: Braid Developers

//! The extension's preferences.
//!
//! Only presentation choices live here — what the daemon owns (the local
//! device name, per-device plugin toggles, the command editor) is edited in
//! the companion application, which is what this window opens.

import Adw from 'gi://Adw';
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import Gtk from 'gi://Gtk';

import {ExtensionPreferences, gettext as _} from 'resource:///org/gnome/Shell/Extensions/js/extensions/prefs.js';

import {braidAppPath, launchBraidApp} from './utils';

export default class BraidPreferences extends ExtensionPreferences {
    override async fillPreferencesWindow(window: Adw.PreferencesWindow): Promise<void> {
        const settings = this.getSettings();

        window.add(this._shellPage(settings));
        window.add(this._aboutPage());

        // The interesting settings are the daemon's; opening the application
        // is the shortest path to them.
        if (braidAppPath() !== null)
            launchBraidApp(['--preferences']);
    }

    private _shellPage(settings: Gio.Settings): Adw.PreferencesPage {
        const page = new Adw.PreferencesPage({
            title: _('Shell'),
            icon_name: 'preferences-system-symbolic',
        });
        const group = new Adw.PreferencesGroup({
            title: _('Panel and menu'),
            description: _('How braid appears in the shell.'),
        });

        group.add(this._switch(
            settings,
            'show-indicator',
            _('Show a panel icon'),
            _('Show a phone icon while at least one device is connected.')));

        group.add(this._switch(
            settings,
            'show-battery',
            _('Show battery level'),
            _('Show the phone\'s battery percentage in the device list.')));

        page.add(group);

        const notifications = new Adw.PreferencesGroup({
            title: _('Notifications'),
            description: _('Which events the extension reports itself.'),
        });

        notifications.add(this._switch(
            settings,
            'notify-pairing',
            _('Pairing requests'),
            _('Show the verification key and accept or reject a pairing.')));

        notifications.add(this._switch(
            settings,
            'notify-telephony',
            _('Calls'),
            _('Show incoming and ongoing calls, with a mute action.')));

        notifications.add(this._switch(
            settings,
            'notify-transfers',
            _('File transfers'),
            _('Show a notification when a file arrives from a device.')));

        notifications.add(this._switch(
            settings,
            'notify-battery',
            _('Battery warnings'),
            _('Show a notification when a device\'s battery is low or full.')));

        page.add(notifications);

        const app = new Adw.PreferencesGroup({title: _('Application')});
        const row = new Adw.ActionRow({
            title: _('Open Braid'),
            subtitle: _('Pair devices, choose plugins, edit commands and read messages.'),
        });
        const button = new Gtk.Button({
            label: _('Open'),
            valign: Gtk.Align.CENTER,
            css_classes: ['suggested-action'],
        });

        button.connect('clicked', () => launchBraidApp(['--preferences']));
        row.add_suffix(button);
        row.activatable_widget = button;
        app.add(row);
        page.add(app);

        return page;
    }

    private _aboutPage(): Adw.PreferencesPage {
        const page = new Adw.PreferencesPage({
            title: _('About'),
            icon_name: 'help-about-symbolic',
        });
        const group = new Adw.PreferencesGroup();
        const row = new Adw.ActionRow({
            title: _('Braid'),
            subtitle: _('KDE Connect for GNOME — %s').format(this.metadata['version-name'] ?? ''),
        });

        group.add(row);
        page.add(group);

        return page;
    }

    private _switch(settings: Gio.Settings, key: string, title: string,
        subtitle: string): Adw.SwitchRow {
        const row = new Adw.SwitchRow({title, subtitle});

        settings.bind(key, row, 'active', Gio.SettingsBindFlags.DEFAULT);

        return row;
    }
}
