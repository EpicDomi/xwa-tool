//! Writing what was downloaded to a ZIM file.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use md5::{Digest, Md5};
use rayon::prelude::*;
use xwa_zim::writer::{Kind, ZimWriter};

use crate::fetch::{Contents, Lacking};
use crate::html::{self, Around, escape, relative};
use crate::net::Net;
use crate::site::language_code;
use crate::store::Store;
use crate::{Error, Options, Progress, Result, Saved, Site, Stage};

const STYLE: &str = "_assets_/style.css";

/// How Kiwix's apps show the pages: the converter needs none of it.
const CSS: &str = "\
body{margin:0 auto;padding:0 1em 2em;max-width:60em;font-family:sans-serif;line-height:1.5}\n\
h1{font-family:serif;font-weight:normal;border-bottom:1px solid #aaa}\n\
img{max-width:100%;height:auto}\n\
table{max-width:100%;border-collapse:collapse}\n\
.wikitable td,.wikitable th{border:1px solid #aaa;padding:.2em .4em}\n\
figure{margin:.5em}figcaption,.thumbcaption{font-size:.9em}\n\
.portable-infobox,.infobox{float:right;clear:right;width:18em;margin:0 0 1em 1em;\
border:1px solid #aaa;padding:.5em;font-size:.9em}\n\
.pi-data{display:flex;gap:.5em}.pi-data-label{flex:0 0 38%;margin:0;font-size:1em}\n\
.wikia-gallery,.gallery{display:flex;flex-wrap:wrap;gap:1em;list-style:none;padding:0}\n\
.wikia-gallery-item,.gallerybox{width:12em!important}\n\
.navbox,.noprint,.toc{display:none}\n\
@media(max-width:40em){.portable-infobox,.infobox{float:none;width:auto;margin:0}}\n\
footer{clear:both;margin-top:2em;border-top:1px solid #aaa;font-size:.9em}\n";

/// A picture's type, by how it starts, if it is one that can be shown.
pub(crate) fn picture_type(data: &[u8]) -> Option<(&'static str, &'static str)> {
    match data {
        [0x89, b'P', b'N', b'G', ..] => Some(("image/png", "png")),
        [0xFF, 0xD8, 0xFF, ..] => Some(("image/jpeg", "jpg")),
        [b'G', b'I', b'F', b'8', ..] => Some(("image/gif", "gif")),
        [
            b'R',
            b'I',
            b'F',
            b'F',
            _,
            _,
            _,
            _,
            b'W',
            b'E',
            b'B',
            b'P',
            ..,
        ] => Some(("image/webp", "webp")),
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn pack(
    net: &Net,
    site: &Site,
    options: Options,
    date: &str,
    contents: &Contents,
    store: &mut Store,
    dest: &Path,
    lacking: Lacking,
    progress: &mut dyn FnMut(Progress) -> bool,
) -> Result<Saved> {
    let path_of = |title: &str| title.replace(' ', "_");
    let pages: Vec<_> = contents
        .pages
        .iter()
        .filter(|p| !lacking.pages.contains(&p.title))
        .collect();
    let mut paths: HashSet<String> = pages.iter().map(|p| path_of(&p.title)).collect();
    paths.extend(contents.redirects.iter().map(|r| path_of(&r.title)));

    // The pictures the pages use, each stored once.
    let mut pictures: HashMap<String, String> = HashMap::new();
    let tmp = dest.with_extension("zim.tmp");
    // Before the writer, so as to go after it: a file still open cannot be
    // removed on Windows.
    let guard = Remove(&tmp);
    let mut zim = ZimWriter::create(
        &tmp,
        &[
            "text/html",
            "text/css",
            "image/png",
            "image/jpeg",
            "image/gif",
            "image/webp",
        ],
    )?;
    let report = |n: usize, progress: &mut dyn FnMut(Progress) -> bool| {
        progress(Progress {
            stage: Stage::Packing,
            pages: (n as u64, pages.len() as u64),
            pictures: (0, 0),
            bytes: 0,
            left: None,
        })
    };
    zim.add(STYLE, "", "text/css", CSS.as_bytes(), Kind::Text)?;
    let mut packed = 0;
    for batch in pages.chunks(256) {
        if !report(packed, progress) {
            return Err(Error::Cancelled);
        }
        packed += batch.len();
        let mut texts = Vec::with_capacity(batch.len());
        for p in batch {
            for w in store
                .pages
                .get(&p.title)
                .map_or(Vec::new(), |s| s.wants.clone())
            {
                if pictures.contains_key(&w.key) {
                    continue;
                }
                let Some(data) = store.picture_data(&w.key)? else {
                    continue;
                };
                let Some((mime, end)) = picture_type(&data) else {
                    continue;
                };
                let hash: String = Md5::digest(w.key.as_bytes())
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect();
                let path = format!("_assets_/{hash}.{end}");
                zim.add(&path, "", mime, &data, Kind::Media)?;
                pictures.insert(w.key, path);
            }
            texts.push((p, store.page_html(&p.title)?.unwrap_or_default()));
        }
        let done: Vec<(String, String)> = texts
            .par_iter()
            .map(|(p, text)| {
                let path = path_of(&p.title);
                let body = html::rewrite(
                    text,
                    &Around {
                        site,
                        path: &path,
                        has_page: &|p| paths.contains(p),
                        picture: &|k| pictures.get(k).cloned(),
                    },
                );
                let html = page(site, &p.title, &path, &body, p.disambiguation);
                (path, html)
            })
            .collect();
        for ((path, html), (p, _)) in done.iter().zip(&texts) {
            zim.add(path, &p.title, "text/html", html.as_bytes(), Kind::Article)?;
        }
    }
    if !report(packed, progress) {
        return Err(Error::Cancelled);
    }
    for r in &contents.redirects {
        let (from, to) = (path_of(&r.title), path_of(&r.to));
        match &r.section {
            // A ZIM's redirects lead to whole pages: one to a section is a
            // page that sends its reader on, as Kiwix's own do it.
            Some(section) if zim.contains(&to) && !zim.contains(&from) => {
                let mut title = String::new();
                escape(&r.title, true, &mut title);
                let mut url = String::new();
                let place = format!("{}#{}", relative(&from, &to), section.replace(' ', "_"));
                escape(&place, true, &mut url);
                let html = format!(
                    "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><title>{title}</title>\
                     <meta http-equiv=\"refresh\" content=\"0;URL='{}'\"></head>\
                     <body><a href=\"{url}\">{title}</a></body></html>",
                    url.replace('\'', "%27")
                );
                zim.add(&from, &r.title, "text/html", html.as_bytes(), Kind::Article)?;
            }
            _ => zim.add_redirect(&from, &r.title, &to),
        }
    }
    zim.set_main_page(&path_of(&site.main_page));
    metadata(net, site, options, date, &mut zim)?;
    let size = zim.finish()?;
    std::fs::rename(&tmp, dest)?;
    std::mem::forget(guard);
    Ok(Saved {
        path: dest.to_path_buf(),
        size,
        pages: pages.len() as u64,
        pages_failed: lacking.pages.len() as u64,
        pictures: pictures.len() as u64,
        pictures_failed: lacking.pictures,
        pictures_missing: lacking.refused,
        refused_by: lacking.refused_by,
    })
}

/// Removes an unfinished file.
struct Remove<'a>(&'a Path);

impl Drop for Remove<'_> {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.0);
    }
}

fn page(site: &Site, title: &str, path: &str, body: &str, disambiguation: bool) -> String {
    let mut name = String::new();
    escape(title, true, &mut name);
    let mut wiki = String::new();
    escape(&site.name, true, &mut wiki);
    let mut license = String::new();
    escape(&site.license, true, &mut license);
    let mut source = String::new();
    let there = relative("", path);
    let there = there.trim_start_matches("./");
    let address = site.article_path.replace("$1", there);
    let address = crate::site::absolute(&address, crate::net::origin(&site.api));
    escape(&address, true, &mut source);
    let style = relative(path, STYLE);
    let mark = if disambiguation {
        "<meta property=\"mw:PageProp/disambiguation\">"
    } else {
        ""
    };
    format!(
        "<!DOCTYPE html>\n<html><head><meta charset=\"utf-8\"><title>{name}</title>\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <link rel=\"stylesheet\" href=\"{style}\"></head>\n<body><h1>{name}</h1>\n\
         <div class=\"mw-parser-output\">{mark}{body}</div>\n\
         <footer>From <a class=\"external\" href=\"{source}\">{wiki}</a>, by its contributors\
         {}{license}.</footer></body></html>\n",
        if license.is_empty() {
            ""
        } else {
            ". Licence: "
        }
    )
}

fn metadata(
    net: &Net,
    site: &Site,
    options: Options,
    date: &str,
    zim: &mut ZimWriter,
) -> Result<()> {
    let license = match (site.license.as_str(), site.license_url.as_str()) {
        (t, "") => t.to_string(),
        ("", u) => u.to_string(),
        (t, u) => format!("{t} ({u})"),
    };
    let tags = format!(
        "_category:other;mediawiki;_pictures:{};_videos:no;_details:yes;_ftindex:no",
        if options.pictures { "yes" } else { "no" }
    );
    for (name, value) in [
        ("Title", site.name.as_str()),
        ("Name", &site.book_name()),
        ("Description", &format!("Every article of {}", site.host())),
        ("Language", language_code(&site.language)),
        ("Flavour", options.flavour()),
        ("Date", date),
        ("Creator", &format!("The contributors of {}", site.name)),
        ("Publisher", "xwa-tool"),
        ("Source", crate::net::origin(&site.api)),
        ("License", &license),
        ("Tags", &tags),
        ("Scraper", concat!("xwa-tool ", env!("CARGO_PKG_VERSION"))),
    ] {
        if !value.is_empty() {
            zim.add_metadata(name, value)?;
        }
    }
    // The wiki's logo, when there is one to show.
    let logo = site
        .logo
        .as_ref()
        .and_then(|url| net.get(url).ok())
        .filter(|r| r.status == 200)
        .and_then(|r| illustration(&r.body));
    if let Some(png) = logo {
        zim.add_illustration(&png)?;
    }
    Ok(())
}

/// A picture as the 48 by 48 PNG a ZIM shows itself by.
fn illustration(data: &[u8]) -> Option<Vec<u8>> {
    const SIDE: u32 = 48;
    let logo = image::load_from_memory(data).ok()?.to_rgba8();
    let small = image::DynamicImage::ImageRgba8(logo)
        .resize(SIDE, SIDE, image::imageops::FilterType::Lanczos3)
        .to_rgba8();
    let mut out = image::RgbaImage::new(SIDE, SIDE);
    let (x, y) = ((SIDE - small.width()) / 2, (SIDE - small.height()) / 2);
    image::imageops::overlay(&mut out, &small, x as i64, y as i64);
    let mut png = std::io::Cursor::new(Vec::new());
    out.write_to(&mut png, image::ImageFormat::Png).ok()?;
    Some(png.into_inner())
}

/// Today's date, `2026-12-21`.
pub(crate) fn today() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    date(secs / 86_400)
}

/// The date `days` after 1 January 1970.
fn date(days: u64) -> String {
    // Years from March, so that a leap day ends one.
    let z = days + 719_468;
    let era = z / 146_097;
    let day = z % 146_097;
    let year = (day - day / 1460 + day / 36_524 - day / 146_096) / 365;
    let of_year = day - (365 * year + year / 4 - year / 100);
    let m = (5 * of_year + 2) / 153;
    let d = of_year - (153 * m + 2) / 5 + 1;
    let month = if m < 10 { m + 3 } else { m - 9 };
    let year = year + era * 400 + u64::from(month <= 2);
    format!("{year:04}-{month:02}-{d:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_are_right() {
        assert_eq!(date(0), "1970-01-01");
        assert_eq!(date(11_016), "2000-02-29");
        assert_eq!(date(20_808), "2026-12-21");
    }
}
