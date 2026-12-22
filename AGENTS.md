# xwa-tool agent guide

xwa-tool converts Kiwix ZIM archives into XWA archives for Xteink e-readers
running the CPR-vCodex wiki firmware (`EpicDomi/cpr-vcodex-wiki-x4pro`). The
X4 Pro (ESP32-S3, 8 MB PSRAM) is the primary target; the X4/X3 (ESP32-C3,
about 380 KB RAM, no PSRAM) are supported through the compact profile.

## Layout

- `crates/xwa-zim`: ZIM reader, and writer (`writer.rs`).
- `crates/xwa-format`: XWA format reference implementation: content
  encoding, title index, archive writer, reader and verifier.
- `crates/xwa-convert`: ZIM to XWA conversion (HTML extraction, link
  resolution, the parallel pipeline), shared by the CLI and the GUI.
- `crates/xwa-fetch`: Kiwix library catalog (OPDS), downloads (Metalink,
  resume, SHA-256), removable drives and copying to them, and sharper
  diagrams from Wikimedia (`wikimedia.rs`).
- `crates/xwa-wiki`: downloads wikis that are not in the Kiwix library from
  their own sites, through MediaWiki's API, as ZIM files: finding the wiki
  from an address (`site.rs`), `robots.txt` (`robots.rs`), patience and pace
  (`net.rs`), pages one at a time and their pictures alongside
  (`fetch.rs`), the `.part` file it resumes from (`store.rs`), and the ZIM
  (`html.rs` rewrites links and pictures only, `pack.rs`). What a wiki's
  markup means (Fandom's infoboxes, galleries, tabs) is the converter's
  business (`xwa-convert/src/html.rs`), so that improving it needs no new
  download. See `docs/wikis.md`.
- `crates/xwa-flash`: installs firmware on the e-reader over USB
  (espflash): firmware image checks (`image.rs`), the Xteink partition
  layouts and OTA data (`layout.rs`), GitHub releases and the firmware
  projects they come from (`release.rs`), dual boot on the X4 and X4
  Pro (`dualboot.rs`), and the reader itself (`device.rs`). Installing writes
  only the app slot not in use and then the OTA data. Dual boot also writes
  the bootloader, last, from `bootloader/` (ESP-IDF projects built
  per reader with `-D XWA_READER=x4|x4pro`: run `build.sh` with ESP-IDF
  5.5.6 after changing them and commit the `.bin` files; CI checks that
  they match). See `docs/dual-boot.md`.
- `crates/xwa-cli`: the `xwa-tool` command line.
- `crates/xwa-gui`: the `xwa-tool-gui` desktop app (iced), drawn as the
  e-reader: `device.rs` (the cases and keys of each model, and whether the
  window is the device's shape), `eink.rs` (the screen: the firmware's
  Lyra theme sizes, fonts and widgets), `screens.rs` (what each screen
  shows), `app.rs` (state and messages), `library.rs` (the wikis, filters
  and sorts of the library browser), `downloads.rs` (the download queue),
  `graphics.rs` (which renderer draws the window, and starting again
  another way when one fails), `crash.rs` (the crash report and dialog),
  `prefs.rs` (remembered choices), `read/` (reading an archive in the app:
  `layout.rs` lays articles out in pages, as the firmware does, and
  `draw.rs` draws them on a canvas). `XWA_GUI_SCREENS=DIR cargo test -p
  xwa-gui -- --ignored screens` draws every screen of every model into
  `DIR` (`XWA_GUI_ZIM` adds a real ZIM, `XWA_GUI_XWA` an archive to read
  with `XWA_GUI_READ=Title:0,3;Other:1` choosing articles and pages,
  `XWA_GUI_ONLY` picks screens by name).
- `vendor/iced_wgpu`, `vendor/iced_winit`: iced's wgpu renderer and window
  shell with small patches, used through `[patch.crates-io]`: a transparent
  window on Windows, resizing that works on Wayland (KDE), and windows that
  open centred. `vendor/README.md` says what each is; re-apply them when
  iced is upgraded, and change nothing else there.
- `xtask`: repository chores; `cargo xtask licenses` writes the third-party
  notice that ships in every release zip, and `cargo xtask days` writes
  `crates/xwa-convert/data/days.tsv.zst`, each Wikipedia's day articles
  from Wikidata, for the DAYS section; `cargo xtask fonts` writes
  `crates/xwa-convert/data/fonts.tsv.zst`, the Noto fonts on Google Fonts
  (each style's address, SHA-256, coverage) that the fallback FONT and
  FONT_BOLD are drawn from
  (`xwa-convert/src/fallback.rs`; `xwa-fetch/src/fonts.rs` downloads and
  keeps them); `cargo xtask fonts --rare` writes `fonts-rare.tsv.zst` beside
  it, the optional fonts for rare characters (other Noto designs,
  Plangothic's and Sealie's latest releases, NewGardiner and Mallige at
  their newest commits, GNU Unifont), each listed only for what it adds,
  with the mean size of those glyphs for cost estimates. It needs
  api.github.com and github.com (and `git`), and fails, after writing what
  it could, when a source can't be had. `cargo xtask unicode` follows the
  newest Unicode version, and `cargo xtask coverage` reports what it
  assigns that no font draws. `.github/workflows/watch.yml` runs all three
  weekly and opens an issue (or updates the open one) when the data would
  change; bring the data in by running them and committing it.
- `docs/format-spec-v0.md`: the format specification.
- `docs/wikis.md`: how wikis are downloaded from their own sites, and what
  is asked of those.
- `docs/dual-boot.md`: how the dual bootloader works, and how it was worked
  out from the X4 Dualbooter's.

## Rules

- The spec is the contract with the firmware. Change the spec and the
  `xwa-format` code together, and never let the X4/X3 limits of the compact
  profile leak into the X4 Pro's full profile.
- Back size and speed claims with measurements on real ZIMs.
- Keep `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`
  and `cargo test --workspace` passing; CI runs all three on Windows, macOS
  and Linux.
- The GUI targets non-technical users: plain wording, no jargon.
- The app's screen copies the firmware's Lyra theme (CPR-vCodex
  `src/components/themes/lyra/`): keep its sizes, fonts and icons in step
  with the firmware rather than inventing new ones.
- Do not test sharper diagrams against Wikimedia from CI or shared servers:
  point `XWA_TOOL_UPLOADS` at a local stand-in server instead. Likewise,
  test the fallback font with stand-in fonts (KaTeX's) and a prepared
  cache, not against Google Fonts.
- Do not test wiki downloads against real sites from CI: the tests in
  `crates/xwa-wiki/tests` serve a small wiki of their own. Never have it
  ask for more than one page at a time, get round a site that turns
  programs away, or pass for a browser.
- Do not commit, tag, or push unless the user asks.
