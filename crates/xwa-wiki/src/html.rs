//! A wiki's page as it goes into the ZIM: its links lead to other pages in
//! the file and its pictures are the file's own, with what only a website
//! needs (scripts, players, forms) left out. The rest of the markup stays
//! as the wiki wrote it, for the converter to make sense of, so that what
//! it learns later needs no new download.

use ego_tree::iter::Edge;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use scraper::node::Element;
use scraper::{Html, Node};
use serde_json::{Value, json};

use crate::Site;
use crate::site::absolute;

/// The widest a picture is asked for: what the converter keeps at most.
const WIDEST: u32 = 800;
/// A picture shown no larger than this is an icon.
const ICON: u32 = 64;

/// How a path in the ZIM is written in a link.
const PATH: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~')
    .remove(b'/')
    .remove(b'!')
    .remove(b'(')
    .remove(b')')
    .remove(b',');

/// Elements left out with all they hold.
const LEFT_OUT: &[&str] = &[
    "script", "style", "noscript", "template", "iframe", "object", "embed", "video", "audio",
    "form", "input", "button", "select", "textarea", "link", "meta", "svg", "canvas",
];

const VOID: &[&str] = &["br", "hr", "img", "wbr", "col", "area"];

/// Attributes that say something about the text, its look or its parts.
const KEPT: &[&str] = &[
    "class",
    "id",
    "style",
    "title",
    "alt",
    "width",
    "height",
    "colspan",
    "rowspan",
    "scope",
    "start",
    "value",
    "reversed",
    "type",
    "dir",
    "lang",
    "role",
    "typeof",
    "name",
    "data-source",
    "data-title",
    "data-mw-tabber-title",
    "data-hash",
    "data-file-width",
    "data-file-height",
    "data-file-type",
];

/// A picture to get.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Want {
    /// What tells it from others, at whatever size it is shown.
    pub key: String,
    /// Where it is, at about the size wanted.
    pub url: String,
    pub width: u32,
}

impl Want {
    pub(crate) fn to_json(&self) -> Value {
        json!([self.key, self.url, self.width])
    }

    pub(crate) fn from_json(v: &Value) -> Option<Want> {
        Some(Want {
            key: v[0].as_str()?.to_string(),
            url: v[1].as_str()?.to_string(),
            width: v[2].as_u64()? as u32,
        })
    }

    /// Whether one got at `width` will do for this.
    pub fn is_met_by(&self, width: u32) -> bool {
        width * 5 >= self.width * 4
    }
}

/// The picture an `img` shows. Sites that load pictures late keep the
/// address in `data-src`, with a stand-in for `src`.
fn want(e: &Element, site: &Site) -> Option<Want> {
    let src = ["src", "data-src"]
        .iter()
        .filter_map(|a| e.attr(a))
        .find(|s| !s.is_empty() && !s.starts_with("data:"))?;
    let shown = e.attr("width").and_then(|w| w.trim().parse::<u32>().ok());
    let src = absolute(src, site.origin());
    if !src.starts_with("http") {
        return None;
    }

    // Fandom's picture server scales to any width, by the address:
    // .../Name.jpg/revision/latest/scale-to-width-down/268?cb=2019...
    if let Some((file, rest)) = src.split_once("/revision/")
        && src.contains(".nocookie.net/")
    {
        let width = match shown {
            Some(w) if w <= ICON => 2 * ICON,
            _ => WIDEST,
        };
        let query = rest.split_once('?').map_or("", |(_, q)| q);
        let mark = if query.is_empty() { "" } else { "?" };
        return Some(Want {
            key: file.to_string(),
            url: format!("{file}/revision/latest/scale-to-width-down/{width}{mark}{query}"),
            width,
        });
    }

    // Elsewhere, only sizes the page itself names: others would have the
    // wiki make them for us. The largest up to the widest wanted.
    let shown = shown.unwrap_or(WIDEST);
    let mut best = (shown, src);
    for list in ["srcset", "data-srcset"].iter().filter_map(|a| e.attr(a)) {
        for part in list.split(", ") {
            let mut words = part.split_whitespace();
            let (Some(url), Some(times)) = (words.next(), words.next()) else {
                continue;
            };
            let Some(times) = times.strip_suffix('x').and_then(|t| t.parse::<f32>().ok()) else {
                continue;
            };
            let width = (shown as f32 * times) as u32;
            if width > best.0 && width <= WIDEST * 5 / 4 && !url.starts_with("data:") {
                best = (width, absolute(url, site.origin()));
            }
        }
    }
    let (width, url) = best;
    let bare = url.split(['?', '#']).next().unwrap_or(&url);
    // .../thumb/a/ab/Name.jpg/300px-Name.jpg is .../a/ab/Name.jpg.
    let key = match bare.split_once("/thumb/") {
        Some((start, rest)) => match rest.rsplit_once('/') {
            Some((file, _)) => format!("{start}/{file}"),
            None => bare.to_string(),
        },
        None if bare.to_ascii_lowercase().ends_with(".svg") => return None,
        None => bare.to_string(),
    };
    Some(Want { key, url, width })
}

/// The pictures in a page.
pub fn pictures(html: &str, site: &Site) -> Vec<Want> {
    let doc = Html::parse_fragment(html);
    let mut out: Vec<Want> = Vec::new();
    let mut hidden = 0;
    for edge in doc.tree.root().traverse() {
        let (open, node) = match edge {
            Edge::Open(n) => (true, n),
            Edge::Close(n) => (false, n),
        };
        let Node::Element(e) = node.value() else {
            continue;
        };
        if LEFT_OUT.contains(&e.name()) {
            if open {
                hidden += 1;
            } else {
                hidden -= 1;
            }
        } else if open
            && hidden == 0
            && e.name() == "img"
            && let Some(w) = want(e, site)
        {
            match out.iter_mut().find(|o| o.key == w.key) {
                Some(o) if o.width < w.width => *o = w,
                Some(_) => {}
                None => out.push(w),
            }
        }
    }
    out
}

/// What rewriting a page needs to know of the rest.
pub struct Around<'a> {
    pub site: &'a Site,
    /// The page's own path in the ZIM.
    pub path: &'a str,
    /// Whether there is a page at a path.
    pub has_page: &'a (dyn Fn(&str) -> bool + Sync),
    /// The path of the picture with a key, if there is one.
    pub picture: &'a (dyn Fn(&str) -> Option<String> + Sync),
}

/// A link from the page at `from` to `to` in the ZIM.
pub fn relative(from: &str, to: &str) -> String {
    let up = match from.matches('/').count() {
        0 => "./".to_string(),
        n => "../".repeat(n),
    };
    format!("{up}{}", utf8_percent_encode(to, PATH))
}

/// The page as it goes into the ZIM.
pub fn rewrite(html: &str, around: &Around) -> String {
    let doc = Html::parse_fragment(html);
    let mut out = String::with_capacity(html.len());
    let mut hidden = 0usize;
    // Whether each open element was written, for its end tag.
    let mut open: Vec<bool> = Vec::new();
    for edge in doc.tree.root().traverse() {
        match edge {
            Edge::Open(n) => match n.value() {
                Node::Text(t) if hidden == 0 => escape(t, false, &mut out),
                Node::Element(e) => {
                    if hidden > 0 || LEFT_OUT.contains(&e.name()) {
                        hidden += 1;
                        continue;
                    }
                    // The fragment's own root.
                    let written = e.name() != "html" && start_tag(e, around, &mut out);
                    open.push(written);
                }
                _ => {}
            },
            Edge::Close(n) => {
                if let Node::Element(e) = n.value() {
                    if hidden > 0 {
                        hidden -= 1;
                    } else if open.pop() == Some(true) && !VOID.contains(&e.name()) {
                        out.push_str("</");
                        out.push_str(e.name());
                        out.push('>');
                    }
                }
            }
        }
    }
    out
}

/// Writes an element's start tag, unless it is a link that leads nowhere,
/// whose text stays without it.
fn start_tag(e: &Element, around: &Around, out: &mut String) -> bool {
    let mut extra: Vec<(&str, String)> = Vec::new();
    if e.name() == "a"
        && let Some(href) = e.attr("href")
    {
        let (page, place) = match href.split_once('#') {
            Some((p, f)) => (p, Some(f)),
            None => (href, None),
        };
        let place = place.map_or(String::new(), |f| format!("#{f}"));
        if page.is_empty() {
            extra.push(("href", place));
        } else if let Some(path) = around.site.page_path(page).filter(|p| (around.has_page)(p)) {
            extra.push(("rel", "mw:WikiLink".into()));
            extra.push(("href", relative(around.path, &path) + &place));
        } else if e.classes().any(|c| matches!(c, "external" | "extiw"))
            && (href.starts_with("http") || href.starts_with("//"))
        {
            extra.push(("href", absolute(href, around.site.origin())));
        } else {
            return false;
        }
    }
    if e.name() == "img" {
        let w = want(e, around.site);
        if let Some(path) = w.as_ref().and_then(|w| (around.picture)(&w.key)) {
            extra.push(("src", relative(around.path, &path)));
        }
        if e.attr("data-file-type").is_none()
            && w.is_some_and(|w| w.key.to_ascii_lowercase().ends_with(".svg"))
        {
            extra.push(("data-file-type", "drawing".into()));
        }
    }
    out.push('<');
    out.push_str(e.name());
    let kept = e.attrs().filter(|(k, _)| KEPT.contains(k));
    for (k, v) in kept.chain(extra.iter().map(|(k, v)| (*k, v.as_str()))) {
        out.push(' ');
        out.push_str(k);
        out.push_str("=\"");
        escape(v, true, out);
        out.push('"');
    }
    out.push('>');
    true
}

pub fn escape(text: &str, attribute: bool, out: &mut String) {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' if attribute => out.push_str("&quot;"),
            c => out.push(c),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::site::tests::site;

    const FILE: &str = "https://static.wikia.nocookie.net/dune/images/d/dc/Paul.jpg";

    fn page(html: &str, path: &str) -> String {
        rewrite(
            html,
            &Around {
                site: &site("https://dune.fandom.com"),
                path,
                has_page: &|p| matches!(p, "Usul" | "Star_Trek:_Picard" | "Paul_Atreides/XD"),
                picture: &|k| (k == FILE).then(|| "_assets_/p.webp".to_string()),
            },
        )
    }

    #[test]
    fn links_lead_within_the_file_or_become_text() {
        assert_eq!(
            page(
                r##"<p><a href="/wiki/Usul#Life" title="Usul">Usul</a></p>"##,
                "Paul"
            ),
            r##"<p><a title="Usul" rel="mw:WikiLink" href="./Usul#Life">Usul</a></p>"##
        );
        assert_eq!(
            page(r#"<a href="/wiki/Star_Trek:_Picard">P</a>"#, "Paul/XD"),
            r#"<a rel="mw:WikiLink" href="../Star_Trek%3A_Picard">P</a>"#
        );
        assert_eq!(
            page(
                r#"<a class="new" href="/wiki/Gone?action=edit&amp;redlink=1">Gone</a> <a href="/wiki/Category:Men">Men</a>"#,
                "Paul"
            ),
            "Gone Men"
        );
        assert_eq!(
            page(r##"<a href="#cite_1">[1]</a>"##, "P"),
            r##"<a href="#cite_1">[1]</a>"##
        );
        assert_eq!(
            page(
                r#"<a class="external text" href="https://x.org/a">x</a>"#,
                "P"
            ),
            r#"<a class="external text" href="https://x.org/a">x</a>"#
        );
    }

    #[test]
    fn pictures_that_load_late_are_found() {
        let html = format!(
            r#"<figure><a class="image" href="{FILE}/revision/latest?cb=1"><noscript><img src="{FILE}/revision/latest?cb=1"></noscript><img alt="Paul &amp; co" src="data:image/gif;base64,R0" data-src="{FILE}/revision/latest/scale-to-width-down/268?cb=1" width="268" height="200" class="lazyload"></a></figure>"#
        );
        let site = site("https://dune.fandom.com");
        assert_eq!(
            pictures(&html, &site),
            [Want {
                key: FILE.into(),
                url: format!("{FILE}/revision/latest/scale-to-width-down/800?cb=1"),
                width: 800
            }]
        );
        assert_eq!(
            page(&html, "Paul"),
            r#"<figure><img alt="Paul &amp; co" class="lazyload" height="200" width="268" src="./_assets_/p.webp"></figure>"#
        );
        // One the file lacks stays for its alternative text.
        assert_eq!(
            page(r#"<img src="/x/tick.png" alt="Yes">"#, "Paul"),
            r#"<img alt="Yes">"#
        );
    }

    #[test]
    fn other_wikis_pictures_are_asked_for_at_sizes_they_have() {
        let s = site("https://x.org");
        let html = r#"<img src="/images/thumb/a/ab/Map.svg/300px-Map.svg.png" width="300" srcset="/images/thumb/a/ab/Map.svg/450px-Map.svg.png 1.5x, /images/thumb/a/ab/Map.svg/600px-Map.svg.png 2x"><img src="/images/thumb/a/ab/Map.svg/60px-Map.svg.png" width="60"><img src="/images/Raw.svg">"#;
        assert_eq!(
            pictures(html, &s),
            [Want {
                key: "https://x.org/images/a/ab/Map.svg".into(),
                url: "https://x.org/images/thumb/a/ab/Map.svg/600px-Map.svg.png".into(),
                width: 600
            }]
        );
    }

    #[test]
    fn what_a_website_needs_is_left_out() {
        assert_eq!(
            page(
                r#"<style>.a{}</style><p data-x="1" onclick="f()" class="a">A<script>1</script> &lt; <b>B</b><br></p><form><input><p>Search</p></form>"#,
                "P"
            ),
            r#"<p class="a">A &lt; <b>B</b><br></p>"#
        );
    }
}
