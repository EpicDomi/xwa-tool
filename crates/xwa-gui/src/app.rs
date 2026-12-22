//! The app's state and what each message does to it.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use iced::widget::operation;
use iced::{Point, Size, Subscription, Task, event, keyboard, mouse, window};
use xwa_convert::Stage;
use xwa_fetch::drives::Drive;
use xwa_fetch::fonts::Fonts;
use xwa_fetch::wikimedia::Diagrams;
use xwa_fetch::{Book, Language, size_text};
use xwa_flash::release::Release;
use xwa_format::font::FontChars;

use crate::device::{Finish, Key, Model};
use crate::downloads::{self, Download, Fetch, Queue, Rate};
use crate::eink;
use crate::graphics::{self, Graphics};
use crate::library::{self, View, Wiki};
use crate::prefs::{self, Prefs};

/// Zoom steps, in desktop pixels per screen pixel.
pub const ZOOMS: [f32; 10] = [0.5, 0.6, 0.7, 0.8, 0.9, 1.0, 1.1, 1.25, 1.4, 1.6];
/// The zoom the window opens at before the monitor's size is known: small
/// enough for any screen.
pub const FIRST_ZOOM: f32 = 0.7;
/// How much of the monitor's height the device may take when fitted.
const FIT: f32 = 0.92;
/// How many times to ask for the monitor's size once the window is up.
const MONITOR_TRIES: u8 = 10;
/// The smallest the device can be drawn.
pub const MIN_ZOOM: f32 = 0.4;

/// What a conversion stopped on request says, rather than "It did not
/// work".
pub(crate) const STOPPED: &str = "Stopped before it finished.";
/// How long after the last resize the window settles round the device.
const SETTLE: Duration = Duration::from_millis(300);
/// How long size reports may lag behind the app's own resizing.
const OWN_RESIZE: Duration = Duration::from_millis(700);

/// A full refresh: black, then white, then the new screen.
const FLASH_BLACK: Duration = Duration::from_millis(45);
const FLASH_WHITE: Duration = Duration::from_millis(90);
/// How long a key looks pressed when pressed from the keyboard.
const KEY_PRESS: Duration = Duration::from_millis(130);

pub const SEARCH_ID: &str = "search";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Home,
    Library,
    Languages,
    Book,
    Convert,
    Card,
    Settings,
    /// How the library's list is filtered and sorted.
    Filter,
    Downloads,
    /// Pictures of real italic beside slanted regular letters.
    Italic,
    /// Installing firmware on the e-reader over USB.
    Firmware,
    /// Two firmwares on the X4 or X4 Pro, a button held as it starts
    /// switching between them.
    DualBoot,
    /// An archive opened for reading: its search, and ways in.
    Read,
    /// An article, a page at a time, as the e-reader shows it.
    Article,
    /// The open article's contents.
    Contents,
    /// A table too wide for the article's pages, on its own.
    Table,
    /// One of the open article's sidebars: its links, under its headings.
    Sidebar,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Popup {
    Power,
    /// Turning off would stop work in progress.
    TurnOffBusy,
    /// Stopping a conversion throws away the work so far.
    StopConversion,
    /// Installing firmware, once confirmed.
    InstallFirmware,
    /// The reader has dual boot: which slot the firmware goes into.
    ChooseSlot,
    /// The reader's partition table or bootloader does not suit its chip
    /// (another model's firmware was written to it): repairing it, and as
    /// which model. `found` is the model whose layout it has, if known.
    Repair {
        chip: xwa_flash::Chip,
        found: Option<xwa_flash::Model>,
    },
    /// Turning dual boot on, once confirmed.
    InstallDual,
    /// Taking dual boot off: which firmware stays.
    RemoveDual,
    /// An archive of the same name is already where this one would go.
    ReplaceArchive,
    /// Where the archive goes may lack the room for it: about how much it
    /// needs, and what is free.
    LowSpace {
        needs: u64,
        has: u64,
    },
    /// Picking one of a setting's values.
    Choose(Choice),
    /// What can be done with one of the downloads.
    Download(usize),
}

/// A setting chosen from a list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    Device,
    Case,
    Size,
    Graphics,
    Wiki,
    Pictures,
    Selection,
    Articles,
    Sort,
    /// Which firmware to install.
    Firmware,
    /// Which firmware goes into a slot for dual boot (0 or 1).
    Slot(usize),
}

/// A long task on a worker thread: converting, downloading or copying.
#[derive(Debug, Default)]
pub enum Job {
    #[default]
    Idle,
    Running {
        label: String,
        fraction: f32,
        /// Which step of the work it is on, for conversions.
        step: usize,
        cancel: Arc<AtomicBool>,
        started: Instant,
        /// Bytes a second, for downloads and copies.
        rate: Option<f64>,
        /// Time left, when the worker can tell from its speed.
        left: Option<Duration>,
    },
    Finished(Result<String, String>),
}

impl Job {
    pub(crate) fn start() -> (Job, Arc<AtomicBool>) {
        let cancel = Arc::new(AtomicBool::new(false));
        (
            Job::Running {
                label: "Starting…".into(),
                fraction: 0.0,
                step: 0,
                cancel: cancel.clone(),
                started: Instant::now(),
                rate: None,
                left: None,
            },
            cancel,
        )
    }

    pub fn label(&self) -> &str {
        match self {
            Job::Running { label, .. } => label,
            _ => "",
        }
    }

    /// Which step a running job is on.
    pub fn step(&self) -> Option<usize> {
        match self {
            Job::Running { step, .. } => Some(*step),
            _ => None,
        }
    }

    pub fn running(&self) -> bool {
        matches!(self, Job::Running { .. })
    }

    /// Asked to stop, and finishing the work in hand.
    pub fn stopping(&self) -> bool {
        matches!(self, Job::Running { cancel, .. } if cancel.load(Ordering::Relaxed))
    }

    pub(crate) fn cancel(&mut self) {
        if let Job::Running { cancel, label, .. } = self {
            cancel.store(true, Ordering::Relaxed);
            *label = "Stopping…".into();
        }
    }

    pub(crate) fn progress(&mut self, p: Progress) {
        if let Job::Running {
            label,
            fraction,
            step,
            cancel,
            rate,
            left,
            ..
        } = self
            && !cancel.load(Ordering::Relaxed)
        {
            *label = p.label;
            *fraction = p.fraction;
            *step = p.step;
            *rate = p.rate;
            *left = p.left;
        }
    }

    pub fn fraction(&self) -> Option<f32> {
        match self {
            Job::Running { fraction, .. } => Some(*fraction),
            _ => None,
        }
    }

    /// Roughly how long is left, once there is enough to go on.
    pub fn time_left(&self) -> Option<Duration> {
        let Job::Running {
            fraction,
            started,
            left,
            ..
        } = self
        else {
            return None;
        };
        if left.is_some() {
            return *left;
        }
        let elapsed = started.elapsed().as_secs_f32();
        (*fraction >= 0.02 && elapsed >= 10.0)
            .then(|| Duration::from_secs_f32(elapsed * (1.0 - fraction) / fraction))
    }
}

/// Which firmware the Firmware screen installs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FirmwareChoice {
    /// The newest release that is not a pre-release (else the newest).
    Latest,
    /// The release at this place in the list.
    Release(usize),
    /// A file, when other firmware is allowed.
    File(PathBuf),
}

/// What goes into a slot when dual boot is turned on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum SlotChoice {
    /// The firmware in it now.
    #[default]
    Keep,
    /// The latest release of the project at this place in
    /// [`xwa_flash::release::PROJECTS`].
    Project(usize),
    /// A firmware file.
    File(PathBuf),
}

/// The Dual boot screen's state.
#[derive(Debug, Default)]
pub struct DualBoot {
    /// What is on the reader, once looked at: its port, and what it holds.
    pub reader: Option<Result<(String, xwa_flash::device::Reader), String>>,
    /// Looking at the reader now.
    pub reading: bool,
    pub choice: [SlotChoice; 2],
    /// The slot a file is being chosen for.
    pub file_for: usize,
    /// Each project's releases, once asked for.
    pub releases: Vec<Option<Result<Vec<Release>, String>>>,
}

impl DualBoot {
    /// What the reader holds, if it was looked at.
    pub fn looked(&self) -> Option<&xwa_flash::device::Reader> {
        match &self.reader {
            Some(Ok((_, r))) => Some(r),
            _ => None,
        }
    }

    /// The release of project `i` to install on `model`, if there is one.
    pub fn release(&self, i: usize, model: xwa_flash::Model) -> Option<&Release> {
        let releases = self.releases.get(i)?.as_ref()?.as_ref().ok()?;
        let project = xwa_flash::release::PROJECTS.get(i)?;
        let with_firmware: Vec<_> = releases
            .iter()
            .filter(|r| project.firmware(r, model).is_some())
            .cloned()
            .collect();
        let latest = xwa_flash::release::latest(&with_firmware)?.tag.clone();
        releases.iter().find(|r| r.tag == latest)
    }
}

/// What to do once firmware is written on a reader that cannot be restarted
/// over USB (the X4 Pro).
const UNPLUG: &str = " Unplug the USB cable, plug it in again, and hold the power button until \
                      the reader starts.";

/// How a firmware job on a worker thread ended well.
#[derive(Debug, Clone)]
pub enum Outcome {
    /// What it did, in words.
    Said(String),
    /// The reader has dual boot: the firmware must go into a slot chosen;
    /// what each holds.
    ChooseSlot([String; 2]),
    /// The reader must be repaired first ([`xwa_flash::Error::Layout`]).
    Repair {
        chip: xwa_flash::Chip,
        found: Option<xwa_flash::Model>,
    },
    /// What is on the reader, looked at on this port.
    Looked(String, Box<xwa_flash::device::Reader>),
}

/// Looking for a wiki on its own site.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Lookup {
    #[default]
    Idle,
    /// Asking the site at this address, or of this name.
    Looking(String),
    /// Why it was not found.
    Failed(String),
}

/// An article laid out in pages, and the page shown.
#[derive(Debug)]
pub struct Reading {
    pub article: u32,
    pub title: String,
    pub laid: crate::read::layout::Laid,
    pub page: usize,
    /// Its contents: each heading's level and text.
    pub toc: Vec<(u8, String)>,
    /// Its sidebars ("Part of a series on ..."), listed in Contents.
    pub sidebars: Vec<xwa_format::content::Sidebar>,
}

/// A table on its own: laid out as wide as it needs, and its size.
#[derive(Debug)]
pub struct TableView {
    pub title: String,
    pub laid: crate::read::layout::Laid,
    pub width: f32,
    pub height: f32,
}

/// The scrolling view of a table.
pub const TABLE_ID: &str = "table";

/// What a ZIM file says about itself.
#[derive(Debug, Clone)]
pub struct ZimInfo {
    pub title: String,
    pub language: String,
    pub flavour: String,
    pub date: String,
    pub entries: u32,
    pub size: u64,
    /// False for a ZIM made without pictures ("nopic" or "mini").
    pub pictures: bool,
    /// Its illustration in the panel's greys.
    pub cover: Option<iced::widget::image::Handle>,
}

#[derive(Debug, Clone)]
pub struct Progress {
    pub label: String,
    pub fraction: f32,
    pub step: usize,
    pub rate: Option<f64>,
    pub left: Option<Duration>,
}

impl Progress {
    /// Bytes moved: how many of how many, how fast, and so how long is left.
    fn bytes(done: u64, total: u64, rate: Option<f64>, step: usize) -> Progress {
        let mut label = format!("{} of {}", size_text(done), size_text(total));
        if let Some(r) = rate {
            label += &format!(" · {}", downloads::speed_text(r));
        }
        Progress {
            label,
            fraction: done as f32 / total.max(1) as f32,
            step,
            rate,
            left: rate
                .filter(|r| *r > 0.0)
                .map(|r| Duration::from_secs_f64(total.saturating_sub(done) as f64 / r)),
        }
    }
}

/// The zoom at which a device with this `window` fills as much of `monitor`
/// as it may; with no monitor known, the largest step.
pub fn fit_zoom_for(monitor: Option<Size>, window: Size) -> f32 {
    let Some(monitor) = monitor else {
        return ZOOMS[ZOOMS.len() - 1];
    };
    (FIT * monitor.height / window.height)
        .min(FIT * monitor.width / window.width)
        .max(MIN_ZOOM)
}

/// The largest zoom step no bigger than `fit`.
fn step_below(fit: f32) -> f32 {
    ZOOMS
        .iter()
        .copied()
        .rfind(|&z| z <= fit + 1e-3)
        .unwrap_or(ZOOMS[0])
}

/// The zoom to use: the one `chosen`, or the biggest step up to life size
/// that fits; never more than fits.
pub fn wanted_zoom_for(chosen: Option<f32>, monitor: Option<Size>, window: Size) -> f32 {
    let fit = fit_zoom_for(monitor, window);
    chosen
        .unwrap_or(step_below(fit).min(1.0))
        .clamp(MIN_ZOOM, fit)
}

/// The zoom the window opens at: the one wanted on the monitor it was on
/// last time, or, the very first time, a small one until the monitor's size
/// is known.
pub fn start_zoom(prefs: &Prefs) -> f32 {
    match prefs.monitor {
        Some((w, h)) => wanted_zoom_for(
            prefs.zoom,
            Some(Size::new(w, h)),
            prefs.model.spec().window(),
        ),
        None => prefs.zoom.unwrap_or(FIRST_ZOOM),
    }
}

/// Messages from a worker thread.
#[derive(Debug, Clone)]
pub enum Event<T> {
    Progress(Progress),
    Done(Result<T, String>),
}

/// How many of the fallback font's Noto font files are kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FontsKept {
    pub kept: usize,
    pub total: usize,
    /// The size of the rest.
    pub missing_bytes: u64,
}

impl FontsKept {
    /// Looks in the font cache.
    pub fn count() -> Option<FontsKept> {
        let fonts = Fonts::new(Fonts::default_cache()?);
        let files = xwa_convert::fallback::all_files();
        let missing: Vec<_> = files
            .iter()
            .filter(|f| !fonts.is_cached(&f.sha256))
            .collect();
        Some(FontsKept {
            kept: files.len() - missing.len(),
            total: files.len(),
            missing_bytes: missing.iter().map(|f| f.size).sum(),
        })
    }

    pub fn all(&self) -> bool {
        self.kept == self.total
    }
}

/// What the fonts for rare characters would add to an archive made
/// without them: characters of its text, and about how many bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RareChars {
    pub chars: usize,
    pub bytes: u64,
}

/// What the app knows of the chosen archive's fallback font (spec 10).
#[derive(Debug, Clone, Default)]
pub enum ArchiveFont {
    /// Not looked at yet.
    #[default]
    Unknown,
    /// Every glyph its fonts have for its text; the characters it was built
    /// for, and what rare characters would add.
    Complete {
        chars: Arc<FontChars>,
        rare: RareChars,
    },
    /// Glyphs its fonts could add, the characters to build for, and what
    /// rare characters would add.
    Missing {
        glyphs: usize,
        chars: Arc<FontChars>,
        rare: RareChars,
    },
    /// Made before archives listed their characters: finding out means
    /// reading its text.
    Unchecked,
    /// No fallback font, or the archive could not be read.
    None,
}

/// How complete `archive`'s fallback font is, from its CHARS section;
/// without one, [`ArchiveFont::Unchecked`] when it has a FONT to check.
pub(crate) fn archive_font(path: &Path) -> ArchiveFont {
    let look = || -> Result<ArchiveFont, xwa_format::Error> {
        let archive = xwa_format::reader::Archive::open(path)?;
        match archive.font_chars()? {
            Some(chars) => Ok(font_state(&archive, chars)?),
            None if archive.font()?.is_some() => Ok(ArchiveFont::Unchecked),
            None => Ok(ArchiveFont::None),
        }
    };
    look().unwrap_or(ArchiveFont::None)
}

/// Reads an older archive's text (spec 10.2) to see what its font lacks.
fn check_font(
    path: &Path,
    send: &mut dyn FnMut(String, u64, u64) -> bool,
) -> Result<(ArchiveFont, String), String> {
    let archive = xwa_format::reader::Archive::open(path).map_err(|e| e.to_string())?;
    let mut stopped = false;
    let chars = archive
        .scan_font_chars(&mut |done, total| {
            let label = format!("Reading articles: {} of {}", group(done), group(total));
            stopped |= !send(label, done, total);
        })
        .map_err(|e| e.to_string())?;
    if stopped {
        return Err("cancelled".into());
    }
    let state = font_state(&archive, chars).map_err(|e| e.to_string())?;
    let said = match &state {
        ArchiveFont::Missing { glyphs, .. } => format!(
            "Its fallback font lacks {} glyphs the Noto fonts have.",
            group(*glyphs as u64)
        ),
        _ => "Its fallback font has every glyph it needs.".into(),
    };
    Ok((state, said))
}

/// Gets the glyphs `path`'s font lacks, with `rare` rare characters too,
/// and puts them in the archive.
fn complete_font(
    path: &Path,
    chars: &FontChars,
    fonts: &Fonts,
    rare: bool,
    send: &mut dyn FnMut(String, u64, u64) -> bool,
) -> Result<(ArchiveFont, String), String> {
    let report = xwa_convert::rebuild_font(path, chars, fonts, rare, &mut |p| {
        let label = format!("Fonts: {} of {}", group(p.done), group(p.total));
        send(label, p.done, p.total)
    })
    .map_err(|e| e.to_string())?;
    let state = archive_font(path);
    let said = match &state {
        ArchiveFont::Complete { .. } if rare => format!(
            "Its fallback font now has every glyph it needs, rare characters included \
             ({} glyphs).",
            group(report.glyphs as u64)
        ),
        ArchiveFont::Complete { .. } => {
            "Its fallback font now has every glyph it needs.".to_string()
        }
        ArchiveFont::Missing { glyphs, .. } => {
            let why = report
                .failed
                .first()
                .map(|(_, why)| format!(" ({why})"))
                .unwrap_or_default();
            format!(
                "{} glyphs are still missing: some fonts could not be downloaded{why}.",
                group(*glyphs as u64)
            )
        }
        _ => "The archive could not be read again.".into(),
    };
    Ok((state, said))
}

fn font_state(
    archive: &xwa_format::reader::Archive,
    chars: FontChars,
) -> Result<ArchiveFont, xwa_format::Error> {
    let status = xwa_convert::font_status(archive, &chars)
        .map_err(|e| xwa_format::Error::Invalid(e.to_string()))?;
    let rare = RareChars {
        chars: status.rare_chars,
        bytes: status.rare_bytes,
    };
    let chars = Arc::new(chars);
    Ok(if status.complete() {
        ArchiveFont::Complete { chars, rare }
    } else {
        ArchiveFont::Missing {
            glyphs: status.missing + status.missing_styled,
            chars,
            rare,
        }
    })
}

#[derive(Debug, Clone)]
pub enum Message {
    // The window and the device.
    Window(Option<window::Id>),
    Monitor(Option<Size>),
    Placed(Option<Point>),
    /// The window's new size, in this window's units.
    Resized(Size),
    /// A size the window took that the user was not dragging it to, once
    /// the system has said whether the window is minimised.
    ResizedUnlessMinimized(Size, bool),
    /// A resize handle was pressed: the system takes over the drag.
    ResizeFrom(window::Direction),
    Settle,
    SettleUnlessMaximized(bool),
    /// Sizes the window for the device at the current zoom.
    ApplySize,
    Drag,
    SystemMenu,
    KeyHover(Option<Key>),
    KeyDown(Key),
    KeyUp(Key),
    /// A key's action, from the device, the screen or the keyboard.
    Press(Key),
    Frame(Instant),
    Clock,
    Zoom(i32),
    CloseRequested,
    Sleep,
    TurnOff,
    ClosePopup,
    // Moving about.
    Open(Screen),
    Back,
    Focus(usize),
    PopupFocus(usize),
    Scroll(mouse::ScrollDelta),
    // Settings.
    Choose(Choice),
    SetModel(Model),
    SetFinish(Finish),
    /// A zoom, or `None` to fit the monitor.
    SetZoom(Option<f32>),
    SetGraphics(Graphics),
    ToggleFlash,
    /// Allow any valid firmware file, not only the releases.
    ToggleAnyFirmware,
    // Firmware.
    LoadReleases,
    FirmwareReleases(Result<Vec<Release>, String>),
    LookForReaders,
    /// Install the release at this place in the list.
    ChooseRelease(usize),
    ChooseFirmwareFile,
    FirmwareFileChosen(Option<PathBuf>),
    AskInstallFirmware,
    InstallFirmware,
    /// Install into this slot of a reader with dual boot.
    InstallInto(usize),
    /// Repair the reader as this model, then install the firmware.
    Repair(xwa_flash::Model),
    Installing(Event<Outcome>),
    // Dual boot.
    /// Look at what is on the reader.
    LookAtReader,
    ProjectReleases(usize, Result<Vec<Release>, String>),
    ChooseForSlot(usize, SlotChoice),
    ChooseSlotFile(usize),
    /// A file for the slot whose file was asked for.
    SlotFileChosen(Option<PathBuf>),
    AskInstallDual,
    InstallDual,
    AskRemoveDual,
    /// Take dual boot off, keeping the firmware in this slot.
    RemoveDual(usize),
    CancelInstall,
    ChooseDownloadDir,
    DownloadDirChosen(Option<PathBuf>),
    /// A file dialog has closed, with what it gives on to.
    DialogClosed(Box<Message>),
    /// Asks again which monitor the window is on.
    FindMonitor,
    /// A file opened with the app or dropped on it.
    Opened(PathBuf),
    // Converting.
    ChooseZim,
    ZimChosen(Option<PathBuf>),
    /// Reading archives.
    ChooseWiki,
    WikiChosen(Option<PathBuf>),
    WikiSearch(String),
    /// An article, at a section (0 for the top).
    WikiOpen(u32, u32),
    WikiLink(crate::read::layout::Link),
    /// A link or a table's line, clicked on a page.
    WikiTarget(crate::read::layout::Target),
    WikiRandom,
    WikiSection(usize),
    /// One of the open article's sidebars, by its place in the list.
    WikiSidebar(usize),
    /// A sidebar's link: back to the article, then on to the link.
    WikiSidebarLink(crate::read::layout::Link),
    ZimRead(PathBuf, Result<ZimInfo, String>),
    ToggleImages,
    ToggleSharper,
    ToggleItalic,
    ToggleRare,
    /// The next (1) or previous (-1) picture of italic.
    ItalicPicture(isize),
    Convert,
    /// What sampling the ZIM found it holds, for the archive's size.
    ZimShares(PathBuf, Option<xwa_convert::ZimShares>),
    /// Choose the folder the archive is saved in.
    ChooseSaveDir,
    SaveDirChosen(Option<PathBuf>),
    /// The low-space popup's way to choose another folder.
    ChooseSaveDirFromPopup,
    /// Convert, replacing an archive of the same name.
    ConvertReplacing,
    /// Convert though the drive may be too full.
    ConvertAnyway,
    Conversion(Event<String>),
    AskStopConversion,
    CancelConversion,
    /// Back to the settings, to convert the same file again.
    ConvertAgain,
    // Copying.
    ChooseArchive,
    ArchiveChosen(Option<PathBuf>),
    LookForCards,
    DriveChosen(Drive),
    CopyToCard,
    Copying(Event<PathBuf>),
    CancelCopy,
    // Fonts.
    /// Download every Noto font the fallback font could need, or stop.
    DownloadFonts,
    FontDownload(Event<String>),
    /// What looking at an archive's fallback font found.
    ArchiveFontRead(PathBuf, ArchiveFont),
    /// Read an older archive's text to find what its font lacks.
    CheckFont,
    /// Get the glyphs the archive's font lacks and put them in it.
    CompleteFont,
    /// Add the glyphs of its rare characters to the archive's font.
    AddRareCharacters,
    FontWork(Event<(ArchiveFont, String)>),
    CancelFontWork,
    // The Kiwix library.
    LoadLibrary,
    LanguagesLoaded(Result<Vec<Language>, String>),
    LanguageChosen(Language),
    BooksLoaded(Result<Vec<Book>, String>),
    Search(String),
    SetWiki(Wiki),
    SetView(View),
    /// A page of the list, from its scroll bar.
    ShowPage(usize),
    LanguageSearch(String),
    Submit,
    OpenBook(Book),
    /// Look for a wiki on its own site, by its address or name.
    FindWiki(String),
    WikiFound(String, Result<Box<xwa_wiki::Site>, String>),
    /// Whether such a wiki is downloaded with its pictures.
    ToggleWikiPictures,
    /// Adds the book on screen to the downloads.
    Download,
    /// From the worker of a download's run.
    Downloading(u64, Event<PathBuf>),
    /// The download is done but for these pictures, which this server
    /// would not send.
    PicturesMissing(u64, u64, String),
    PauseDownload(String),
    ResumeDownload(String),
    RemoveDownload(String),
    /// What can be done with a download, in a popup.
    DownloadMenu(usize),
}

pub struct App {
    pub prefs: Prefs,
    pub window: Option<window::Id>,
    pub zoom: f32,
    /// The monitor's size in desktop pixels, once known.
    monitor: Option<Size>,
    retried_monitor: bool,
    /// The edge being dragged to resize the window, when one of ours.
    resizing: Option<window::Direction>,
    /// When the window, resized, is to be fitted round the device again.
    pub(crate) settle_at: Option<Instant>,
    /// Until when size reports are taken as the echo of the app's own
    /// resizing (they can lag behind it), rather than the user's.
    pub(crate) own_resize_until: Option<Instant>,
    /// How many times the device's size was asked for again, after the
    /// system answered the app's resize with another size.
    insisted: u8,
    /// How many times the monitor's size has been asked for, on systems
    /// (Wayland) that only know it some time after the window is up.
    monitor_tries: u8,
    /// A file dialog is open, or opening: Windows can take a while to show
    /// one, and a second click would open another.
    dialog_open: bool,
    /// Whether the window has been shown.
    pub(crate) shown: bool,
    pub screen: Screen,
    history: Vec<(Screen, usize)>,
    pub focus: usize,
    scrolled: f32,
    pub popup: Option<Popup>,
    pub popup_focus: usize,
    pub flash: Option<Instant>,
    pub hovered_key: Option<Key>,
    pub pressed_key: Option<Key>,
    /// A key pressed from the keyboard, shown pressed for a moment.
    pub tapped_key: Option<(Key, Instant)>,
    pub clock: String,
    /// How this launch draws, and whether that has been seen to work.
    pub graphics: Graphics,
    shown_at: Option<Instant>,
    graphics_confirmed: bool,

    // Converting.
    pub zim: Option<PathBuf>,
    pub zim_info: Option<Result<ZimInfo, String>>,
    /// The archive open for reading.
    pub wiki: Option<crate::read::Wiki>,
    pub wiki_search: String,
    /// What the search finds, the most popular first.
    pub wiki_hits: Vec<xwa_format::title_index::Hit>,
    /// Why the last archive or article would not open.
    pub wiki_error: Option<String>,
    /// The article being read.
    pub reading: Option<Reading>,
    /// Articles read before it, and the page each was on.
    pub reading_trail: Vec<(u32, usize)>,
    /// A table opened from the article, and whether it shows its right end.
    pub reading_table: Option<TableView>,
    /// The sidebar shown, by its place in the article's list.
    pub reading_sidebar: usize,
    pub table_right: bool,
    pub images: bool,
    pub sharper: bool,
    /// Real italic letters in the fallback font.
    pub real_italic: bool,
    /// Rare characters in the fallback font.
    pub rare_characters: bool,
    /// Which picture the italic screen shows.
    pub italic_picture: usize,
    pub conversion: Job,
    /// Whether the running conversion fetches sharper diagrams.
    pub converting_sharper: bool,
    pub converting_images: bool,
    pub output: Option<PathBuf>,
    /// What the ZIM holds, sampled, for the archive's likely size.
    pub zim_shares: Option<xwa_convert::ZimShares>,
    /// The free space where the archive is saved, and that folder.
    pub save_free: Option<(PathBuf, u64)>,

    /// The fallback font's Noto fonts kept for converting offline.
    pub fonts_kept: Option<FontsKept>,
    pub font_download: Job,

    // Copying.
    pub archive: Option<PathBuf>,
    /// How complete the archive's fallback font is.
    pub archive_font: ArchiveFont,
    /// Checking or completing it.
    pub font_work: Job,
    pub drives: Vec<Drive>,

    // Firmware.
    /// The firmware releases, once asked for.
    pub releases: Option<Result<Vec<Release>, String>>,
    pub firmware_choice: FirmwareChoice,
    /// Readers connected by USB.
    pub readers: Vec<xwa_flash::device::Port>,
    pub install: Job,
    pub dual: DualBoot,
    /// What each slot holds, when the reader asked which to install into.
    pub slot_labels: [String; 2],
    pub drive: Option<Drive>,
    pub copy: Job,

    // The Kiwix library.
    pub languages: Vec<Language>,
    pub language: Option<Language>,
    pub books: Vec<Book>,
    pub library_status: Option<String>,
    pub library_failed: bool,
    pub search: String,
    pub language_search: String,
    pub book: Option<Book>,
    /// Where `book` comes from, when that is not the library.
    pub site: Option<xwa_wiki::Site>,
    pub lookup: Lookup,
    pub downloads: Queue,
}

/// Work on an archive's fallback font.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FontJob {
    /// Read an older archive's text to see what its font lacks.
    Check,
    /// Get the glyphs its fonts could add.
    Complete,
    /// Add its rare characters.
    AddRare,
}

impl ArchiveFont {
    /// What rare characters would add to it, when it was checked.
    pub fn rare(&self) -> RareChars {
        match self {
            ArchiveFont::Complete { rare, .. } | ArchiveFont::Missing { rare, .. } => *rare,
            _ => RareChars::default(),
        }
    }

    fn chars(&self) -> Option<&Arc<FontChars>> {
        match self {
            ArchiveFont::Complete { chars, .. } | ArchiveFont::Missing { chars, .. } => Some(chars),
            _ => None,
        }
    }
}

impl App {
    /// Opens an archive to read, in place of any open before.
    pub(crate) fn open_wiki(&mut self, path: &Path) {
        self.reading = None;
        self.reading_trail.clear();
        self.wiki_search.clear();
        self.wiki_hits.clear();
        match crate::read::Wiki::open(path) {
            Ok(w) => {
                self.wiki = Some(w);
                self.wiki_error = None;
            }
            Err(e) => {
                self.wiki = None;
                self.wiki_error = Some(e);
            }
        }
    }

    /// The size of the page an article is laid out in: the screen less its
    /// header, the key hints and margins.
    pub(crate) fn reading_size(&self) -> (f32, f32) {
        let spec = self.spec();
        let hints = if spec.hints.is_some() {
            eink::HINTS
        } else {
            0.0
        };
        (
            spec.screen.width - 2.0 * eink::SIDE,
            spec.screen.height - eink::HEADER - hints - 20.0,
        )
    }

    /// Opens an article at a section (0 for its top), laid out for the
    /// screen; `trail` keeps the one before for Back.
    pub(crate) fn read_article(&mut self, id: u32, section: u32, trail: bool) {
        let Some(wiki) = &self.wiki else {
            return;
        };
        let article = match wiki.article(id) {
            Ok(a) => a,
            Err(e) => {
                self.wiki_error = Some(e);
                return;
            }
        };
        let (w, h) = self.reading_size();
        let laid = crate::read::layout::lay_out(wiki, &article, w, h);
        let page = match section {
            0 => 0,
            s => laid.section_pages.get(s as usize - 1).copied().unwrap_or(0),
        };
        let toc = article
            .body
            .iter()
            .filter_map(|b| match b {
                xwa_format::content::Block::Heading { level, content } => {
                    Some((*level, xwa_format::content::plain_text(content)))
                }
                _ => None,
            })
            .collect();
        if trail && let Some(r) = &self.reading {
            self.reading_trail.push((r.article, r.page));
        }
        self.reading = Some(Reading {
            article: id,
            title: article.title,
            laid,
            page,
            toc,
            sidebars: article.sidebars,
        });
        self.wiki_error = None;
        if self.screen != Screen::Article {
            self.go(Screen::Article);
        }
    }

    /// Opens one of the article's tables in a view of its own.
    pub(crate) fn open_table(&mut self, index: u32) {
        let (Some(wiki), Some(r)) = (&self.wiki, &self.reading) else {
            return;
        };
        let Ok(article) = wiki.article(r.article) else {
            return;
        };
        let Some(t) = article.tables.get(index as usize) else {
            return;
        };
        let (w, _) = self.reading_size();
        let (laid, width, height) = crate::read::layout::lay_out_table(wiki, t, w);
        let caption = xwa_format::content::plain_text(&t.caption);
        self.reading_table = Some(TableView {
            title: if caption.is_empty() {
                format!("Table in {}", r.title)
            } else {
                caption
            },
            laid,
            width,
            height,
        });
        self.table_right = false;
        self.go(Screen::Table);
    }

    /// Turns the article's page by `step`, within the article.
    pub(crate) fn turn_reading(&mut self, step: isize) {
        if let Some(r) = &mut self.reading {
            let n = r.laid.pages.len().max(1) as isize;
            r.page = (r.page as isize + step).clamp(0, n - 1) as usize;
        }
    }

    /// Whether the chosen ZIM has pictures to convert: false once it is
    /// known to be made without them, true until then.
    pub(crate) fn zim_has_pictures(&self) -> bool {
        !matches!(&self.zim_info, Some(Ok(info)) if !info.pictures)
    }

    /// Whether the conversion includes pictures: the setting, unless the
    /// ZIM has none.
    pub(crate) fn pictures(&self) -> bool {
        self.images && self.zim_has_pictures()
    }

    pub fn new(
        prefs: Prefs,
        zoom: f32,
        open: Option<PathBuf>,
        graphics: Graphics,
    ) -> (Self, Task<Message>) {
        let mut app = App {
            prefs,
            graphics,
            shown_at: None,
            graphics_confirmed: false,
            window: None,
            zoom,
            monitor: None,
            retried_monitor: false,
            resizing: None,
            settle_at: None,
            own_resize_until: None,
            insisted: 0,
            monitor_tries: 0,
            dialog_open: false,
            shown: false,
            screen: Screen::Home,
            history: Vec::new(),
            focus: 0,
            scrolled: 0.0,
            popup: None,
            popup_focus: 0,
            flash: None,
            hovered_key: None,
            pressed_key: None,
            tapped_key: None,
            clock: clock(),
            zim: None,
            zim_info: None,
            wiki: None,
            wiki_search: String::new(),
            wiki_hits: Vec::new(),
            wiki_error: None,
            reading: None,
            reading_trail: Vec::new(),
            reading_table: None,
            reading_sidebar: 0,
            table_right: false,
            images: true,
            sharper: false,
            real_italic: true,
            rare_characters: false,
            italic_picture: 0,
            conversion: Job::Idle,
            converting_sharper: false,
            converting_images: true,
            output: None,
            zim_shares: None,
            save_free: None,
            fonts_kept: None,
            font_download: Job::Idle,
            archive: None,
            archive_font: ArchiveFont::Unknown,
            font_work: Job::Idle,
            drives: Vec::new(),
            releases: None,
            firmware_choice: FirmwareChoice::Latest,
            readers: Vec::new(),
            install: Job::Idle,
            dual: DualBoot::default(),
            slot_labels: Default::default(),
            drive: None,
            copy: Job::Idle,
            languages: Vec::new(),
            language: None,
            books: Vec::new(),
            library_status: None,
            library_failed: false,
            site: None,
            lookup: Lookup::Idle,
            search: String::new(),
            language_search: String::new(),
            book: None,
            downloads: Queue::default(),
        };
        let mut tasks = vec![window::oldest().map(Message::Window)];
        if let Some(path) = open {
            tasks.push(app.open_file(path));
        }
        app.settle();
        (app, Task::batch(tasks))
    }

    pub fn spec(&self) -> &'static crate::device::Spec {
        self.prefs.model.spec()
    }

    pub fn download_dir(&self) -> PathBuf {
        self.prefs
            .download_dir
            .clone()
            .unwrap_or_else(prefs::default_download_dir)
    }

    pub fn busy(&self) -> bool {
        self.conversion.running()
            || self.copy.running()
            || self.downloads.is_running()
            || self.install.running()
    }

    /// What is running, for the status line.
    pub fn status(&self) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(f) = self.conversion.fraction() {
            parts.push(format!("Converting {:.0}%", f * 100.0));
        }
        if let Some(f) = self.downloads.running().and_then(Download::fraction) {
            parts.push(format!("Downloading {:.0}%", f * 100.0));
        }
        if let Some(f) = self.copy.fraction() {
            parts.push(format!("Copying {:.0}%", f * 100.0));
        }
        if self.install.running() {
            parts.push("Installing firmware".into());
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    }

    /// A ZIM to convert or an archive to copy, from the command line or a
    /// file dropped on the window.
    fn open_file(&mut self, path: PathBuf) -> Task<Message> {
        let ext = path
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase());
        if ext.as_deref() == Some("xwa") {
            if self.copy.running() || self.font_work.running() {
                return Task::none();
            }
            let look = self.use_archive(path);
            self.refresh_drives();
            self.go(Screen::Card);
            look
        } else {
            self.update(Message::ZimChosen(Some(path)))
        }
    }

    // -----------------------------------------------------------------------
    // Moving between screens

    /// Opens a screen on top of this one.
    pub fn go(&mut self, screen: Screen) {
        if screen == self.screen {
            return;
        }
        if screen == Screen::Home {
            self.history.clear();
        } else {
            self.history.push((self.screen, self.focus));
        }
        self.show(screen, 0);
        self.focus = self.first_focusable();
    }

    fn show(&mut self, screen: Screen, focus: usize) {
        self.screen = screen;
        self.focus = focus;
        self.scrolled = 0.0;
        if self.prefs.refresh_flash {
            self.flash = Some(Instant::now());
        }
    }

    /// Goes back to the screen before, and does the work it needs, such as
    /// putting the cursor back in its search field.
    /// Scales the device to a size the window took.
    fn resized(&mut self, size: Size) -> Task<Message> {
        let window = self.spec().window();
        let (w, h) = (size.width * self.zoom, size.height * self.zoom);
        if self.resizing.is_none() && self.own_resize_until.is_some_and(|t| Instant::now() < t) {
            // Just after the app sized the window, another size is
            // the system catching up with something earlier: KWin
            // sends the size a drag ended at after the app has fitted
            // the window round the device. The device's size is
            // asked for again, twice at most.
            if self.insisted < 2 {
                self.insisted += 1;
                return self.size_window();
            }
            return Task::none();
        }
        let (across, down) = (w / window.width, h / window.height);
        use window::Direction::{East, North, South, West};
        // The device follows the edge being dragged; anything else
        // scales it to fit.
        let zoom = match self.resizing {
            Some(East | West) => across,
            Some(North | South) => down,
            Some(_) => across.max(down),
            None => across.min(down),
        };
        self.zoom = zoom.clamp(MIN_ZOOM, self.fit_zoom());
        self.settle_at = Some(Instant::now() + SETTLE);
        Task::none()
    }

    fn back(&mut self) -> Task<Message> {
        // Back in an article goes to the one read before it.
        if self.screen == Screen::Article
            && let Some((article, page)) = self.reading_trail.pop()
        {
            self.read_article(article, 0, false);
            if let Some(r) = &mut self.reading {
                r.page = page.min(r.laid.pages.len().saturating_sub(1));
            }
            return Task::none();
        }
        match self.history.pop() {
            Some((screen, focus)) => self.show(screen, focus),
            None if self.screen != Screen::Home => self.show(Screen::Home, 0),
            None => return Task::none(),
        }
        self.entered()
    }

    fn first_focusable(&self) -> usize {
        self.page()
            .rows
            .iter()
            .position(eink::Row::focusable)
            .unwrap_or(0)
    }

    /// Keeps the selection on a row that can take it.
    fn settle(&mut self) {
        let rows = self.page().rows;
        if rows.is_empty() {
            self.focus = 0;
            return;
        }
        self.focus = self.focus.min(rows.len() - 1);
        if !rows[self.focus].focusable() {
            let after = (self.focus..rows.len()).find(|&i| rows[i].focusable());
            let before = (0..self.focus).rev().find(|&i| rows[i].focusable());
            self.focus = after.or(before).unwrap_or(self.focus);
        }
    }

    /// Moves the selection by `step` rows, round the ends.
    fn step_focus(&mut self, step: isize) {
        let rows = self.page().rows;
        let n = rows.len() as isize;
        if n == 0 {
            return;
        }
        let mut i = self.focus as isize;
        for _ in 0..n {
            i = (i + step).rem_euclid(n);
            if rows[i as usize].focusable() {
                self.focus = i as usize;
                return;
            }
        }
    }

    /// Shows the next or previous page of the list.
    fn turn_page(&mut self, step: isize) {
        if self.screen == Screen::Article {
            self.turn_reading(step);
            return;
        }
        if self.screen == Screen::Italic {
            self.turn_italic(step);
            return;
        }
        let page = self.page();
        let pages = eink::paginate(&page.rows, self.list_room(&page));
        if pages.len() < 2 {
            self.step_focus(step);
            return;
        }
        let current = pages
            .iter()
            .position(|p| p.contains(&self.focus))
            .unwrap_or(0) as isize;
        let next = (current + step).rem_euclid(pages.len() as isize) as usize;
        self.focus = pages[next].start;
        self.settle();
    }

    fn turn_italic(&mut self, step: isize) {
        let n = crate::screens::ITALIC_PICTURES.len() as isize;
        self.italic_picture = (self.italic_picture as isize + step).rem_euclid(n) as usize;
    }

    /// The height left for the list rows on the current screen.
    pub fn list_room(&self, page: &crate::screens::Page) -> f32 {
        let spec = self.spec();
        let hints = if spec.hints.is_some() {
            eink::HINTS
        } else {
            0.0
        };
        spec.screen.height - eink::HEADER - page.top - page.bottom - hints
    }

    fn press(&mut self, key: Key) -> Task<Message> {
        if let Some(popup) = self.popup {
            let rows = self.popup_rows(popup);
            let n = rows.len();
            if n == 0 {
                self.popup = None;
                return Task::none();
            }
            match key {
                Key::Back | Key::Power | Key::Home => self.popup = None,
                Key::Left | Key::Up => self.popup_focus = (self.popup_focus + n - 1) % n,
                Key::Right | Key::Down => self.popup_focus = (self.popup_focus + 1) % n,
                Key::Confirm => {
                    if let Some(m) = rows.get(self.popup_focus).and_then(|r| r.on_press.clone()) {
                        return self.update(m);
                    }
                }
            }
            return Task::none();
        }
        match key {
            Key::Power => {
                self.popup = Some(Popup::Power);
                self.popup_focus = 0;
            }
            Key::Home => self.go(Screen::Home),
            Key::Back => return self.back(),
            // An article's pages turn with any of the four keys round
            // Select, which opens its contents.
            Key::Left | Key::Up if self.screen == Screen::Article => self.turn_reading(-1),
            Key::Right | Key::Down if self.screen == Screen::Article => self.turn_reading(1),
            // A table scrolls a screen at a time; Select goes to its other
            // side.
            Key::Left | Key::Up | Key::Right | Key::Down if self.screen == Screen::Table => {
                let (_, h) = self.reading_size();
                let step = if matches!(key, Key::Left | Key::Up) {
                    -0.85
                } else {
                    0.85
                } * h;
                return operation::scroll_by(
                    TABLE_ID,
                    iced::widget::scrollable::AbsoluteOffset { x: 0.0, y: step },
                );
            }
            Key::Confirm if self.screen == Screen::Table => {
                self.table_right = !self.table_right;
                return operation::snap_to(
                    TABLE_ID,
                    iced::widget::scrollable::RelativeOffset {
                        x: if self.table_right { 1.0 } else { 0.0 },
                        y: 0.0,
                    },
                );
            }
            Key::Confirm if self.screen == Screen::Article => {
                if self.reading.is_some() {
                    self.go(Screen::Contents);
                }
            }
            // The italic pictures turn like pages, whichever way.
            Key::Left | Key::Up if self.screen == Screen::Italic => self.turn_italic(-1),
            Key::Right | Key::Down | Key::Confirm if self.screen == Screen::Italic => {
                self.turn_italic(1)
            }
            Key::Confirm => {
                let rows = self.page().rows;
                if let Some(m) = rows.get(self.focus).and_then(|r| r.on_press.clone()) {
                    return self.update(m);
                }
            }
            Key::Left => self.step_focus(-1),
            Key::Right => self.step_focus(1),
            Key::Up => self.turn_page(-1),
            Key::Down => self.turn_page(1),
        }
        Task::none()
    }

    // -----------------------------------------------------------------------
    // The window

    /// Sizes the window round the device at this zoom.
    fn resize(&mut self) -> Task<Message> {
        self.insisted = 0;
        self.size_window()
    }

    fn size_window(&mut self) -> Task<Message> {
        match self.window {
            Some(id) => {
                self.own_resize_until = Some(Instant::now() + OWN_RESIZE);
                window::resize(id, self.spec().window())
            }
            None => Task::none(),
        }
    }

    /// Opens a file dialog, unless one is open already, and passes on what
    /// it gives.
    fn dialog(
        &mut self,
        dialog: impl std::future::Future<Output = Option<PathBuf>> + Send + 'static,
        then: fn(Option<PathBuf>) -> Message,
    ) -> Task<Message> {
        if self.dialog_open {
            return Task::none();
        }
        self.dialog_open = true;
        Task::perform(dialog, move |path| {
            Message::DialogClosed(Box::new(then(path)))
        })
    }

    /// The largest zoom step at which the device fits the monitor.
    /// The zoom at which the device fills as much of the monitor as it may.
    pub fn fit_zoom(&self) -> f32 {
        fit_zoom_for(self.monitor, self.spec().window())
    }

    /// The largest zoom step at which the device fits the monitor.
    pub fn max_zoom(&self) -> f32 {
        step_below(self.fit_zoom())
    }

    /// The zoom to use: the one chosen, or the biggest step up to life size
    /// that fits; never more than fits.
    fn wanted_zoom(&self) -> f32 {
        wanted_zoom_for(self.prefs.zoom, self.monitor, self.spec().window())
    }

    /// Changes the zoom and resizes the window to match.
    fn zoom_to(&mut self, zoom: f32) -> Task<Message> {
        if (zoom - self.zoom).abs() < 1e-3 {
            return Task::none();
        }
        self.zoom = zoom;
        Task::done(Message::ApplySize)
    }

    /// Changes the zoom by choice, and remembers it.
    fn choose_zoom(&mut self, zoom: f32) -> Task<Message> {
        self.prefs.zoom = Some(zoom.clamp(MIN_ZOOM, self.fit_zoom()));
        self.prefs.save();
        let zoom = self.wanted_zoom();
        self.zoom_to(zoom)
    }

    fn show_window(&mut self) -> Task<Message> {
        let Some(id) = self.window else {
            return Task::none();
        };
        if self.shown {
            return Task::none();
        }
        self.shown = true;
        self.shown_at = Some(Instant::now());
        if self.prefs.refresh_flash {
            self.flash = Some(Instant::now());
        }
        Task::batch([
            window::set_mode(id, window::Mode::Windowed),
            window::gain_focus(id),
        ])
        // A message after showing makes sure the first frame is drawn now.
        .chain(Task::done(Message::Clock))
    }

    // -----------------------------------------------------------------------
    // Updating

    pub fn update(&mut self, message: Message) -> Task<Message> {
        let task = self.apply(message);
        self.settle();
        task
    }

    fn apply(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Window(Some(id)) => {
                self.window = Some(id);
                return window::monitor_size(id).map(Message::Monitor);
            }
            Message::Window(None) => {}
            Message::Monitor(size) => {
                let Some(id) = self.window else {
                    return Task::none();
                };
                let Some(size) = size else {
                    // Some systems (Wayland) only say once the window is up.
                    let show = self.show_window();
                    return if self.monitor.is_none() && !self.retried_monitor {
                        self.retried_monitor = true;
                        show.chain(window::monitor_size(id).map(Message::Monitor))
                    } else {
                        show
                    };
                };
                // The size comes in this window's units: undo the zoom.
                let monitor = Size::new(size.width * self.zoom, size.height * self.zoom);
                self.monitor = Some(monitor);
                // Remembered, so the window opens at its size next time.
                let remembered = Some((monitor.width.round(), monitor.height.round()));
                if self.prefs.monitor != remembered {
                    self.prefs.monitor = remembered;
                    self.prefs.save();
                }
                // A size being dragged to is the user's: the window is not
                // fitted to the monitor under them when it comes to be known
                // late (Wayland).
                let dragging = self.resizing.is_some() || self.settle_at.is_some();
                if dragging || (self.wanted_zoom() - self.zoom).abs() < 1e-3 {
                    return self.show_window();
                }
                return window::position(id).map(Message::Placed);
            }
            Message::Placed(position) => {
                // Grow or shrink about the window's middle, so the device
                // stays on screen.
                let Some(id) = self.window else {
                    return Task::none();
                };
                let wanted = self.wanted_zoom();
                let body = self.spec().window();
                let mut tasks = Vec::new();
                if let Some(at) = position {
                    let change = wanted - self.zoom;
                    tasks.push(window::move_to(
                        id,
                        Point::new(
                            at.x - body.width * change / 2.0,
                            (at.y - body.height * change / 2.0).max(0.0),
                        ),
                    ));
                }
                self.zoom = wanted;
                // The window is shown once it has its size.
                tasks.push(Task::done(Message::ApplySize));
                return Task::batch(tasks);
            }
            Message::ApplySize => {
                // A message of its own, so that iced has taken up the new
                // zoom before the size, given in the window's units, is
                // turned into pixels.
                let resize = self.resize();
                return if self.shown {
                    resize
                } else {
                    let show = self.show_window();
                    resize.chain(show)
                };
            }
            Message::Zoom(0) => {
                // Back to fitting the monitor.
                self.prefs.zoom = None;
                self.prefs.save();
                let zoom = self.wanted_zoom();
                return self.zoom_to(zoom);
            }
            Message::Zoom(step) => {
                let i = ZOOMS
                    .iter()
                    .position(|&z| z >= self.zoom - 1e-3)
                    .unwrap_or(ZOOMS.len() - 1) as i32;
                let target = ZOOMS[(i + step).clamp(0, ZOOMS.len() as i32 - 1) as usize];
                return self.choose_zoom(target);
            }
            Message::SetZoom(zoom) => {
                self.popup = None;
                return match zoom {
                    Some(z) => self.choose_zoom(z),
                    None => self.update(Message::Zoom(0)),
                };
            }
            Message::ResizeFrom(direction) => {
                self.resizing = Some(direction);
                if let Some(id) = self.window {
                    return window::drag_resize(id, direction);
                }
            }
            Message::Resized(size) => {
                // A minimised window has no size (Windows says 0 × 0):
                // nothing is being resized.
                if !self.shown || size.width < 1.0 || size.height < 1.0 {
                    return Task::none();
                }
                // In desktop pixels, against the device at this zoom.
                let window = self.spec().window();
                let (w, h) = (size.width * self.zoom, size.height * self.zoom);
                if (w - window.width * self.zoom).abs() <= 2.0
                    && (h - window.height * self.zoom).abs() <= 2.0
                {
                    return Task::none();
                }
                // Minimising from the Windows taskbar can give the small
                // size Windows keeps for minimised windows rather than
                // 0 × 0; scaling to that left the device at the smallest
                // zoom when it came back. A size the user is not dragging
                // to waits until the system says the window is not
                // minimised.
                if self.resizing.is_none()
                    && let Some(id) = self.window
                {
                    return window::is_minimized(id).map(move |minimized| {
                        Message::ResizedUnlessMinimized(size, minimized == Some(true))
                    });
                }
                return self.resized(size);
            }
            Message::ResizedUnlessMinimized(size, minimized) => {
                if !minimized && self.shown {
                    return self.resized(size);
                }
            }
            Message::Settle => {
                if self.settle_at.is_some_and(|t| Instant::now() >= t) {
                    self.settle_at = None;
                    self.resizing = None;
                    self.prefs.zoom = Some(self.zoom);
                    self.prefs.save();
                    if let Some(id) = self.window {
                        return window::is_maximized(id).map(Message::SettleUnlessMaximized);
                    }
                }
            }
            Message::SettleUnlessMaximized(maximized) => {
                // A maximised window keeps its size, the device in its middle.
                if !maximized {
                    return self.resize();
                }
            }
            Message::Drag => {
                if let Some(id) = self.window {
                    return window::drag(id);
                }
            }
            Message::SystemMenu => {
                if let Some(id) = self.window {
                    return window::show_system_menu(id);
                }
            }
            Message::KeyHover(key) => {
                self.hovered_key = key;
                if key.is_none() {
                    self.pressed_key = None;
                }
            }
            Message::KeyDown(key) => self.pressed_key = Some(key),
            Message::KeyUp(key) => {
                if self.pressed_key.take() == Some(key) {
                    return self.press(key);
                }
            }
            Message::Press(key) => {
                self.tapped_key = Some((key, Instant::now()));
                return self.press(key);
            }
            Message::Frame(now) => {
                if self
                    .flash
                    .is_some_and(|f| now.saturating_duration_since(f) >= FLASH_WHITE)
                {
                    self.flash = None;
                }
                if self
                    .tapped_key
                    .is_some_and(|(_, at)| now.saturating_duration_since(at) >= KEY_PRESS)
                {
                    self.tapped_key = None;
                }
            }
            Message::Clock => {
                self.clock = clock();
                // Drawing has worked for a few seconds: keep this way.
                if !self.graphics_confirmed
                    && self
                        .shown_at
                        .is_some_and(|t| t.elapsed() >= Duration::from_secs(4))
                {
                    self.graphics_confirmed = true;
                    graphics::confirm(self.graphics);
                }
            }
            Message::FindMonitor => {
                if self.monitor.is_none() && self.monitor_tries < MONITOR_TRIES {
                    self.monitor_tries += 1;
                    if let Some(id) = self.window {
                        return window::monitor_size(id).map(Message::Monitor);
                    }
                }
            }
            Message::CloseRequested => {
                if self.busy() {
                    self.popup = Some(Popup::TurnOffBusy);
                    self.popup_focus = 0;
                } else {
                    graphics::confirm(self.graphics);
                    return iced::exit();
                }
            }
            Message::TurnOff => {
                self.conversion.cancel();
                self.copy.cancel();
                for d in &mut self.downloads.items {
                    if let Fetch::Running { job, .. } = &mut d.state {
                        job.cancel();
                    }
                }
                graphics::confirm(self.graphics);
                return iced::exit();
            }
            Message::Sleep => {
                self.popup = None;
                if let Some(id) = self.window {
                    return window::minimize(id, true);
                }
            }
            Message::ClosePopup => self.popup = None,
            Message::Opened(path) => return self.open_file(path),
            Message::Open(screen) => {
                if screen == Screen::Italic {
                    self.italic_picture = 0;
                }
                self.go(screen);
                return self.entered();
            }
            Message::Back => return self.back(),
            Message::Focus(i) => self.focus = i,
            Message::PopupFocus(i) => self.popup_focus = i,
            Message::Scroll(delta) => {
                let lines = match delta {
                    mouse::ScrollDelta::Lines { y, .. } => y,
                    mouse::ScrollDelta::Pixels { y, .. } => y / 40.0,
                };
                self.scrolled += lines;
                if self.scrolled.abs() >= 1.0 {
                    let step = if self.scrolled > 0.0 { -1 } else { 1 };
                    self.scrolled = 0.0;
                    self.turn_page(step);
                }
            }

            // Settings.
            Message::Choose(choice) => {
                // What a running conversion is made for cannot change.
                if choice == Choice::Device && self.conversion.running() {
                    return Task::none();
                }
                let popup = Popup::Choose(choice);
                // The list opens on the value in use.
                self.popup_focus = self
                    .popup_rows(popup)
                    .iter()
                    .position(|r| r.value.as_deref() == Some(crate::screens::SELECTED))
                    .unwrap_or(0);
                self.popup = Some(popup);
            }
            Message::SetModel(model) => {
                self.popup = None;
                if !self.conversion.running() && model != self.prefs.model {
                    self.prefs.model = model;
                    self.prefs.save();
                    // A bigger case may no longer fit at this zoom.
                    self.zoom = self.wanted_zoom();
                    return Task::done(Message::ApplySize);
                }
            }
            Message::SetGraphics(g) => {
                self.popup = None;
                self.prefs.graphics = g;
                self.prefs.save();
            }
            Message::SetFinish(finish) => {
                self.popup = None;
                self.prefs.finish = Some(finish);
                self.prefs.save();
            }
            Message::ToggleFlash => {
                self.prefs.refresh_flash = !self.prefs.refresh_flash;
                self.prefs.save();
            }
            Message::ToggleAnyFirmware => {
                self.prefs.any_firmware = !self.prefs.any_firmware;
                self.prefs.save();
                if !self.prefs.any_firmware
                    && matches!(self.firmware_choice, FirmwareChoice::File(_))
                {
                    self.firmware_choice = FirmwareChoice::Latest;
                }
            }
            Message::LoadReleases => return self.load_releases(),
            Message::FirmwareReleases(result) => self.releases = Some(result),
            Message::LookForReaders => {
                if !self.install.running() {
                    self.readers = xwa_flash::device::ports();
                    // What was looked at is of another reader now.
                    if let (Some(Ok((port, _))), [one]) = (&self.dual.reader, &*self.readers)
                        && one.name != *port
                    {
                        self.dual.reader = None;
                    }
                }
            }
            Message::ChooseRelease(i) => {
                self.popup = None;
                self.firmware_choice = FirmwareChoice::Release(i);
            }
            Message::ChooseFirmwareFile => {
                self.popup = None;
                if !self.prefs.any_firmware {
                    return Task::none();
                }
                return self.dialog(
                    async {
                        rfd::AsyncFileDialog::new()
                            .add_filter("Firmware", &["bin"])
                            .pick_file()
                            .await
                            .map(|f| f.path().to_path_buf())
                    },
                    Message::FirmwareFileChosen,
                );
            }
            Message::FirmwareFileChosen(Some(path)) => {
                if self.prefs.any_firmware {
                    self.firmware_choice = FirmwareChoice::File(path);
                }
            }
            Message::FirmwareFileChosen(None) => {}
            Message::AskInstallFirmware => {
                if self.can_install() {
                    self.popup = Some(Popup::InstallFirmware);
                    self.popup_focus = 0;
                }
            }
            Message::InstallFirmware => {
                self.popup = None;
                return self.start_install(None);
            }
            Message::InstallInto(slot) => {
                self.popup = None;
                return self.start_install(Some(slot));
            }
            Message::Repair(model) => {
                self.popup = None;
                return self.start_repair(model);
            }
            Message::Installing(Event::Progress(p)) => self.install.progress(p),
            Message::Installing(Event::Done(result)) => {
                let looking = std::mem::take(&mut self.dual.reading);
                self.install = match result {
                    Ok(Outcome::Said(s)) => Job::Finished(Ok(s)),
                    Ok(Outcome::ChooseSlot(labels)) => {
                        self.slot_labels = labels;
                        self.popup = Some(Popup::ChooseSlot);
                        self.popup_focus = 0;
                        Job::Idle
                    }
                    Ok(Outcome::Repair { chip, found }) => {
                        self.popup = Some(Popup::Repair { chip, found });
                        self.popup_focus = 0;
                        Job::Idle
                    }
                    Ok(Outcome::Looked(port, reader)) => {
                        self.dual.reader = Some(Ok((port, *reader)));
                        Job::Idle
                    }
                    Err(e) if e == "cancelled" => {
                        Job::Finished(Err("Stopped; nothing was written.".into()))
                    }
                    Err(e) if looking => {
                        self.dual.reader = Some(Err(e));
                        Job::Idle
                    }
                    Err(e) => Job::Finished(Err(e)),
                };
                self.readers = xwa_flash::device::ports();
                self.focus = self.first_focusable();
            }
            Message::LookAtReader => {
                if self.readers.len() == 1 && !self.install.running() {
                    return self.look_at_reader();
                }
            }
            Message::ProjectReleases(i, result) => {
                if let Some(r) = self.dual.releases.get_mut(i) {
                    *r = Some(result);
                }
            }
            Message::ChooseForSlot(slot, choice) => {
                self.popup = None;
                self.dual.choice[slot] = choice;
            }
            Message::ChooseSlotFile(slot) => {
                self.popup = None;
                self.dual.file_for = slot;
                return self.dialog(
                    async {
                        rfd::AsyncFileDialog::new()
                            .add_filter("Firmware", &["bin"])
                            .pick_file()
                            .await
                            .map(|f| f.path().to_path_buf())
                    },
                    Message::SlotFileChosen,
                );
            }
            Message::SlotFileChosen(Some(path)) => {
                self.dual.choice[self.dual.file_for.min(1)] = SlotChoice::File(path);
            }
            Message::SlotFileChosen(None) => {}
            Message::AskInstallDual => {
                if self.can_install_dual() {
                    self.popup = Some(Popup::InstallDual);
                    self.popup_focus = 0;
                }
            }
            Message::InstallDual => {
                self.popup = None;
                return self.start_dual_install();
            }
            Message::AskRemoveDual => {
                if self.can_remove_dual() {
                    self.popup = Some(Popup::RemoveDual);
                    self.popup_focus = 0;
                }
            }
            Message::RemoveDual(keep) => {
                self.popup = None;
                return self.start_dual_remove(keep);
            }
            Message::CancelInstall => self.install.cancel(),
            Message::ChooseDownloadDir => {
                let dir = self.download_dir();
                return self.dialog(
                    async move {
                        rfd::AsyncFileDialog::new()
                            .set_directory(dir)
                            .pick_folder()
                            .await
                            .map(|f| f.path().to_path_buf())
                    },
                    Message::DownloadDirChosen,
                );
            }
            Message::DialogClosed(then) => {
                self.dialog_open = false;
                return self.update(*then);
            }
            Message::DownloadDirChosen(Some(dir)) => {
                self.prefs.download_dir = Some(dir);
                self.prefs.save();
            }
            Message::DownloadDirChosen(None) => {}

            // Converting.
            Message::ChooseZim => {
                return self.dialog(
                    async {
                        rfd::AsyncFileDialog::new()
                            .add_filter("Kiwix ZIM file", &["zim"])
                            .pick_file()
                            .await
                            .map(|f| f.path().to_path_buf())
                    },
                    Message::ZimChosen,
                );
            }
            Message::ZimChosen(Some(path)) if !self.conversion.running() => {
                self.popup = None;
                self.go(Screen::Convert);
                return self.use_zim(path);
            }
            Message::ZimChosen(_) => {}
            Message::ChooseWiki => {
                return self.dialog(
                    async {
                        rfd::AsyncFileDialog::new()
                            .add_filter("Wiki archive", &["xwa"])
                            .pick_file()
                            .await
                            .map(|f| f.path().to_path_buf())
                    },
                    Message::WikiChosen,
                );
            }
            Message::WikiChosen(Some(path)) => {
                self.popup = None;
                self.open_wiki(&path);
                if self.screen != Screen::Read {
                    self.go(Screen::Read);
                }
                return self.entered();
            }
            Message::WikiChosen(None) => {}
            Message::WikiSearch(s) => {
                self.wiki_hits = self
                    .wiki
                    .as_ref()
                    .map(|w| w.search(&s, 40))
                    .unwrap_or_default();
                self.wiki_search = s;
                self.focus = 0;
            }
            Message::WikiOpen(article, section) => self.read_article(article, section, true),
            Message::WikiLink(link) => {
                if let Some(wiki) = &self.wiki {
                    let section = wiki.resolve(link.article, link.place);
                    self.read_article(link.article, section, true);
                }
            }
            Message::WikiTarget(crate::read::layout::Target::Link(link)) => {
                return self.update(Message::WikiLink(link));
            }
            Message::WikiTarget(crate::read::layout::Target::Table(i)) => {
                self.open_table(i);
                return operation::snap_to(
                    TABLE_ID,
                    iced::widget::scrollable::RelativeOffset::START,
                );
            }
            Message::WikiRandom => {
                let seed = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(1, |d| d.as_nanos() as u64);
                if let Some(id) = self.wiki.as_ref().and_then(|w| w.random(seed)) {
                    self.read_article(id, 0, true);
                }
            }
            Message::WikiSidebar(i) => {
                if self.reading.as_ref().is_some_and(|r| i < r.sidebars.len()) {
                    self.reading_sidebar = i;
                    self.go(Screen::Sidebar);
                }
            }
            Message::WikiSidebarLink(link) => {
                // Back from the link returns to the page the sidebar was
                // opened from, as from a link on that page.
                while self.screen != Screen::Article {
                    match self.history.pop() {
                        Some((screen, focus)) => self.show(screen, focus),
                        None => break,
                    }
                }
                return self.update(Message::WikiLink(link));
            }
            Message::WikiSection(i) => {
                if let Some(r) = &mut self.reading {
                    r.page = match i {
                        0 => 0,
                        i => r.laid.section_pages.get(i - 1).copied().unwrap_or(0),
                    };
                }
                // Back to the article, as it was left.
                return self.back();
            }
            Message::ZimRead(path, info) => {
                if self.zim.as_ref() == Some(&path) {
                    self.zim_info = Some(info);
                }
            }
            Message::ToggleImages => {
                if !self.conversion.running() && self.zim_has_pictures() {
                    self.images = !self.images;
                }
            }
            Message::ToggleSharper => {
                if !self.conversion.running() && self.pictures() {
                    self.sharper = !self.sharper;
                }
            }
            Message::ToggleItalic => {
                if !self.conversion.running() {
                    self.real_italic = !self.real_italic;
                }
            }
            Message::ToggleRare => {
                if !self.conversion.running() {
                    self.rare_characters = !self.rare_characters;
                }
            }
            Message::ItalicPicture(step) => self.turn_italic(step),
            Message::Convert => return self.convert(true),
            Message::ConvertReplacing => {
                self.popup = None;
                return self.convert(false);
            }
            Message::ConvertAnyway => {
                self.popup = None;
                return match self.output_path() {
                    Some(out) => self.start_conversion(out),
                    None => Task::none(),
                };
            }
            Message::ZimShares(path, shares) => {
                if self.zim.as_ref() == Some(&path) {
                    self.zim_shares = shares;
                }
            }
            Message::ChooseSaveDir => {
                let dir = self.save_dir();
                return self.dialog(
                    async move {
                        let mut dialog = rfd::AsyncFileDialog::new();
                        if let Some(dir) = dir {
                            dialog = dialog.set_directory(dir);
                        }
                        dialog.pick_folder().await.map(|f| f.path().to_path_buf())
                    },
                    Message::SaveDirChosen,
                );
            }
            Message::SaveDirChosen(Some(dir)) => {
                self.prefs.save_dir = Some(dir);
                self.prefs.save();
                self.refresh_save_free();
            }
            Message::SaveDirChosen(None) => {}
            Message::ChooseSaveDirFromPopup => {
                self.popup = None;
                return self.update(Message::ChooseSaveDir);
            }
            Message::Conversion(Event::Progress(p)) => self.conversion.progress(p),
            Message::Conversion(Event::Done(result)) => {
                let mut look = Task::none();
                if result.is_ok() {
                    if let Some(out) = self.output.take()
                        && !self.copy.running()
                        && !self.font_work.running()
                    {
                        look = self.use_archive(out);
                    }
                    self.refresh_drives();
                }
                self.conversion = Job::Finished(match result {
                    Err(e) if e == "cancelled" => Err(STOPPED.into()),
                    other => other,
                });
                self.focus = self.first_focusable();
                return look;
            }
            Message::ConvertAgain => {
                if !self.conversion.running() {
                    self.conversion = Job::Idle;
                    self.focus = self.first_focusable();
                }
            }
            Message::AskStopConversion => {
                if self.conversion.running() && !self.conversion.stopping() {
                    self.popup = Some(Popup::StopConversion);
                    self.popup_focus = 0;
                }
            }
            Message::CancelConversion => {
                self.popup = None;
                self.conversion.cancel();
            }

            // Copying.
            Message::ChooseArchive => {
                return self.dialog(
                    async {
                        rfd::AsyncFileDialog::new()
                            .add_filter("XWA archive", &["xwa"])
                            .pick_file()
                            .await
                            .map(|f| f.path().to_path_buf())
                    },
                    Message::ArchiveChosen,
                );
            }
            Message::ArchiveChosen(Some(path))
                if !self.copy.running() && !self.font_work.running() =>
            {
                return self.use_archive(path);
            }
            Message::ArchiveChosen(_) => {}
            Message::LookForCards => self.refresh_drives(),
            Message::DriveChosen(drive) => self.drive = Some(drive),
            Message::CopyToCard => return self.start_copy(),
            Message::Copying(Event::Progress(p)) => self.copy.progress(p),
            Message::Copying(Event::Done(result)) => {
                self.copy = Job::Finished(match result {
                    Ok(path) => Ok(format!(
                        "Copied to {}. Eject the card, then put it back in your e-reader.",
                        path.display()
                    )),
                    Err(e) if e == "cancelled" => Err("Copy stopped.".into()),
                    Err(e) => Err(e),
                });
                self.focus = self.first_focusable();
            }
            Message::CancelCopy => self.copy.cancel(),
            Message::DownloadFonts => {
                if self.font_download.running() {
                    self.font_download.cancel();
                } else {
                    return self.start_font_download();
                }
            }
            Message::FontDownload(Event::Progress(p)) => self.font_download.progress(p),
            Message::FontDownload(Event::Done(result)) => {
                self.fonts_kept = FontsKept::count();
                self.font_download = match result {
                    Ok(_) => Job::Idle,
                    Err(e) if e == "cancelled" => Job::Idle,
                    Err(e) => Job::Finished(Err(e)),
                };
            }
            Message::ArchiveFontRead(path, state) => {
                if self.archive.as_ref() == Some(&path) && !self.font_work.running() {
                    self.archive_font = state;
                }
            }
            Message::CheckFont => return self.start_font_work(FontJob::Check),
            Message::CompleteFont => return self.start_font_work(FontJob::Complete),
            Message::AddRareCharacters => return self.start_font_work(FontJob::AddRare),
            Message::FontWork(Event::Progress(p)) => self.font_work.progress(p),
            Message::FontWork(Event::Done(result)) => {
                self.font_work = Job::Finished(match result {
                    Ok((state, said)) => {
                        self.archive_font = state;
                        Ok(said)
                    }
                    Err(e) if e == "cancelled" => Err("Stopped.".into()),
                    Err(e) => Err(format!(
                        "The fallback font could not be checked or completed: {e}"
                    )),
                });
                self.focus = self.first_focusable();
            }
            Message::CancelFontWork => self.font_work.cancel(),

            // The library.
            Message::LoadLibrary => return self.load_library(),
            Message::LanguagesLoaded(Ok(languages)) => {
                let wanted = self.prefs.language.clone().unwrap_or_else(|| "eng".into());
                self.language = languages
                    .iter()
                    .find(|l| l.code == wanted)
                    .or_else(|| languages.iter().find(|l| l.code == "eng"))
                    .or(languages.first())
                    .cloned();
                self.languages = languages;
                return self.load_books();
            }
            Message::LanguagesLoaded(Err(e)) => {
                self.library_status = Some(format!("Could not reach the Kiwix library: {e}"));
                self.library_failed = true;
            }
            Message::LanguageChosen(language) => {
                self.prefs.language = Some(language.code.clone());
                self.prefs.save();
                self.language = Some(language);
                self.language_search.clear();
                let back = self.back();
                return Task::batch([back, self.load_books()]);
            }
            Message::BooksLoaded(Ok(books)) => {
                self.library_status = books.is_empty().then(|| {
                    format!(
                        "The library has no {} in this language.",
                        self.prefs.wiki.name()
                    )
                });
                self.books = books;
                self.library_failed = false;
            }
            Message::SetWiki(wiki) => {
                self.popup = None;
                if wiki != self.prefs.wiki {
                    self.prefs.wiki = wiki;
                    self.prefs.save();
                    self.lookup = Lookup::Idle;
                    self.search.clear();
                    if wiki == Wiki::Fan {
                        return Task::none();
                    }
                    if self.languages.is_empty() {
                        return self.load_library();
                    }
                    return self.load_books();
                }
            }
            Message::SetView(view) => {
                self.popup = None;
                self.prefs.view = view;
                self.prefs.save();
            }
            Message::ShowPage(i) => {
                let page = self.page();
                let pages = eink::paginate(&page.rows, self.list_room(&page));
                if let Some(p) = pages.get(i) {
                    self.focus = p.start;
                }
            }
            Message::BooksLoaded(Err(e)) => {
                self.library_status = Some(format!("Could not load the list: {e}"));
                self.library_failed = true;
            }
            Message::Search(s) => {
                self.search = s;
                // The first match is where Enter goes.
                self.focus = if self.prefs.wiki == Wiki::Fan {
                    1
                } else {
                    crate::screens::LIBRARY_ROWS
                };
                if !matches!(self.lookup, Lookup::Looking(_)) {
                    self.lookup = Lookup::Idle;
                }
            }
            Message::LanguageSearch(s) => {
                self.language_search = s;
                self.focus = 0;
            }
            Message::Submit => return self.press(Key::Confirm),
            Message::OpenBook(book) => {
                self.book = Some(book);
                self.site = None;
                self.go(Screen::Book);
            }
            Message::FindWiki(address) => {
                if matches!(self.lookup, Lookup::Looking(_)) {
                    return Task::none();
                }
                self.lookup = Lookup::Looking(address.clone());
                let asked = address.clone();
                return Task::perform(
                    background(move || xwa_wiki::Site::find(&address).map_err(|e| e.to_string())),
                    move |found| Message::WikiFound(asked.clone(), found.map(Box::new)),
                );
            }
            Message::WikiFound(address, found) => {
                // Someone who has gone elsewhere since is left there.
                let waiting = self.lookup == Lookup::Looking(address)
                    && self.screen == Screen::Library
                    && self.prefs.wiki == Wiki::Fan;
                self.lookup = match found {
                    Err(e) if waiting => Lookup::Failed(e),
                    Ok(site) if waiting => {
                        self.book = Some(library::site_book(&site, true));
                        self.site = Some(*site);
                        self.go(Screen::Book);
                        Lookup::Idle
                    }
                    _ => Lookup::Idle,
                };
            }
            Message::ToggleWikiPictures => {
                if let (Some(b), Some(site)) = (&self.book, &self.site) {
                    self.book = Some(library::site_book(site, !b.has_pictures()));
                }
            }
            Message::Download => {
                if let Some(book) = self.book.clone() {
                    self.downloads.add(book, self.site.clone());
                }
                let start = self.next_download();
                // The rows change: start again at the top, not on whatever
                // took the place of the Download button (such as Remove).
                self.focus = self.first_focusable();
                return start;
            }
            Message::Downloading(run, Event::Progress(p)) => {
                if let Some(Download {
                    state: Fetch::Running { job, .. },
                    ..
                }) = self.downloads.by_run(run)
                {
                    job.progress(p);
                }
            }
            Message::PicturesMissing(run, n, server) => {
                if let Some(d) = self.downloads.by_run(run) {
                    d.missing = Some((n, server));
                }
            }
            Message::Downloading(run, Event::Done(result)) => {
                self.downloads.stopped(run);
                let Some(d) = self.downloads.by_run(run) else {
                    return self.next_download();
                };
                let watching = self.screen == Screen::Downloads
                    || (self.screen == Screen::Book
                        && self.book.as_ref().is_some_and(|b| b.id == d.book.id));
                let whole = d.missing.is_none();
                let mut finished = None;
                d.state = match result {
                    Ok(path) => {
                        finished = Some(path.clone());
                        Fetch::Done(path)
                    }
                    Err(e) if e == "cancelled" => Fetch::Paused {
                        fraction: d.fraction().unwrap_or(0.0),
                    },
                    Err(e) => Fetch::Failed(e),
                };
                let next = self.next_download();
                let Some(path) = finished else {
                    return next;
                };
                if self.conversion.running() {
                    return next;
                }
                if watching && whole {
                    // Someone watching it finish goes on to converting it.
                    let convert = self.update(Message::ZimChosen(Some(path)));
                    return Task::batch([next, convert]);
                }
                if self.zim.is_none() {
                    // Otherwise it waits on the Convert screen, if that has
                    // nothing else to convert.
                    return Task::batch([next, self.use_zim(path)]);
                }
                return next;
            }
            Message::PauseDownload(id) => {
                self.popup = None;
                if let Some(Download {
                    state: Fetch::Running { job, .. },
                    ..
                }) = self.downloads.items.iter_mut().find(|d| d.id() == id)
                {
                    job.cancel();
                }
            }
            Message::ResumeDownload(id) => {
                self.popup = None;
                if let Some(d) = self.downloads.get(&id) {
                    self.downloads.add(d.book.clone(), None);
                }
                return self.next_download();
            }
            Message::RemoveDownload(id) => {
                self.popup = None;
                self.downloads.remove(&id);
                return self.next_download();
            }
            Message::DownloadMenu(i) => {
                if i < self.downloads.items.len() {
                    self.popup = Some(Popup::Download(i));
                    self.popup_focus = 0;
                }
            }
        }
        Task::none()
    }

    /// Work a screen needs when it is opened.
    fn entered(&mut self) -> Task<Message> {
        match self.screen {
            Screen::Library
                if self.prefs.wiki != Wiki::Fan
                    && self.languages.is_empty()
                    && !self.library_failed =>
            {
                Task::batch([self.load_library(), operation::focus(SEARCH_ID)])
            }
            Screen::Library | Screen::Languages => operation::focus(SEARCH_ID),
            Screen::Read if self.wiki.is_some() => operation::focus(SEARCH_ID),
            Screen::Card => {
                self.refresh_drives();
                Task::none()
            }
            Screen::Convert => {
                self.refresh_save_free();
                Task::none()
            }
            Screen::Firmware => {
                self.readers = xwa_flash::device::ports();
                if matches!(self.releases, None | Some(Err(_))) {
                    return self.load_releases();
                }
                Task::none()
            }
            Screen::DualBoot => {
                self.readers = xwa_flash::device::ports();
                self.load_project_releases()
            }
            Screen::Settings => {
                if !self.font_download.running() {
                    self.fonts_kept = FontsKept::count();
                }
                Task::none()
            }
            _ => Task::none(),
        }
    }

    /// The folder the archive is saved in: the one chosen last, while it
    /// is there, else the ZIM's.
    pub(crate) fn save_dir(&self) -> Option<PathBuf> {
        self.prefs
            .save_dir
            .clone()
            .filter(|d| d.is_dir())
            .or_else(|| self.zim.as_deref()?.parent().map(Path::to_path_buf))
    }

    /// Where the archive is written: the save folder, under the ZIM's name.
    pub(crate) fn output_path(&self) -> Option<PathBuf> {
        let name = self.zim.as_deref()?.with_extension("xwa");
        Some(self.save_dir()?.join(name.file_name()?))
    }

    /// The largest the archive is likely to be, once the ZIM is sampled.
    pub(crate) fn archive_estimate(&self) -> Option<u64> {
        self.zim_shares.map(|s| {
            xwa_convert::archive_size_estimate(&s, self.pictures(), self.prefs.model.converter())
        })
    }

    /// Room for the archive where it goes: free space, and what an archive
    /// of the same name there, which it replaces, frees.
    fn room_for_archive(&self) -> Option<u64> {
        let (dir, free) = self.save_free.as_ref()?;
        if Some(dir) != self.save_dir().as_ref() {
            return None;
        }
        let replaced = self
            .output_path()
            .and_then(|o| std::fs::metadata(o).ok())
            .map_or(0, |m| m.len());
        Some(free + replaced)
    }

    /// Whether the archive likely fits where it goes; `None` until both
    /// are known.
    pub(crate) fn archive_fits(&self) -> Option<bool> {
        Some(self.archive_estimate()? <= self.room_for_archive()?)
    }

    pub(crate) fn refresh_save_free(&mut self) {
        self.save_free = self.save_dir().and_then(|dir| {
            let free = xwa_fetch::drives::free_space(&dir)?;
            Some((dir, free))
        });
    }

    /// Starts converting, asking first when that would replace an archive
    /// (with `ask_replace`) or the drive may be too full.
    fn convert(&mut self, ask_replace: bool) -> Task<Message> {
        let Some(out) = self.output_path() else {
            return Task::none();
        };
        if ask_replace && out.exists() {
            self.popup = Some(Popup::ReplaceArchive);
            self.popup_focus = 0;
            return Task::none();
        }
        self.refresh_save_free();
        if self.archive_fits() == Some(false) {
            self.popup = Some(Popup::LowSpace {
                needs: self.archive_estimate().unwrap_or(0),
                has: self.room_for_archive().unwrap_or(0),
            });
            self.popup_focus = 0;
            return Task::none();
        }
        self.start_conversion(out)
    }

    fn load_releases(&mut self) -> Task<Message> {
        self.releases = None;
        Task::perform(
            background(|| {
                xwa_flash::release::releases(xwa_flash::release::FIRMWARE_REPO)
                    .map_err(|e| e.to_string())
            }),
            Message::FirmwareReleases,
        )
    }

    /// The release the Firmware screen would install, if any.
    pub(crate) fn chosen_release(&self) -> Option<&Release> {
        let releases = self.releases.as_ref()?.as_ref().ok()?;
        match &self.firmware_choice {
            FirmwareChoice::Latest => releases
                .iter()
                .find(|r| !r.prerelease)
                .or_else(|| releases.first()),
            FirmwareChoice::Release(i) => releases.get(*i),
            FirmwareChoice::File(_) => None,
        }
    }

    /// Whether there is a reader, and firmware to put on it.
    pub(crate) fn can_install(&self) -> bool {
        let source = match &self.firmware_choice {
            FirmwareChoice::File(_) => self.prefs.any_firmware,
            _ => self.chosen_release().is_some(),
        };
        source && self.readers.len() == 1 && !self.install.running()
    }

    /// What will be installed, in a few words.
    pub(crate) fn firmware_name(&self) -> String {
        match (&self.firmware_choice, self.chosen_release()) {
            (FirmwareChoice::File(path), _) => crate::screens::file_name(path),
            (_, Some(r)) => format!("Firmware {}", r.tag),
            (_, None) => "the firmware".into(),
        }
    }

    /// The reader to install on and the firmware chosen for it, if both
    /// are there (a file that can't be read says so).
    fn install_source(&mut self) -> Option<(xwa_flash::device::Port, xwa_flash::device::Source)> {
        use xwa_flash::device::Source;
        use xwa_flash::release::PROJECTS;
        if !self.can_install() {
            return None;
        }
        let port = self.readers[0].clone();
        let source = match &self.firmware_choice {
            FirmwareChoice::File(path) => match std::fs::read(path) {
                Ok(data) => Source::File(data),
                Err(e) => {
                    self.install =
                        Job::Finished(Err(format!("{}: {e}", crate::screens::file_name(path))));
                    return None;
                }
            },
            _ => Source::Release(&PROJECTS[0], self.chosen_release()?.clone()),
        };
        Some((port, source))
    }

    /// The firmware installed, in words.
    fn installed_name(tag: &Option<String>, app: &Option<xwa_flash::image::AppDesc>) -> String {
        match (tag, app) {
            (Some(t), _) => format!("Firmware {t}"),
            (None, Some(app)) => app.label(),
            (None, None) => "the firmware".into(),
        }
    }

    fn start_install(&mut self, slot: Option<usize>) -> Task<Message> {
        use xwa_flash::device;
        let Some((port, source)) = self.install_source() else {
            return Task::none();
        };
        let tag = self.chosen_release().map(|r| r.tag.clone());
        self.firmware_job(false, move |progress| {
            let done = match device::install(&port, &source, slot, progress) {
                Err(xwa_flash::Error::ChooseSlot(labels)) => {
                    return Ok(Outcome::ChooseSlot(labels));
                }
                Err(xwa_flash::Error::Layout { chip, found, .. }) => {
                    return Ok(Outcome::Repair { chip, found });
                }
                other => other?,
            };
            let what = Self::installed_name(&tag, &done.firmware);
            let mut said = format!("{what} is installed on the {}.", done.model.name());
            if done.dual {
                said = format!(
                    "{what} is installed as the {} firmware of the {}, and starts from now on. \
                     Hold {} as the reader starts to switch to the other.",
                    if done.slot == 0 { "first" } else { "second" },
                    done.model.name(),
                    xwa_flash::dualboot::button(done.model)
                );
            }
            if done.restarts {
                said += " It is restarting.";
            } else {
                said += UNPLUG;
            }
            Ok(Outcome::Said(said))
        })
    }

    /// Repairs the reader as `model` and installs the firmware chosen
    /// ([`xwa_flash::device::repair`]).
    fn start_repair(&mut self, model: xwa_flash::Model) -> Task<Message> {
        let Some((port, source)) = self.install_source() else {
            return Task::none();
        };
        let tag = self.chosen_release().map(|r| r.tag.clone());
        self.firmware_job(false, move |progress| {
            let done = xwa_flash::device::repair(&port, Some(model), &source, progress)?;
            let mut said = format!(
                "The {} is repaired: its memory is laid out as it came, and {} is installed. \
                 The start of its memory as it was is kept in {}.",
                done.model.name(),
                Self::installed_name(&tag, &done.firmware),
                done.kept.display()
            );
            if done.restarts {
                said += " It is restarting.";
            } else {
                said += UNPLUG;
            }
            Ok(Outcome::Said(said))
        })
    }

    /// Runs `work` on a worker thread with the reader, showing its stages
    /// (`dual` names the slots as the first and second firmware).
    fn firmware_job(
        &mut self,
        dual: bool,
        work: impl FnOnce(
            &mut dyn FnMut(xwa_flash::device::Stage) -> bool,
        ) -> Result<Outcome, xwa_flash::Error>
        + Send
        + 'static,
    ) -> Task<Message> {
        use xwa_flash::device::{Part, Stage};
        let (job, cancel) = Job::start();
        self.install = job;
        self.focus = 0;
        let (tx, rx) = iced::futures::channel::mpsc::unbounded();
        std::thread::spawn(move || {
            let mut throttle = Throttle::default();
            let part = |p: Part| match (p, dual) {
                (Part::Bootloader, _) => "the bootloader",
                (Part::Firmware(_), false) => "the firmware",
                (Part::Firmware(0), true) => "the first firmware",
                (Part::Firmware(_), true) => "the second firmware",
            };
            let result = work(&mut |stage| {
                let (label, fraction, step) = match stage {
                    Stage::Connecting => ("Connecting to the reader".to_string(), 0.0, 0),
                    Stage::Downloading(p, done, total) => (
                        format!(
                            "Downloading {}: {} of {}",
                            part(p),
                            xwa_fetch::size_text(done),
                            xwa_fetch::size_text(total)
                        ),
                        if total > 0 {
                            done as f32 / total as f32
                        } else {
                            0.0
                        },
                        1,
                    ),
                    Stage::Writing(p, f) => (format!("Writing {}", part(p)), f, 2),
                    Stage::Verifying(p) => (format!("Checking {}", part(p)), 1.0, 3),
                    Stage::Restarting => ("Restarting the reader".to_string(), 1.0, 4),
                };
                let steady = matches!(stage, Stage::Writing(..) | Stage::Downloading(..));
                if !steady || throttle.due(step) {
                    let _ = tx.unbounded_send(Event::Progress(Progress {
                        label,
                        fraction,
                        step,
                        rate: None,
                        left: None,
                    }));
                }
                !(stage.can_stop() && cancel.load(Ordering::Relaxed))
            });
            let _ = tx.unbounded_send(Event::Done(result.map_err(|e| e.to_string())));
        });
        Task::run(rx, Message::Installing)
    }

    /// Asks each firmware project for its releases, unless they are here.
    fn load_project_releases(&mut self) -> Task<Message> {
        use xwa_flash::release::PROJECTS;
        self.dual.releases.resize(PROJECTS.len(), None);
        let tasks: Vec<_> = PROJECTS
            .iter()
            .enumerate()
            .filter(|(i, _)| matches!(self.dual.releases[*i], None | Some(Err(_))))
            .map(|(i, project)| {
                Task::perform(
                    background(move || project.releases().map_err(|e| e.to_string())),
                    move |r| Message::ProjectReleases(i, r),
                )
            })
            .collect();
        Task::batch(tasks)
    }

    /// Connects to the reader to see what is on it; it restarts.
    fn look_at_reader(&mut self) -> Task<Message> {
        let port = self.readers[0].clone();
        self.dual.reading = true;
        self.dual.reader = None;
        self.firmware_job(true, move |progress| {
            if !progress(xwa_flash::device::Stage::Connecting) {
                return Err(xwa_flash::Error::Cancelled);
            }
            let reader = xwa_flash::device::inspect(&port)?;
            Ok(Outcome::Looked(port.name.clone(), Box::new(reader)))
        })
    }

    /// The reader the Dual boot screen is for: the one looked at, else the
    /// device chosen in Settings.
    pub(crate) fn dual_model(&self) -> xwa_flash::Model {
        match (self.dual.looked(), self.prefs.model) {
            (Some(r), _) => r.model,
            (None, Model::X4Pro) => xwa_flash::Model::X4Pro,
            (None, Model::X4) => xwa_flash::Model::X4,
            (None, Model::X3) => xwa_flash::Model::X3,
        }
    }

    /// The release of project `i` the Dual boot screen would install.
    pub(crate) fn dual_release(&self, i: usize) -> Option<&Release> {
        self.dual.release(i, self.dual_model())
    }

    /// The button that starts the second firmware, in words.
    pub(crate) fn dual_button(&self) -> &'static str {
        xwa_flash::dualboot::button(self.dual_model())
    }

    /// What will go into a slot, in a few words.
    pub(crate) fn slot_name(&self, slot: usize) -> String {
        match &self.dual.choice[slot] {
            SlotChoice::Keep => match self.dual.looked() {
                Some(r) => format!("{} (kept)", r.slots[slot].label()),
                None => "What is there now".into(),
            },
            SlotChoice::Project(i) => {
                let name = xwa_flash::release::PROJECTS[*i].name;
                match self.dual_release(*i) {
                    Some(r) => format!("{name} {}", r.tag),
                    None => name.to_string(),
                }
            }
            SlotChoice::File(path) => crate::screens::file_name(path),
        }
    }

    /// Whether dual boot can be turned on: one reader, and firmware (or
    /// what is there) for each slot.
    pub(crate) fn can_install_dual(&self) -> bool {
        let ready = |slot: usize| match &self.dual.choice[slot] {
            SlotChoice::Keep => self.dual.looked().is_none_or(|r| r.slots[slot].firmware),
            SlotChoice::Project(i) => self.dual_release(*i).is_some(),
            SlotChoice::File(_) => true,
        };
        let model_ok = self
            .dual
            .looked()
            .is_none_or(xwa_flash::device::Reader::can_dual_boot);
        ready(0) && ready(1) && model_ok && self.readers.len() == 1 && !self.install.running()
    }

    /// Whether dual boot can be taken off: the reader looked at has it.
    pub(crate) fn can_remove_dual(&self) -> bool {
        self.dual.looked().is_some_and(|r| r.bootloader.is_dual())
            && self.readers.len() == 1
            && !self.install.running()
    }

    fn start_dual_install(&mut self) -> Task<Message> {
        use xwa_flash::device::{self, Source};
        use xwa_flash::release::PROJECTS;
        if !self.can_install_dual() {
            return Task::none();
        }
        let port = self.readers[0].clone();
        let mut sources: [Option<Source>; 2] = [None, None];
        for slot in 0..2 {
            sources[slot] = match &self.dual.choice[slot] {
                SlotChoice::Keep => None,
                SlotChoice::Project(i) => match self.dual_release(*i) {
                    Some(r) => Some(Source::Release(&PROJECTS[*i], r.clone())),
                    None => return Task::none(),
                },
                SlotChoice::File(path) => match std::fs::read(path) {
                    Ok(data) => Some(Source::File(data)),
                    Err(e) => {
                        self.install =
                            Job::Finished(Err(format!("{}: {e}", crate::screens::file_name(path))));
                        return Task::none();
                    }
                },
            };
        }
        self.dual.reader = None;
        self.firmware_job(true, move |progress| {
            let done = device::install_dual(&port, &sources, progress)?;
            // The confirmation said where the reader's own bootloader is kept.
            let mut said = format!(
                "Dual boot is on, starting {}. Hold {} as the reader starts to switch to {}, \
                 and again to switch back. Update them here, not over Wi-Fi: a firmware \
                 updating itself writes over the other.",
                done.slots[0].label(),
                xwa_flash::dualboot::button(done.model),
                done.slots[1].label()
            );
            if !done.restarts {
                said += UNPLUG;
            }
            Ok(Outcome::Said(said))
        })
    }

    fn start_dual_remove(&mut self, keep: usize) -> Task<Message> {
        use xwa_flash::device::{self, Restored};
        if !self.can_remove_dual() {
            return Task::none();
        }
        let port = self.readers[0].clone();
        self.dual.reader = None;
        self.firmware_job(true, move |progress| {
            let done = device::remove_dual(&port, keep, None, progress)?;
            let mut said = format!("Dual boot is off. The reader starts {}", done.kept.label());
            said += match done.bootloader {
                Restored::Own(_) => ", with its own bootloader back on.",
                Restored::File => ".",
                Restored::Plain => {
                    ", with a standard bootloader (its own was not kept on \
                                    this computer)."
                }
            };
            if !done.restarts {
                said += UNPLUG;
            }
            Ok(Outcome::Said(said))
        })
    }

    fn refresh_drives(&mut self) {
        self.drives = xwa_fetch::drives::removable();
        if self.drive.as_ref().is_none_or(|d| !self.drives.contains(d)) {
            self.drive = self.drives.first().cloned();
        }
    }

    fn load_library(&mut self) -> Task<Message> {
        self.library_status = Some("Loading the library…".into());
        self.library_failed = false;
        Task::perform(
            background(|| {
                xwa_fetch::Client::new()
                    .languages()
                    .map_err(|e| e.to_string())
            }),
            Message::LanguagesLoaded,
        )
    }

    fn load_books(&mut self) -> Task<Message> {
        let lang = self.language.as_ref().map(|l| l.code.clone());
        let category = self.prefs.wiki.category();
        self.books.clear();
        self.library_status = Some("Loading the list…".into());
        Task::perform(
            background(move || {
                let filter = xwa_fetch::Filter {
                    lang: lang.as_deref(),
                    category: Some(category),
                    name: None,
                };
                xwa_fetch::Client::new()
                    .books(&filter)
                    .map_err(|e| e.to_string())
            }),
            Message::BooksLoaded,
        )
    }

    fn start_conversion(&mut self, out: PathBuf) -> Task<Message> {
        let Some(zim) = self.zim.clone() else {
            return Task::none();
        };
        if out == zim {
            self.conversion = Job::Finished(Err(
                "Choose a different name: that would replace the ZIM file.".into(),
            ));
            return Task::none();
        }
        let (job, cancel) = Job::start();
        self.conversion = job;
        self.output = Some(out.clone());
        self.focus = 0;
        let device = self.prefs.model.converter();
        let images = self.pictures();
        let diagrams = (images && self.sharper)
            .then(Diagrams::default_cache)
            .flatten()
            .map(|cache| Arc::new(Diagrams::new(cache)));
        let sharper = diagrams.is_some();
        // The fallback font, for letters and symbols the e-reader's fonts lack.
        let fonts = Fonts::default_cache().map(|cache| Arc::new(Fonts::new(cache)));
        let real_italic = self.real_italic;
        let rare_characters = self.rare_characters;
        self.converting_sharper = sharper;
        self.converting_images = images;
        let (tx, rx) = iced::futures::channel::mpsc::unbounded();
        std::thread::spawn(move || {
            let opts = xwa_convert::Options {
                images,
                diagrams,
                fonts,
                real_italic,
                rare_characters,
                ..xwa_convert::Options::new(device)
            };
            let mut throttle = Throttle::default();
            let result = xwa_convert::convert(&zim, &out, &opts, &mut |p| {
                if throttle.due(p.stage as usize) {
                    let _ =
                        tx.unbounded_send(Event::Progress(conversion_progress(p, images, sharper)));
                }
                !cancel.load(Ordering::Relaxed)
            });
            let _ = tx.unbounded_send(Event::Done(
                result
                    .map(|r| summary(&r, &out, device))
                    .map_err(|e| e.to_string()),
            ));
        });
        Task::run(rx, Message::Conversion)
    }

    /// Downloads every Noto font file not kept yet, one at a time.
    fn start_font_download(&mut self) -> Task<Message> {
        let Some(cache) = Fonts::default_cache() else {
            return Task::none();
        };
        let (job, cancel) = Job::start();
        self.font_download = job;
        let (tx, rx) = iced::futures::channel::mpsc::unbounded();
        std::thread::spawn(move || {
            let mut throttle = Throttle::default();
            let result = xwa_convert::download_all_fonts(&Fonts::new(cache), &mut |done, total| {
                if throttle.due(0) {
                    let _ =
                        tx.unbounded_send(Event::Progress(Progress::bytes(done, total, None, 0)));
                }
                !cancel.load(Ordering::Relaxed)
            });
            let result = result.map(|n| n.to_string()).map_err(|e| e.to_string());
            let _ = tx.unbounded_send(Event::Done(result));
        });
        Task::run(rx, Message::FontDownload)
    }

    /// Makes `path` the archive to copy, and looks at its fallback font.
    fn use_archive(&mut self, path: PathBuf) -> Task<Message> {
        self.archive = Some(path.clone());
        self.copy = Job::Idle;
        self.font_work = Job::Idle;
        self.archive_font = ArchiveFont::Unknown;
        let look = path.clone();
        Task::perform(background(move || archive_font(&look)), move |state| {
            Message::ArchiveFontRead(path.clone(), state)
        })
    }

    /// Reads an older archive's text to find what its font lacks, or gets
    /// what it lacks (or its rare characters) and puts it in the archive.
    fn start_font_work(&mut self, job: FontJob) -> Task<Message> {
        let Some(path) = self.archive.clone() else {
            return Task::none();
        };
        if self.copy.running() || self.font_work.running() {
            return Task::none();
        }
        let chars = match (&self.archive_font, job) {
            (ArchiveFont::Missing { chars, .. }, FontJob::Complete) => Some(chars.clone()),
            (font, FontJob::AddRare) if font.rare().chars > 0 => font.chars().cloned(),
            (ArchiveFont::Unchecked, FontJob::Check) => None,
            _ => return Task::none(),
        };
        let rare = job == FontJob::AddRare;
        let Some(cache) = Fonts::default_cache() else {
            self.font_work = Job::Finished(Err("There is no folder to keep fonts in.".into()));
            return Task::none();
        };
        let (job, cancel) = Job::start();
        self.font_work = job;
        self.focus = 0;
        let (tx, rx) = iced::futures::channel::mpsc::unbounded();
        std::thread::spawn(move || {
            let mut throttle = Throttle::default();
            let mut send = |label: String, done: u64, total: u64| {
                if throttle.due(0) {
                    let fraction = if total == 0 {
                        0.0
                    } else {
                        done as f32 / total as f32
                    };
                    let _ = tx.unbounded_send(Event::Progress(Progress {
                        label,
                        fraction,
                        step: 0,
                        rate: None,
                        left: None,
                    }));
                }
                !cancel.load(Ordering::Relaxed)
            };
            let result = match chars {
                None => check_font(&path, &mut send),
                Some(chars) => complete_font(&path, &chars, &Fonts::new(cache), rare, &mut send),
            };
            let _ = tx.unbounded_send(Event::Done(result));
        });
        Task::run(rx, Message::FontWork)
    }

    fn start_copy(&mut self) -> Task<Message> {
        let (Some(file), Some(drive)) = (self.archive.clone(), self.drive.clone()) else {
            return Task::none();
        };
        if self.font_work.running() {
            return Task::none();
        }
        self.font_work = Job::Idle;
        let (job, cancel) = Job::start();
        self.copy = job;
        self.focus = 0;
        let (tx, rx) = iced::futures::channel::mpsc::unbounded();
        std::thread::spawn(move || {
            let dir = xwa_fetch::drives::archive_dir(&drive.mount);
            let mut throttle = Throttle::default();
            let mut rate = Rate::default();
            let result = xwa_fetch::drives::copy(&file, &dir, Some(&drive), &mut |p| {
                let speed = rate.add(p.done);
                if throttle.due(0) {
                    let _ = tx.unbounded_send(Event::Progress(Progress::bytes(
                        p.done, p.total, speed, 0,
                    )));
                }
                !cancel.load(Ordering::Relaxed)
            });
            let _ = tx.unbounded_send(Event::Done(result.map_err(|e| e.to_string())));
        });
        Task::run(rx, Message::Copying)
    }

    /// Makes `path` the ZIM file to convert, and reads what it holds.
    fn use_zim(&mut self, path: PathBuf) -> Task<Message> {
        self.zim = Some(path.clone());
        self.zim_info = None;
        self.zim_shares = None;
        self.conversion = Job::Idle;
        self.refresh_save_free();
        let read = path.clone();
        let describe = Task::perform(background(move || describe(&read)), {
            let path = path.clone();
            move |info| Message::ZimRead(path.clone(), info)
        });
        // Sampling reads a few thousand places in the file: seconds from a
        // slow card, so after the rest.
        let sample = path.clone();
        let shares = Task::perform(
            background(move || xwa_convert::zim_shares(&sample).ok()),
            move |shares| Message::ZimShares(path.clone(), shares),
        );
        Task::batch([describe, shares])
    }

    /// Starts the next waiting download, if nothing is downloading. Its
    /// worker starts when the task runs.
    fn next_download(&mut self) -> Task<Message> {
        use iced::futures::StreamExt;
        let (job, cancel) = Job::start();
        let Some(downloads::Start {
            run,
            book,
            site,
            dir,
        }) = self.downloads.start_next(job, self.download_dir())
        else {
            return Task::none();
        };
        let worker = async move {
            let (tx, rx) = iced::futures::channel::mpsc::unbounded();
            std::thread::spawn(move || {
                let tell = |e| {
                    let _ = tx.unbounded_send(Message::Downloading(run, e));
                };
                let mut throttle = Throttle::default();
                let mut rate = Rate::default();
                if let Some(site) = site {
                    let options = xwa_wiki::Options {
                        pictures: book.has_pictures(),
                    };
                    let result = xwa_wiki::download(&site, options, &dir, &mut |p| {
                        if throttle.due(p.stage as usize) {
                            tell(Event::Progress(wiki_progress(&p)));
                        }
                        !cancel.load(Ordering::Relaxed)
                    });
                    if let Ok(s) = &result
                        && s.pictures_missing > 0
                    {
                        let _ = tx.unbounded_send(Message::PicturesMissing(
                            run,
                            s.pictures_missing,
                            s.refused_by.clone().unwrap_or_default(),
                        ));
                    }
                    tell(Event::Done(
                        result.map(|s| s.path).map_err(|e| e.to_string()),
                    ));
                    return;
                }
                let result = xwa_fetch::Client::new().download(&book.url, &dir, &mut |p| {
                    let speed = rate.add(p.done);
                    if !throttle.due(p.stage as usize) {
                        return !cancel.load(Ordering::Relaxed);
                    }
                    let progress = match p.stage {
                        xwa_fetch::Stage::Downloading => Progress::bytes(p.done, p.total, speed, 0),
                        xwa_fetch::Stage::Checking => Progress {
                            label: "Checking the download…".into(),
                            fraction: p.done as f32 / p.total.max(1) as f32,
                            step: 1,
                            rate: None,
                            left: None,
                        },
                    };
                    tell(Event::Progress(progress));
                    !cancel.load(Ordering::Relaxed)
                });
                tell(Event::Done(result.map_err(|e| e.to_string())));
            });
            rx
        };
        Task::stream(iced::futures::stream::once(worker).flatten())
    }

    // -----------------------------------------------------------------------
    // Events

    pub fn subscription(&self) -> Subscription<Message> {
        let mut subs = vec![
            event::listen_with(|event, status, _window| match event {
                iced::Event::Window(window::Event::FileDropped(path)) => {
                    Some(Message::Opened(path))
                }
                iced::Event::Keyboard(keyboard::Event::KeyPressed { key, modifiers, .. }) => {
                    keyboard_message(&key, modifiers, status)
                }
                _ => None,
            }),
            window::close_requests().map(|_| Message::CloseRequested),
            iced::time::every(Duration::from_secs(5)).map(|_| Message::Clock),
        ];
        subs.push(window::resize_events().map(|(_, size)| Message::Resized(size)));
        if self.settle_at.is_some() {
            subs.push(iced::time::every(Duration::from_millis(100)).map(|_| Message::Settle));
        }
        // Wayland says which monitor the window is on only once it shows on
        // one: until then the app cannot fit the window to it.
        if self.shown && self.monitor.is_none() && self.monitor_tries < MONITOR_TRIES {
            subs.push(iced::time::every(Duration::from_millis(250)).map(|_| Message::FindMonitor));
        }
        if self.flash.is_some() || self.tapped_key.is_some() {
            subs.push(window::frames().map(Message::Frame));
        }
        // A reader plugged in or out shows on the Firmware screen by itself.
        if matches!(self.screen, Screen::Firmware | Screen::DualBoot) && !self.install.running() {
            subs.push(iced::time::every(Duration::from_secs(2)).map(|_| Message::LookForReaders));
        }
        Subscription::batch(subs)
    }

    /// The key shown pressed on the device.
    pub fn shown_pressed(&self) -> Option<Key> {
        self.pressed_key.or(self.tapped_key.map(|(k, _)| k))
    }

    /// The flash covering the screen, if a refresh is under way.
    pub fn flash_colour(&self) -> Option<iced::Color> {
        let elapsed = self.flash?.elapsed();
        if elapsed < FLASH_BLACK {
            Some(eink::INK)
        } else if elapsed < FLASH_WHITE {
            Some(eink::PAPER)
        } else {
            None
        }
    }
}

/// Lets progress through at most ten times a second, and whenever the step
/// changes: workers report far more often than a screen can show, and each
/// report redraws the window.
#[derive(Default)]
struct Throttle {
    last: Option<(Instant, usize)>,
}

impl Throttle {
    fn due(&mut self, step: usize) -> bool {
        let now = Instant::now();
        let due = self.last.is_none_or(|(at, s)| {
            s != step || now.duration_since(at) >= Duration::from_millis(100)
        });
        if due {
            self.last = Some((now, step));
        }
        due
    }
}

fn keyboard_message(
    key: &keyboard::Key,
    modifiers: keyboard::Modifiers,
    status: event::Status,
) -> Option<Message> {
    use keyboard::key::Named;
    if modifiers.command() {
        return match key.as_ref() {
            keyboard::Key::Character("q") => Some(Message::CloseRequested),
            keyboard::Key::Character("=" | "+") => Some(Message::Zoom(1)),
            keyboard::Key::Character("-") => Some(Message::Zoom(-1)),
            keyboard::Key::Character("0") => Some(Message::Zoom(0)),
            keyboard::Key::Character("m") => Some(Message::Sleep),
            _ => None,
        };
    }
    // Keys a text field used stay with it.
    if status == event::Status::Captured {
        return None;
    }
    let pressed = match key.as_ref() {
        keyboard::Key::Named(Named::ArrowUp) => Key::Left,
        keyboard::Key::Named(Named::ArrowDown) => Key::Right,
        keyboard::Key::Named(Named::ArrowLeft | Named::PageUp) => Key::Up,
        keyboard::Key::Named(Named::ArrowRight | Named::PageDown) => Key::Down,
        keyboard::Key::Named(Named::Enter | Named::Space) => Key::Confirm,
        keyboard::Key::Named(Named::Escape | Named::Backspace) => Key::Back,
        keyboard::Key::Named(Named::Home) => Key::Home,
        _ => return None,
    };
    Some(Message::Press(pressed))
}

fn clock() -> String {
    chrono::Local::now().format("%H:%M").to_string()
}

/// Runs `f` on its own thread and resolves to its result.
/// Where the download of a wiki from its own site is.
fn wiki_progress(p: &xwa_wiki::Progress) -> Progress {
    let part = |(done, total): (u64, u64)| done as f32 / total.max(1) as f32;
    let (label, fraction, step) = match p.stage {
        xwa_wiki::Stage::Listing => (
            format!("Asking what it has: {} pages", group(p.pages.0)),
            0.0,
            0,
        ),
        xwa_wiki::Stage::Downloading => (
            if p.pictures.1 > 0 {
                format!(
                    "{} of {} pages · {} pictures",
                    group(p.pages.0),
                    group(p.pages.1),
                    group(p.pictures.0)
                )
            } else {
                format!("{} of {} pages", group(p.pages.0), group(p.pages.1))
            },
            // The pictures keep up with the pages, and end soon after.
            if p.pages.0 < p.pages.1 {
                0.95 * part(p.pages)
            } else {
                0.95 + 0.05 * part(p.pictures)
            },
            0,
        ),
        xwa_wiki::Stage::Packing => ("Making the ZIM file…".into(), part(p.pages), 1),
    };
    Progress {
        label,
        fraction,
        step,
        rate: None,
        left: p.left,
    }
}

fn background<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
) -> impl Future<Output = T> {
    let (tx, rx) = iced::futures::channel::oneshot::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    async move { rx.await.expect("the worker thread stopped") }
}

/// The steps of a conversion with these options, as shown while it runs.
pub fn conversion_steps(images: bool, sharper: bool) -> Vec<&'static str> {
    let mut steps = vec!["Reading the ZIM file", "Converting articles"];
    if sharper {
        steps.push("Downloading sharper diagrams");
    }
    if images {
        steps.push("Converting pictures");
    }
    steps.push("Finishing");
    steps
}

fn conversion_progress(p: xwa_convert::Progress, images: bool, sharper: bool) -> Progress {
    let steps = conversion_steps(images, sharper);
    let name = match p.stage {
        Stage::Scanning => "Reading the ZIM file",
        Stage::Articles => "Converting articles",
        Stage::Diagrams => "Downloading sharper diagrams",
        Stage::Images => "Converting pictures",
        Stage::Fonts | Stage::Finishing => "Finishing",
    };
    let step = steps.iter().position(|s| *s == name).unwrap_or(0);
    let part = if p.total == 0 {
        1.0
    } else {
        p.done as f32 / p.total as f32
    };
    // Rough shares of the time: reading 5%, articles 55%, pictures 35%,
    // finishing 5%; downloading diagrams, when asked for, takes 30% from
    // articles and pictures.
    let (articles, diagrams) = if sharper { (0.35, 0.30) } else { (0.55, 0.0) };
    let pictures = 0.90 - articles - diagrams;
    let fraction = match p.stage {
        Stage::Scanning => 0.05 * part,
        Stage::Articles => 0.05 + articles * part,
        Stage::Diagrams => 0.05 + articles + diagrams * part,
        Stage::Images => 0.05 + articles + diagrams + pictures * part,
        Stage::Fonts => 0.95 + 0.025 * part,
        Stage::Finishing => 0.975 + 0.025 * part,
    };
    let label = if p.stage == Stage::Fonts {
        format!("Fonts: {} of {}", group(p.done), group(p.total))
    } else if p.stage == Stage::Scanning {
        // Reading goes over the ZIM three times; its counts are only
        // shares of the step, so say which pass it is on instead.
        let pass = (p.done * 3).checked_div(p.total).unwrap_or(0).min(2) as usize;
        let what = ["Listing entries", "Sorting pages", "Listing redirects"][pass];
        format!("{what} ({} of 3)", pass + 1)
    } else if p.total > 0 && p.stage != Stage::Finishing {
        format!("{} of {}", group(p.done), group(p.total))
    } else {
        String::new()
    };
    Progress {
        label,
        fraction,
        step,
        rate: None,
        left: None,
    }
}

/// A count with thousands separated: 1,234,567.
pub fn group(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn summary(r: &xwa_convert::Report, out: &Path, device: xwa_convert::Device) -> String {
    let name = out
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let pictures = match r.summary.images {
        0 => "no pictures".to_string(),
        1 => "1 picture".to_string(),
        n => format!("{} pictures", group(n as u64)),
    };
    let mut done = format!(
        "{} articles and {pictures} in {name} ({}), made for the {}.",
        group(r.summary.articles as u64),
        size_text(r.summary.file_size),
        device.name()
    );
    if let Some(d) = &r.diagrams {
        done.push_str(&format!(
            " {} diagrams are sharper copies from Wikipedia.",
            group(r.sharper_images)
        ));
        if let Some(why) = &d.stopped {
            done.push_str(&format!(" Some could not be downloaded: {why}."));
        }
    }
    if let Some(f) = &r.fallback_font
        && f.rare.0 > 0
    {
        done.push_str(&format!(
            " Its text has {} the fallback font leaves out as rare: Add rare characters, \
             on the Copy to SD card screen, draws them for about {} more.",
            crate::screens::characters(f.rare.0),
            size_text(f.rare.1)
        ));
    }
    if let Some(f) = &r.fallback_font
        && let Some((_, why)) = f.failed.first()
    {
        done.push_str(&format!(
            " The fallback font is incomplete: {} of its Noto fonts could not be had ({why}), \
             so {} characters the e-reader's fonts lack have no glyph. Converting again \
             downloads what is missing.",
            group(f.failed.len() as u64),
            group(f.missing as u64),
        ));
    }
    done
}

/// What the ZIM's header and metadata say (no full scan), with its
/// illustration dithered for the panel.
pub(crate) fn describe(path: &Path) -> Result<ZimInfo, String> {
    let zim = xwa_zim::Archive::open(path).map_err(|e| e.to_string())?;
    let meta = |name: &str| -> Option<Vec<u8>> { zim.metadata(name).ok().flatten() };
    let text = |name: &str| -> String {
        meta(name)
            .map(|v| String::from_utf8_lossy(&v).trim().to_string())
            .unwrap_or_default()
    };
    let cover = meta("Illustration_48x48@1").and_then(|png| eink::panel_picture(&png));
    let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let file_title = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let title = Some(text("Title"))
        .filter(|t| !t.is_empty())
        .unwrap_or(file_title);
    Ok(ZimInfo {
        title,
        language: text("Language"),
        flavour: text("Flavour"),
        date: text("Date"),
        entries: zim.entry_count(),
        size,
        pictures: zim.has_pictures(),
        cover,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_read_with_separators() {
        assert_eq!(group(0), "0");
        assert_eq!(group(999), "999");
        assert_eq!(group(1000), "1,000");
        assert_eq!(group(6_912_345), "6,912,345");
    }

    #[test]
    fn the_summary_says_when_the_fallback_font_is_incomplete() {
        let mut r = xwa_convert::Report {
            summary: Default::default(),
            stats: Default::default(),
            failed_articles: 0,
            failed_images: 0,
            dangling_redirects: 0,
            pages_left_out: 0,
            diagrams: None,
            sharper_images: 0,
            fallback_font: None,
            zim_has_pictures: true,
            zim_bytes: 0,
            elapsed: Duration::ZERO,
        };
        r.summary.articles = 2;
        let out = std::path::Path::new("wiki.xwa");
        let device = xwa_convert::Device::X4;
        assert!(!summary(&r, out, device).contains("fallback"));
        r.fallback_font = Some(xwa_convert::fallback::Report {
            missing: 1_234,
            failed: vec![
                ("Noto Sans".into(), "network: timed out".into()),
                (
                    "Noto Sans SC".into(),
                    "not downloaded: no connection".into(),
                ),
            ],
            ..Default::default()
        });
        let s = summary(&r, out, device);
        assert!(
            s.contains("2 of its Noto fonts could not be had (network: timed out)"),
            "{s}"
        );
        assert!(s.contains("1,234 characters"), "{s}");
    }

    #[test]
    fn conversion_steps_follow_the_options() {
        assert_eq!(conversion_steps(false, false).len(), 3);
        assert_eq!(conversion_steps(true, true).len(), 5);
        let p = conversion_progress(
            xwa_convert::Progress {
                stage: Stage::Images,
                done: 5,
                total: 10,
            },
            true,
            false,
        );
        assert_eq!(p.step, 2);
        assert!((p.fraction - (0.05 + 0.55 + 0.35 * 0.5)).abs() < 1e-6);
        assert_eq!(p.label, "5 of 10");
        // Reading reports shares of its three passes, not counts to show.
        let part = 1 << 20;
        for (done, label) in [
            (0, "Listing entries (1 of 3)"),
            (part + part / 2, "Sorting pages (2 of 3)"),
            (3 * part, "Listing redirects (3 of 3)"),
        ] {
            let p = conversion_progress(
                xwa_convert::Progress {
                    stage: Stage::Scanning,
                    done,
                    total: 3 * part,
                },
                true,
                false,
            );
            assert_eq!(p.label, label);
        }
    }
}
