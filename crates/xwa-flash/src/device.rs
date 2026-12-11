//! Talking to the reader over USB. Xteink readers show up as the ESP32
//! chips' own USB serial port (Espressif's vendor ID 0x303A, product
//! 0x1001), whose bootloader in ROM espflash talks to.

use std::borrow::Cow;
use std::path::PathBuf;

use espflash::connection::{Connection, ResetAfterOperation, ResetBeforeOperation};
use espflash::flasher::Flasher;
use espflash::image_format::Segment;
use espflash::target::ProgressCallbacks;
use serialport::{SerialPortType, UsbPortInfo};

use crate::dualboot::{self, Bootloader, Write};
use crate::image::{self, AppDesc};
use crate::layout::{self, Layout, Ota};
use crate::release::Project;
use crate::{Chip, Error, Model, Result};

const ESPRESSIF: u16 = 0x303A;
const USB_SERIAL_JTAG: u16 = 0x1001;

/// A reader plugged in, not yet connected to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Port {
    pub name: String,
    info: UsbPortInfo,
}

/// The readers plugged in over USB.
pub fn ports() -> Vec<Port> {
    let Ok(ports) = serialport::available_ports() else {
        return Vec::new();
    };
    ports
        .into_iter()
        .filter_map(|p| match p.port_type {
            SerialPortType::UsbPort(info)
                if info.vid == ESPRESSIF && info.pid == USB_SERIAL_JTAG =>
            {
                Some(Port {
                    name: p.port_name,
                    info,
                })
            }
            _ => None,
        })
        // macOS lists each port twice; the call-out device is the one to use.
        .filter(|p| !(cfg!(target_os = "macos") && p.name.starts_with("/dev/tty.")))
        .collect()
}

/// What is on a connected reader.
#[derive(Debug, Clone)]
pub struct Reader {
    pub model: Model,
    pub layout: Layout,
    /// The firmware that boots now, if it says what it is.
    pub installed: Option<AppDesc>,
    /// What is in each firmware slot.
    pub slots: [Slot; 2],
    /// The slot the OTA data starts (with dual boot, the one started last).
    pub booting: usize,
    /// Its bootloader: whether dual boot is on.
    pub bootloader: Bootloader,
    /// Its MAC address, by which its bootloader is kept.
    pub mac: Option<String>,
    ota: Ota,
    otadata: Vec<u8>,
    window: Vec<u8>,
}

/// What a firmware slot holds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Slot {
    /// Whether it starts with a firmware image.
    pub firmware: bool,
    /// What the firmware says it is.
    pub app: Option<AppDesc>,
}

impl Slot {
    /// What is in it, in words.
    pub fn label(&self) -> String {
        match (&self.app, self.firmware) {
            (Some(app), _) => app.label(),
            (None, true) => "firmware".into(),
            (None, false) => "nothing".into(),
        }
    }
}

impl Reader {
    /// Whether dual boot can be turned on: an X4 (any bootloader).
    pub fn can_dual_boot(&self) -> bool {
        dualboot::supported(self.model)
    }

    /// Whether its bootloader is this build of xwa-tool's dual bootloader,
    /// so turning dual boot on would leave it as it is.
    pub fn has_current_dual(&self) -> bool {
        dualboot::bootloader(self.model).is_some_and(|b| self.window == dualboot::window(b))
    }

    /// Where its bootloader is kept on this computer, if it was.
    pub fn kept_bootloader(&self) -> Option<PathBuf> {
        let path = dualboot::backup_path(self.mac.as_deref()?)?;
        path.is_file().then_some(path)
    }
}

/// What is being written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part {
    /// The firmware for this slot (0 or 1).
    Firmware(usize),
    Bootloader,
}

/// What a [`Session`] is doing.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Step {
    /// Writing: the fraction done.
    Writing(Part, f32),
    Verifying(Part),
    Restarting,
}

/// What installing did.
#[derive(Debug, Clone)]
pub struct Installed {
    pub model: Model,
    /// The slot (0 or 1) it went into.
    pub slot: usize,
    pub previous: Option<AppDesc>,
    pub firmware: Option<AppDesc>,
    /// Whether the reader restarts by itself; the X4 Pro's ESP32-S3 cannot
    /// be restarted over USB, so it is unplugged and switched on again.
    pub restarts: bool,
    /// Whether the reader has dual boot: it starts this firmware until
    /// a button is held as it starts ([`dualboot::button`]).
    pub dual: bool,
}

/// What turning dual boot on did.
#[derive(Debug, Clone)]
pub struct DualInstalled {
    pub model: Model,
    /// What is in each slot now.
    pub slots: [Slot; 2],
    /// Where the reader's own bootloader was kept, when it was replaced.
    pub kept: Option<PathBuf>,
    /// Whether the reader restarts by itself (see [`Installed::restarts`]).
    pub restarts: bool,
}

/// What taking dual boot off did.
#[derive(Debug, Clone)]
pub struct DualRemoved {
    pub model: Model,
    /// The firmware kept, which the reader now starts.
    pub kept: Slot,
    pub bootloader: Restored,
    /// Whether the reader restarts by itself (see [`Installed::restarts`]).
    pub restarts: bool,
}

/// What repairing a reader did.
#[derive(Debug, Clone)]
pub struct Repaired {
    pub model: Model,
    /// The firmware installed with the repair.
    pub firmware: Option<AppDesc>,
    /// Where the start of its flash (bootloader, partition table, settings
    /// and OTA data, 64 KB) was kept as it was before.
    pub kept: PathBuf,
    /// Whether the reader restarts by itself (see [`Installed::restarts`]).
    pub restarts: bool,
}

/// Which bootloader went back on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Restored {
    /// The reader's own, kept when dual boot was turned on.
    Own(PathBuf),
    /// One from a file.
    File,
    /// ESP-IDF's, built from source, when its own was not kept here.
    Plain,
}

/// A connection to a reader in its bootloader, with what is on it.
pub struct Session {
    flasher: Flasher,
    reader: Reader,
}

fn reader_error(port: &str, e: espflash::Error) -> Error {
    let text = e.to_string();
    let lower = text.to_lowercase();
    if lower.contains("permission denied") || lower.contains("access is denied") {
        return Error::Reader(if cfg!(target_os = "linux") {
            format!(
                "no permission to use {port}: add yourself to the dialout group (uucp on \
                 Arch), then log out and in again"
            )
        } else {
            format!("{port} is in use by another program; close it and try again")
        });
    }
    Error::Reader(format!("could not talk to the reader on {port}: {text}"))
}

/// Connects to the device on `port`, which restarts it into its ROM
/// bootloader, and checks that its chip is an Xteink reader's.
fn open(port: &Port) -> Result<(Flasher, Chip)> {
    let serial = serialport::new(&port.name, 115_200)
        .flow_control(serialport::FlowControl::None)
        .open_native()
        .map_err(|e| reader_error(&port.name, e.into()))?;
    let connection = Connection::new(
        serial,
        port.info.clone(),
        ResetAfterOperation::HardReset,
        ResetBeforeOperation::DefaultReset,
        115_200,
    );
    let flasher = Flasher::connect(connection, true, true, false, None, None)
        .map_err(|e| reader_error(&port.name, e))?;
    let chip = match flasher.chip() {
        espflash::target::Chip::Esp32c3 => Chip::Esp32c3,
        espflash::target::Chip::Esp32s3 => Chip::Esp32s3,
        other => {
            return Err(Error::Reader(format!(
                "the device on {} is an {other}, not an Xteink reader",
                port.name
            )));
        }
    };
    Ok((flasher, chip))
}

/// The chip a bootloader (or any image) at the start of `data` is for, if
/// it starts like an ESP image.
fn image_chip(data: &[u8]) -> Option<Option<Chip>> {
    (data.len() >= 14 && data[0] == 0xE9)
        .then(|| Chip::from_image_id(u16::from_le_bytes([data[12], data[13]])))
}

/// Whether a bootloader at the start of `window` is another chip's, so the
/// reader cannot start whatever its table says.
fn foreign_bootloader(window: &[u8], chip: Chip) -> Option<Error> {
    match image_chip(window) {
        Some(Some(c)) if c == chip => None,
        Some(other) => Some(Error::Layout {
            chip,
            found: None,
            why: format!(
                "its bootloader is for {} but its chip is an {}, so nothing was written",
                other.map_or("another chip".to_string(), |c| format!("an {}", c.name())),
                chip.name()
            ),
        }),
        // Not an image's start: nothing to say (it may be encrypted).
        None => None,
    }
}

impl Session {
    /// Connects to the reader on `port`, which restarts it into its
    /// bootloader, and reads what is on it. Nothing is written. A reader
    /// whose partition table or bootloader does not suit its chip gives
    /// [`Error::Layout`]; [`repair`] lays it out again.
    pub fn connect(port: &Port) -> Result<Session> {
        let (mut flasher, chip) = open(port)?;
        let table = read(&mut flasher, layout::TABLE_AT, layout::TABLE_LEN)?;
        let layout = layout::identify(&layout::parse_table(&table), chip)?;
        let otadata = read(&mut flasher, layout.otadata, layout::OTADATA_LEN)?;
        let ota = Ota::parse(&otadata)?;
        let mut slots: [Slot; 2] = Default::default();
        for (slot, part) in slots.iter_mut().zip(layout.slots) {
            let head = read(&mut flasher, part.offset, image::APP_DESC_END as u32)?;
            *slot = Slot {
                firmware: dualboot::has_image(&head),
                app: image::app_desc(&head),
            };
        }
        let window = read(&mut flasher, 0, dualboot::WINDOW)?;
        if let Some(e) = foreign_bootloader(&window, chip) {
            return Err(e);
        }
        let chip = flasher.chip();
        let mac = chip.mac_address(flasher.connection()).ok();
        Ok(Session {
            flasher,
            reader: Reader {
                model: layout.model,
                layout,
                installed: slots[ota.active].app.clone(),
                booting: ota.active,
                slots,
                bootloader: Bootloader::identify(&window),
                mac,
                ota,
                otadata,
                window,
            },
        })
    }

    pub fn reader(&self) -> &Reader {
        &self.reader
    }

    /// Lets the reader go without writing anything: restarts it into its
    /// firmware (the X4 Pro is unplugged and switched on instead).
    pub fn leave(mut self) {
        let _ = self.flasher.connection().reset();
    }

    /// Checks that `firmware` is whole and fits this reader.
    fn check(&self, firmware: &[u8]) -> Result<image::Image> {
        let model = self.reader.model;
        let info = image::check(firmware)?;
        if info.chip != model.chip() {
            return Err(Error::Image(format!(
                "it is for an {}, and the {} has an {}",
                info.chip.name(),
                model.name(),
                model.chip().name()
            )));
        }
        let size = self.reader.layout.slot_size();
        if firmware.len() as u64 > size as u64 {
            return Err(Error::Image(format!(
                "it is {} bytes and the {}'s firmware slots hold {}",
                firmware.len(),
                model.name(),
                size
            )));
        }
        Ok(info)
    }

    /// Writes `plan`, each write verified before the next, then restarts
    /// the reader.
    fn write(
        &mut self,
        plan: &[Write],
        firmware: &[Option<&[u8]>; 2],
        bootloader: Option<&[u8]>,
        progress: &mut dyn FnMut(Step),
    ) -> Result<()> {
        let slots = self.reader.layout.slots;
        let writes = plan
            .iter()
            .map(|w| match w {
                Write::Firmware(i) => {
                    let mut app = firmware[*i]
                        .expect("the plan writes only firmware given")
                        .to_vec();
                    // Flash is written in words.
                    app.resize(app.len().next_multiple_of(4), 0xFF);
                    (slots[*i].offset, app, Some(Part::Firmware(*i)))
                }
                Write::Ota(at, sector) => (*at, sector.clone(), None),
                Write::Bootloader => (
                    0,
                    dualboot::window(bootloader.expect("the plan writes a bootloader given")),
                    Some(Part::Bootloader),
                ),
            })
            .collect();
        write_all(&mut self.flasher, writes, progress)
    }

    /// Writes `firmware` into the slot not in use, verifies it, and sets
    /// the reader to boot it; then restarts the reader where it can. The
    /// OTA data is written after the firmware, and only once the firmware
    /// is verified: if writing fails or stops, the reader still boots what
    /// it had.
    ///
    /// With dual boot on, `slot` says which slot it goes into (the other
    /// firmware stays), and the OTA data then selects that slot, so the
    /// firmware installed is the one that starts; without, it must be
    /// `None`.
    pub fn install(
        mut self,
        firmware: &[u8],
        slot: Option<usize>,
        progress: &mut dyn FnMut(Step),
    ) -> Result<Installed> {
        let model = self.reader.model;
        let info = self.check(firmware)?;
        let dual = self.reader.bootloader.is_dual();
        let (slot_index, plan) = match (dual, slot) {
            (false, None) => {
                let to = self.reader.ota.inactive();
                let (at, sector) = self
                    .reader
                    .ota
                    .switch(&self.reader.otadata, self.reader.layout.otadata);
                (to, vec![Write::Firmware(to), Write::Ota(at, sector)])
            }
            (true, Some(to)) if to < 2 => (
                to,
                dualboot::plan_update(
                    &self.reader.ota,
                    &self.reader.otadata,
                    self.reader.layout.otadata,
                    to,
                ),
            ),
            (true, Some(to)) => {
                return Err(Error::Reader(format!(
                    "the reader has slots 1 and 2, not {}",
                    to + 1
                )));
            }
            (true, None) => return Err(choose_slot(&self.reader)),
            (false, Some(_)) => return Err(Error::NoDualBoot),
        };
        let mut both = [None, None];
        both[slot_index] = Some(firmware);
        self.write(&plan, &both, None, progress)?;
        Ok(Installed {
            model,
            slot: slot_index,
            previous: self.reader.slots[slot_index].app.clone(),
            firmware: info.app,
            restarts: model != Model::X4Pro,
            dual,
        })
    }

    /// Turns dual boot on: puts `firmware[i]` into slot `i`, or keeps the
    /// firmware there when it is `None`, and xwa-tool's dual bootloader on
    /// (unless the reader has this very one). The reader's own bootloader
    /// is first kept on this computer, to put back when dual boot is taken
    /// off. The first firmware is then the one that starts. See
    /// [`dualboot::plan_install`] for the order of the writes.
    pub fn install_dual(
        mut self,
        firmware: [Option<&[u8]>; 2],
        progress: &mut dyn FnMut(Step),
    ) -> Result<DualInstalled> {
        let reader = &self.reader;
        if !reader.can_dual_boot() {
            return Err(Error::Reader(format!(
                "dual boot works only on the Xteink X4 and X4 Pro, and this is an {}",
                reader.model.name()
            )));
        }
        let mut slots = reader.slots.clone();
        for (i, data) in firmware.iter().enumerate() {
            match data {
                Some(data) => {
                    let info = self.check(data)?;
                    slots[i] = Slot {
                        firmware: true,
                        app: info.app,
                    };
                }
                None if !slots[i].firmware => {
                    return Err(Error::Reader(format!(
                        "slot {} has no firmware to keep; choose firmware for it",
                        i + 1
                    )));
                }
                None => {}
            }
        }
        let reader = &self.reader;
        let model = reader.model;
        let dual = dualboot::bootloader(model).expect("dual boot works on it");
        // Any bootloader but this build of xwa-tool's is replaced, so every
        // reader switches the same way. Only the reader's own, single one is
        // kept: a dual one is no use to go back to.
        let replace = !reader.has_current_dual();
        let mut kept = None;
        if reader.bootloader == Bootloader::Single {
            let path = reader
                .mac
                .as_deref()
                .and_then(dualboot::backup_path)
                .ok_or_else(|| {
                    Error::Reader(
                        "there is nowhere on this computer to keep the reader's bootloader, \
                         so nothing was written"
                            .into(),
                    )
                })?;
            let keep = || -> std::io::Result<()> {
                std::fs::create_dir_all(path.parent().expect("a file in a folder"))?;
                let tmp = path.with_extension("tmp");
                std::fs::write(&tmp, &reader.window)?;
                std::fs::rename(&tmp, &path)
            };
            keep().map_err(|e| {
                Error::Reader(format!(
                    "could not keep the reader's bootloader in {} ({e}), so nothing was \
                     written",
                    path.display()
                ))
            })?;
            kept = Some(path);
        }
        let plan = dualboot::plan_install(
            &reader.ota,
            &reader.otadata,
            reader.layout.otadata,
            [firmware[0].is_some(), firmware[1].is_some()],
            replace,
        );
        self.write(&plan, &firmware, Some(dual), progress)?;
        Ok(DualInstalled {
            model,
            slots,
            kept,
            restarts: model != Model::X4Pro,
        })
    }

    /// Takes dual boot off, keeping the firmware in slot `keep`: the OTA
    /// data selects it, then a bootloader that starts one firmware goes
    /// back on: `bootloader` if given, else the reader's own if it was
    /// kept, else ESP-IDF's. Neither firmware is written.
    pub fn remove_dual(
        mut self,
        keep: usize,
        bootloader: Option<&[u8]>,
        progress: &mut dyn FnMut(Step),
    ) -> Result<DualRemoved> {
        let reader = &self.reader;
        if !reader.bootloader.is_dual() {
            return Err(Error::Reader("the reader does not have dual boot".into()));
        }
        let Some(kept) = reader.slots.get(keep).filter(|s| s.firmware).cloned() else {
            return Err(Error::Reader(format!(
                "slot {} has no firmware to keep",
                keep + 1
            )));
        };
        let model = reader.model;
        let own = reader.kept_bootloader().and_then(|path| {
            let data = std::fs::read(&path).ok()?;
            let data = trim(&data);
            dualboot::check_bootloader(data, model).ok()?;
            Some((path, data.to_vec()))
        });
        let (data, restored) = match (bootloader, own) {
            (Some(data), _) => {
                dualboot::check_bootloader(data, model)
                    .map_err(|e| Error::Image(format!("that bootloader cannot go back on: {e}")))?;
                (data.to_vec(), Restored::File)
            }
            (None, Some((path, data))) => (data, Restored::Own(path)),
            (None, None) => (dualboot::plain(model).to_vec(), Restored::Plain),
        };
        let plan = dualboot::plan_remove(&reader.ota, &reader.otadata, reader.layout.otadata, keep);
        self.write(&plan, &[None, None], Some(&data), progress)?;
        Ok(DualRemoved {
            model,
            kept,
            bootloader: restored,
            restarts: model != Model::X4Pro,
        })
    }
}

fn choose_slot(reader: &Reader) -> Error {
    Error::ChooseSlot([reader.slots[0].label(), reader.slots[1].label()])
}

/// Writes each `(address, data, part)` in turn, each verified (its MD5 read
/// back) before the next is written; writing stops at the first that does
/// not check out. `part` names what progress is reported for.
fn write_all(
    flasher: &mut Flasher,
    writes: Vec<(u32, Vec<u8>, Option<Part>)>,
    progress: &mut dyn FnMut(Step),
) -> Result<()> {
    let mut parts = Vec::new();
    let mut segments = Vec::new();
    for (addr, data, part) in writes {
        if let Some(part) = part {
            parts.push((addr, part));
        }
        segments.push(Segment {
            addr,
            data: Cow::Owned(data),
        });
    }
    let mut report = Report {
        parts,
        part: None,
        total: 1,
        progress,
    };
    flasher
        .write_bins_to_flash(&segments, &mut report)
        .map_err(|e| Error::Reader(format!("writing failed: {e}")))?;
    (report.progress)(Step::Restarting);
    Ok(())
}

/// A bootloader's room in the flash without the blank (0xFF) after it.
fn trim(window: &[u8]) -> &[u8] {
    let end = window.iter().rposition(|&b| b != 0xFF).map_or(0, |i| i + 1);
    &window[..end]
}

/// Reads `size` bytes of the reader's flash at `offset`.
fn read(flasher: &mut Flasher, offset: u32, size: u32) -> Result<Vec<u8>> {
    let file = tempfile::NamedTempFile::new()?;
    flasher
        .read_flash(offset, size, 0x1000, 64, file.path().to_path_buf())
        .map_err(|e| Error::Reader(format!("could not read the reader's flash: {e}")))?;
    let data = std::fs::read(file.path())?;
    if data.len() != size as usize {
        return Err(Error::Reader(
            "the reader's flash could not be read whole".into(),
        ));
    }
    Ok(data)
}

/// espflash's progress, as [`Step`]s for the firmware and the bootloader.
struct Report<'a> {
    /// Where each part reported is written.
    parts: Vec<(u32, Part)>,
    part: Option<Part>,
    total: usize,
    progress: &'a mut dyn FnMut(Step),
}

impl ProgressCallbacks for Report<'_> {
    fn init(&mut self, addr: u32, total: usize) {
        self.part = self.parts.iter().find(|p| p.0 == addr).map(|p| p.1);
        self.total = total.max(1);
        if let Some(part) = self.part {
            (self.progress)(Step::Writing(part, 0.0));
        }
    }

    fn update(&mut self, current: usize) {
        if let Some(part) = self.part {
            (self.progress)(Step::Writing(part, current as f32 / self.total as f32));
        }
    }

    fn verifying(&mut self) {
        if let Some(part) = self.part {
            (self.progress)(Step::Verifying(part));
        }
    }

    fn finish(&mut self, _skipped: bool) {}
}

/// Where firmware comes from.
#[derive(Debug, Clone)]
pub enum Source {
    /// A project's release: the file in it for the reader's model.
    Release(&'static Project, crate::release::Release),
    /// A firmware file's contents.
    File(Vec<u8>),
}

/// What [`install`], [`install_dual`] and [`remove_dual`] are doing.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Stage {
    Connecting,
    /// Downloading the firmware for a slot: bytes done and in all.
    Downloading(Part, u64, u64),
    Writing(Part, f32),
    Verifying(Part),
    Restarting,
}

impl Stage {
    /// Whether stopping is still possible: until writing starts.
    pub fn can_stop(self) -> bool {
        matches!(self, Stage::Connecting | Stage::Downloading(..))
    }

    fn from(step: Step) -> Stage {
        match step {
            Step::Writing(part, f) => Stage::Writing(part, f),
            Step::Verifying(part) => Stage::Verifying(part),
            Step::Restarting => Stage::Restarting,
        }
    }
}

/// Connects to the reader on `port`, reads what is on it, and lets it go
/// (it restarts). Nothing is written.
pub fn inspect(port: &Port) -> Result<Reader> {
    let session = Session::connect(port)?;
    let reader = session.reader().clone();
    session.leave();
    Ok(reader)
}

/// The firmware from `source` for `model`, checked (a release's is
/// downloaded first).
fn fetch<'a>(
    source: &'a Source,
    model: Model,
    slot: usize,
    progress: &mut dyn FnMut(Stage) -> bool,
) -> Result<Cow<'a, [u8]>> {
    let firmware = match source {
        Source::File(data) => Cow::Borrowed(data.as_slice()),
        Source::Release(project, release) => {
            let Some(asset) = project.firmware(release, model) else {
                return Err(Error::Reader(format!(
                    "{} {} has no firmware for the {}",
                    project.name,
                    release.tag,
                    model.name()
                )));
            };
            Cow::Owned(crate::release::download(asset, &mut |done, total| {
                progress(Stage::Downloading(Part::Firmware(slot), done, total))
            })?)
        }
    };
    image::check(&firmware)?;
    Ok(firmware)
}

/// Runs `f` with a session on `port`, letting the reader go untouched if
/// `prepare` fails or stopping is asked for before writing starts.
fn with_session<T, P>(
    port: &Port,
    progress: &mut dyn FnMut(Stage) -> bool,
    prepare: impl FnOnce(&Reader, &mut dyn FnMut(Stage) -> bool) -> Result<(P, Part)>,
    write: impl FnOnce(Session, P, &mut dyn FnMut(Step)) -> Result<T>,
) -> Result<T> {
    if !progress(Stage::Connecting) {
        return Err(Error::Cancelled);
    }
    let session = Session::connect(port)?;
    // Everything is downloaded and checked before anything is written, so
    // a bad file or a failed download leaves the reader as it was.
    let (prepared, first) = match prepare(session.reader(), progress) {
        Ok(p) => p,
        Err(e) => {
            session.leave();
            return Err(e);
        }
    };
    if !progress(Stage::Writing(first, 0.0)) {
        session.leave();
        return Err(Error::Cancelled);
    }
    write(session, prepared, &mut |step| {
        progress(Stage::from(step));
    })
}

/// Installs firmware from `source` on the reader on `port`: connects,
/// finds which reader it is, takes the release's firmware for it (or the
/// file), checks it, and writes it (into `slot` when the reader has dual
/// boot; see [`Session::install`]). `progress` stops it by returning
/// false, which it heeds until writing starts.
pub fn install(
    port: &Port,
    source: &Source,
    slot: Option<usize>,
    progress: &mut dyn FnMut(Stage) -> bool,
) -> Result<Installed> {
    with_session(
        port,
        progress,
        |reader, progress| {
            let to = match (reader.bootloader.is_dual(), slot) {
                (true, None) => return Err(choose_slot(reader)),
                (false, Some(_)) => return Err(Error::NoDualBoot),
                (true, Some(to)) => to.min(1),
                (false, None) => reader.ota.inactive(),
            };
            let firmware = fetch(source, reader.model, to, progress)?.into_owned();
            Ok((firmware, Part::Firmware(to)))
        },
        |session, firmware, progress| session.install(&firmware, slot, progress),
    )
}

/// Turns dual boot on for the reader on `port`, with firmware from
/// `sources[i]` in slot `i` (`None` keeps what is there); see
/// [`Session::install_dual`].
pub fn install_dual(
    port: &Port,
    sources: &[Option<Source>; 2],
    progress: &mut dyn FnMut(Stage) -> bool,
) -> Result<DualInstalled> {
    with_session(
        port,
        progress,
        |reader, progress| {
            if !reader.can_dual_boot() {
                return Err(Error::Reader(format!(
                    "dual boot works only on the Xteink X4 and X4 Pro, and this is an {}",
                    reader.model.name()
                )));
            }
            let mut out: [Option<Vec<u8>>; 2] = [None, None];
            for (i, source) in sources.iter().enumerate() {
                if let Some(source) = source {
                    out[i] = Some(fetch(source, reader.model, i, progress)?.into_owned());
                }
            }
            // The slot not booting is written first, if it is written.
            let other = 1 - reader.booting;
            let first = match (&out[other], &out[1 - other], reader.has_current_dual()) {
                (Some(_), _, _) => Part::Firmware(other),
                (None, Some(_), _) => Part::Firmware(1 - other),
                (None, None, false) => Part::Bootloader,
                (None, None, true) => {
                    return Err(Error::Reader(
                        "the reader has dual boot already; choose firmware for a slot".into(),
                    ));
                }
            };
            Ok((out, first))
        },
        |session, firmware, progress| {
            session.install_dual([firmware[0].as_deref(), firmware[1].as_deref()], progress)
        },
    )
}

/// Takes dual boot off the reader on `port`, keeping the firmware in slot
/// `keep`; see [`Session::remove_dual`].
pub fn remove_dual(
    port: &Port,
    keep: usize,
    bootloader: Option<&[u8]>,
    progress: &mut dyn FnMut(Stage) -> bool,
) -> Result<DualRemoved> {
    with_session(
        port,
        progress,
        |reader, _| {
            if !reader.bootloader.is_dual() {
                return Err(Error::Reader("the reader does not have dual boot".into()));
            }
            Ok(((), Part::Bootloader))
        },
        |session, (), progress| session.remove_dual(keep, bootloader, progress),
    )
}

/// The start of the flash that repairing rewrites (bootloader, partition
/// table, OTA data) and the settings among them: what is kept on this
/// computer first.
const BOOT_REGION: u32 = 0x10000;

/// Where the start of a reader's flash is kept before it is repaired:
/// `xwa-tool/repairs/<MAC address>-<seconds since 1970>.bin` in the user's
/// data folder.
fn repair_backup(mac: Option<&str>) -> Option<PathBuf> {
    let name: String = mac
        .unwrap_or("reader")
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    Some(
        dirs::data_dir()?
            .join("xwa-tool")
            .join("repairs")
            .join(format!("{name}-{secs}.bin")),
    )
}

/// Lays the reader on `port` out as a `model` again, as it came, and
/// installs firmware from `source` (for when another model's firmware, with
/// its partition table, was written to it): ESP-IDF's bootloader for its
/// chip, `model`'s partition table, and OTA data erased, so the firmware,
/// written into the first slot, is what starts. The settings (NVS) are
/// left as they are, and so is everything after the first slot's start.
///
/// The reader's chip must be `model`'s (`None` takes the model from the
/// chip, which only the X4 Pro's tells), and the firmware is downloaded and
/// checked before anything is written. The first 64 KB of the flash is
/// kept on this computer first ([`Repaired::kept`]). The firmware goes
/// first and the bootloader last, each write verified before the next, and
/// the ROM's download mode can always write them again. A reader that is
/// already laid out as `model` with a bootloader for its chip is refused:
/// there is nothing to repair.
pub fn repair(
    port: &Port,
    model: Option<Model>,
    source: &Source,
    progress: &mut dyn FnMut(Stage) -> bool,
) -> Result<Repaired> {
    if !progress(Stage::Connecting) {
        return Err(Error::Cancelled);
    }
    let (mut flasher, chip) = open(port)?;
    let model = match (model, Model::with_chip(chip)) {
        (Some(model), _) => model,
        (None, [one]) => *one,
        (None, _) => {
            let _ = flasher.connection().reset();
            return Err(Error::Reader(format!(
                "the reader has an {}, so it is an X4 or an X3: say which",
                chip.name()
            )));
        }
    };
    let layout = layout::known(model);
    let prepared = (|| {
        if chip != model.chip() {
            return Err(Error::Reader(format!(
                "the reader has an {}, and the {} an {}; nothing was written",
                chip.name(),
                model.name(),
                model.chip().name()
            )));
        }
        let region = read(&mut flasher, 0, BOOT_REGION)?;
        let table =
            layout::parse_table(&region[layout::TABLE_AT as usize..][..layout::TABLE_LEN as usize]);
        let laid_out = layout::identify(&table, chip).is_ok_and(|l| l.known && l.model == model);
        if laid_out && foreign_bootloader(&region, chip).is_none() {
            return Err(Error::Reader(format!(
                "it is laid out as an {} already, with a bootloader for its chip; there is \
                 nothing to repair",
                model.name()
            )));
        }
        let firmware = fetch(source, model, 0, progress)?.into_owned();
        let info = image::check(&firmware)?;
        if info.chip != chip {
            return Err(Error::Image(format!(
                "it is for an {}, and the {} has an {}",
                info.chip.name(),
                model.name(),
                chip.name()
            )));
        }
        if firmware.len() as u64 > layout.slots[0].size as u64 {
            return Err(Error::Image(format!(
                "it is {} bytes and the {}'s firmware slots hold {}",
                firmware.len(),
                model.name(),
                layout.slots[0].size
            )));
        }
        Ok((region, firmware, info))
    })();
    let leave = |mut flasher: Flasher| {
        let _ = flasher.connection().reset();
    };
    let (region, mut firmware, info) = match prepared {
        Ok(p) => p,
        Err(e) => {
            leave(flasher);
            return Err(e);
        }
    };
    if !progress(Stage::Writing(Part::Firmware(0), 0.0)) {
        leave(flasher);
        return Err(Error::Cancelled);
    }
    let mac = flasher.chip().mac_address(flasher.connection()).ok();
    let Some(kept) = repair_backup(mac.as_deref()) else {
        leave(flasher);
        return Err(Error::Reader(
            "there is nowhere on this computer to keep the start of the reader's flash, so \
             nothing was written"
                .into(),
        ));
    };
    let keep = || -> std::io::Result<()> {
        std::fs::create_dir_all(kept.parent().expect("a file in a folder"))?;
        std::fs::write(&kept, &region)
    };
    if let Err(e) = keep() {
        leave(flasher);
        return Err(Error::Reader(format!(
            "could not keep the start of the reader's flash in {} ({e}), so nothing was \
             written",
            kept.display()
        )));
    }
    // Flash is written in words.
    firmware.resize(firmware.len().next_multiple_of(4), 0xFF);
    let writes = vec![
        (layout.slots[0].offset, firmware, Some(Part::Firmware(0))),
        // Blank OTA data starts the first slot.
        (
            layout.otadata,
            vec![0xFF; layout::OTADATA_LEN as usize],
            None,
        ),
        (layout::TABLE_AT, layout::table(model), None),
        (
            0,
            dualboot::window(dualboot::plain(model)),
            Some(Part::Bootloader),
        ),
    ];
    write_all(&mut flasher, writes, &mut |step| {
        progress(Stage::from(step));
    })?;
    Ok(Repaired {
        model,
        firmware: info.app,
        kept,
        restarts: model != Model::X4Pro,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bootloader_for_another_chip_is_a_layout_to_repair() {
        // The plain bootloaders are each built for their reader's chip.
        let c3 = dualboot::plain(Model::X4);
        let s3 = dualboot::plain(Model::X4Pro);
        assert!(foreign_bootloader(c3, Chip::Esp32c3).is_none());
        assert!(foreign_bootloader(s3, Chip::Esp32s3).is_none());
        // An X4's on an X4 Pro, as a full X4 image written to it leaves.
        let e = foreign_bootloader(c3, Chip::Esp32s3).expect("another chip's");
        assert!(matches!(
            e,
            Error::Layout {
                chip: Chip::Esp32s3,
                ..
            }
        ));
        assert!(e.to_string().contains("for an ESP32-C3"), "{e}");
        // Something that isn't an image's start is left be.
        assert!(foreign_bootloader(&[0xFF; 64], Chip::Esp32s3).is_none());
        let mut odd = s3.to_vec();
        odd[12] = 0x42;
        assert!(
            foreign_bootloader(&odd, Chip::Esp32s3)
                .unwrap()
                .to_string()
                .contains("another chip")
        );
    }

    #[test]
    fn the_start_of_the_flash_is_kept_by_mac_address_and_time() {
        let Some(path) = repair_backup(Some("A0:B1:C2:D3:E4:F5")) else {
            return; // No data folder here.
        };
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            name.starts_with("a0b1c2d3e4f5-") && name.ends_with(".bin"),
            "{name}"
        );
        assert!(path.parent().unwrap().ends_with("xwa-tool/repairs"));
    }
}
