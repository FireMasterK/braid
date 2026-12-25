// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: Braid Developers

//! Type definitions for shell API that the published typings lag behind.
//!
//! The extension targets the shell version in `metadata.json`, which is newer
//! than the newest `@girs/gnome-shell` release. Anything only the running
//! shell has goes here, so the rest of the code stays strictly typed.

export {};

declare module '@girs/gnome-shell/ui/quickSettings' {
    namespace QuickMenuToggle {
        interface ConstructorProps {
            /** The accessible name of the button that opens the menu. */
            menuButtonAccessibleName?: string;
        }
    }
}
