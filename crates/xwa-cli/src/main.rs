use std::collections::{BTreeMap, HashMap};
use std::error::Error;
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use clap::{ArgGroup, Args, Parser, Subcommand, ValueEnum};
use xwa_convert::{Device, Stage};
use xwa_fetch::fonts::Fonts;
use xwa_fetch::wikimedia::Diagrams;
use xwa_format::content::{Place, for_each_link_mut};
use xwa_format::font::FontStyle;
use xwa_format::normalize::search_key;
use xwa_format::reader::{self, Archive as Xwa};
use xwa_format::records::image_encoding;
use xwa_format::title_index::{self, TitleEntry};
use xwa_format::{la2, optional, required};
use xwa_zim::{Archive, Compression, Target};

type CliResult = Result<(), Box<dyn Error>>;

#[derive(Parser)]
#[command(
    name = "xwa-tool",
    version,
    about = "Fetch and convert ZIM archives to XWA format for Xteink devices"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum DualBootAction {
    /// Show what is on the reader: whether it has dual boot, and the
    /// firmware in each slot. Nothing is written (the reader restarts).
    Status {
        /// The reader's serial port, when more than one is connected.
        #[arg(long)]
        port: Option<String>,
    },
    /// Turn dual boot on, with firmware for each slot: `keep` (what is in
    /// the slot now), a project's latest release (`crosspoint`, see
    /// `xwa-tool flash --list --project crosspoint`) or one of its
    /// releases (`crosspoint@v2.0.1`), or a firmware file. The reader's
    /// own bootloader is kept on this computer, to put back with `remove`.
    Install {
        /// The first firmware (slot 1), which starts until the button is
        /// held.
        #[arg(long)]
        first: String,
        /// The second firmware (slot 2): holding a button as the reader
        /// starts switches to it (a face button on the X4, the right button
        /// on the X4 Pro), and back.
        #[arg(long)]
        second: String,
        /// The reader's serial port, when more than one is connected.
        #[arg(long)]
        port: Option<String>,
    },
    /// Take dual boot off, keeping the firmware in one slot. The reader's
    /// own bootloader goes back on if it was kept here, else ESP-IDF's.
    Remove {
        /// The slot whose firmware stays: 1 or 2.
        #[arg(long, value_parser = clap::value_parser!(u8).range(1..=2))]
        keep: u8,
        /// Put this bootloader back instead (such as the
        /// x4-original-bootloader.bin the X4 Dualbooter saved).
        #[arg(long)]
        bootloader: Option<PathBuf>,
        /// The reader's serial port, when more than one is connected.
        #[arg(long)]
        port: Option<String>,
    },
}

#[derive(Subcommand)]
enum Command {
    /// Convert a ZIM file into an XWA archive.
    Convert {
        /// The ZIM file.
        zim: PathBuf,
        /// Where to write the archive (default: next to the ZIM, ending in .xwa).
        #[arg(long, short)]
        out: Option<PathBuf>,
        /// The e-reader the archive is for.
        #[arg(long, value_enum, default_value_t = DeviceArg::X4Pro)]
        device: DeviceArg,
        /// Worker threads (default: one per CPU).
        #[arg(long, default_value_t = 0)]
        threads: usize,
        /// Leave pictures out (a much smaller archive).
        #[arg(long)]
        no_images: bool,
        /// JPEG quality for photos, 1-100.
        #[arg(long, default_value_t = 75, value_parser = clap::value_parser!(u8).range(1..=100))]
        jpeg_quality: u8,
        /// Write formulas as text instead of drawing them.
        #[arg(long)]
        math_as_text: bool,
        /// Download sharper copies of diagrams from Wikimedia (needs the internet).
        #[arg(long)]
        hd_diagrams: bool,
        /// Where downloaded diagrams are kept for next time (default: the
        /// system's cache folder).
        #[arg(long, requires = "hd_diagrams")]
        hd_cache: Option<PathBuf>,
        /// Leave out the fallback font that draws the characters the
        /// e-reader's own fonts lack (Greek, IPA, symbols, other scripts).
        /// Its Noto fonts are downloaded the first time they are needed.
        #[arg(long)]
        no_fallback_font: bool,
        /// Where the fallback font's Noto fonts are kept for next time
        /// (default: the system's cache folder).
        #[arg(long, conflicts_with = "no_fallback_font")]
        font_cache: Option<PathBuf>,
        /// Leave out the fallback font's real italic letters; the e-reader
        /// slants the regular ones instead (a little smaller archive).
        #[arg(long, conflicts_with = "no_fallback_font")]
        no_real_italic: bool,
        /// Draw rare characters too: what no Noto font has, such as the rare
        /// CJK ideographs, Seal and the newest scripts, from Plangothic,
        /// Sealie, NewGardiner, Mallige and GNU Unifont. The archive grows only by the characters its text uses;
        /// the report of a conversion without it says how many and how much.
        #[arg(long, conflicts_with = "no_fallback_font")]
        rare_characters: bool,
    },
    /// List the ZIM files in the Kiwix library.
    Catalog {
        /// Language, as an ISO 639-3 code (eng, fra, deu...).
        #[arg(long, default_value = "eng")]
        lang: String,
        /// Category; "all" for every category.
        #[arg(long, default_value = "wikipedia")]
        category: String,
        /// Only books whose name or title contains this.
        #[arg(long)]
        search: Option<String>,
        /// List the languages instead.
        #[arg(long)]
        languages: bool,
    },
    /// Download a ZIM file from the Kiwix library (resumes, checks its checksum).
    Download {
        /// The book's name, as `catalog` lists it (e.g. wikipedia_en_ray-charles).
        name: String,
        /// maxi (complete, with pictures), nopic or mini.
        #[arg(long, default_value = "maxi")]
        flavour: String,
        /// Folder to download into.
        #[arg(long, default_value = ".")]
        dir: PathBuf,
    },
    /// Download a whole wiki from its own site as a ZIM file, for wikis the
    /// Kiwix library does not have: Fandom's, and others that run MediaWiki
    /// and let programs read them. Stopped, it carries on next time.
    DownloadWiki {
        /// The wiki's address, or that of any page in it
        /// (dune.fandom.com); a name alone is a wiki on Fandom (dune).
        address: String,
        /// Leave out the pictures.
        #[arg(long)]
        no_pictures: bool,
        /// Only say what the wiki has, and about how long it would take.
        #[arg(long)]
        info: bool,
        /// Folder to download into.
        #[arg(long, default_value = ".")]
        dir: PathBuf,
    },
    /// Copy an archive to an SD card (or another folder).
    Copy {
        /// The XWA file.
        file: PathBuf,
        /// The SD card, or a folder standing for it (default: the one removable
        /// drive, if there is exactly one). The archive goes in its `wiki` folder,
        /// where the e-reader looks for archives.
        #[arg(long)]
        to: Option<PathBuf>,
    },
    /// Describe a ZIM or XWA file.
    Info {
        /// The ZIM or XWA file.
        file: PathBuf,
        /// ZIM only: decompress every cluster to report decompressed sizes.
        #[arg(long)]
        decompress: bool,
    },
    /// Install firmware on an Xteink reader connected by USB: the latest
    /// release of the reader's firmware unless told otherwise. It goes into
    /// the firmware slot not in use (with dual boot, the slot chosen);
    /// books, settings and the SD card are kept.
    Flash {
        /// List the releases, and the readers connected, without installing.
        #[arg(long)]
        list: bool,
        /// Install another project's firmware (see --list --project);
        /// needs --any-firmware unless it reads XWA archives.
        #[arg(long, conflicts_with = "file")]
        project: Option<String>,
        /// Install this release (its tag) instead of the latest.
        #[arg(long, conflicts_with = "file")]
        release: Option<String>,
        /// Install this firmware file; needs --any-firmware.
        #[arg(long, requires = "any_firmware")]
        file: Option<PathBuf>,
        /// Allow firmware other than the releases (any valid firmware file).
        #[arg(long)]
        any_firmware: bool,
        /// With dual boot, the slot to install into: 1 or 2. The firmware
        /// installed is the one that starts, until the button is held.
        #[arg(long, value_parser = clap::value_parser!(u8).range(1..=2))]
        slot: Option<u8>,
        /// Lay the reader out again as it came (its bootloader, partition
        /// table and OTA data; settings are kept) and install the firmware,
        /// for a reader that had another model's firmware written to it.
        #[arg(long, conflicts_with = "slot")]
        repair: bool,
        /// With --repair, which reader it is; needed for an X4 or X3, whose
        /// chip is the same.
        #[arg(long, value_enum, requires = "repair")]
        device: Option<DeviceArg>,
        /// The reader's serial port, when more than one is connected.
        #[arg(long)]
        port: Option<String>,
    },
    /// Two firmwares on an Xteink X4 or X4 Pro. One starts each time it is
    /// switched on; holding a button as it starts switches to the other,
    /// which then starts each time (a face button on the X4, the right
    /// button on the X4 Pro).
    DualBoot {
        #[command(subcommand)]
        action: DualBootAction,
    },
    /// Download every Noto font the fallback font could need (about 120 MB),
    /// so conversions made offline later still get a complete one.
    DownloadFonts {
        /// Where to keep them (default: the system's cache folder).
        #[arg(long)]
        font_cache: Option<PathBuf>,
    },
    /// Download the fallback font glyphs an XWA file lacks (after a
    /// conversion made offline, say) and put them in the file.
    CompleteFont {
        /// The XWA file; it is changed in place.
        file: PathBuf,
        /// Where the Noto fonts are kept (default: the system's cache folder).
        #[arg(long)]
        font_cache: Option<PathBuf>,
        /// Add rare characters too (see `convert --rare-characters`); an
        /// archive made with them keeps them anyway.
        #[arg(long)]
        rare_characters: bool,
    },
    /// Check every checksum, chunk, article, link, image and title in an XWA file.
    Verify {
        /// The XWA file.
        file: PathBuf,
    },
    /// Print an article, search titles, or extract an image from an XWA file.
    Dump(DumpArgs),
    /// Build the title index from a ZIM file and report its size.
    TitleIndex {
        zim: PathBuf,
        /// Run prefix searches against the built index.
        #[arg(long = "query")]
        queries: Vec<String>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum DeviceArg {
    /// X4 Pro: full profile.
    #[value(name = "x4-pro")]
    X4Pro,
    /// X4: compact profile.
    X4,
    /// X3: compact profile.
    X3,
}

impl DeviceArg {
    fn model(self) -> xwa_flash::Model {
        match self {
            DeviceArg::X4Pro => xwa_flash::Model::X4Pro,
            DeviceArg::X4 => xwa_flash::Model::X4,
            DeviceArg::X3 => xwa_flash::Model::X3,
        }
    }
}

#[derive(Args)]
#[group(skip)]
#[command(group = ArgGroup::new("what").required(true).args(["id", "title", "search", "image"]))]
struct DumpArgs {
    /// The XWA file.
    file: PathBuf,
    /// Print the article with this id.
    #[arg(long)]
    id: Option<u32>,
    /// Print the article with this title (case and accents ignored).
    #[arg(long)]
    title: Option<String>,
    /// List titles starting with this prefix.
    #[arg(long)]
    search: Option<String>,
    /// Extract this image (see --out).
    #[arg(long)]
    image: Option<u32>,
    /// Where --image writes. Line art is converted when the name ends in .pgm.
    #[arg(long, short, requires = "image")]
    out: Option<PathBuf>,
    /// With --id or --title: also write the article's formulas, drawn, to
    /// this HTML page.
    #[arg(long)]
    formulas: Option<PathBuf>,
    /// Maximum results for --search.
    #[arg(long, default_value_t = 20)]
    limit: usize,
    /// With --search: the most popular titles first, as the device ranks
    /// them, instead of index order.
    #[arg(long, requires = "search")]
    popular: bool,
}

fn main() -> ExitCode {
    // Stop quietly when the output is piped into something like `head`.
    #[cfg(unix)]
    // SAFETY: restoring the default signal disposition at startup, before any threads exist.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    let cli = Cli::parse();
    let result = match cli.command {
        Command::Convert {
            zim,
            out,
            device,
            threads,
            no_images,
            jpeg_quality,
            math_as_text,
            hd_diagrams,
            hd_cache,
            no_fallback_font,
            font_cache,
            no_real_italic,
            rare_characters,
        } => {
            let device = match device {
                DeviceArg::X4Pro => Device::X4Pro,
                DeviceArg::X4 => Device::X4,
                DeviceArg::X3 => Device::X3,
            };
            let fonts = if no_fallback_font {
                None
            } else {
                font_cache
                    .or_else(Fonts::default_cache)
                    .map(|cache| std::sync::Arc::new(Fonts::new(cache)))
            };
            match diagram_source(hd_diagrams && !no_images, hd_cache) {
                Ok(diagrams) => {
                    let opts = xwa_convert::Options {
                        device,
                        threads,
                        images: !no_images,
                        jpeg_quality,
                        math: !math_as_text,
                        diagrams,
                        fonts,
                        real_italic: !no_real_italic,
                        rare_characters,
                    };
                    convert(&zim, out, &opts)
                }
                Err(e) => Err(e),
            }
        }
        Command::Catalog {
            lang,
            category,
            search,
            languages,
        } => catalog(&lang, &category, search.as_deref(), languages),
        Command::Download { name, flavour, dir } => download(&name, &flavour, &dir),
        Command::DownloadWiki {
            address,
            no_pictures,
            info,
            dir,
        } => download_wiki(&address, !no_pictures, info, &dir),
        Command::Copy { file, to } => copy(&file, to.as_deref()),
        Command::Info { file, decompress } => info(&file, decompress),
        Command::Verify { file } => verify(&file),
        Command::DownloadFonts { font_cache } => download_fonts(font_cache),
        Command::Flash {
            list,
            project,
            release,
            file,
            any_firmware,
            slot,
            repair,
            device,
            port,
        } => flash(&FlashArgs {
            list,
            project: project.as_deref(),
            tag: release.as_deref(),
            file: file.as_deref(),
            any_firmware,
            slot: slot.map(|s| s as usize - 1),
            repair: repair.then(|| device.map(DeviceArg::model)),
            port: port.as_deref(),
        }),
        Command::DualBoot { action } => dual_boot(action),
        Command::CompleteFont {
            file,
            font_cache,
            rare_characters,
        } => complete_font(&file, font_cache, rare_characters),
        Command::Dump(args) => dump_cmd(&args),
        Command::TitleIndex { zim, queries } => title_index_cmd(&zim, &queries).map_err(Into::into),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Wikimedia, for `--hd-diagrams`. `XWA_TOOL_UPLOADS` points it at another
/// server laid out the same way, for testing.
fn diagram_source(
    wanted: bool,
    cache: Option<PathBuf>,
) -> Result<Option<std::sync::Arc<Diagrams>>, Box<dyn Error>> {
    if !wanted {
        return Ok(None);
    }
    let cache = cache
        .or_else(Diagrams::default_cache)
        .ok_or("no cache folder for diagrams; pass --hd-cache")?;
    let base = std::env::var("XWA_TOOL_UPLOADS")
        .unwrap_or_else(|_| xwa_fetch::wikimedia::UPLOADS.to_string());
    Ok(Some(std::sync::Arc::new(Diagrams::with_base(&base, cache))))
}

fn convert(zim: &Path, out: Option<PathBuf>, opts: &xwa_convert::Options) -> CliResult {
    let device = opts.device;
    let out = out.unwrap_or_else(|| zim.with_extension("xwa"));
    if out == zim {
        return Err("the output would overwrite the ZIM file".into());
    }
    let mut progress = Progress::new();
    let report = xwa_convert::convert(zim, &out, opts, &mut |p| {
        let stage = match p.stage {
            Stage::Scanning => "reading the ZIM directory",
            Stage::Articles => "converting articles",
            Stage::Diagrams => "downloading sharper diagrams",
            Stage::Images => "converting pictures",
            Stage::Fonts => "getting fonts for the fallback font",
            Stage::Finishing => "writing the title index and tables",
        };
        progress.update(stage, p.done, p.total);
        true
    });
    progress.clear();
    let r = report?;
    let s = &r.summary;
    println!(
        "wrote {} for the {}: {} articles, {} redirects, {:.1} MB (ZIM: {:.1} MB)",
        out.display(),
        device.name(),
        s.articles,
        s.redirects,
        mb(s.file_size),
        mb(r.zim_bytes)
    );
    println!(
        "  text: {:.1} MB of article content, {:.1} MB stored in {} chunks{}",
        mb(s.text_raw),
        mb(s.text_stored),
        s.chunks,
        if s.dictionary_bytes > 0 {
            " (zstd with dictionary)"
        } else {
            ""
        }
    );
    println!(
        "  links: {} ({} to pages not in this ZIM, kept as text); tables: {}; cladograms: {}",
        r.stats.links, r.stats.unresolved_links, r.stats.tables, r.stats.trees
    );
    println!(
        "  sidebars: {} kept for the article menu, with {} links",
        r.stats.sidebars, r.stats.sidebar_links
    );
    if r.zim_has_pictures {
        println!(
            "  pictures: {} stored ({:.1} MB) for {} places in articles; {} left out",
            s.images,
            mb(s.image_bytes),
            r.stats.images,
            r.stats.images_skipped
        );
    } else {
        println!("  pictures: none (this ZIM was made without them)");
    }
    if let Some(d) = &r.diagrams {
        println!(
            "  sharper diagrams: {} of {} pictures drawn from SVG; {} downloaded ({:.1} MB), {} not on Wikimedia, {} failed",
            r.sharper_images,
            d.wanted,
            d.downloaded,
            mb(d.bytes),
            d.missing,
            d.failed
        );
        if let Some(why) = &d.stopped {
            println!("  sharper diagrams stopped early: {why}");
        }
    }
    if let Some(f) = &r.fallback_font {
        print_fallback_font(f);
    }
    println!(
        "  formulas: {} drawn as math, {} as text",
        r.stats.formulas_drawn,
        r.stats.formulas - r.stats.formulas_drawn
    );
    if r.pages_left_out > 0 {
        println!(
            "  left out {} pages that are not articles (categories and the like)",
            r.pages_left_out
        );
    }
    if r.failed_articles > 0 || r.failed_images > 0 || r.dangling_redirects > 0 {
        println!(
            "  unreadable: {} articles (kept as titles), {} pictures (left blank); redirects to missing pages: {}",
            r.failed_articles, r.failed_images, r.dangling_redirects
        );
    }
    println!("  took {:.1}s", r.elapsed.as_secs_f64());
    Ok(())
}

fn catalog(lang: &str, category: &str, search: Option<&str>, languages: bool) -> CliResult {
    let client = xwa_fetch::Client::new();
    if languages {
        for l in client.languages()? {
            println!("{:<5} {:<30} {:>5} books", l.code, l.name, l.books);
        }
        return Ok(());
    }
    let filter = xwa_fetch::Filter {
        lang: Some(lang).filter(|l| !l.is_empty() && *l != "all"),
        category: Some(category).filter(|c| !c.is_empty() && *c != "all"),
        name: None,
    };
    let needle = search.map(str::to_lowercase);
    let books = client.books(&filter)?;
    let mut shown = 0;
    for b in &books {
        if let Some(n) = &needle
            && !b.name.to_lowercase().contains(n)
            && !b.title.to_lowercase().contains(n)
        {
            continue;
        }
        shown += 1;
        println!(
            "{:<45} {:<6} {}  {:>9}  {:>10} articles  {}",
            b.name,
            b.flavour,
            b.date,
            xwa_fetch::size_text(b.size),
            b.article_count,
            b.title
        );
    }
    println!("{shown} books");
    Ok(())
}

/// Throttled progress for downloads and copies.
fn transfer_progress(progress: &mut Progress, p: xwa_fetch::Progress) {
    let stage = match p.stage {
        xwa_fetch::Stage::Downloading => "transferring",
        xwa_fetch::Stage::Checking => "checking",
    };
    progress.update(stage, p.done, p.total);
}

fn download(name: &str, flavour: &str, dir: &Path) -> CliResult {
    let client = xwa_fetch::Client::new();
    let books = client.books(&xwa_fetch::Filter {
        name: Some(name),
        ..Default::default()
    })?;
    let book = books.iter().find(|b| b.flavour == flavour).ok_or_else(|| {
        let flavours: Vec<&str> = books.iter().map(|b| b.flavour.as_str()).collect();
        if flavours.is_empty() {
            format!("the Kiwix library has no book named {name}; see `xwa-tool catalog`")
        } else {
            format!("{name} comes in these flavours: {}", flavours.join(", "))
        }
    })?;
    println!(
        "{} ({}, {}): {}",
        book.file_name(),
        book.flavour_description(),
        book.date,
        xwa_fetch::size_text(book.size)
    );
    std::fs::create_dir_all(dir)?;
    let mut progress = Progress::new();
    let result = client.download(&book.url, dir, &mut |p| {
        transfer_progress(&mut progress, p);
        true
    });
    progress.clear();
    println!("saved {}", result?.display());
    Ok(())
}

/// A length of time in hours and minutes, roughly.
fn about(time: Duration) -> String {
    let minutes = time.as_secs().div_ceil(60);
    match minutes {
        0..=1 => "about a minute".into(),
        2..=89 => format!("about {minutes} minutes"),
        _ => format!("about {} hours", (minutes + 30) / 60),
    }
}

fn download_wiki(address: &str, pictures: bool, info: bool, dir: &Path) -> CliResult {
    use xwa_wiki::Stage;
    let site = xwa_wiki::Site::find(address)?;
    let options = xwa_wiki::Options { pictures };
    println!(
        "{} ({}): {} articles, {} pictures; licence: {}",
        site.name,
        site.host(),
        site.articles,
        site.pictures,
        if site.license.is_empty() {
            "not given"
        } else {
            &site.license
        }
    );
    println!(
        "{} to download, one page at a time; the ZIM will take about {}",
        about(site.time_estimate()),
        xwa_fetch::size_text(site.size_estimate(options))
    );
    if info {
        return Ok(());
    }
    std::fs::create_dir_all(dir)?;
    let mut progress = Progress::new();
    let result = xwa_wiki::download(&site, options, dir, &mut |p| {
        let line = match p.stage {
            Stage::Listing => format!("listing the pages: {}", p.pages.0),
            Stage::Downloading => format!(
                "downloading: {} of {} pages, {} pictures{}",
                p.pages.0,
                p.pages.1,
                p.pictures.0,
                p.left
                    .map_or(String::new(), |t| format!(", {} left", about(t)))
            ),
            Stage::Packing => format!("writing the ZIM: {} of {} pages", p.pages.0, p.pages.1),
        };
        progress.say(&line);
        true
    });
    progress.clear();
    let saved = result?;
    println!(
        "saved {} ({} pages, {} pictures, {})",
        saved.path.display(),
        saved.pages,
        saved.pictures,
        xwa_fetch::size_text(saved.size)
    );
    if saved.pages_failed + saved.pictures_failed > 0 {
        println!(
            "  the wiki could not give {} pages and {} pictures",
            saved.pages_failed, saved.pictures_failed
        );
    }
    if saved.pictures_missing > 0 {
        println!(
            "  {} pictures are missing: {} would not send them. Run this again later to \
             add them; nothing else is downloaded again.",
            saved.pictures_missing,
            saved.refused_by.as_deref().unwrap_or("the server")
        );
    }
    Ok(())
}

fn copy(file: &Path, to: Option<&Path>) -> CliResult {
    let drives = xwa_fetch::drives::removable();
    let (card, drive) = match to {
        Some(dir) => (
            dir.to_path_buf(),
            drives.iter().find(|d| dir.starts_with(&d.mount)),
        ),
        None => match drives.as_slice() {
            [one] => (one.mount.clone(), Some(one)),
            [] => return Err("no SD card found; insert one or pass --to with a folder".into()),
            many => {
                for d in many {
                    println!("{}", d.label());
                }
                return Err("several removable drives found; pass --to with the one to use".into());
            }
        },
    };
    let dir = xwa_fetch::drives::archive_dir(&card);
    let mut progress = Progress::new();
    let result = xwa_fetch::drives::copy(file, &dir, drive, &mut |p| {
        transfer_progress(&mut progress, p);
        true
    });
    progress.clear();
    println!("copied to {}", result?.display());
    Ok(())
}

/// Picks the reader by the file's signature.
fn info(path: &Path, decompress: bool) -> CliResult {
    let mut magic = [0u8; 8];
    let n = std::fs::File::open(path)?.read(&mut magic)?;
    if magic[..n].starts_with(&xwa_format::MAGIC) {
        xwa_info(path)
    } else if magic[..n].starts_with(&[0x5A, 0x49, 0x4D, 0x04]) {
        Ok(inspect(path, decompress)?)
    } else {
        Err(format!("{} is neither a ZIM nor an XWA file", path.display()).into())
    }
}

fn feature_names(bits: u32, names: &[(u32, &str)]) -> String {
    let mut out: Vec<String> = names
        .iter()
        .filter(|(b, _)| bits & b != 0)
        .map(|(_, n)| n.to_string())
        .collect();
    let known = names.iter().fold(0, |acc, (b, _)| acc | b);
    if bits & !known != 0 {
        out.push(format!("unknown {:#x}", bits & !known));
    }
    if out.is_empty() {
        "none".into()
    } else {
        out.join(", ")
    }
}

fn xwa_info(path: &Path) -> CliResult {
    let a = Xwa::open(path)?;
    let sb = a.superblock();
    println!(
        "XWA {}.{}  {:?} profile, {:?} text{}  {:.1} MB",
        sb.version_major,
        sb.version_minor,
        sb.profile,
        sb.text_codec,
        if a.has_dictionary() {
            " with dictionary"
        } else {
            ""
        },
        mb(sb.file_size)
    );
    let req = [
        (required::ZSTD_TEXT, "zstd text"),
        (required::MATH, "math"),
        (required::LINE_ART, "line art"),
        (required::JPEG, "JPEG"),
    ];
    let opt = [
        (optional::FONT, "font"),
        (optional::WORD_INDEX, "word index"),
        (optional::POPULARITY, "popularity"),
        (optional::HD_IMAGES, "HD images"),
    ];
    println!("  requires: {}", feature_names(sb.required_features, &req));
    println!("  optional: {}", feature_names(sb.optional_features, &opt));
    println!(
        "  {} articles, {} chunks of {} bytes, {} images{}",
        a.article_count(),
        a.chunk_count(),
        a.chunk_size(),
        a.image_count(),
        a.glyph_count()
            .map_or(String::new(), |g| format!(", {g} math glyphs"))
    );
    println!("  {} folding rules for search", a.fold_entries());
    if let Some(font) = a.font()? {
        println!("  {} glyphs in the fallback font", font.glyphs.len());
    }
    for style in &FontStyle::ALL[1..] {
        if let Some(font) = a.styled_font(*style)? {
            println!("  {} {} glyphs", font.glyphs.len(), style_word(*style));
        }
    }
    if let Some(days) = a.days()? {
        let found = days.iter().flatten().count();
        println!("  an article for {found} of the 366 days of the year");
    }
    println!("sections:");
    let mut sections = sb.sections.clone();
    sections.sort_by_key(|s| s.offset);
    for s in sections {
        println!(
            "  {:<13} at {:>12}  {:>12} bytes  crc {:08x}",
            reader::section_name(s.kind),
            s.offset,
            s.length,
            s.crc32
        );
    }
    println!("metadata:");
    for (k, v) in a.meta() {
        println!("  {k}: {v}");
    }
    Ok(())
}

/// Throttled progress on stderr, only when it is a terminal. Each update
/// rewrites the line, padding with spaces over what was there: Windows'
/// console does not always understand terminal escape codes.
struct Progress {
    enabled: bool,
    last: Instant,
    /// Characters on the progress line now.
    shown: usize,
}

impl Progress {
    fn new() -> Self {
        Self {
            enabled: std::io::stderr().is_terminal(),
            last: Instant::now(),
            shown: 0,
        }
    }

    fn update(&mut self, stage: &str, done: u64, total: u64) {
        if !self.enabled || (self.last.elapsed() < Duration::from_millis(100) && done < total) {
            return;
        }
        self.last = Instant::now();
        let pct = if total == 0 {
            100.0
        } else {
            done as f64 * 100.0 / total as f64
        };
        self.show(&format!("{stage}: {pct:.0}%"));
    }

    /// Shows a line as it is.
    fn say(&mut self, line: &str) {
        if self.enabled && self.last.elapsed() >= Duration::from_millis(100) {
            self.last = Instant::now();
            self.show(line);
        }
    }

    fn show(&mut self, line: &str) {
        eprint!("{}", overwrite(line, self.shown));
        let _ = std::io::stderr().flush();
        self.shown = line.chars().count();
    }

    fn clear(&mut self) {
        if self.shown > 0 {
            eprint!("{}\r", overwrite("", self.shown));
            self.shown = 0;
        }
    }
}

/// `line` from the start of the current line, with spaces over the rest
/// of the `shown` characters already there.
fn overwrite(line: &str, shown: usize) -> String {
    let pad = shown.saturating_sub(line.chars().count());
    format!("\r{line}{}", " ".repeat(pad))
}

struct FlashArgs<'a> {
    list: bool,
    project: Option<&'a str>,
    tag: Option<&'a str>,
    file: Option<&'a Path>,
    any_firmware: bool,
    slot: Option<usize>,
    /// Repair first, as the model given (if one is).
    repair: Option<Option<xwa_flash::Model>>,
    port: Option<&'a str>,
}

/// The project named on the command line, or this app's own.
fn project(id: Option<&str>) -> Result<&'static xwa_flash::release::Project, String> {
    use xwa_flash::release::{PROJECTS, Project};
    match id {
        None => Ok(&PROJECTS[0]),
        Some(id) => Project::find(id).ok_or_else(|| {
            let ids: Vec<_> = PROJECTS.iter().map(|p| p.id).collect();
            format!("no firmware project {id}; there are {}", ids.join(", "))
        }),
    }
}

/// A release of `project`: the one tagged `tag`, else the latest.
fn choose_release(
    project: &xwa_flash::release::Project,
    tag: Option<&str>,
) -> Result<xwa_flash::release::Release, Box<dyn Error>> {
    let releases = project.releases()?;
    let chosen = match tag {
        Some(tag) => releases.iter().find(|r| r.tag == tag),
        None => xwa_flash::release::latest(&releases),
    };
    let r = chosen.cloned().ok_or_else(|| match tag {
        Some(t) => format!("{} has no release {t}", project.repo),
        None => format!("{} has no releases yet", project.repo),
    })?;
    Ok(r)
}

/// The firmware file at `path`, checked.
fn firmware_file(path: &Path) -> Result<xwa_flash::device::Source, Box<dyn Error>> {
    let data = std::fs::read(path)?;
    let info = xwa_flash::image::check(&data)?;
    println!(
        "{}: firmware for the {}{}",
        path.display(),
        info.chip.name(),
        info.app
            .map(|a| format!(", {}", a.label()))
            .unwrap_or_default()
    );
    Ok(xwa_flash::device::Source::File(data))
}

/// The reader to use: the one on `port`, or the only one connected.
fn choose_port(port: Option<&str>) -> Result<xwa_flash::device::Port, String> {
    let ports = xwa_flash::device::ports();
    match (port, ports.as_slice()) {
        (Some(name), _) => ports
            .iter()
            .find(|p| p.name == name)
            .cloned()
            .ok_or_else(|| format!("no Xteink reader on {name}")),
        (None, [one]) => Ok(one.clone()),
        (None, []) => Err("no reader is connected: connect it by USB and switch it on".into()),
        (None, _) => Err("more than one reader is connected: choose one with --port".into()),
    }
}

/// Shows a firmware [`Stage`](xwa_flash::device::Stage) on the progress line.
fn show_stage(progress: &mut Progress, stage: xwa_flash::device::Stage) {
    use xwa_flash::device::{Part, Stage};
    let what = |part: Part| match part {
        Part::Firmware(slot) => format!("slot {}", slot + 1),
        Part::Bootloader => "the bootloader".into(),
    };
    match stage {
        Stage::Connecting => progress.update("connecting", 0, 1),
        Stage::Downloading(part, done, total) => {
            progress.update(&format!("downloading for {}", what(part)), done, total)
        }
        Stage::Writing(part, f) => progress.update(
            &format!("writing {}", what(part)),
            (f * 1000.0) as u64,
            1000,
        ),
        Stage::Verifying(part) => progress.update(&format!("verifying {}", what(part)), 1, 1),
        Stage::Restarting => progress.update("restarting", 1, 1),
    }
}

/// What to do once firmware is written on a reader that cannot be restarted
/// over USB (the X4 Pro).
const UNPLUG: &str =
    "Unplug the USB cable, plug it in again, and hold the power button until the reader starts.";

fn flash(args: &FlashArgs) -> CliResult {
    use xwa_flash::device::{self, Source};
    use xwa_flash::{Error as FlashError, Model, image};

    let project = project(args.project)?;
    if args.list {
        let releases = project.releases().unwrap_or_else(|e| {
            println!("No releases: {e}");
            Vec::new()
        });
        if releases.is_empty() {
            println!("No releases of {} to install.", project.repo);
        }
        for r in &releases {
            let has = |m: Model| {
                if project.firmware(r, m).is_some() {
                    "yes"
                } else {
                    "no"
                }
            };
            println!(
                "{}  {}{}  X4/X3: {}  X4 Pro: {}",
                r.tag,
                r.date(),
                if r.prerelease { "  (pre-release)" } else { "" },
                has(Model::X4),
                has(Model::X4Pro)
            );
        }
        if args.project.is_none() {
            let others: Vec<_> = xwa_flash::release::PROJECTS[1..]
                .iter()
                .map(|p| format!("{} ({})", p.id, p.name))
                .collect();
            println!("Other firmware (--project): {}", others.join(", "));
        }
        match device::ports().as_slice() {
            [] => println!("No reader is connected by USB."),
            ports => {
                for p in ports {
                    println!("Reader connected on {}", p.name);
                }
            }
        }
        return Ok(());
    }
    if !project.reads_xwa && !args.any_firmware {
        return Err(format!(
            "{} cannot open XWA archives; pass --any-firmware to install it anyway",
            project.name
        )
        .into());
    }
    let source = match args.file {
        Some(path) => firmware_file(path)?,
        None => {
            let r = choose_release(project, args.tag)?;
            println!("{} {} ({})", project.name, r.tag, r.date());
            Source::Release(project, r)
        }
    };
    let port = choose_port(args.port)?;
    let mut progress = Progress::new();
    let label = |a: &Option<image::AppDesc>| {
        a.as_ref()
            .map(image::AppDesc::label)
            .unwrap_or_else(|| "firmware".into())
    };
    if let Some(model) = args.repair {
        let done = device::repair(&port, model, &source, &mut |stage| {
            show_stage(&mut progress, stage);
            true
        })?;
        progress.clear();
        println!(
            "Repaired the {}: it is laid out as it came, with {} installed.",
            done.model.name(),
            label(&done.firmware)
        );
        println!(
            "The start of its flash as it was is kept in {}",
            done.kept.display()
        );
        if !done.restarts {
            println!("{UNPLUG}");
        }
        return Ok(());
    }
    let installed = device::install(&port, &source, args.slot, &mut |stage| {
        show_stage(&mut progress, stage);
        true
    })
    .map_err(|e| -> Box<dyn Error> {
        match e {
            FlashError::ChooseSlot([first, second]) => format!(
                "the reader has dual boot (two firmwares): choose the slot with --slot 1 \
                 (now {first}) or --slot 2 (now {second})"
            )
            .into(),
            FlashError::Layout { chip, why, .. } => format!(
                "{why}. `xwa-tool flash --repair` lays it out again as it came and installs \
                 the firmware{}",
                match Model::with_chip(chip) {
                    [one] => format!(" (it is an {})", one.name()),
                    _ => " (add --device x4 or --device x3)".into(),
                }
            )
            .into(),
            e => e.into(),
        }
    })?;
    progress.clear();
    println!(
        "Installed {} on the {} (in slot {}; it had {}).",
        label(&installed.firmware),
        installed.model.name(),
        installed.slot + 1,
        label(&installed.previous)
    );
    if installed.dual {
        println!(
            "It starts from now on; hold {} while the reader starts to switch to the other \
             firmware.",
            xwa_flash::dualboot::button(installed.model)
        );
    }
    if !installed.restarts {
        println!("{UNPLUG}");
    }
    Ok(())
}

/// What `--first` or `--second` names: `None` to keep the slot's firmware.
fn slot_source(spec: &str) -> Result<Option<xwa_flash::device::Source>, Box<dyn Error>> {
    use xwa_flash::device::Source;
    use xwa_flash::release::Project;
    if spec.eq_ignore_ascii_case("keep") {
        return Ok(None);
    }
    let (id, tag) = match spec.split_once('@') {
        Some((id, tag)) => (id, Some(tag)),
        None => (spec, None),
    };
    if let Some(project) = Project::find(id) {
        let r = choose_release(project, tag)?;
        println!("{} {} ({})", project.name, r.tag, r.date());
        return Ok(Some(Source::Release(project, r)));
    }
    let path = Path::new(spec);
    if path.is_file() {
        return Ok(Some(firmware_file(path)?));
    }
    Err(format!(
        "{spec} is neither `keep`, a firmware project ({}) nor a firmware file",
        xwa_flash::release::PROJECTS
            .iter()
            .map(|p| p.id)
            .collect::<Vec<_>>()
            .join(", ")
    )
    .into())
}

fn dual_boot(action: DualBootAction) -> CliResult {
    use xwa_flash::device::{self, Restored};
    use xwa_flash::dualboot;

    match action {
        DualBootAction::Status { port } => {
            let port = choose_port(port.as_deref())?;
            let reader = device::inspect(&port)?;
            println!("{} on {}", reader.model.name(), port.name);
            let button = dualboot::button(reader.model);
            if !reader.can_dual_boot() {
                println!("Dual boot: works only on the X4 and X4 Pro");
            } else {
                println!("Dual boot: {}", reader.bootloader.describe());
                if reader.bootloader.is_dual() && !reader.has_current_dual() {
                    println!(
                        "  (`xwa-tool dual-boot install --first keep --second keep` puts this \
                         version's bootloader on, which switches firmware with {button} held)"
                    );
                }
            }
            for (i, slot) in reader.slots.iter().enumerate() {
                let note = match reader.bootloader {
                    dualboot::Bootloader::X4boot if i == 0 => " (starts)".into(),
                    dualboot::Bootloader::X4boot => format!(" (starts with {button} held)"),
                    dualboot::Bootloader::Dual if i != reader.booting => {
                        format!(" (hold {button} as it starts to switch to it)")
                    }
                    dualboot::Bootloader::OtherDual => String::new(),
                    _ if i == reader.booting => " (starts)".into(),
                    _ => String::new(),
                };
                println!("Slot {}: {}{note}", i + 1, slot.label());
            }
            if let Some(path) = reader.kept_bootloader() {
                println!("Its own bootloader is kept in {}", path.display());
            }
        }
        DualBootAction::Install {
            first,
            second,
            port,
        } => {
            let sources = [slot_source(&first)?, slot_source(&second)?];
            let port = choose_port(port.as_deref())?;
            let mut progress = Progress::new();
            let done = device::install_dual(&port, &sources, &mut |stage| {
                show_stage(&mut progress, stage);
                true
            })?;
            progress.clear();
            println!("Dual boot is on.");
            println!("Slot 1 (starts): {}", done.slots[0].label());
            println!("Slot 2: {}", done.slots[1].label());
            println!(
                "Hold {} while the reader starts to switch to the other firmware; it then \
                 starts each time, until you switch back.",
                dualboot::button(done.model)
            );
            if let Some(path) = done.kept {
                println!("The reader's own bootloader is kept in {}", path.display());
            }
            println!(
                "Firmware that updates itself over Wi-Fi writes over the other slot's \
                 firmware; update each with `xwa-tool flash --slot` instead."
            );
            if !done.restarts {
                println!("{UNPLUG}");
            }
        }
        DualBootAction::Remove {
            keep,
            bootloader,
            port,
        } => {
            let file = match &bootloader {
                // Checked against the reader once it is connected.
                Some(path) => Some(std::fs::read(path)?),
                None => None,
            };
            let port = choose_port(port.as_deref())?;
            let mut progress = Progress::new();
            let done = device::remove_dual(&port, keep as usize - 1, file.as_deref(), &mut |s| {
                show_stage(&mut progress, s);
                true
            })?;
            progress.clear();
            println!("Dual boot is off; the reader starts {}.", done.kept.label());
            match done.bootloader {
                Restored::Own(path) => {
                    println!("Its own bootloader is back on (from {}).", path.display())
                }
                Restored::File => println!("The bootloader from the file is on."),
                Restored::Plain => {
                    println!("ESP-IDF's bootloader is on (its own was not kept on this computer).")
                }
            }
            if !done.restarts {
                println!("{UNPLUG}");
            }
        }
    }
    Ok(())
}

fn download_fonts(cache: Option<PathBuf>) -> CliResult {
    let cache = cache
        .or_else(Fonts::default_cache)
        .ok_or("no cache folder for fonts; pass --font-cache")?;
    let mut progress = Progress::new();
    let n = xwa_convert::download_all_fonts(&Fonts::new(cache.clone()), &mut |done, total| {
        progress.update("downloading fonts", done, total);
        true
    })?;
    progress.clear();
    match n {
        0 => println!("Every Noto font is already kept in {}.", cache.display()),
        n => println!("Downloaded {n} Noto fonts to {}.", cache.display()),
    }
    Ok(())
}

/// What building the fallback font did, as `convert` reports it.
fn print_fallback_font(f: &xwa_convert::fallback::Report) {
    println!(
        "  fallback font: {} glyphs ({:.1} MB) from {}{}",
        f.glyphs,
        mb(f.bytes as u64),
        if f.fonts.is_empty() {
            "no font".to_string()
        } else {
            f.fonts.join(", ")
        },
        if f.missing > 0 {
            format!("; {} characters have no glyph", f.missing)
        } else {
            String::new()
        }
    );
    let (rare, bytes) = f.rare;
    if rare > 0 {
        println!(
            "  rare characters: {rare} of those are in the fonts for rare characters; \
             converting with `--rare-characters` would draw them, adding about {}",
            size_words(bytes)
        );
    }
    for s in f.styled.iter().filter(|s| s.glyphs + s.synthesised > 0) {
        let word = style_word(s.style);
        println!(
            "  {}: {} glyphs ({} KB){}",
            s.style.section_name(),
            s.glyphs,
            s.bytes.div_ceil(1000),
            if s.synthesised > 0 {
                format!(
                    "; the e-reader synthesises the {} other characters drawn {word} (no {word} font)",
                    s.synthesised
                )
            } else {
                String::new()
            }
        );
    }
    // One line per reason: offline, every font fails the same way.
    let mut reasons: Vec<(&str, Vec<&str>)> = Vec::new();
    for (family, why) in &f.failed {
        match reasons.iter_mut().find(|(w, _)| *w == why.as_str()) {
            Some((_, families)) => families.push(family),
            None => reasons.push((why, vec![family])),
        }
    }
    for (why, families) in reasons {
        let names = if families.len() > 3 {
            format!(
                "{} and {} more",
                families[..3].join(", "),
                families.len() - 3
            )
        } else {
            families.join(", ")
        };
        println!("  fallback font: could not get {names}: {why}");
    }
}

fn complete_font(path: &Path, cache: Option<PathBuf>, rare: bool) -> CliResult {
    let fonts = Fonts::new(
        cache
            .or_else(Fonts::default_cache)
            .ok_or("no cache folder for fonts; pass --font-cache")?,
    );
    let archive = Xwa::open(path)?;
    let chars = match archive.font_chars()? {
        Some(chars) => chars,
        None => {
            // Made before archives listed their characters: read the text.
            let mut progress = Progress::new();
            let chars = archive.scan_font_chars(&mut |done, total| {
                progress.update("reading the text", done, total)
            })?;
            progress.clear();
            chars
        }
    };
    let status = xwa_convert::font_status(&archive, &chars)?;
    drop(archive);
    let adding_rare = rare && !status.rare;
    if status.complete() && !(adding_rare && status.rare_chars > 0) {
        if status.rare {
            println!("The fallback font has every glyph its fonts can give; nothing to do.");
        } else {
            println!("The fallback font has every glyph the Noto fonts can give; nothing to do.");
            if status.rare_chars > 0 && !rare {
                println!(
                    "{} characters are in the fonts for rare characters; \
                     `--rare-characters` adds them (about {} to the file).",
                    status.rare_chars,
                    size_words(status.rare_bytes)
                );
            }
        }
        return Ok(());
    }
    if adding_rare {
        println!(
            "{} characters lack a glyph the Noto fonts have, {} bold or italic glyphs, \
             and {} rare characters (about {} to the file); getting them",
            status.missing,
            status.missing_styled,
            status.rare_chars,
            size_words(status.rare_bytes)
        );
    } else {
        println!(
            "{} characters lack a glyph, and {} bold or italic glyphs; getting them",
            status.missing, status.missing_styled
        );
    }
    let mut progress = Progress::new();
    let report = xwa_convert::rebuild_font(path, &chars, &fonts, rare, &mut |p| {
        progress.update("getting fonts", p.done, p.total);
        true
    })?;
    progress.clear();
    print_fallback_font(&report);
    let after = xwa_convert::font_status(&Xwa::open(path)?, &chars)?;
    if after.complete() {
        println!("done: {} now has every glyph it needs", path.display());
        Ok(())
    } else {
        Err(format!(
            "{} characters and {} bold or italic glyphs are still missing",
            after.missing, after.missing_styled
        )
        .into())
    }
}

/// Why the characters FONT lacks are missing, for `verify`.
fn print_lacking(archive: &Xwa, chars: &[char]) {
    if chars.is_empty() {
        println!("  every character of the text has a glyph");
        return;
    }
    use xwa_convert::fallback;
    let rare = archive.meta_value(fallback::RARE_META) == Some("yes");
    let language = archive.meta_value("language");
    let l = if rare {
        // Its fonts include those for rare characters.
        fallback::lacking(chars, &fallback::fonts(language, true), &[])
    } else {
        fallback::lacking(
            chars,
            &fallback::fonts(language, false),
            &fallback::rare_catalogue(),
        )
    };
    let sample = |chars: &[char]| -> String {
        let shown: String = chars.iter().take(24).collect();
        if shown.is_empty() {
            String::new()
        } else {
            format!(": {shown}")
        }
    };
    println!(
        "  {} characters of the text that the e-reader's fonts lack have no glyph in it:",
        chars.len()
    );
    if !l.in_noto.is_empty() {
        println!(
            "    {} are in a Noto font; `xwa-tool complete-font` adds them{}",
            l.in_noto.len(),
            sample(&l.in_noto)
        );
    }
    let ideographs = |n: usize| {
        if n > 0 {
            format!(" ({n} of them rare CJK ideographs, of Unicode's extensions B to J)")
        } else {
            String::new()
        }
    };
    if !l.in_rare.is_empty() {
        println!(
            "    {} are in the fonts for rare characters{}; \
             `xwa-tool complete-font --rare-characters` adds them, about {} to the file{}",
            l.in_rare.len(),
            ideographs(l.rare_ideographs),
            size_words(l.rare_bytes),
            sample(&l.in_rare)
        );
    }
    if !l.not_in_noto.is_empty() {
        println!(
            "    {} are in no font xwa-tool draws from{}{}",
            l.not_in_noto.len(),
            ideographs(l.unknown_ideographs),
            sample(&l.not_in_noto)
        );
    }
    if !l.no_character.is_empty() {
        println!(
            "    {} are code points no font draws (not assigned in Unicode, private use, or controls){}",
            l.no_character.len(),
            sample(&l.no_character)
        );
    }
}

fn verify(path: &Path) -> CliResult {
    let t = Instant::now();
    let a = Xwa::open(path)?;
    let mut progress = Progress::new();
    let report = a.verify(&mut |stage, done, total| progress.update(stage, done, total));
    progress.clear();
    let r = report?;
    println!(
        "{} articles ({:.1} MB of text in {} chunks), {} links, {} formulas",
        r.articles,
        mb(r.text_bytes),
        r.chunks,
        r.links,
        r.formulas
    );
    if r.anchor_links > 0 {
        println!(
            "{} links to sections of other articles: {} lead to their section, {} to the top (no such place)",
            r.anchor_links,
            r.anchor_links_found,
            r.anchor_links - r.anchor_links_found
        );
    }
    if r.font_glyphs > 0 || !r.without_glyph.is_empty() {
        let styled: String = FontStyle::ALL[1..]
            .iter()
            .zip(r.styled_glyphs)
            .filter(|&(_, n)| n > 0)
            .map(|(s, n)| format!(", {n} {}", style_word(*s)))
            .collect();
        println!("fallback font: {} glyphs{styled}", r.font_glyphs);
        print_lacking(&a, &r.without_glyph);
    }
    if r.listed_places > 0 {
        println!(
            "{} named places listed in articles; {} headings repeat an earlier one's text",
            r.listed_places, r.repeated_headings
        );
    }
    println!(
        "{} images ({:.1} MB), {} titles ({} redirects); checked in {:.1}s",
        r.images,
        mb(r.image_bytes),
        r.title_entries,
        r.redirects,
        t.elapsed().as_secs_f64()
    );
    if r.ok() {
        println!("OK: no problems found");
        return Ok(());
    }
    for p in &r.problems {
        println!("problem: {p}");
    }
    if r.problem_count > r.problems.len() as u64 {
        println!("... and {} more", r.problem_count - r.problems.len() as u64);
    }
    Err(format!("{} problems found", r.problem_count).into())
}

fn dump_cmd(args: &DumpArgs) -> CliResult {
    let a = Xwa::open(&args.file)?;
    let title_of = |id: u32| a.title(id).ok();
    let id = if let Some(id) = args.id {
        Some(id)
    } else if let Some(title) = &args.title {
        let key = a.search_key(title);
        let hits = a.search(title, 1000)?;
        let mut exact: Vec<_> = hits
            .iter()
            .filter(|h| a.search_key(&h.display) == key)
            .collect();
        exact.sort_by_key(|h| h.flags & title_index::FLAG_REDIRECT);
        match exact.first() {
            Some(h) => Some(h.article),
            None => return Err(format!("no article titled {title:?}").into()),
        }
    } else {
        None
    };
    if let Some(id) = id {
        let mut article = a.article(id)?;
        // Show links to places in other articles by their section number.
        for_each_link_mut(&mut article, &mut |target, place| {
            if let Place::Anchor(hash) = *place
                && let Ok(Some(n)) = a.find_place(target, hash)
            {
                *place = Place::Section(n);
            }
        });
        let rec = a.article_record(id)?;
        println!(
            "article {id}: chunk {} offset {}, {} chunk(s), flags {:#06x}, popularity {}",
            rec.first_chunk, rec.offset_in_chunk, rec.chunk_count, rec.flags, rec.popularity
        );
        print!("{}", xwa_format::text::article_text(&article, &title_of));
        if let Some(page) = &args.formulas {
            let glyphs = a
                .math_glyphs()?
                .ok_or("this archive has no drawn formulas")?;
            let mut html = format!(
                "<!DOCTYPE html><meta charset=utf-8><title>{}</title><body style=\"font: 16px serif\">",
                article.title.replace('&', "&amp;").replace('<', "&lt;")
            );
            let mut n = 0;
            xwa_format::content::walk_refs(&article, &mut |r| {
                if let xwa_format::content::Ref::Formula(f) = r {
                    n += 1;
                    let svg = xwa_format::math_svg::formula_svg(f, &glyphs, 24.0);
                    html.push_str(&format!("<p>{n}. {svg}</p>"));
                }
            });
            std::fs::write(page, html)?;
            println!("wrote {n} formulas to {}", page.display());
        }
        return Ok(());
    }
    if let Some(prefix) = &args.search {
        let hits = if args.popular {
            a.search_popular(prefix, args.limit)?
        } else {
            a.search(prefix, args.limit)?
        };
        eprintln!(
            "{} results, {} title index blocks read",
            hits.len(),
            a.index_block_reads()
        );
        for h in hits {
            if h.flags & title_index::FLAG_REDIRECT != 0 {
                let target = title_of(h.article).unwrap_or_default();
                let section = match h.anchor {
                    Some(hash) => match a.find_place(h.article, hash)? {
                        Some(n) => format!(" §{n}"),
                        None => format!(" §#{hash:08x} (not found)"),
                    },
                    None => String::new(),
                };
                println!(
                    "{:>9} {:>3}  {} -> {target}{section}",
                    h.article, h.popularity, h.display
                );
            } else {
                println!("{:>9} {:>3}  {}", h.article, h.popularity, h.display);
            }
        }
        return Ok(());
    }
    let image = args.image.expect("clap requires one of the options");
    let (rec, data) = a.image(image)?;
    println!(
        "image {image}: {}x{}, encoding {}, kind {}, flags {:#x}, {} bytes",
        rec.width, rec.height, rec.encoding, rec.kind, rec.flags, rec.size
    );
    if let Some(out) = &args.out {
        let pgm = out
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("pgm"));
        if pgm && rec.encoding == image_encoding::LINE_ART {
            std::fs::write(out, la2::decode(&data)?.to_pgm())?;
        } else {
            std::fs::write(out, &data)?;
        }
        println!("wrote {}", out.display());
    }
    Ok(())
}

fn mb(bytes: u64) -> f64 {
    bytes as f64 / 1e6
}

/// A size in kilobytes or megabytes, for estimates.
fn size_words(bytes: u64) -> String {
    if bytes < 1_000_000 {
        format!("{} KB", bytes.div_ceil(1000))
    } else {
        format!("{:.1} MB", mb(bytes))
    }
}

fn inspect(path: &Path, decompress: bool) -> xwa_zim::Result<()> {
    let zim = Archive::open(path)?;
    let h = zim.header();
    println!(
        "ZIM {}.{}  entries {}  clusters {}",
        h.major_version, h.minor_version, h.entry_count, h.cluster_count
    );
    for name in ["Title", "Language", "Date", "Flavour", "Scraper"] {
        if let Some(v) = zim.metadata(name)? {
            println!("  {name}: {}", String::from_utf8_lossy(&v));
        }
    }
    let mut by_mime: BTreeMap<String, u64> = BTreeMap::new();
    let mut redirects = 0u64;
    zim.for_each_entry(|e| {
        match zim.mime_type(&e) {
            Some(m) => {
                *by_mime
                    .entry(m.split(';').next().unwrap_or(m).to_string())
                    .or_default() += 1
            }
            None => redirects += 1,
        }
        Ok(())
    })?;
    println!("entries by type:");
    let mut sorted: Vec<_> = by_mime.into_iter().collect();
    sorted.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    for (mime, n) in sorted {
        println!("  {n:>9}  {mime}");
    }
    println!("  {redirects:>9}  (redirects)");
    let mut stats: HashMap<&str, (u64, u64)> = HashMap::new();
    let mut windows: BTreeMap<u64, u64> = BTreeMap::new();
    let (mut dec_total, mut dec_max, mut dec_n) = (0u64, 0u64, 0u64);
    let t = Instant::now();
    for c in 0..zim.cluster_count() {
        let info = zim.cluster_info(c)?;
        let name = match info.compression {
            Compression::None => "uncompressed",
            Compression::Zstd => "zstd",
            Compression::Xz => "xz",
        };
        let s = stats.entry(name).or_default();
        s.0 += 1;
        s.1 += info.stored_size;
        if let Some(w) = info.zstd_window {
            *windows.entry(w).or_default() += 1;
        }
        if decompress && info.compression != Compression::None {
            let len = zim.cluster(c)?.decompressed_len() as u64;
            dec_total += len;
            dec_max = dec_max.max(len);
            dec_n += 1;
        }
    }
    println!("clusters:");
    for (name, (n, bytes)) in &stats {
        println!(
            "  {name:>12}: {n:>6} clusters, {:>10.1} MB stored",
            mb(*bytes)
        );
    }
    for (w, n) in &windows {
        println!(
            "  zstd frames declaring a {:.0} KB window: {n}",
            *w as f64 / 1024.0
        );
    }
    if decompress && dec_n > 0 {
        println!(
            "  compressed clusters decompress to {:.2} MB on average (max {:.2} MB); {:.0} MB/s here including disk reads",
            mb(dec_total) / dec_n as f64,
            mb(dec_max),
            mb(dec_total) / t.elapsed().as_secs_f64()
        );
    }
    Ok(())
}

fn title_index_cmd(path: &Path, queries: &[String]) -> xwa_zim::Result<()> {
    let zim = Archive::open(path)?;
    let t = Instant::now();
    // Articles get ids in path order; redirects point at them.
    let mut article_ids: HashMap<u32, u32> = HashMap::new();
    let mut articles: Vec<(u32, String)> = Vec::new();
    let mut redirects: Vec<(String, u32)> = Vec::new();
    zim.for_each_entry(|e| {
        let content_ns = e.namespace == b'C' || e.namespace == b'A';
        if !content_ns || e.path.starts_with('_') {
            return Ok(());
        }
        match e.target {
            Target::Redirect(to) => redirects.push((e.display_title().to_string(), to)),
            Target::Blob { .. }
                if zim
                    .mime_type(&e)
                    .is_some_and(|m| m.starts_with("text/html")) =>
            {
                article_ids.insert(e.index, articles.len() as u32);
                articles.push((e.index, e.display_title().to_string()));
            }
            Target::Blob { .. } => {}
        }
        Ok(())
    })?;
    let mut entries: Vec<TitleEntry> = articles
        .iter()
        .enumerate()
        .map(|(id, (_, t))| TitleEntry::new(t.clone(), id as u32, false))
        .collect();
    let (mut dropped, mut dangling) = (0usize, 0usize);
    for (title, to) in &redirects {
        // Follow redirect chains to an article.
        let mut target = *to;
        let mut id = None;
        for _ in 0..8 {
            if let Some(&a) = article_ids.get(&target) {
                id = Some(a);
                break;
            }
            match zim.entry(target)?.target {
                Target::Redirect(next) => target = next,
                Target::Blob { .. } => break,
            }
        }
        let Some(id) = id else {
            dangling += 1;
            continue;
        };
        if search_key(title) == search_key(&articles[id as usize].1) {
            dropped += 1;
            continue;
        }
        entries.push(TitleEntry::new(title.clone(), id, true));
    }
    let idx = title_index::build(entries);
    let n = idx.entry_count;
    let bytes = idx.leaves.len() + idx.inner.len();
    println!(
        "articles {}, redirects {} ({} dropped as case/accent duplicates, {} dangling)",
        articles.len(),
        redirects.len(),
        dropped,
        dangling
    );
    println!(
        "index: {n} entries in {} leaf + {} inner blocks ({} levels) = {:.2} MB, {:.1} bytes/entry, built in {:.1}s",
        idx.leaf_blocks(),
        idx.inner_blocks(),
        idx.levels,
        mb(bytes as u64),
        idx.leaves.len() as f64 / n.max(1) as f64,
        t.elapsed().as_secs_f64()
    );
    let reader = idx.reader();
    for q in queries {
        match reader.prefix(q, 8) {
            Ok(hits) => {
                println!("query {q:?}:");
                for h in hits {
                    let kind = if h.flags & title_index::FLAG_REDIRECT != 0 {
                        " (redirect)"
                    } else {
                        ""
                    };
                    println!(
                        "  {} -> {}{kind}",
                        h.display, articles[h.article as usize].1
                    );
                }
            }
            Err(e) => println!("query {q:?} failed: {e:?}"),
        }
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn progress_lines_cover_the_longer_line_before_them() {
    assert_eq!(overwrite("images: 16%", 0), "\rimages: 16%");
    // "reading the ZIM directory: 100%" is longer: the rest becomes spaces.
    let before = "reading the ZIM directory: 100%".len();
    let out = overwrite("images: 16%", before);
    assert_eq!(out.len(), 1 + before);
    assert!(out.ends_with("16%                    "));
    assert!(!out.contains('\x1b'));
}

/// How a style is named in output.
fn style_word(style: FontStyle) -> &'static str {
    match style {
        FontStyle::Regular => "regular",
        FontStyle::Bold => "bold",
        FontStyle::Italic => "italic",
        FontStyle::BoldItalic => "bold italic",
    }
}
