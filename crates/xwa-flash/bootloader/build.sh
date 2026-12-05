#!/bin/sh
# Builds the dual bootloader and the plain one with ESP-IDF (v5.5.6, as in
# CI) and copies them next to this script, where xwa-flash includes them.
set -eu
cd "$(dirname "$0")"
for p in dualboot plain; do
    rm -rf "$p/build" "$p/sdkconfig"
    (cd "$p" && idf.py -B build bootloader >/dev/null)
    cp "$p/build/bootloader/bootloader.bin" "$p.bin"
    rm -rf "$p/build" "$p/sdkconfig"
done
sha256sum dualboot.bin plain.bin
