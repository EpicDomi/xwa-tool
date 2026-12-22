//! Downloads from a small wiki on this computer that behaves as real ones
//! do, trouble included. No test here talks to anyone's site.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use xwa_wiki::{Error, Options, Site, Stage, download};

const PNG: &[u8] = include_bytes!("dot.png");

#[derive(Default)]
struct Asked {
    /// How often each address was asked for.
    counts: HashMap<String, u32>,
    agents: Vec<String>,
}

struct Wiki {
    origin: String,
    asked: Arc<Mutex<Asked>>,
}

impl Wiki {
    /// Serves `answer(path and query, times asked before)`: a status,
    /// extra headers and a body.
    fn start(
        answer: impl Fn(&str, u32, &str) -> (u16, String, Vec<u8>) + Send + Sync + 'static,
    ) -> Wiki {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let asked = Arc::new(Mutex::new(Asked::default()));
        let wiki = Wiki {
            origin: origin.clone(),
            asked: asked.clone(),
        };
        let answer = Arc::new(answer);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let (asked, answer, origin) = (asked.clone(), answer.clone(), origin.clone());
                std::thread::spawn(move || {
                    let mut stream = stream.unwrap();
                    let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
                    let first = lines.next().unwrap().unwrap();
                    let path = first.split(' ').nth(1).unwrap().to_string();
                    let mut agent = String::new();
                    for l in lines.map_while(Result::ok).take_while(|l| !l.is_empty()) {
                        if let Some(a) = l.to_ascii_lowercase().strip_prefix("user-agent: ") {
                            agent = a.to_string();
                        }
                    }
                    let before = {
                        let mut a = asked.lock().unwrap();
                        a.agents.push(agent);
                        let n = a.counts.entry(path.clone()).or_default();
                        *n += 1;
                        *n - 1
                    };
                    let (status, headers, body) = answer(&path, before, &origin);
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(&body);
                });
            }
        });
        wiki
    }

    fn times(&self, part: &str) -> u32 {
        let a = self.asked.lock().unwrap();
        a.counts
            .iter()
            .filter(|(k, _)| k.contains(part))
            .map(|(_, n)| n)
            .sum()
    }
}

fn json(s: String) -> (u16, String, Vec<u8>) {
    (
        200,
        "Content-Type: application/json\r\n".into(),
        s.into_bytes(),
    )
}

fn siteinfo(origin: &str) -> (u16, String, Vec<u8>) {
    json(format!(
        r#"{{"query":{{"general":{{"mainpage":"Dune Wiki","sitename":"Dune Wiki","lang":"en","articlepath":"/wiki/$1","logo":"{origin}/logo.png"}},
        "statistics":{{"articles":4,"images":2}},"rightsinfo":{{"text":"CC-BY-SA","url":"https://example.org/l"}},
        "namespaces":{{"0":{{"id":0,"content":true}},"14":{{"id":14,"content":false}}}}}}}}"#
    ))
}

/// The Dune Wiki in small.
fn dune(path: &str, before: u32, origin: &str) -> (u16, String, Vec<u8>) {
    let has = |s: &str| path.contains(s);
    let text = |t: &str| {
        json(format!(
            r#"{{"parse":{{"text":{}}}}}"#,
            serde_json::Value::from(t)
        ))
    };
    if has("robots.txt") {
        (
            200,
            String::new(),
            b"User-agent: *\nDisallow: /private\n".to_vec(),
        )
    } else if has("siteinfo") {
        siteinfo(origin)
    } else if has("generator=allpages") {
        // In two batches, with a script among the pages.
        if has("gapcontinue=P") {
            json(r#"{"query":{"pages":[{"pageid":3,"title":"Paul Atreides","lastrevid":30,"length":9,"contentmodel":"wikitext"},
                {"pageid":4,"title":"Paul (disambiguation)","lastrevid":40,"length":9,"contentmodel":"wikitext","pageprops":{"disambiguation":""}},
                {"pageid":5,"title":"Data.json","lastrevid":50,"length":9,"contentmodel":"json"}]}}"#.into())
        } else {
            json(r#"{"continue":{"gapcontinue":"P","continue":"gapcontinue||"},
                "query":{"pages":[{"pageid":1,"title":"Dune Wiki","lastrevid":10,"length":9,"contentmodel":"wikitext"},
                {"pageid":2,"title":"Arrakis/Places","lastrevid":20,"length":9,"contentmodel":"wikitext"}]}}"#.into())
        }
    } else if has("list=allpages") {
        json(r#"{"query":{"allpages":[{"pageid":7,"title":"Usul"},{"pageid":8,"title":"Arrakeen"}]}}"#.into())
    } else if has("list=allredirects") {
        json(r#"{"query":{"allredirects":[{"fromid":7,"title":"Paul Atreides"},
            {"fromid":8,"title":"Arrakis/Places","fragment":"The city"},{"fromid":99,"title":"X"}]}}"#.into())
    } else if has("pageid=1&") {
        // Busy twice: once by status, once in the wiki's own words.
        match before {
            0 if has("maxlag") => (429, "Retry-After: 0\r\n".into(), Vec::new()),
            1 => (
                200,
                "Retry-After: 0\r\n".into(),
                br#"{"error":{"code":"maxlag","info":"lagged"}}"#.to_vec(),
            ),
            _ => text(r#"<p>Welcome to <a href="/wiki/Usul">Usul</a>.</p>"#),
        }
    } else if has("pageid=2&") {
        text(
            r#"<h2><span class="mw-headline" id="The_city">The city</span></h2><p><a href="/wiki/Paul_Atreides">Paul</a></p><img src="/images/thumb/a/ab/Map.png/300px-Map.png" width="300">"#,
        )
    } else if has("pageid=3&") {
        text(
            r#"<p><b>Paul</b> <a href="/wiki/Gone">gone</a></p><img src="/images/gone.png" alt="Gone"><img src="data:image/gif;base64,R0lG" data-src="/images/thumb/a/ab/Map.png/300px-Map.png" width="300">"#,
        )
    } else if has("pageid=4&") {
        text("<p>Paul may be</p>")
    } else if has("Map.png") || has("logo.png") {
        (200, String::new(), PNG.to_vec())
    } else {
        (404, String::new(), b"no".to_vec())
    }
}

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("xwa-wiki-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn a_wiki_becomes_a_zim() {
    let wiki = Wiki::start(dune);
    let site = Site::find(&format!("{}/wiki/Paul_Atreides", wiki.origin)).unwrap();
    assert_eq!((site.name.as_str(), site.articles), ("Dune Wiki", 4));
    let dir = folder("whole");
    let mut stages = Vec::new();
    let saved = download(&site, Options { pictures: true }, &dir, &mut |p| {
        if stages.last() != Some(&p.stage) {
            stages.push(p.stage);
        }
        true
    })
    .unwrap();
    assert_eq!(stages, [Stage::Listing, Stage::Downloading, Stage::Packing]);
    assert_eq!((saved.pages, saved.pages_failed), (4, 0));
    assert_eq!((saved.pictures, saved.pictures_failed), (1, 1));
    assert_eq!(wiki.times("300px-Map.png"), 1, "each picture once");
    assert!(
        wiki.asked
            .lock()
            .unwrap()
            .agents
            .iter()
            .all(|a| a.starts_with("xwa-tool/")),
        "it says who it is"
    );
    assert_eq!(
        std::fs::read_dir(&dir).unwrap().count(),
        1,
        "only the ZIM is left"
    );

    let zim = xwa_zim::Archive::open(&saved.path).unwrap();
    let html = |path: &str| {
        let e = zim
            .find(b'C', path)
            .unwrap()
            .unwrap_or_else(|| panic!("{path}"));
        String::from_utf8(zim.content(&zim.resolve(e).unwrap()).unwrap()).unwrap()
    };
    let main = zim.entry(zim.header().main_page.unwrap()).unwrap();
    assert_eq!(zim.resolve(main).unwrap().path, "Dune_Wiki");
    assert!(html("Dune_Wiki").contains(r#"href="./Usul""#));
    let places = html("Arrakis/Places");
    assert!(places.contains(r#"href="../Paul_Atreides""#), "{places}");
    assert!(places.contains(r#"src="../_assets_/"#), "{places}");
    let paul = html("Usul");
    assert!(paul.contains("<b>Paul</b> gone</p>"), "{paul}");
    assert!(paul.contains(r#"<img alt="Gone">"#), "{paul}");
    assert!(
        paul.contains("CC-BY-SA") && paul.contains("/wiki/Paul_Atreides"),
        "{paul}"
    );
    assert!(html("Arrakeen").contains("URL='./Arrakis/Places#The_city'"));
    assert!(html("Paul_(disambiguation)").contains("mw:PageProp/disambiguation"));
    assert!(zim.find(b'C', "Data.json").unwrap().is_none());
    let meta = |k: &str| String::from_utf8(zim.metadata(k).unwrap().unwrap()).unwrap();
    assert_eq!(meta("Language"), "eng");
    assert_eq!(meta("License"), "CC-BY-SA (https://example.org/l)");
    assert!(zim.has_pictures());
    assert!(zim.metadata("Illustration_48x48@1").unwrap().is_some());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_stopped_download_carries_on() {
    let wiki = Wiki::start(|path, before, origin| {
        // The third page's server goes away for good, the first time round.
        if path.contains("pageid=3&") && before < 1 {
            return (403, String::new(), Vec::new());
        }
        dune(path, before, origin)
    });
    let site = Site::find(&wiki.origin).unwrap();
    let dir = folder("resume");
    let options = Options { pictures: false };
    let e = download(&site, options, &dir, &mut |_| true).unwrap_err();
    assert!(matches!(e, Error::Refused(_)), "{e}");
    assert!(dir.join(site.file_name(options) + ".part").exists());
    // Pages are asked for by title: these two came before it.
    let asked = |id: u32| wiki.times(&format!("pageid={id}&"));
    let before = (asked(1), asked(2));
    let saved = download(&site, options, &dir, &mut |_| true).unwrap();
    assert_eq!(saved.pages, 4);
    assert_eq!((asked(1), asked(2)), before, "what had come is kept");
    assert_eq!(wiki.times("Map.png"), 0, "no pictures were asked for");
    assert!(!xwa_zim::Archive::open(&saved.path).unwrap().has_pictures());
    std::fs::remove_dir_all(dir).unwrap();
}

/// A page with twenty pictures, and one with none.
fn many_pictures(path: &str, origin: &str) -> Option<(u16, String, Vec<u8>)> {
    if path.contains("siteinfo") {
        return Some(siteinfo(origin));
    }
    if path.contains("generator=allpages") {
        return Some(json(
            r#"{"query":{"pages":[{"pageid":1,"title":"Dune Wiki","lastrevid":1,"length":9},
            {"pageid":2,"title":"Zed","lastrevid":2,"length":9}]}}"#
                .into(),
        ));
    }
    if path.contains("action=query") {
        return Some(json(r#"{"query":{"allpages":[]}}"#.into()));
    }
    let text = if path.contains("pageid=1&") {
        (0..20)
            .map(|i| format!(r#"<img src="/images/{i}.png" width="300">"#))
            .collect()
    } else if path.contains("pageid=2&") {
        "<p>Text</p>".to_string()
    } else {
        return None;
    };
    Some(json(format!(
        r#"{{"parse":{{"text":{}}}}}"#,
        serde_json::Value::from(text)
    )))
}

#[test]
fn pictures_refused_do_not_stop_the_text() {
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    xwa_wiki::REST_MS.store(20, Ordering::Relaxed);
    let (sent, open) = (
        Arc::new(AtomicU32::new(0)),
        Arc::new(AtomicBool::new(false)),
    );
    let (s, o) = (sent.clone(), open.clone());
    // Sends five pictures, then no more.
    let wiki = Wiki::start(move |path, _, origin| {
        if let Some(r) = many_pictures(path, origin) {
            return r;
        }
        if path.contains("/images/") {
            if o.load(Ordering::Relaxed) || s.fetch_add(1, Ordering::Relaxed) < 5 {
                return (200, String::new(), PNG.to_vec());
            }
            return (403, String::new(), Vec::new());
        }
        (404, String::new(), Vec::new())
    });
    let site = Site::find(&wiki.origin).unwrap();
    let dir = folder("refused");
    let options = Options { pictures: true };
    let saved = download(&site, options, &dir, &mut |_| true).unwrap();
    assert_eq!((saved.pages, saved.pictures), (2, 5));
    assert_eq!((saved.pictures_missing, saved.pictures_failed), (15, 0));
    assert!(saved.refused_by.unwrap().contains("403"));
    assert!(wiki.times("/images/") <= 25, "it does not go on asking");

    // Another day it sends them: only those are asked for.
    open.store(true, Ordering::Relaxed);
    let (pages, pictures) = (wiki.times("action=parse"), wiki.times("/images/"));
    let saved = download(&site, options, &dir, &mut |_| true).unwrap();
    assert_eq!((saved.pictures, saved.pictures_missing), (20, 0));
    assert_eq!(wiki.times("action=parse"), pages);
    assert_eq!(wiki.times("/images/") - pictures, 15);
    assert_eq!(
        std::fs::read_dir(&dir).unwrap().count(),
        1,
        "the part is gone"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn one_picture_that_cannot_be_had_is_let_go() {
    let wiki = Wiki::start(|path, _, origin| {
        if let Some(r) = many_pictures(path, origin) {
            return r;
        }
        match path {
            "/images/7.png" => (403, String::new(), Vec::new()),
            p if p.contains("/images/") => (200, String::new(), PNG.to_vec()),
            _ => (404, String::new(), Vec::new()),
        }
    });
    let site = Site::find(&wiki.origin).unwrap();
    let dir = folder("one");
    let saved = download(&site, Options { pictures: true }, &dir, &mut |_| true).unwrap();
    assert_eq!((saved.pictures, saved.pictures_failed), (19, 1));
    assert_eq!((saved.pictures_missing, saved.refused_by), (0, None));
    assert_eq!(wiki.times("/images/7.png"), 3);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_download_can_be_cancelled() {
    let wiki = Wiki::start(|path, before, origin| {
        if path.contains("pageid=") {
            // Busy for a while: waiting ends when it is told to stop.
            return (503, "Retry-After: 60\r\n".into(), Vec::new());
        }
        dune(path, before, origin)
    });
    let site = Site::find(&wiki.origin).unwrap();
    let dir = folder("cancel");
    let started = std::time::Instant::now();
    let e = download(&site, Options { pictures: true }, &dir, &mut |p| {
        p.stage != Stage::Downloading || started.elapsed().as_millis() < 300
    })
    .unwrap_err();
    assert!(matches!(e, Error::Cancelled), "{e}");
    assert!(started.elapsed().as_secs() < 10);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn cancelled_while_packing_it_keeps_what_came() {
    let wiki = Wiki::start(dune);
    let site = Site::find(&wiki.origin).unwrap();
    let dir = folder("packing");
    let options = Options { pictures: true };
    let e = download(&site, options, &dir, &mut |p| p.stage != Stage::Packing).unwrap_err();
    assert!(matches!(e, Error::Cancelled), "{e}");
    let left: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|f| f.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(left, [site.file_name(options) + ".part"]);
    let pages = wiki.times("action=parse");
    download(&site, options, &dir, &mut |_| true).unwrap();
    assert_eq!(
        wiki.times("action=parse"),
        pages,
        "nothing is asked for again"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn sites_that_turn_programs_away_are_left_alone() {
    let wiki = Wiki::start(|path, before, origin| match path {
        "/robots.txt" => (
            200,
            String::new(),
            b"User-agent: *\nDisallow: /api.php\n".to_vec(),
        ),
        _ => dune(path, before, origin),
    });
    let e = Site::find(&wiki.origin).unwrap_err();
    assert!(matches!(e, Error::Robots(_)), "{e}");

    let wiki = Wiki::start(|_, _, _| (403, String::new(), b"<html>Just a moment</html>".to_vec()));
    let e = Site::find(&wiki.origin).unwrap_err();
    assert!(matches!(e, Error::Refused(_)), "{e}");

    let wiki = Wiki::start(|_, _, _| (404, String::new(), b"<html>".to_vec()));
    let e = Site::find(&wiki.origin).unwrap_err();
    assert!(matches!(e, Error::NoWiki(_)), "{e}");
}
