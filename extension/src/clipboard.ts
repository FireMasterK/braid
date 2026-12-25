// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: Braid Developers

//! The clipboard and notification portal the daemon borrows.
//!
//! Wayland gives a background process no supported way to read the clipboard,
//! so the daemon reads and writes it through us: it claims `dev.braid.Shell`
//! and exports `dev.braid.Shell1` at `/dev/braid/Shell`. The same object is
//! the daemon's way to ask for a notification that lives in the shell's
//! message tray, where an inline reply can reach the phone.

import GdkPixbuf from 'gi://GdkPixbuf';
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import Meta from 'gi://Meta';
import St from 'gi://St';

import type {BraidNotificationService} from './notification';
import type {Dict} from './utils';
import {SHELL_BUS_NAME, SHELL_INTERFACE, SHELL_PATH, reportError, unpackDict} from './utils';

const INTERFACE_XML = `
<node>
  <interface name="${SHELL_INTERFACE}">
    <property name="HasClipboard" type="b" access="read"/>
    <method name="GetClipboard">
      <arg type="s" name="Content" direction="out"/>
    </method>
    <method name="SetClipboard">
      <arg type="s" name="Content" direction="in"/>
    </method>
    <method name="ExportClipboard">
      <arg type="s" name="OutDir" direction="in"/>
      <arg type="t" name="MaxBytes" direction="in"/>
      <arg type="s" name="Kind" direction="out"/>
      <arg type="s" name="Mimetype" direction="out"/>
      <arg type="s" name="Value" direction="out"/>
    </method>
    <method name="ImportClipboard">
      <arg type="s" name="Path" direction="in"/>
      <arg type="b" name="IsImage" direction="in"/>
    </method>
    <method name="ShowNotification">
      <arg type="a{sv}" name="Notification" direction="in"/>
      <arg type="s" name="Token" direction="out"/>
    </method>
    <method name="WithdrawNotification">
      <arg type="s" name="Token" direction="in"/>
    </method>
    <signal name="ClipboardOwnerChanged">
      <arg type="s" name="Owner"/>
    </signal>
  </interface>
</node>
`;

const READ_TIMEOUT_MS = 250;
const REMOTE_OWNER_MS = 2000;
const OUTBOX_MAX_AGE_MS = 10 * 60 * 1000;
// Sweeping the outbox costs a directory walk on the Shell's main loop, and the
// daemon is blocked on `ExportClipboard` while it runs. Once a minute is enough
// to clear what a crash left behind.
const OUTBOX_CLEAN_INTERVAL_MS = 60 * 1000;

const EXTENSION_MIMETYPES: Readonly<Record<string, string>> = Object.freeze({
    png: 'image/png',
    jpg: 'image/jpeg',
    jpeg: 'image/jpeg',
    gif: 'image/gif',
    webp: 'image/webp',
    bmp: 'image/bmp',
});

/** How the clipboard contents are handed to the daemon. */
interface ClipboardExport {
    kind: 'none' | 'file' | 'image' | 'text';
    mimetype: string;
    value: string;
}

/** A file the clipboard names, with the mimetype the file manager reported. */
interface CopiedFile {
    path: string;
    mimetype: string;
}

/**
 * `dev.braid.Shell1` on the session bus.
 *
 * Construct one while the extension is enabled and call {@link export}; the
 * object stays alive until {@link destroy}.
 */
export class ClipboardService {
    private _notifications: BraidNotificationService | null;
    private _nameId = 0;
    private _exported = false;
    private _copying = false;
    private _importing = false;
    private _outboxCleanedAt = 0;
    private _ownedSource: Meta.SelectionSourceMemory | null;
    private readonly _selection: Meta.Selection;
    private _ownerId: number;
    private readonly _impl: Gio.DBusExportedObject;

    constructor(options: {notifications?: BraidNotificationService} = {}) {
        this._notifications = options.notifications ?? null;
        this._ownedSource = null;
        this._selection = global.display.get_selection();
        this._ownerId = this._selection.connect(
            'owner-changed',
            this._onOwnerChanged.bind(this));

        this._impl = Gio.DBusExportedObject.wrapJSObject(INTERFACE_XML, this._methods());
    }

    /**
     * Attach the notification service after both are constructed.
     */
    setNotifications(notifications: BraidNotificationService): void {
        this._notifications = notifications;
    }

    /** Claim `dev.braid.Shell` and export the object. */
    export(): void {
        this._nameId = Gio.bus_own_name(
            Gio.BusType.SESSION,
            SHELL_BUS_NAME,
            Gio.BusNameOwnerFlags.NONE,
            connection => {
                try {
                    this._impl.export(connection, SHELL_PATH);
                    this._exported = true;
                } catch (error) {
                    reportError(error, 'exporting dev.braid.Shell1');
                }
            },
            null,
            () => {
                if (!this._exported)
                    return;

                try {
                    this._impl.unexport();
                } catch (error) {
                    reportError(error, 'unexporting dev.braid.Shell1');
                }

                this._exported = false;
            });
    }

    /** The current clipboard text, or `null` when there is none. */
    readText(): Promise<string | null> {
        return new Promise(resolve => {
            let settled = false;
            const finish = (text: string | null) => {
                if (settled)
                    return;

                settled = true;
                resolve(text);
            };

            try {
                St.Clipboard.get_default().get_text(St.ClipboardType.CLIPBOARD,
                    (_clipboard, text) => finish(text ?? null));
            } catch (error) {
                reportError(error, 'reading the clipboard');
                finish(null);
                return;
            }

            GLib.timeout_add(GLib.PRIORITY_DEFAULT, READ_TIMEOUT_MS, () => {
                finish(null);

                return GLib.SOURCE_REMOVE;
            });
        });
    }

    /** Release the name and drop the selection watcher. */
    destroy(): void {
        if (this._ownerId !== 0)
            this._selection.disconnect(this._ownerId);

        this._ownerId = 0;

        if (this._exported) {
            try {
                this._impl.unexport();
            } catch (error) {
                reportError(error, 'unexporting dev.braid.Shell1');
            }
        }

        this._exported = false;

        if (this._nameId !== 0)
            Gio.bus_unown_name(this._nameId);

        this._nameId = 0;
    }

    private _methods(): Record<string, unknown> {
        const service = this;

        return {
            get HasClipboard() {
                return service._hasClipboard();
            },
            GetClipboardAsync: (params: GLib.Variant, invocation: Gio.DBusMethodInvocation) => {
                this._getClipboard(params, invocation);
            },
            SetClipboard: (content: string) => {
                this._setClipboard(content);
            },
            ExportClipboardAsync: (params: GLib.Variant, invocation: Gio.DBusMethodInvocation) => {
                this._exportClipboard(params, invocation);
            },
            ImportClipboard: (path: string, isImage: boolean) => {
                this._importClipboard(path, isImage);
            },
            ShowNotification: (dictionary: Dict) => this._showNotification(dictionary),
            WithdrawNotification: (token: string) => {
                this._withdrawNotification(token);
            },
        };
    }

    private _hasClipboard(): boolean {
        return this._selection !== null;
    }

    private _getClipboard(_params: GLib.Variant, invocation: Gio.DBusMethodInvocation): void {
        this.readText().then(text => {
            invocation.return_value(new GLib.Variant('(s)', [text ?? '']));
        }).catch(error => {
            reportError(error, 'reading the clipboard');
            invocation.return_value(new GLib.Variant('(s)', ['']));
        });
    }

    private _setClipboard(content: string): void {
        try {
            St.Clipboard.get_default().set_text(St.ClipboardType.CLIPBOARD, `${content ?? ''}`);
        } catch (error) {
            reportError(error, 'writing the clipboard');
        }
    }

    /**
     * Hand the current clipboard to the daemon.
     *
     * The daemon decides whether sharing is allowed; this only reports what is
     * there. A copied file is passed by path, an image is written into the
     * daemon's outbox as PNG, and text is returned inline.
     */
    private _exportClipboard(params: GLib.Variant, invocation: Gio.DBusMethodInvocation): void {
        const [outDir, maxBytes] = params.deepUnpack() as [string, bigint | number];

        this._export(outDir, Number(maxBytes)).then(result => {
            invocation.return_value(new GLib.Variant('(sss)', [
                result.kind,
                result.mimetype,
                result.value,
            ]));
        }).catch(error => {
            reportError(error, 'exporting the clipboard');
            invocation.return_value(new GLib.Variant('(sss)', ['none', '', '']));
        });
    }

    /** Classify the clipboard and, for files and images, make it readable. */
    private async _export(outDir: string, maxBytes: number): Promise<ClipboardExport> {
        const none: ClipboardExport = {kind: 'none', mimetype: '', value: ''};
        const mimetypes = this._mimetypes();

        // A copied file wins over its text representation: file managers offer
        // both, and the file is what the user meant.
        const copied = await this._copiedFile(mimetypes, maxBytes);

        if (copied !== null)
            return {kind: 'file', mimetype: copied.mimetype, value: copied.path};

        const imageMime = mimetypes.find(mime => mime.startsWith('image/'));

        if (imageMime !== undefined) {
            const bytes = await this._readBytes(imageMime);

            if (bytes !== null) {
                if (bytes.get_size() > maxBytes) {
                    log(`braid: the clipboard image is larger than ${maxBytes} bytes`);
                    return none;
                }

                const path = this._writeImage(outDir, bytes, imageMime);

                if (path !== null)
                    return {kind: 'image', mimetype: 'image/png', value: path};
            }
        }

        const text = await this.readText();

        if (text === null || text === '')
            return none;
        if (new TextEncoder().encode(text).length > maxBytes)
            return none;

        return {kind: 'text', mimetype: 'text/plain', value: text};
    }

    /** The mimetypes the clipboard offers, or an empty list. */
    private _mimetypes(): string[] {
        try {
            return this._selection.get_mimetypes(Meta.SelectionType.SELECTION_CLIPBOARD) ?? [];
        } catch (error) {
            reportError(error, 'reading the clipboard mimetypes');
        }

        try {
            return St.Clipboard.get_default().get_mimetypes(St.ClipboardType.CLIPBOARD) ?? [];
        } catch (error) {
            return [];
        }
    }

    /** Read one representation of the clipboard as bytes. */
    private _readBytes(mimetype: string): Promise<GLib.Bytes | null> {
        return new Promise(resolve => {
            let settled = false;
            const finish = (bytes: GLib.Bytes | null) => {
                if (settled)
                    return;

                settled = true;
                resolve(bytes);
            };

            try {
                St.Clipboard.get_default().get_content(St.ClipboardType.CLIPBOARD, mimetype,
                    (_clipboard, bytes) => finish(bytes ?? null));
            } catch (error) {
                reportError(error, `reading ${mimetype} from the clipboard`);
                finish(null);
                return;
            }

            GLib.timeout_add(GLib.PRIORITY_DEFAULT, READ_TIMEOUT_MS, () => {
                finish(null);

                return GLib.SOURCE_REMOVE;
            });
        });
    }

    /**
     * The local file the clipboard carries, when it names one.
     *
     * File managers publish `x-special/gnome-copied-files`; plain
     * applications use `text/uri-list`. Both are newline-separated, with an
     * optional `copy`/`cut` first line and `#` comments.
     */
    private async _copiedFile(mimetypes: string[], maxBytes: number): Promise<CopiedFile | null> {
        const mimetype = mimetypes.find(mime =>
            mime === 'x-special/gnome-copied-files' || mime === 'text/uri-list');

        if (mimetype === undefined)
            return null;

        const bytes = await this._readBytes(mimetype);
        const data = bytes?.get_data();
        let text = data === undefined || data === null ? null : new TextDecoder().decode(data);

        if (text === null)
            text = await this.readText();
        if (text === null)
            return null;

        for (const line of text.split('\n')) {
            const value = line.trim();

            if (value === '' || value.startsWith('#') || value === 'copy' || value === 'cut')
                continue;
            if (!value.startsWith('file://'))
                continue;

            let filename: string | null = null;

            try {
                filename = Gio.File.new_for_uri(value).get_path();
            } catch {
                continue;
            }
            if (filename === null)
                continue;

            try {
                const info = Gio.File.new_for_path(filename).query_info(
                    'standard::type,standard::size,standard::content-type',
                    Gio.FileQueryInfoFlags.NONE, null);

                if (info.get_file_type() !== Gio.FileType.REGULAR)
                    continue;
                if (info.get_size() > maxBytes) {
                    log(`braid: the copied file is larger than ${maxBytes} bytes`);
                    return null;
                }

                return {path: filename, mimetype: info.get_content_type() ?? ''};
            } catch (error) {
                reportError(error, `reading ${filename}`);
            }
        }

        return null;
    }

    /** Encode a clipboard image as PNG in the daemon's outbox. */
    private _writeImage(outDir: string, bytes: GLib.Bytes, mimetype: string): string | null {
        try {
            Gio.File.new_for_path(outDir).make_directory_with_parents(null);
        } catch (error) {
            const exists = error instanceof GLib.Error &&
                error.matches(Gio.IOErrorEnum, Gio.IOErrorEnum.EXISTS);

            if (!exists) {
                reportError(error, `creating ${outDir}`);
                return null;
            }
        }

        this._cleanOutboxIfStale(outDir);

        const path = GLib.build_filenamev([outDir, `${Date.now()}.png`]);
        const data = bytes.get_data();

        if (data === null)
            return null;

        try {
            if (mimetype === 'image/png') {
                Gio.File.new_for_path(path).replace_contents(data, null, false,
                    Gio.FileCreateFlags.REPLACE_DESTINATION, null);
                return path;
            }

            const stream = Gio.MemoryInputStream.new_from_bytes(bytes);
            const pixbuf = GdkPixbuf.Pixbuf.new_from_stream(stream, null);

            pixbuf.savev(path, 'png', [], []);
            return path;
        } catch (error) {
            reportError(error, 'converting a clipboard image to PNG');
            return null;
        }
    }

    /** Sweep the outbox, but only when the last sweep is old enough to matter. */
    private _cleanOutboxIfStale(outDir: string): void {
        const now = Date.now();

        if (now - this._outboxCleanedAt < OUTBOX_CLEAN_INTERVAL_MS)
            return;

        this._outboxCleanedAt = now;
        this._cleanOutbox(outDir);
    }

    /** Remove exports left behind by a crash or a disabled extension. */
    private _cleanOutbox(outDir: string): void {
        let directory: Gio.FileEnumerator;

        try {
            directory = Gio.File.new_for_path(outDir).enumerate_children(
                'standard::name,time::modified', Gio.FileQueryInfoFlags.NONE, null);
        } catch {
            return;
        }

        const cutoff = GLib.get_real_time() / 1000 - OUTBOX_MAX_AGE_MS;

        while (true) {
            let info: Gio.FileInfo | null;

            try {
                info = directory.next_file(null);
            } catch {
                return;
            }
            if (info === null)
                return;

            const modified = info.get_attribute_uint64('time::modified') * 1000;

            if (modified === 0 || modified >= cutoff)
                continue;

            try {
                Gio.File.new_for_path(GLib.build_filenamev([outDir, info.get_name()]))
                    .delete(null);
            } catch (error) {
                reportError(error, 'removing a stale clipboard export');
            }
        }
    }

    /** Put a received image or file on the clipboard. */
    private _importClipboard(path: string, isImage: boolean): void {
        try {
            const file = Gio.File.new_for_path(path);
            const [ok, contents] = file.load_contents(null);

            if (!ok)
                return;

            let mimetype: string;
            let bytes: GLib.Bytes;

            if (isImage) {
                mimetype = this._mimetypeFor(path);
                bytes = new GLib.Bytes(contents);
            } else {
                mimetype = 'x-special/gnome-copied-files';
                bytes = new GLib.Bytes(new TextEncoder().encode(`copy\n${file.get_uri()}\n`));
            }

            const source = Meta.SelectionSourceMemory.new(mimetype, bytes);

            this._ownedSource = source;
            this._importing = true;
            this._selection.set_owner(Meta.SelectionType.SELECTION_CLIPBOARD, source);

            GLib.timeout_add(GLib.PRIORITY_DEFAULT, REMOTE_OWNER_MS, () => {
                this._importing = false;

                return GLib.SOURCE_REMOVE;
            });
        } catch (error) {
            reportError(error, 'putting a received clipboard file on the clipboard');
        }
    }

    /** The image mimetype named by a file extension. */
    private _mimetypeFor(path: string): string {
        const extension = path.split('.').pop()?.toLowerCase() ?? '';

        return EXTENSION_MIMETYPES[extension] ?? 'image/png';
    }

    private _showNotification(dictionary: Dict): string {
        if (this._notifications === null)
            return '';

        return this._notifications.showExternal(unpackDict(dictionary));
    }

    private _withdrawNotification(token: string): void {
        this._notifications?.withdraw(token);
    }

    private _onOwnerChanged(_selection: Meta.Selection, type: Meta.SelectionType, source: Meta.SelectionSource): void {
        if (type !== Meta.SelectionType.SELECTION_CLIPBOARD)
            return;

        // Importing a received file also changes the owner. Reporting that as
        // remote stops the same picture from being sent straight back.
        if (this._ownedSource !== null && source === this._ownedSource) {
            this._importing = false;
            this._emitOwner('remote');
            return;
        }

        // On Wayland the transfer resolves after the signal, and the
        // intermediate memory stream emits a second time. Those are still our
        // own write; anything that is not a memory source means another
        // application owns the clipboard now, so the window closes early and a
        // copy made right after a received file is reported as local.
        if (this._importing) {
            if (source instanceof Meta.SelectionSourceMemory) {
                this._emitOwner('remote');
                return;
            }

            this._importing = false;
        }

        // One idle pass per change is enough for the daemon, which timestamps
        // what it reads.
        if (this._copying)
            return;

        this._copying = true;

        GLib.idle_add(GLib.PRIORITY_DEFAULT_IDLE, () => {
            this._copying = false;
            this._emitOwner('local');

            return GLib.SOURCE_REMOVE;
        });
    }

    private _emitOwner(owner: string): void {
        try {
            this._impl.emit_signal(
                'ClipboardOwnerChanged',
                new GLib.Variant('(s)', [owner]));
        } catch (error) {
            reportError(error, 'emitting ClipboardOwnerChanged');
        }
    }
}
