// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: Braid Developers

//! Check braid's published MPRIS players the way GNOME Shell does.
//!
//! Braid publishes each phone player as `org.mpris.MediaPlayer2.braid_*`, which
//! is what GNOME's media widget lists in the top bar. This script mirrors what
//! the widget does: list names with the player prefix, read `Identity`, require
//! `CanPlay`, unpack `Metadata` (`xesam:artist` must be an array of strings),
//! then drive `PlayPause`/`Next`/`Previous`.
//!
//! Run it against `fake_phone_player`:
//!
//! ```text
//! cargo run -p braid-desktop --example fake_phone_player -- "Demo" 30
//! gjs -m crates/braid-desktop/examples/shell-media-widget.js
//! ```

import Gio from 'gi://Gio';
import System from 'system';

const PREFIX = 'org.mpris.MediaPlayer2.';
const ROOT_INTERFACE = 'org.mpris.MediaPlayer2';
const BRAID_PREFIX = `${PREFIX}braid_`;
const PATH = '/org/mpris/MediaPlayer2';

let failures = 0;

function fail(message) {
    failures++;
    printerr(`FAIL ${message}`);
}

function checkPlayer(busName) {
    const root = Gio.DBusProxy.new_sync(Gio.DBus.session, Gio.DBusProxyFlags.NONE, null,
        busName, PATH, ROOT_INTERFACE, null);
    const player = Gio.DBusProxy.new_sync(Gio.DBus.session, Gio.DBusProxyFlags.NONE, null,
        busName, PATH, 'org.mpris.MediaPlayer2.Player', null);

    const identity = root.get_cached_property('Identity')?.deepUnpack();
    const desktopEntry = root.get_cached_property('DesktopEntry')?.deepUnpack();
    const canPlay = player.get_cached_property('CanPlay')?.deepUnpack();
    const status = player.get_cached_property('PlaybackStatus')?.deepUnpack();
    const canNext = player.get_cached_property('CanGoNext')?.deepUnpack();
    const canPrevious = player.get_cached_property('CanGoPrevious')?.deepUnpack();

    // Shell's MprisPlayer unpacks each value of the `a{sv}` itself.
    const rawMetadata = player.get_cached_property('Metadata')?.deepUnpack() ?? {};
    const metadata = {};
    for (const key in rawMetadata)
        metadata[key] = rawMetadata[key].deepUnpack();

    const artists = metadata['xesam:artist'];

    print(`player ${busName}`);
    print(`  source title: ${desktopEntry ? `app ${desktopEntry}` : identity}`);
    print(`  status=${status} canPlay=${canPlay} canNext=${canNext} canPrevious=${canPrevious}`);
    print(`  track=${metadata['xesam:title']} artist=${JSON.stringify(artists)}`);
    print(`  artUrl=${metadata['mpris:artUrl']} lengthUs=${metadata['mpris:length']} trackid=${metadata['mpris:trackid']}`);

    if (!identity)
        fail(`${busName}: no Identity, the widget would show nothing`);
    if (canPlay !== true)
        fail(`${busName}: CanPlay is ${canPlay}, the widget hides the player`);
    if (typeof metadata['xesam:title'] !== 'string')
        fail(`${busName}: xesam:title is not a string`);
    if (!Array.isArray(artists) || !artists.every(artist => typeof artist === 'string'))
        fail(`${busName}: xesam:artist is not an array of strings`);
    if (typeof metadata['mpris:trackid'] !== 'string')
        fail(`${busName}: mpris:trackid is missing, SetPosition would be rejected`);

    for (const method of ['PlayPause', 'Next', 'Previous']) {
        try {
            player.call_sync(method, null, Gio.DBusCallFlags.NONE, 2000, null);
            print(`  ${method} ok`);
        } catch (error) {
            fail(`${busName}: ${method} failed: ${error.message}`);
        }
    }
}

const [names] = Gio.DBus.session.call_sync('org.freedesktop.DBus', '/org/freedesktop/DBus',
    'org.freedesktop.DBus', 'ListNames', null, null, Gio.DBusCallFlags.NONE, -1, null)
    .deepUnpack();
const braidPlayers = names.filter(name => name.startsWith(BRAID_PREFIX));

print(`braid players on the bus: ${braidPlayers.length}`);
if (braidPlayers.length === 0)
    fail('no braid players found; start fake_phone_player first');

for (const name of braidPlayers)
    checkPlayer(name);

if (failures > 0) {
    printerr(`${failures} problem(s)`);
    System.exit(1);
}

print('all braid players satisfy the Shell media widget contract');
