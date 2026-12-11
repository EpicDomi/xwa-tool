//! The reader's partition table and OTA data. Firmware goes into the app
//! slot the OTA data says is not in use, and the OTA data then says to boot
//! it, as the firmware's own updates do. The known Xteink layouts (as the
//! factory and CrossPoint-based firmware lay them out) name the reader;
//! any other table with OTA data and two app slots that fit the flash is
//! used as it is.

use crate::{Chip, Error, Model, Result};

/// Where the partition table is, and how much of it to read.
pub const TABLE_AT: u32 = 0x8000;
pub const TABLE_LEN: u32 = 0x1000;
/// The OTA data: two 4 KB sectors, each starting with a selection entry.
pub const OTADATA_LEN: u32 = 0x2000;
const SECTOR: usize = 0x1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Nvs,
    OtaData,
    App0,
    App1,
    Spiffs,
    Coredump,
    /// Any other type and subtype.
    Other(u8, u8),
}

impl Kind {
    fn name(self) -> String {
        match self {
            Kind::Nvs => "nvs".into(),
            Kind::OtaData => "otadata".into(),
            Kind::App0 => "app0".into(),
            Kind::App1 => "app1".into(),
            Kind::Spiffs => "spiffs".into(),
            Kind::Coredump => "coredump".into(),
            Kind::Other(t, s) => format!("{t:#x}/{s:#x}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Partition {
    pub kind: Kind,
    pub offset: u32,
    pub size: u32,
}

/// Reads an ESP-IDF partition table: 32-byte entries starting 0xAA 0x50,
/// up to the MD5 entry or the first blank one.
pub fn parse_table(data: &[u8]) -> Vec<Partition> {
    let mut out = Vec::new();
    for e in data.as_chunks::<32>().0 {
        if e.iter().all(|&b| b == 0xFF) || e[..2] == [0xEB, 0xEB] {
            break;
        }
        if e[..2] != [0xAA, 0x50] {
            break;
        }
        let kind = match (e[2], e[3]) {
            (0, 0x10) => Kind::App0,
            (0, 0x11) => Kind::App1,
            (1, 0) => Kind::OtaData,
            (1, 2) => Kind::Nvs,
            (1, 3) => Kind::Coredump,
            (1, 0x82) => Kind::Spiffs,
            (t, s) => Kind::Other(t, s),
        };
        let u32_at = |at: usize| u32::from_le_bytes(e[at..at + 4].try_into().unwrap());
        out.push(Partition {
            kind,
            offset: u32_at(4),
            size: u32_at(8),
        });
    }
    out
}

const fn p(kind: Kind, offset: u32, size: u32) -> Partition {
    Partition { kind, offset, size }
}

/// The layouts firmware is installed on, as the readers come and as
/// CrossPoint and CPR-vCodex keep them.
const LAYOUTS: &[(Model, [Partition; 6])] = &[
    (
        Model::X4,
        [
            p(Kind::Nvs, 0x9000, 0x5000),
            p(Kind::OtaData, 0xE000, 0x2000),
            p(Kind::App0, 0x10000, 0x640000),
            p(Kind::App1, 0x650000, 0x640000),
            p(Kind::Spiffs, 0xC90000, 0x360000),
            p(Kind::Coredump, 0xFF0000, 0x10000),
        ],
    ),
    (
        Model::X3,
        [
            p(Kind::Nvs, 0x9000, 0x5000),
            p(Kind::OtaData, 0xE000, 0x2000),
            p(Kind::App0, 0x10000, 0x770000),
            p(Kind::App1, 0x780000, 0x770000),
            p(Kind::Spiffs, 0xEF0000, 0x100000),
            p(Kind::Coredump, 0xFF0000, 0x10000),
        ],
    ),
    (
        Model::X4Pro,
        [
            p(Kind::Nvs, 0x9000, 0x5000),
            p(Kind::OtaData, 0xE000, 0x2000),
            p(Kind::App0, 0x10000, 0x7E0000),
            p(Kind::App1, 0x7F0000, 0x7E0000),
            p(Kind::Spiffs, 0xFD0000, 0x14000),
            p(Kind::Coredump, 0xFE4000, 0x1C000),
        ],
    ),
];

/// The readers' flash: 16 MB.
const FLASH: u64 = 16 << 20;
/// App slots start on a 64 KB boundary (the cache maps them in 64 KB pages).
const APP_ALIGN: u32 = 0x10000;

/// The partition table of `model`'s known layout, as ESP-IDF's
/// `gen_esp32part.py` writes it from the firmware's `partitions.csv`: an
/// entry for each partition with its name, then an entry holding the MD5 of
/// those before it, then blank (0xFF) to fill the table's sector.
pub fn table(model: Model) -> Vec<u8> {
    use md5::{Digest, Md5};
    let (_, parts) = LAYOUTS
        .iter()
        .find(|(m, _)| *m == model)
        .expect("every model has a layout");
    let mut out = vec![0xFF; TABLE_LEN as usize];
    for (part, e) in parts.iter().zip(out.chunks_mut(32)) {
        let (t, s, name) = match part.kind {
            Kind::Nvs => (1, 2, "nvs"),
            Kind::OtaData => (1, 0, "otadata"),
            Kind::App0 => (0, 0x10, "app0"),
            Kind::App1 => (0, 0x11, "app1"),
            Kind::Spiffs => (1, 0x82, "spiffs"),
            Kind::Coredump => (1, 3, "coredump"),
            Kind::Other(..) => unreachable!("the known layouts name every partition"),
        };
        e.fill(0);
        e[..4].copy_from_slice(&[0xAA, 0x50, t, s]);
        e[4..8].copy_from_slice(&part.offset.to_le_bytes());
        e[8..12].copy_from_slice(&part.size.to_le_bytes());
        e[12..12 + name.len()].copy_from_slice(name.as_bytes());
    }
    let n = parts.len() * 32;
    let digest = Md5::digest(&out[..n]);
    out[n..n + 2].copy_from_slice(&[0xEB, 0xEB]);
    out[n + 16..n + 32].copy_from_slice(&digest);
    out
}

/// `model`'s known layout.
pub fn known(model: Model) -> Layout {
    identify(&parse_table(&table(model)), model.chip()).expect("a known layout")
}

/// A reader's layout: its model, and where its OTA data and slots are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    pub model: Model,
    pub otadata: u32,
    pub slots: [Partition; 2],
    /// Whether the table is one of the known Xteink layouts.
    pub known: bool,
}

impl Layout {
    /// The largest firmware that fits either slot.
    pub fn slot_size(&self) -> u32 {
        self.slots[0].size.min(self.slots[1].size)
    }
}

/// Which reader a partition table on `chip` is, and where its OTA data and
/// slots are. A known layout names the reader. Any other table is used if
/// it has one OTA data partition and the two app slots, all within the
/// flash and apart; the reader is then named by its chip (and, on the
/// ESP32-C3, its slot size: the X3's are larger than the X4's).
pub fn identify(table: &[Partition], chip: Chip) -> Result<Layout> {
    if let Some((model, parts)) = LAYOUTS.iter().find(|(_, l)| table == l.as_slice()) {
        if model.chip() != chip {
            return Err(Error::Layout {
                chip,
                found: Some(*model),
                why: format!(
                    "its partitions are an {}'s but its chip is an {}, so nothing was written",
                    model.name(),
                    chip.name()
                ),
            });
        }
        return Ok(Layout {
            model: *model,
            otadata: parts[1].offset,
            slots: [parts[2], parts[3]],
            known: true,
        });
    }
    let refuse = |why: &str| {
        let found = if table.is_empty() {
            "nothing".to_string()
        } else {
            table
                .iter()
                .map(|p| format!("{} {:#x}+{:#x}", p.kind.name(), p.offset, p.size))
                .collect::<Vec<_>>()
                .join(", ")
        };
        Error::Layout {
            chip,
            found: None,
            why: format!("its partition table {why}, so nothing was written (found: {found})"),
        }
    };
    if table.is_empty() {
        return Err(refuse("could not be found"));
    }
    let only = |kind: Kind| {
        let mut of = table.iter().filter(|p| p.kind == kind);
        match (of.next(), of.next()) {
            (Some(p), None) => Some(*p),
            _ => None,
        }
    };
    let (Some(otadata), Some(app0), Some(app1)) =
        (only(Kind::OtaData), only(Kind::App0), only(Kind::App1))
    else {
        return Err(refuse("has no OTA data or not two app slots"));
    };
    let inside = |p: &Partition| p.size > 0 && p.offset as u64 + p.size as u64 <= FLASH;
    let apart = |a: &Partition, b: &Partition| {
        a.offset as u64 + a.size as u64 <= b.offset as u64
            || b.offset as u64 + b.size as u64 <= a.offset as u64
    };
    let parts = [otadata, app0, app1];
    if otadata.size < OTADATA_LEN
        || [app0, app1].iter().any(|p| p.offset % APP_ALIGN != 0)
        || !parts.iter().all(inside)
        || !(apart(&otadata, &app0) && apart(&otadata, &app1) && apart(&app0, &app1))
    {
        return Err(refuse("has slots that overlap or don't fit the flash"));
    }
    let model = match chip {
        Chip::Esp32s3 => Model::X4Pro,
        Chip::Esp32c3 if app0.size.min(app1.size) > 0x640000 => Model::X3,
        Chip::Esp32c3 => Model::X4,
    };
    Ok(Layout {
        model,
        otadata: otadata.offset,
        slots: [app0, app1],
        known: false,
    })
}

/// ESP-IDF's `esp_ota_img_states_t`.
const STATE_NEW: u32 = 0;
const STATE_VALID: u32 = 2;
const STATE_INVALID: u32 = 3;
const STATE_ABORTED: u32 = 4;
const BLANK: u32 = 0xFFFF_FFFF;

/// The CRC ESP-IDF keeps of a selection entry's sequence number: the ROM's
/// little-endian CRC-32 from `u32::MAX`, which starts from 0 and inverts at
/// the end.
fn seq_crc(seq: u32) -> u32 {
    let mut crc = 0u32;
    for b in seq.to_le_bytes() {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// What the OTA data says, and how to make it boot the other slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ota {
    /// The slot (0 or 1) that boots now.
    pub active: usize,
    /// Its sequence number; 0 when neither entry is valid (slot 0 boots).
    pub seq: u32,
    /// The sector (0 or 1) the active entry is in, if any is valid.
    sector: Option<usize>,
}

impl Ota {
    pub fn parse(data: &[u8]) -> Result<Ota> {
        if data.len() < 2 * SECTOR {
            return Err(Error::Reader("its OTA data could not be read whole".into()));
        }
        let valid = |sector: usize| {
            let e = &data[sector * SECTOR..sector * SECTOR + 32];
            let u32_at = |at: usize| u32::from_le_bytes(e[at..at + 4].try_into().unwrap());
            let (seq, state, crc) = (u32_at(0), u32_at(24), u32_at(28));
            (seq != BLANK
                && crc == seq_crc(seq)
                && state != STATE_INVALID
                && state != STATE_ABORTED)
                .then_some(seq)
        };
        let best = [0, 1]
            .into_iter()
            .filter_map(|s| valid(s).map(|seq| (s, seq)))
            .max_by_key(|&(_, seq)| seq);
        Ok(match best {
            Some((sector, seq)) => Ota {
                active: ((seq - 1) % 2) as usize,
                seq,
                sector: Some(sector),
            },
            None => Ota {
                active: 0,
                seq: 0,
                sector: None,
            },
        })
    }

    /// The slot not in use, where new firmware goes.
    pub fn inactive(&self) -> usize {
        1 - self.active
    }

    /// The OTA data sector to write, and where it goes, to boot the
    /// inactive slot next: the other sector than the active entry's,
    /// holding the next sequence number that selects that slot, marked new
    /// (the firmware confirms itself when it starts; a bootloader with
    /// rollback goes back to this slot if it does not).
    pub fn switch(&self, data: &[u8], otadata: u32) -> (u32, Vec<u8>) {
        self.entry(data, otadata, self.inactive(), STATE_NEW)
    }

    /// The OTA data sector to write, and where, to boot `slot`, marked
    /// `state`; `None` when the OTA data already boots it.
    pub fn select(
        &self,
        data: &[u8],
        otadata: u32,
        slot: usize,
        state: State,
    ) -> Option<(u32, Vec<u8>)> {
        (self.active != slot).then(|| self.entry(data, otadata, slot, state as u32))
    }

    pub(crate) fn entry(
        &self,
        data: &[u8],
        otadata: u32,
        slot: usize,
        state: u32,
    ) -> (u32, Vec<u8>) {
        // The smallest sequence number above the active one that selects
        // the slot.
        let mut seq = self.seq + 1;
        while (seq - 1) % 2 != slot as u32 {
            seq += 1;
        }
        let sector = self.sector.map_or(0, |s| 1 - s);
        let mut out = data[sector * SECTOR..(sector + 1) * SECTOR].to_vec();
        out[0..4].copy_from_slice(&seq.to_le_bytes());
        out[24..28].copy_from_slice(&state.to_le_bytes());
        out[28..32].copy_from_slice(&seq_crc(seq).to_le_bytes());
        (otadata + (sector * SECTOR) as u32, out)
    }
}

/// How an OTA data entry marks the firmware it selects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Just installed: the firmware confirms itself when it starts.
    New = STATE_NEW as isize,
    /// Known to work, as a dual bootloader marks the slot it starts.
    Valid = STATE_VALID as isize,
}

/// `data`, the OTA data at `otadata`, with `sector` written at `at`.
pub fn apply(data: &[u8], otadata: u32, (at, sector): &(u32, Vec<u8>)) -> Vec<u8> {
    let mut out = data.to_vec();
    let from = (at - otadata) as usize;
    out[from..from + sector.len()].copy_from_slice(sector);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(parts: &[Partition]) -> Vec<u8> {
        let mut out = vec![0xFF; TABLE_LEN as usize];
        for (i, part) in parts.iter().enumerate() {
            let (t, s) = match part.kind {
                Kind::App0 => (0, 0x10),
                Kind::App1 => (0, 0x11),
                Kind::OtaData => (1, 0),
                Kind::Nvs => (1, 2),
                Kind::Coredump => (1, 3),
                Kind::Spiffs => (1, 0x82),
                Kind::Other(t, s) => (t, s),
            };
            let e = &mut out[i * 32..(i + 1) * 32];
            e.fill(0);
            e[..4].copy_from_slice(&[0xAA, 0x50, t, s]);
            e[4..8].copy_from_slice(&part.offset.to_le_bytes());
            e[8..12].copy_from_slice(&part.size.to_le_bytes());
        }
        // The MD5 entry ends it.
        let n = parts.len();
        out[n * 32..n * 32 + 2].copy_from_slice(&[0xEB, 0xEB]);
        out
    }

    #[test]
    fn each_reader_s_table_is_what_esp_idf_writes() {
        // Made from bootloader/partitions-<reader>.csv by ESP-IDF's
        // gen_esp32part.py (bootloader/build.sh; CI checks they are).
        for (model, esp_idf) in [
            (
                Model::X4,
                &include_bytes!("../bootloader/x4-partitions.bin")[..],
            ),
            (
                Model::X3,
                &include_bytes!("../bootloader/x3-partitions.bin")[..],
            ),
            (
                Model::X4Pro,
                &include_bytes!("../bootloader/x4pro-partitions.bin")[..],
            ),
        ] {
            let ours = super::table(model);
            assert_eq!(&ours[..esp_idf.len()], esp_idf, "{}", model.name());
            assert!(ours[esp_idf.len()..].iter().all(|&b| b == 0xFF));
            let layout = known(model);
            assert_eq!((layout.model, layout.known), (model, true));
        }
    }

    #[test]
    fn the_three_readers_are_told_apart() {
        for (model, parts) in LAYOUTS {
            let layout = identify(&parse_table(&table(parts)), model.chip()).unwrap();
            assert_eq!(layout.model, *model);
            assert!(layout.known);
            assert_eq!(layout.otadata, 0xE000);
            assert_eq!(layout.slots[0].kind, Kind::App0);
        }
        // An X4's table on an ESP32-S3 isn't an X4.
        let x4 = table(&LAYOUTS[0].1);
        let e = identify(&parse_table(&x4), Chip::Esp32s3).unwrap_err();
        assert!(e.to_string().contains("chip is an"), "{e}");
        assert!(matches!(
            e,
            Error::Layout {
                chip: Chip::Esp32s3,
                found: Some(Model::X4),
                ..
            }
        ));
    }

    #[test]
    fn other_tables_with_two_slots_are_used_as_they_are() {
        // The X4 Pro's slots with a different data partition after them.
        let mut parts = LAYOUTS[2].1;
        parts[4] = p(Kind::Other(1, 0x81), 0xFD0000, 0x30000);
        let layout = identify(&parse_table(&table(&parts)), Chip::Esp32s3).unwrap();
        assert_eq!(layout.model, Model::X4Pro);
        assert!(!layout.known);
        assert_eq!(layout.otadata, 0xE000);
        assert_eq!(layout.slots, [parts[2], parts[3]]);
        assert_eq!(layout.slot_size(), 0x7E0000);
        // A factory app beside the slots is fine.
        let mut factory = LAYOUTS[2].1;
        factory[4] = p(Kind::Other(0, 0), 0xFD0000, 0x10000);
        assert!(identify(&parse_table(&table(&factory)), Chip::Esp32s3).is_ok());
        // On the C3, the slot size tells the X3 from the X4.
        let mut x3 = LAYOUTS[1].1;
        x3[5].size = 0x8000;
        let layout = identify(&parse_table(&table(&x3)), Chip::Esp32c3).unwrap();
        assert_eq!((layout.model, layout.known), (Model::X3, false));
        // Slots of different sizes: the smaller one is what fits.
        let mut uneven = LAYOUTS[0].1;
        uneven[3].size -= 0x10000;
        let layout = identify(&parse_table(&table(&uneven)), Chip::Esp32c3).unwrap();
        assert_eq!((layout.model, layout.slot_size()), (Model::X4, 0x630000));
    }

    #[test]
    fn tables_without_room_for_an_update_are_refused_and_described() {
        let refused = |parts: &[Partition]| {
            identify(&parse_table(&table(parts)), Chip::Esp32s3)
                .unwrap_err()
                .to_string()
        };
        let e = identify(&parse_table(&[0xFF; 4096]), Chip::Esp32s3).unwrap_err();
        assert!(e.to_string().contains("could not be found"), "{e}");
        let base = LAYOUTS[2].1;
        // One slot only.
        let e = refused(&[base[0], base[1], base[2], base[4]]);
        assert!(e.contains("not two app slots"), "{e}");
        assert!(e.contains("app0 0x10000+0x7e0000"), "{e}");
        // A second ota_0 is refused.
        let e = refused(&[base[0], base[1], base[2], base[2], base[3]]);
        assert!(e.contains("not two app slots"), "{e}");
        // Overlapping slots, a slot past 16 MB, an unaligned slot.
        let mut bad = base;
        bad[3].offset = 0x700000;
        assert!(refused(&bad).contains("overlap"));
        let mut bad = base;
        bad[3].size = 0x900000;
        assert!(refused(&bad).contains("overlap"));
        let mut bad = base;
        bad[3].offset += 0x1000;
        assert!(refused(&bad).contains("overlap"));
        // Unknown partitions are named by type and subtype.
        let mut other = base;
        other[1] = p(Kind::Other(1, 0x99), 0xE000, 0x2000);
        assert!(refused(&other).contains("0x1/0x99 0xe000+0x2000"));
    }

    fn entry(seq: u32, state: u32) -> Vec<u8> {
        let mut s = vec![0xFF; SECTOR];
        s[0..4].copy_from_slice(&seq.to_le_bytes());
        s[24..28].copy_from_slice(&state.to_le_bytes());
        s[28..32].copy_from_slice(&seq_crc(seq).to_le_bytes());
        s
    }

    #[test]
    fn the_crc_is_esp_idfs() {
        // As ESP-IDF's OTA data holds them (zlib's CRC-32 from 0xFFFFFFFF,
        // the ROM's convention): `9a 98 43 47` after sequence 1.
        assert_eq!(seq_crc(1), 0x4743_989A);
        assert_eq!(seq_crc(2), 0x55F6_3774);
    }

    #[test]
    fn the_other_slot_is_chosen_and_switched_to() {
        let blank = vec![0xFF; 2 * SECTOR];
        // Fresh: slot 0 boots; the next firmware goes to slot 1, via seq 2
        // in sector 0.
        let ota = Ota::parse(&blank).unwrap();
        assert_eq!((ota.active, ota.inactive()), (0, 1));
        let (at, sector) = ota.switch(&blank, 0xE000);
        assert_eq!(at, 0xE000);
        let mut after = blank.clone();
        after[..SECTOR].copy_from_slice(&sector);
        let ota = Ota::parse(&after).unwrap();
        assert_eq!((ota.active, ota.seq), (1, 2));
        // And back: slot 0, seq 3, in the other sector.
        let (at, sector) = ota.switch(&after, 0xE000);
        assert_eq!(at, 0xF000);
        after[SECTOR..].copy_from_slice(&sector);
        let ota = Ota::parse(&after).unwrap();
        assert_eq!((ota.active, ota.seq), (0, 3));

        // The newer entry wins; a bad CRC or an aborted one does not count.
        let data = [entry(4, 2), entry(5, 2)].concat();
        assert_eq!(Ota::parse(&data).unwrap().active, 0);
        let mut bad = data.clone();
        bad[SECTOR + 28] ^= 1;
        assert_eq!(Ota::parse(&bad).unwrap().seq, 4);
        let aborted = [entry(4, 2), entry(5, STATE_ABORTED)].concat();
        let ota = Ota::parse(&aborted).unwrap();
        assert_eq!((ota.active, ota.seq), (1, 4));
        // From there the next goes to slot 0 with seq 5, replacing the
        // aborted entry.
        let (at, sector) = ota.switch(&aborted, 0xE000);
        assert_eq!(at, 0xF000);
        assert_eq!(u32::from_le_bytes(sector[..4].try_into().unwrap()), 5);
    }
}
