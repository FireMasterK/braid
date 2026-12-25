// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: Braid Developers

//! Type definitions for shell API that the published typings lag behind.
//!
//! The extension targets the shell version in `metadata.json`, which is newer
//! than the newest `@girs/gnome-shell` release. Anything only the running
//! shell has goes here, so the rest of the code stays strictly typed.

import type GObject from '@girs/gobject-2.0';
import type St from '@girs/st-51';

export {};

declare module '@girs/gnome-shell/ui/quickSettings' {
    namespace QuickMenuToggle {
        interface ConstructorProps {
            /** The accessible name of the button that opens the menu. */
            menuButtonAccessibleName?: string;
        }
    }
}

declare module '@girs/gnome-shell/ui/modalDialog' {
    namespace ModalDialog {
        interface SignalSignatures extends St.Widget.SignalSignatures {
            opened: () => void;
            closed: () => void;
        }
    }

    interface ModalDialog {
        $signals: ModalDialog.SignalSignatures;
        connect<S extends ModalDialog.SignalSignatures, K extends keyof S>(signal: K, callback: GObject.SignalCallback<this, S[K]>): number;
        connect_after<S extends ModalDialog.SignalSignatures, K extends keyof S>(signal: K, callback: GObject.SignalCallback<this, S[K]>): number;
    }
}

declare module '@girs/gnome-shell/ui/slider' {
    namespace Slider {
        interface SignalSignatures extends St.DrawingArea.SignalSignatures {
            'drag-begin': () => void;
            'drag-end': () => void;
        }
    }

    interface Slider {
        $signals: Slider.SignalSignatures;
        connect<S extends Slider.SignalSignatures, K extends keyof S>(signal: K, callback: GObject.SignalCallback<this, S[K]>): number;
        connect_after<S extends Slider.SignalSignatures, K extends keyof S>(signal: K, callback: GObject.SignalCallback<this, S[K]>): number;
    }
}
