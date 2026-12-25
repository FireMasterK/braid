#!/bin/sh
# Expand the install prefix into braid's D-Bus, systemd and desktop files.
#
# Usage: expand-templates.sh <libexecdir> <bindir>
set -eu

libexecdir=${1:?libexecdir}
bindir=${2:?bindir}
srcdir=$(dirname "$0")

for template in "$srcdir"/*.in; do
    [ -e "$template" ] || continue
    target="${template%.in}"
    sed -e "s|@LIBEXECDIR@|$libexecdir|g" \
        -e "s|@BINDIR@|$bindir|g" \
        "$template" > "$target"
    echo "wrote $target"
done
