// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: Braid Developers

//! Build the GNOME Shell extension.
//!
//! Two bundles come out of here. `extension.js` runs inside the shell and
//! `prefs.js` runs in its own process, which has no shell UI modules, so they
//! are built separately and each is self-contained. GJS provides every
//! `gi://` and `resource://` import at runtime, so those stay external, and
//! the output is not minified because extensions.gnome.org has to be able to
//! read it.
//!
//! Because the bundle is flat, every module's top-level code runs while
//! `extension.js` is still being evaluated. `gettext` resolves the calling
//! extension from the stack and needs the extension to be registered, which
//! only happens after the module finishes evaluating, so a `_()` call at
//! module scope throws "gettext can only be called from extensions" and the
//! whole extension fails to load. Translate inside a function or a thunk
//! instead; `tsc` cannot catch this.

import {cp, rm} from 'node:fs/promises';
import {join} from 'node:path';

const root = import.meta.dir;
const outdir = join(root, 'build', 'braid@braid.dev');

await rm(join(root, 'build'), {recursive: true, force: true});

const result = await Bun.build({
    entrypoints: [join(root, 'src', 'extension.ts'), join(root, 'src', 'prefs.ts')],
    outdir,
    naming: '[name].js',
    format: 'esm',
    target: 'browser',
    splitting: false,
    minify: false,
    sourcemap: 'none',
    external: ['gi://*', 'resource://*', 'gettext', 'system', 'cairo'],
});

if (!result.success) {
    for (const message of result.logs)
        console.error(message);

    process.exit(1);
}

await cp(join(root, 'static'), outdir, {recursive: true});

// The shell reads `schemas/gschemas.compiled` from beside metadata.json, so a
// local build compiles it in place. Packagers compile their own copy.
const schemas = join(outdir, 'schemas');
const compiled = Bun.spawnSync({
    cmd: ['glib-compile-schemas', '--strict', '--targetdir', schemas, schemas],
    stdout: 'inherit',
    stderr: 'inherit',
});

if (compiled.exitCode !== 0)
    process.exit(compiled.exitCode ?? 1);
