//! Finding a wiki, and what it says about itself.

use std::time::Duration;

use percent_encoding::percent_decode_str;
use serde_json::Value;

use crate::net::{Net, Pace, host, origin};
use crate::{Error, Options, Result, robots};

/// A MediaWiki site that lets programs read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Site {
    /// Its API's address, `https://dune.fandom.com/api.php`.
    pub api: String,
    /// What it is called, `Dune Wiki`.
    pub name: String,
    /// Its language, as an ISO 639-1 code or longer (`en`, `pt-br`).
    pub language: String,
    pub articles: u64,
    /// Pictures uploaded to it, in articles or not.
    pub pictures: u64,
    /// Its licence, as it gives it, and where that is explained.
    pub license: String,
    pub license_url: String,
    /// The path of an article, with `$1` for its title: `/wiki/$1`.
    pub article_path: String,
    pub main_page: String,
    pub logo: Option<String>,
    /// The namespaces that hold articles; 0 is the main one.
    pub namespaces: Vec<i64>,
    /// How long it asks programs to wait between requests.
    pub delay: Duration,
}

/// What an address someone gives may mean: places the API may be, the
/// likeliest first.
fn candidates(address: &str) -> Result<Vec<String>> {
    let bad = || Error::Address(address.trim().to_string());
    let a = address.trim();
    if a.is_empty() || a.chars().any(char::is_control) {
        return Err(bad());
    }
    // A name alone is a wiki on Fandom: "dune", "Harry Potter".
    let a = if a.contains(['.', '/', ':']) {
        a.to_string()
    } else {
        let name: String = a
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
            .collect();
        if name.is_empty() {
            return Err(bad());
        }
        format!("{}.fandom.com", name.to_ascii_lowercase())
    };
    let a = if a.contains("://") {
        a
    } else {
        format!("https://{a}")
    };
    if !(a.starts_with("https://") || a.starts_with("http://")) || host(&a).is_empty() {
        return Err(bad());
    }
    if a.contains(char::is_whitespace) {
        return Err(bad());
    }
    let base = origin(&a).to_string();
    let path = a[base.len()..].split(['?', '#']).next().unwrap_or("");
    let mut out = Vec::new();
    let mut add = |api: String| {
        if !out.contains(&api) {
            out.push(api);
        }
    };
    if let Some(at) = path.find("/api.php") {
        add(format!("{base}{}/api.php", &path[..at]));
    }
    // A wiki in a language's own folder ("dune.fandom.com/de/wiki/...").
    let first = path.trim_start_matches('/').split('/').next().unwrap_or("");
    let is_code = |s: &str| {
        let code = s.split('-').next().unwrap_or("");
        (2..=3).contains(&code.len())
            && s.len() <= 8
            && s.chars().all(|c| c.is_ascii_lowercase() || c == '-')
    };
    if is_code(first) {
        add(format!("{base}/{first}/api.php"));
    }
    for folder in ["", "/w", "/mediawiki", "/wiki"] {
        add(format!("{base}{folder}/api.php"));
    }
    Ok(out)
}

impl Site {
    /// Finds the wiki at `address`: the address of its site or of any page
    /// in it, or a name alone for a wiki on Fandom.
    pub fn find(address: &str) -> Result<Site> {
        let net = Net::new();
        let mut refused = false;
        let mut failure = None;
        let tries = candidates(address)?;
        for api in &tries {
            match Site::at(&net, api) {
                Ok(site) => return Ok(site),
                Err(Error::Robots(h)) => return Err(Error::Robots(h)),
                Err(Error::Refused(_)) => refused = true,
                Err(e @ Error::Network(_)) => {
                    // The same host will not answer elsewhere either.
                    failure = Some(e);
                    break;
                }
                Err(_) => {}
            }
        }
        let place = host(&tries[0]).to_string();
        Err(match failure {
            Some(e) => e,
            None if refused => Error::Refused(place),
            None => Error::NoWiki(place),
        })
    }

    fn at(net: &Net, api: &str) -> Result<Site> {
        // Asked once: this is someone waiting at a screen.
        let r = net.get(&format!(
            "{api}?action=query&meta=siteinfo\
             &siprop=general%7Cstatistics%7Crightsinfo%7Cnamespaces\
             &format=json&formatversion=2"
        ))?;
        if matches!(r.status, 401 | 403) {
            return Err(Error::Refused(host(api).to_string()));
        }
        let v: Value = serde_json::from_slice(&r.body).map_err(|e| Error::Format(e.to_string()))?;
        if v["error"]["code"] == "readapidenied" {
            return Err(Error::Refused(host(api).to_string()));
        }
        let mut site = Site::parse(api, &v["query"])
            .ok_or_else(|| Error::Format("no description of the wiki".into()))?;
        // robots.txt is about following a site's pages one after another,
        // which is what a download does. A site without one, or that keeps
        // it to itself, sets no rules (RFC 9309, 2.3.1.3).
        if let Ok(r) = net.get(&format!("{}/robots.txt", origin(api)))
            && r.status == 200
        {
            let rules = robots::parse(&String::from_utf8_lossy(&r.body), "xwa-tool");
            if !rules.allows(&api[origin(api).len()..]) {
                return Err(Error::Robots(host(api).to_string()));
            }
            site.delay = rules.delay.unwrap_or_default();
        }
        Ok(site)
    }

    fn parse(api: &str, q: &Value) -> Option<Site> {
        let general = &q["general"];
        let text = |v: &Value| v.as_str().unwrap_or("").trim().to_string();
        let mut namespaces: Vec<i64> = q["namespaces"]
            .as_object()?
            .values()
            .filter(|n| n["content"] == true)
            .filter_map(|n| n["id"].as_i64())
            .collect();
        namespaces.sort_unstable();
        if namespaces.is_empty() {
            namespaces.push(0);
        }
        Some(Site {
            api: api.to_string(),
            name: Some(text(&general["sitename"])).filter(|n| !n.is_empty())?,
            language: text(&general["lang"]),
            articles: q["statistics"]["articles"].as_u64().unwrap_or(0),
            pictures: q["statistics"]["images"].as_u64().unwrap_or(0),
            license: text(&q["rightsinfo"]["text"]),
            license_url: text(&q["rightsinfo"]["url"]),
            article_path: Some(text(&general["articlepath"])).filter(|p| p.contains("$1"))?,
            main_page: text(&general["mainpage"]),
            logo: general["logo"].as_str().map(|l| absolute(l, origin(api))),
            namespaces,
            delay: Duration::ZERO,
        })
    }

    pub fn host(&self) -> &str {
        host(&self.api)
    }

    pub(crate) fn origin(&self) -> &str {
        origin(&self.api)
    }

    /// The pace its API is asked at: one request after another, with the
    /// wait it asks for between them.
    pub(crate) fn pace(&self) -> Pace {
        Pace::new(self.delay)
    }

    /// Its name among ZIM files, as Kiwix forms them.
    pub fn book_name(&self) -> String {
        let language = self.language.split('-').next().unwrap_or("");
        let language = if language.is_empty() { "mul" } else { language };
        let host: String = self
            .host()
            .trim_start_matches("www.")
            .chars()
            .map(|c| match c {
                'a'..='z' | '0'..='9' | '.' | '-' => c,
                'A'..='Z' => c.to_ascii_lowercase(),
                _ => '-',
            })
            .collect();
        format!("{host}_{language}_all")
    }

    /// The unfinished download's file is this with `.part` after it.
    pub fn file_name(&self, options: Options) -> String {
        format!("{}_{}.zim", self.book_name(), options.flavour())
    }

    /// About how big its ZIM will be, for before there is one: from what
    /// articles and pictures take on wikis measured (docs/wikis.md).
    pub fn size_estimate(&self, options: Options) -> u64 {
        let pictures = if options.pictures { self.pictures } else { 0 };
        self.articles * PAGE_BYTES + pictures * PICTURE_BYTES
    }

    /// About how long a download takes: the pages come one at a time.
    pub fn time_estimate(&self) -> Duration {
        self.delay
            .max(PAGE_TIME)
            .saturating_mul(self.articles.min(u32::MAX as u64) as u32)
    }

    /// Where in the wiki a link to an address on its site leads, as a path
    /// in the ZIM (a title with underscores), if it is to a page's text.
    pub(crate) fn page_path(&self, href: &str) -> Option<String> {
        let path = match href.strip_prefix(self.origin()) {
            Some(rest) if rest.starts_with('/') => rest,
            _ if href.starts_with('/') && !href.starts_with("//") => href,
            _ => return None,
        };
        if path.contains('?') {
            return None;
        }
        let (before, after) = self.article_path.split_once("$1")?;
        // Some wikis give the path with their address before it.
        let before = before.strip_prefix(self.origin()).unwrap_or(before);
        let title = path.strip_prefix(before)?.strip_suffix(after)?;
        let title = percent_decode_str(title).decode_utf8().ok()?;
        (!title.is_empty()).then(|| title.replace(' ', "_"))
    }
}

/// What a page takes in a ZIM, a picture, and a page's share of the time.
const PAGE_BYTES: u64 = 6_000;
const PICTURE_BYTES: u64 = 60_000;
const PAGE_TIME: Duration = Duration::from_millis(450);

/// `url` in full, for one that leaves out what it shares with its page.
pub(crate) fn absolute(url: &str, origin: &str) -> String {
    if url.starts_with("//") {
        let scheme = origin.split("//").next().unwrap_or("https:");
        format!("{scheme}{url}")
    } else if url.starts_with('/') {
        format!("{origin}{url}")
    } else {
        url.to_string()
    }
}

/// The ISO 639-3 code ZIM files give their language by, for the code a
/// wiki gives; `und` for one not known here.
pub(crate) fn language_code(code: &str) -> &'static str {
    const CODES: &[(&str, &str)] = &[
        ("ar", "ara"),
        ("be", "bel"),
        ("bg", "bul"),
        ("bn", "ben"),
        ("ca", "cat"),
        ("cs", "ces"),
        ("da", "dan"),
        ("de", "deu"),
        ("el", "ell"),
        ("en", "eng"),
        ("eo", "epo"),
        ("es", "spa"),
        ("et", "est"),
        ("eu", "eus"),
        ("fa", "fas"),
        ("fi", "fin"),
        ("fr", "fra"),
        ("ga", "gle"),
        ("gl", "glg"),
        ("he", "heb"),
        ("hi", "hin"),
        ("hr", "hrv"),
        ("hu", "hun"),
        ("id", "ind"),
        ("is", "isl"),
        ("it", "ita"),
        ("ja", "jpn"),
        ("ka", "kat"),
        ("ko", "kor"),
        ("la", "lat"),
        ("lt", "lit"),
        ("lv", "lav"),
        ("ms", "msa"),
        ("nl", "nld"),
        ("nb", "nob"),
        ("no", "nor"),
        ("pl", "pol"),
        ("pt", "por"),
        ("ro", "ron"),
        ("ru", "rus"),
        ("sk", "slk"),
        ("sl", "slv"),
        ("sr", "srp"),
        ("sv", "swe"),
        ("ta", "tam"),
        ("te", "tel"),
        ("th", "tha"),
        ("tr", "tur"),
        ("uk", "ukr"),
        ("vi", "vie"),
        ("zh", "zho"),
    ];
    let short = code.split('-').next().unwrap_or("");
    CODES
        .iter()
        .find(|(c, _)| *c == short)
        .map_or("und", |(_, long)| long)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn site(origin: &str) -> Site {
        Site {
            api: format!("{origin}/api.php"),
            name: "Dune Wiki".into(),
            language: "en".into(),
            articles: 3,
            pictures: 2,
            license: "CC-BY-SA".into(),
            license_url: "https://www.fandom.com/licensing".into(),
            article_path: "/wiki/$1".into(),
            main_page: "Dune Wiki".into(),
            logo: None,
            namespaces: vec![0],
            delay: Duration::ZERO,
        }
    }

    #[test]
    fn addresses_lead_to_the_api() {
        let first = |a: &str| candidates(a).unwrap()[0].clone();
        assert_eq!(first("dune.fandom.com"), "https://dune.fandom.com/api.php");
        assert_eq!(
            first(" https://dune.fandom.com/wiki/Paul_Atreides?x=1#Life "),
            "https://dune.fandom.com/api.php"
        );
        assert_eq!(
            first("Harry Potter"),
            "https://harrypotter.fandom.com/api.php"
        );
        assert_eq!(
            first("https://dune.fandom.com/de/wiki/Arrakis"),
            "https://dune.fandom.com/de/api.php"
        );
        assert_eq!(first("x.org/w/api.php?a=b"), "https://x.org/w/api.php");
        assert!(
            candidates("x.org")
                .unwrap()
                .contains(&"https://x.org/w/api.php".into())
        );
        for bad in ["", "  ", "ftp://x.org", "https://", "two words.org", "!!"] {
            assert!(candidates(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn links_lead_to_pages() {
        let s = site("https://dune.fandom.com");
        let to = |h: &str| s.page_path(h);
        assert_eq!(
            to("/wiki/Paul_Atreides/XD").as_deref(),
            Some("Paul_Atreides/XD")
        );
        assert_eq!(
            to("https://dune.fandom.com/wiki/Caf%C3%A9").as_deref(),
            Some("Café")
        );
        assert_eq!(to("https://other.fandom.com/wiki/X"), None);
        assert_eq!(to("//dune.fandom.com/wiki/X"), None);
        assert_eq!(to("/wiki/X?action=edit"), None);
        assert_eq!(to("/index.php"), None);
        let mut root = s.clone();
        root.article_path = "/$1".into();
        assert_eq!(root.page_path("/Main_Page").as_deref(), Some("Main_Page"));
    }

    #[test]
    fn files_are_named_as_kiwix_names_them() {
        let mut s = site("https://dune.fandom.com");
        assert_eq!(
            s.file_name(Options { pictures: true }),
            "dune.fandom.com_en_all_maxi.zim"
        );
        s.api = "http://127.0.0.1:80/api.php".into();
        s.language = "pt-br".into();
        assert_eq!(
            s.file_name(Options { pictures: false }),
            "127.0.0.1-80_pt_all_nopic.zim"
        );
        assert_eq!(language_code("pt-br"), "por");
        assert_eq!(language_code("tlh"), "und");
    }
}
