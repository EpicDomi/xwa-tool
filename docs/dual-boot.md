# Dual boot on the X4 and X4 Pro

With dual boot, an Xteink X4 or X4 Pro holds two firmwares, one in each of
its app slots. The first (`ota_0`, at 0x10000) starts when the reader is
switched on. The second (`ota_1`, at 0x650000 on the X4 and 0x7F0000 on the
X4 Pro) starts when a button is held as the reader starts: any face button on
the X4, the right button on the X4 Pro. xwa-tool sets this up with `xwa-tool dual-boot` or
**Firmware → Dual boot** in the app. This page covers how the bootloader was
worked out, what it does, and what firmware and tools need to know.

## Where it comes from

LowIO's [X4 Dualbooter](https://lowio.xyz/tools/dualboot-x4/) is a browser
flasher (esptool-js over Web Serial). It replaces the X4's second-stage
bootloader with one of its own, which it calls `x4boot`. No source for that
bootloader is published, and code search finds none of its log strings. So
its binary (`bins/bootloader.bin`, 21,712 bytes, SHA-256
`9855f7b2…75db3dfd`) was disassembled. It is ESP-IDF 5.4.1's standard
second-stage bootloader with `bootloader_start.c` replaced, the way
ESP-IDF's `bootloader_override` example does it. The custom code is in the
first IRAM segment (0x403CC710, 0x10F4 bytes), and its entry is 0x403CC7B2.
Capstone (RV32IMC) read the three segments. ESP-IDF's own sources gave the
names of the functions it calls and the registers it touches.

xwa-tool's bootloader, in
[`crates/xwa-flash/bootloader/dualboot`](../crates/xwa-flash/bootloader/dualboot),
is written from that reading, on ESP-IDF 5.5.6. It uses the same steps,
thresholds and timings, so a reader behaves the same with either.
[`plain`](../crates/xwa-flash/bootloader/plain) beside it is ESP-IDF's
bootloader unchanged. It goes back on when dual boot is taken off and the
reader's own bootloader wasn't kept. Each is built once per reader:
`XWA_READER=x4` (ESP32-C3) or `x4pro` (ESP32-S3) picks `x4.defaults` or
`x4pro.defaults` and that reader's partition table. Both readers use 16 MB
of DIO flash at 80 MHz. The builds are reproducible (`build.sh`), and CI
rebuilds them and checks that they match the committed `x4-dualboot.bin`,
`x4-plain.bin`, `x4pro-dualboot.bin` and `x4pro-plain.bin`.

x4boot exists only for the X4. The X4 Pro has no button ladder, so its
button code is xwa-tool's own (below); everything else is shared.

Both bootloaders were tested in Espressif's QEMU (esp32c3) on X4 flash images
against x4boot itself. The tests used blank OTA data, OTA data selecting
either slot, the newer entry in either sector, and an empty second slot.
They also checked xwa-flash's write plans, applied to an image starting from
either slot, then taken back off. QEMU doesn't emulate the ADC, so the
button reads as up there. Holding it was tested with a build forced to the
second slot.

The X4 Pro builds were tested the same way in Espressif's QEMU (esp32s3), on
the X4 Pro's flash layout, including the write plans from either starting
slot. There QEMU reads GPIO7 as low, so the right button reads as held, and
a build forced to the first slot tested it up.

## What the bootloader does

1. `bootloader_init()`, then it loads the partition table (it resets if
   either fails).
2. It reads the button (below) and picks slot 1 if it is held, otherwise
   slot 0.
3. If the table has OTA data (at least 0x2000 bytes) and the slot exists, it
   checks that the slot starts with an app image header: magic 0xE9 and 1 to
   16 segments. If not, it logs `slot %d has no image header, otadata left
   alone` and goes to step 5.
4. It makes the OTA data select the slot, as ESP-IDF would after updating to
   it. The active entry is the valid one with the higher sequence number. If
   `(seq - 1) % 2` is already the slot, nothing is written. Otherwise it
   writes a new entry into the *other* sector: the smallest sequence number
   above the active one that selects the slot, state VALID (2), the rest
   0xFF, and ESP-IDF's CRC of the sequence number. It erases the sector,
   writes the 32 bytes, reads them back and compares. The result is logged as
   `otadata[n] <- seq s (slot k, was j) ok` or `VERIFY FAILED`.
5. `bootloader_utility_load_boot_image(&bs, slot)` starts the slot. If the
   slot won't start, it falls back to the other the way ESP-IDF does.

Step 4 makes each firmware find itself the running OTA slot, just as if it
had been installed normally.

### Reading the X4's face buttons

The X4's face buttons are a resistor ladder on GPIO1, which is ADC1 channel 1.
The bootloader reads it in one-shot mode with the registers set directly
(SAR ADC at 0x60040000):

- It enables the APB SAR ADC clock (SYSTEM `PERIP_CLK_EN0` bit 28,
  remembering whether it was on) and pulses its reset. It forces the SAR on,
  enables ADC1 only, with 12 dB attenuation (11 dB in older names), on
  channel 1.
- It waits 200 ms for the ladder to settle.
- One reading: it clears START and the ADC1 done flag, waits 2 µs, sets START,
  then polls the done flag every 2 µs, up to 1000 times. When done, it waits
  20 µs and takes the 12-bit result. A reading that never finishes counts as
  none.
- It takes 4 readings and throws them away, then takes 20 readings 2 ms
  apart.
- Fewer than 15 good readings: up (slot 0). Otherwise it takes the median
  (insertion sort; the mean of the middle two when the count is even). It
  reads "held" when the median is under 3700 *and* at least three quarters
  of the readings are under 3800.
- It logs `face up/down raw <median>, slot <n>`. Then it puts the ADC back as
  firmware expects to find it: stopped, units off, SAR powered down, then the
  SAR reset pulsed, power back under the FSM, and the clock enable restored.

### Reading the X4 Pro's right button

The X4 Pro's buttons are plain digital inputs, low when pressed: Left on
GPIO0, Right on GPIO7, Power on GPIO3. GPIO0 is a strapping pin. Held low
at power-on, it starts the ESP32-S3's ROM download mode, so the bootloader
never runs. That leaves Right as the only button that can be held as the
reader starts. (Power is the one that starts it.)

- It saves GPIO7's IO_MUX register, then selects the GPIO function, turns
  the pull-down off and the pull-up on, and enables the input.
- It waits 200 ms, as on the X4, then takes 20 readings 2 ms apart.
- It reads "held" when at least three quarters of them are low.
- It logs `right up/down raw <low readings>, slot <n>`, then puts the
  IO_MUX register back as it was.

## Markers

The bootloader carries two strings, so that tools and firmware can find them
in the first 32 KB of flash (the bootloader's room, before the partition
table at 0x8000):

- `xwa-dualboot:1`: xwa-tool's dual bootloader.
- `paperpaw-dualboot:1`: [PaperPaw](https://github.com/hthoene/paperpaw)'s
  marker, meaning "this bootloader manages the two slots; never write the
  other one, nor the OTA data". PaperPaw honours it and won't update itself
  over the other firmware.

x4boot carries the word `x4boot`, which is how LowIO's tool and PaperPaw
recognise it. xwa-tool recognises all three. It treats x4boot like its own,
since they work the same, and leaves it in place when it changes the
firmware.

## Firmware that updates itself

A firmware that updates itself writes the slot it isn't running from and then
switches the OTA data. With dual boot, that slot holds the other firmware,
which the update destroys. Update each firmware over USB instead
(`xwa-tool flash --slot 1|2`, or **Install** in the app, which asks for the
slot). Firmware authors can honour `paperpaw-dualboot:1`, or look for
`x4boot` or `xwa-dualboot:1` in the first 32 KB of flash, and refuse to
update themselves there.

## What xwa-tool writes

Turning dual boot on works only on a reader whose partition table is exactly
its model's: on the X4, `nvs` 0x9000, `otadata` 0xE000, two 0x640000 app
slots, `spiffs`, `coredump`; on the X4 Pro the same with two 0x7E0000 app
slots, `spiffs` at 0xFD0000 and `coredump` at 0xFE4000. Before anything is written, every firmware is downloaded and
checked, as is any firmware the reader is to keep. Then, with each write
verified (its MD5 read back) before the next starts:

1. The slot that isn't starting gets its new firmware.
2. If the starting slot also gets new firmware, the OTA data first switches
   to the other slot, so a reader interrupted here still starts something.
3. The OTA data selects slot 0, as the dual bootloader would.
4. The reader's own bootloader is saved on the computer
   (`xwa-tool/bootloaders/<MAC address>.bin` in the user's data folder), and
   only then is the bootloader replaced. The whole 32 KB is written, padded
   with 0xFF, so nothing of a longer bootloader is left behind.

The bootloader is the one part whose failed write would leave the reader
unable to start. The ROM download mode (ESP32-C3 or ESP32-S3) still works
then, so it can be installed again over USB. On the X4 Pro, hold Left while
switching it on to start download mode. That's why the bootloader goes last.

Taking dual boot off writes no firmware. The OTA data selects the firmware
being kept, then a single-firmware bootloader goes back on: a file given on
the command line (checked against the reader's chip), else the reader's own
if it was saved, else that reader's `plain.bin`.

The X4 Pro can't be restarted over USB. After a write, unplug it, plug it in
again, and hold power until it starts; xwa-tool says so when it couldn't
restart the reader.
