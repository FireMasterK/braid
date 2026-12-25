# Build, test and install braid.

prefix := env_var_or_default("PREFIX", justfile_directory() / "_install")
extdir := env_var_or_default("EXTDIR", env_var("HOME") / ".local/share/gnome-shell/extensions")
datadir := env_var_or_default("DATADIR", env_var("HOME") / ".local/share")
bindir := env_var_or_default("BINDIR", env_var("HOME") / ".local/bin")
libexecdir := env_var_or_default("LIBEXECDIR", env_var("HOME") / ".local/libexec")
unitdir := env_var_or_default("UNITDIR", env_var("HOME") / ".config/systemd/user")
dbussedir := env_var_or_default("DBUSSERVICEDIR", env_var("HOME") / ".local/share/dbus-1/services")
appdir := env_var_or_default("APPDIR", datadir / "applications")

cargo := "cargo"

# List recipes
default:
    @just --list

# Compile everything, including the GTK application
@build:
    {{cargo}} build --workspace

# Compile only the daemon and CLI, which is much faster
@build-daemon:
    {{cargo}} build --workspace --exclude braid-app

# Run the unit and integration tests
@test:
    {{cargo}} test --workspace --exclude braid-app

# Lint
@lint: ext-check
    {{cargo}} clippy --workspace --all-targets -- -D warnings
    {{cargo}} fmt --all --check

# Format
@fmt:
    {{cargo}} fmt --all

# Install binaries, D-Bus activation, systemd unit and desktop files into a user prefix
@install: build
    install -Dm755 target/debug/braidd {{libexecdir}}/braidd
    install -Dm755 target/debug/braid {{bindir}}/braid
    install -Dm755 target/debug/braid-app {{bindir}}/braid-app
    sh data/expand-templates.sh {{libexecdir}} {{bindir}}
    install -Dm644 data/dev.braid.Daemon.service {{dbussedir}}/dev.braid.Daemon.service
    install -Dm644 data/dev.braid.BraidApp.service {{dbussedir}}/dev.braid.BraidApp.service
    install -Dm644 data/braidd.service {{unitdir}}/braidd.service
    install -Dm644 data/dev.braid.BraidApp.desktop {{appdir}}/dev.braid.BraidApp.desktop
    install -Dm644 data/dev.braid.BraidApp.metainfo.xml {{datadir}}/metainfo/dev.braid.BraidApp.metainfo.xml
    install -Dm644 data/braid-firewalld.xml {{datadir}}/firewalld/services/braid.xml
    install -Dm644 data/dev.braid.Daemon.xml {{datadir}}/dbus-1/interfaces/dev.braid.Daemon.xml
    install -Dm644 data/icons/hicolor/scalable/apps/dev.braid.BraidApp.svg {{datadir}}/icons/hicolor/scalable/apps/dev.braid.BraidApp.svg
    install -Dm644 data/icons/hicolor/symbolic/apps/braid-symbolic.svg {{datadir}}/icons/hicolor/symbolic/apps/braid-symbolic.svg
    install -Dm755 nautilus/braid-nautilus.py {{datadir}}/nautilus-python/extensions/braid-nautilus.py
    @case ":$$PATH:" in \
        *":{{bindir}}:"*) ;; \
        *) echo "Note: {{bindir}} is not on PATH, so braid's binaries are only reachable by absolute path."; \
           echo "Link them into /usr/local/bin to run them by name.";; \
    esac
    @echo "Installing the shell extension"
    just pack-extension
    @echo "Run: gnome-extensions install --force dist/braid@braid.dev.shell-extension.zip"

# Remove installation artifacts
@uninstall:
    rm -f {{libexecdir}}/braidd {{bindir}}/braid {{bindir}}/braid-app
    rm -f {{dbussedir}}/dev.braid.Daemon.service {{dbussedir}}/dev.braid.BraidApp.service
    rm -f {{unitdir}}/braidd.service
    rm -f {{appdir}}/dev.braid.BraidApp.desktop
    rm -f {{datadir}}/nautilus-python/extensions/braid-nautilus.py
    rm -rf {{extdir}}/braid@braid.dev

# Bundle the GNOME Shell extension's TypeScript into compiled JavaScript
@ext-build:
    cd extension && bun run build

# Typecheck the extension
@ext-check:
    cd extension && bun install --frozen-lockfile
    cd extension && bun run typecheck

# Validate and zip the GNOME Shell extension
@pack-extension: ext-build
    mkdir -p dist
    gnome-extensions pack --force \
        --schema=schemas/org.gnome.shell.extensions.braid.gschema.xml \
        -o dist extension/build/braid@braid.dev

# Run a nested GNOME Shell with the extension pre-loaded
@nested-shell: pack-extension
    dbus-run-session -- gnome-shell --devkit --wayland

# Run only the protocol tests, which need no desktop session
@test-proto:
    {{cargo}} test -p braid-proto

# Run the daemon in the foreground with debug logging
@run-daemon *ARGS:
    RUST_LOG=braid=debug {{cargo}} run -p braidd -- {{ARGS}}
