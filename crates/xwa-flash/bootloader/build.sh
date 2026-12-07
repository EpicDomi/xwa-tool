#!/bin/sh
# Builds the dual bootloader and the plain one for each reader with ESP-IDF
# (v5.5.6, as in CI) and copies them next to this script as
# <reader>-dualboot.bin and <reader>-plain.bin, where xwa-flash includes them.
set -eu
cd "$(dirname "$0")"
for reader in x4 x4pro; do
    for p in dualboot plain; do
        rm -rf "$p/build" "$p/sdkconfig"
        (cd "$p" && idf.py -B build -D XWA_READER="$reader" bootloader >/dev/null)
        cp "$p/build/bootloader/bootloader.bin" "$reader-$p.bin"
        rm -rf "$p/build" "$p/sdkconfig"
    done
done
sha256sum ./*.bin
