#!/bin/sh
# Builds the dual bootloader and the plain one for each reader with ESP-IDF
# (v5.5.6, as in CI) and copies them next to this script as
# <reader>-dualboot.bin and <reader>-plain.bin, where xwa-flash includes them.
# Also writes each reader's partition table with ESP-IDF's generator, as
# <reader>-partitions.bin, which xwa-flash's own tables are tested against.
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
for reader in x4 x3 x4pro; do
    python "$IDF_PATH/components/partition_table/gen_esp32part.py" --quiet \
        "partitions-$reader.csv" "$reader-partitions.bin"
done
sha256sum ./*.bin
