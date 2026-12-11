//! Dual boot on the X4 and X4 Pro: two firmwares in the reader's two slots,
//! the first starting when the reader is switched on, the second when a
//! button is held as it starts ([`button`]).
//!
//! It takes a bootloader that chooses the slot by the button (ours, built
//! from source in `bootloader/`; on the X4 it does what the X4 Dualbooter's
//! does; see docs/dual-boot.md). The partition table, settings and SD card stay
//! as they are. The bootloader is the one part a failed write could leave
//! the reader unable to start from (until it is installed again over USB),
//! so it is written last, after both firmwares are written and verified,
//! and the one it replaces is kept on the computer to put back.

use std::path::PathBuf;

use crate::layout::{self, Ota, State};
use crate::{Model, image};

/// xwa-tool's dual bootloader for each reader (`bootloader/dualboot`).
const X4_DUAL: &[u8] = include_bytes!("../bootloader/x4-dualboot.bin");
const X4PRO_DUAL: &[u8] = include_bytes!("../bootloader/x4pro-dualboot.bin");
/// ESP-IDF's own bootloader, built for each reader (`bootloader/plain`).
const X4_PLAIN: &[u8] = include_bytes!("../bootloader/x4-plain.bin");
const X4PRO_PLAIN: &[u8] = include_bytes!("../bootloader/x4pro-plain.bin");

/// xwa-tool's dual bootloader for `model`, if dual boot works on it.
pub fn bootloader(model: Model) -> Option<&'static [u8]> {
    match model {
        Model::X4 => Some(X4_DUAL),
        Model::X4Pro => Some(X4PRO_DUAL),
        Model::X3 => None,
    }
}

/// ESP-IDF's own bootloader for `model`: put back when dual boot is taken
/// off and the reader's own was not kept, and when a reader is repaired.
/// The X3 takes the X4's: the same chip and flash, and the bootloader reads
/// the partition table from the flash.
pub fn plain(model: Model) -> &'static [u8] {
    match model {
        Model::X4 | Model::X3 => X4_PLAIN,
        Model::X4Pro => X4PRO_PLAIN,
    }
}

/// The button held as the reader starts to start the second firmware: one
/// of the X4's face buttons (the bootloader reads their resistor ladder),
/// or the X4 Pro's right button (GPIO7; the left one, GPIO0, would start
/// the chip's download mode instead).
pub fn button(model: Model) -> &'static str {
    match model {
        Model::X4Pro => "the right button",
        Model::X4 | Model::X3 => "a face button",
    }
}

/// The bootloader's room in the flash: from the start to the partition
/// table. It is always written whole, so nothing of a longer bootloader is
/// left after a shorter one.
pub const WINDOW: u32 = layout::TABLE_AT;

/// The models dual boot works on: the X4 and X4 Pro, whose buttons the
/// bootloader reads. (The X3's are not known well enough.)
pub fn supported(model: Model) -> bool {
    bootloader(model).is_some()
}

/// Which bootloader a reader has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bootloader {
    /// One that starts the slot the OTA data says, as ESP-IDF's does (the
    /// reader's own).
    Single,
    /// xwa-tool's dual bootloader.
    Dual,
    /// The X4 Dualbooter's (lowio.xyz): it starts the second slot while a
    /// face button is held and the first otherwise.
    X4boot,
    /// Another that starts two firmwares, carrying PaperPaw's marker.
    OtherDual,
}

const OURS: &[u8] = b"xwa-dualboot:1";
const X4BOOT: &[u8] = b"x4boot";
const PAPERPAW: &[u8] = b"paperpaw-dualboot:1";

fn contains(data: &[u8], word: &[u8]) -> bool {
    data.windows(word.len()).any(|w| w == word)
}

impl Bootloader {
    /// Tells it by the words in the bootloader's room in the flash.
    pub fn identify(window: &[u8]) -> Bootloader {
        if contains(window, OURS) {
            Bootloader::Dual
        } else if contains(window, X4BOOT) {
            Bootloader::X4boot
        } else if contains(window, PAPERPAW) {
            Bootloader::OtherDual
        } else {
            Bootloader::Single
        }
    }

    /// Whether it starts either of two firmwares by a button held.
    pub fn is_dual(self) -> bool {
        self != Bootloader::Single
    }

    pub fn describe(self) -> &'static str {
        match self {
            Bootloader::Single => "off",
            Bootloader::Dual => "on",
            Bootloader::X4boot => "on (the X4 Dualbooter's bootloader)",
            Bootloader::OtherDual => "on (another dual bootloader)",
        }
    }
}

/// Where the bootloader taken off the reader with this MAC address is
/// kept: `xwa-tool/bootloaders/<mac>.bin` in the user's data folder.
pub fn backup_path(mac: &str) -> Option<PathBuf> {
    let name: String = mac
        .chars()
        .filter(char::is_ascii_hexdigit)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if name.is_empty() {
        return None;
    }
    Some(
        dirs::data_dir()?
            .join("xwa-tool")
            .join("bootloaders")
            .join(format!("{name}.bin")),
    )
}

/// Whether `data` can go back into the bootloader's room: a bootloader
/// image for the reader's chip, fitting there, that starts one firmware
/// (putting a dual one back would leave dual boot on).
pub fn check_bootloader(data: &[u8], model: Model) -> Result<(), String> {
    if data.len() > WINDOW as usize {
        return Err(format!(
            "it is {} bytes, more than the {} a bootloader has room for",
            data.len(),
            WINDOW
        ));
    }
    if data.len() < 24 || data[0] != 0xE9 {
        return Err("it is not a bootloader".into());
    }
    let chip = u16::from_le_bytes([data[12], data[13]]);
    if chip != model.chip().image_id() {
        return Err(format!("it is not for the {}'s chip", model.name()));
    }
    if Bootloader::identify(data).is_dual() {
        return Err("it is a dual bootloader; it would leave dual boot on".into());
    }
    Ok(())
}

/// `data` padded with 0xFF to fill the bootloader's room.
pub fn window(data: &[u8]) -> Vec<u8> {
    let mut out = data.to_vec();
    out.resize(WINDOW as usize, 0xFF);
    out
}

/// One write, in the order a plan makes them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Write {
    /// The firmware for this slot.
    Firmware(usize),
    /// An OTA data sector, and where it goes.
    Ota(u32, Vec<u8>),
    /// The bootloader.
    Bootloader,
}

/// The writes that turn dual boot on: the firmware for each slot marked in
/// `writing` (the others keep theirs), then the bootloader if `bootloader`.
///
/// Each step leaves a reader that starts: the slot not booting is written
/// first; the OTA data then switches to it before the booting slot is
/// written; the OTA data then selects the first slot, as the dual
/// bootloader would; and the bootloader comes last, once both firmwares
/// are written and verified (each write is verified before the next).
/// The writes that put new firmware into `slot` of a reader with dual boot:
/// the firmware, then the OTA data selecting the slot (unless it does), so
/// the firmware installed is the one that starts, as if the button had been
/// held for it. The other slot is left alone.
pub fn plan_update(ota: &Ota, otadata: &[u8], otadata_at: u32, slot: usize) -> Vec<Write> {
    let mut plan = vec![Write::Firmware(slot)];
    if let Some((at, sector)) = ota.select(otadata, otadata_at, slot, State::Valid) {
        plan.push(Write::Ota(at, sector));
    }
    plan
}

pub fn plan_install(
    ota: &Ota,
    otadata: &[u8],
    otadata_at: u32,
    writing: [bool; 2],
    bootloader: bool,
) -> Vec<Write> {
    let booting = ota.active;
    let other = 1 - booting;
    let mut plan = Vec::new();
    let mut data = otadata.to_vec();
    let mut ota = *ota;
    let mut select = |plan: &mut Vec<Write>, slot: usize, state: State| {
        if let Some(entry) = ota.select(&data, otadata_at, slot, state) {
            data = layout::apply(&data, otadata_at, &entry);
            ota = Ota::parse(&data).expect("the OTA data was read whole");
            plan.push(Write::Ota(entry.0, entry.1));
        }
    };
    if writing[other] {
        plan.push(Write::Firmware(other));
    }
    if writing[booting] {
        select(&mut plan, other, State::New);
        plan.push(Write::Firmware(booting));
    }
    select(&mut plan, 0, State::Valid);
    if bootloader {
        plan.push(Write::Bootloader);
    }
    plan
}

/// The writes that take dual boot off, keeping the firmware in `keep`: the
/// OTA data selects it, then the bootloader is put back.
pub fn plan_remove(ota: &Ota, otadata: &[u8], otadata_at: u32, keep: usize) -> Vec<Write> {
    let mut plan = Vec::new();
    if let Some((at, sector)) = ota.select(otadata, otadata_at, keep, State::Valid) {
        plan.push(Write::Ota(at, sector));
    }
    plan.push(Write::Bootloader);
    plan
}

/// Whether a slot's first bytes are a firmware image's header.
pub fn has_image(head: &[u8]) -> bool {
    head.len() >= 2 && head[0] == image::MAGIC && (1..=16).contains(&head[1])
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECTOR: usize = 0x1000;

    /// OTA data that selected each slot of `slots` in turn.
    fn otadata(slots: &[usize]) -> Vec<u8> {
        let mut data = vec![0xFF; 2 * SECTOR];
        for &slot in slots {
            let e = Ota::parse(&data).unwrap().entry(&data, 0xE000, slot, 2);
            data = layout::apply(&data, 0xE000, &e);
        }
        data
    }

    fn boots(plan: &[Write], mut data: Vec<u8>) -> usize {
        for w in plan {
            if let Write::Ota(at, sector) = w {
                data = layout::apply(&data, 0xE000, &(*at, sector.clone()));
            }
        }
        Ota::parse(&data).unwrap().active
    }

    #[test]
    fn the_committed_bootloaders_are_what_they_say() {
        for (model, other) in [(Model::X4, Model::X4Pro), (Model::X4Pro, Model::X4)] {
            let dual = bootloader(model).unwrap();
            let plain = plain(model);
            assert_eq!(Bootloader::identify(dual), Bootloader::Dual);
            assert!(contains(dual, PAPERPAW), "it tells PaperPaw too");
            assert_eq!(Bootloader::identify(plain), Bootloader::Single);
            assert!(check_bootloader(plain, model).is_ok());
            assert!(check_bootloader(dual, model).is_err());
            assert!(check_bootloader(plain, other).is_err(), "another chip's");
            for b in [dual, plain] {
                // DIO, 80 MHz, 16 MB, for the reader's chip.
                assert_eq!(&b[..4], &[0xE9, b[1], 2, 0x4F]);
                assert_eq!(u16::from_le_bytes([b[12], b[13]]), model.chip().image_id());
                assert!(b.len() < WINDOW as usize);
            }
        }
        assert!(!supported(Model::X3));
        let mut lowio = vec![0xE9; 64];
        lowio.extend_from_slice(b"[x4boot] face %s raw %d, slot %d");
        assert_eq!(Bootloader::identify(&lowio), Bootloader::X4boot);
        assert_eq!(Bootloader::identify(&window(X4_PLAIN)), Bootloader::Single);
    }

    #[test]
    fn turning_dual_boot_on_writes_the_booting_slot_last() {
        // Slot 0 boots: slot 1 first, then the OTA data to slot 1, then
        // slot 0, then back to slot 0, then the bootloader.
        let data = otadata(&[0]);
        let ota = Ota::parse(&data).unwrap();
        let plan = plan_install(&ota, &data, 0xE000, [true, true], true);
        let kinds: Vec<_> = plan
            .iter()
            .map(|w| match w {
                Write::Firmware(s) => format!("fw{s}"),
                Write::Ota(at, _) => format!("ota@{at:x}"),
                Write::Bootloader => "boot".into(),
            })
            .collect();
        assert_eq!(kinds, ["fw1", "ota@f000", "fw0", "ota@e000", "boot"]);
        assert_eq!(boots(&plan, data.clone()), 0);
        // Each OTA write's state before the booting slot is overwritten:
        // the other slot.
        assert_eq!(boots(&plan[..2], data.clone()), 1);

        // Slot 1 boots: slot 0 first, then the OTA data to slot 0 (which is
        // also where it ends), then slot 1.
        let data = otadata(&[0, 1]);
        let ota = Ota::parse(&data).unwrap();
        assert_eq!(ota.active, 1);
        let plan = plan_install(&ota, &data, 0xE000, [true, true], true);
        assert!(matches!(plan[0], Write::Firmware(0)));
        assert!(matches!(plan[1], Write::Ota(..)));
        assert!(matches!(plan[2], Write::Firmware(1)));
        assert!(matches!(plan[3], Write::Bootloader));
        assert_eq!(plan.len(), 4);
        assert_eq!(boots(&plan, data.clone()), 0);

        // Keeping both firmwares: only the OTA data and the bootloader.
        let plan = plan_install(&ota, &data, 0xE000, [false, false], true);
        assert_eq!(plan.len(), 2);
        assert_eq!(boots(&plan, data.clone()), 0);
        // Already dual, slot 0 booting, a new second firmware: only it.
        let data = otadata(&[0]);
        let ota = Ota::parse(&data).unwrap();
        let plan = plan_install(&ota, &data, 0xE000, [false, true], false);
        assert_eq!(plan, [Write::Firmware(1)]);
        // A blank OTA data boots slot 0 already.
        let blank = vec![0xFF; 2 * SECTOR];
        let ota = Ota::parse(&blank).unwrap();
        let plan = plan_install(&ota, &blank, 0xE000, [true, true], true);
        assert!(matches!(plan[0], Write::Firmware(1)));
        assert_eq!(boots(&plan, blank), 0);
    }

    #[test]
    fn firmware_installed_into_a_slot_is_what_starts() {
        // Slot 0 starts; new firmware for slot 1, then the OTA data to it.
        let data = otadata(&[0]);
        let ota = Ota::parse(&data).unwrap();
        let plan = plan_update(&ota, &data, 0xE000, 1);
        assert!(matches!(
            plan[..],
            [Write::Firmware(1), Write::Ota(0xF000, _)]
        ));
        assert_eq!(boots(&plan, data.clone()), 1);
        // Into the slot that starts already: the firmware only.
        assert_eq!(plan_update(&ota, &data, 0xE000, 0), [Write::Firmware(0)]);
        // Slot 1 starts; new firmware for slot 0.
        let data = otadata(&[0, 1]);
        let ota = Ota::parse(&data).unwrap();
        let plan = plan_update(&ota, &data, 0xE000, 0);
        assert_eq!(plan.len(), 2);
        assert_eq!(boots(&plan, data), 0);
    }

    #[test]
    fn taking_dual_boot_off_selects_the_kept_firmware_first() {
        let data = otadata(&[0]);
        let ota = Ota::parse(&data).unwrap();
        let plan = plan_remove(&ota, &data, 0xE000, 1);
        assert_eq!(plan.len(), 2);
        assert_eq!(boots(&plan, data.clone()), 1);
        assert_eq!(plan[1], Write::Bootloader);
        assert_eq!(plan_remove(&ota, &data, 0xE000, 0), [Write::Bootloader]);
    }

    #[test]
    fn backups_are_named_by_the_mac_address() {
        if let Some(p) = backup_path("AC:15:18:0F:3B:2C") {
            assert_eq!(p.file_name().unwrap(), "ac15180f3b2c.bin");
        }
        assert!(backup_path("").is_none());
    }
}
