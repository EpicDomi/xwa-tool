//! Getting a wiki: what it has, then its pages one after another and their
//! pictures alongside.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::html::{self, Want};
use crate::net::{Net, Pace, host};
use crate::store::Store;
use crate::{Error, Options, Progress, Result, Saved, Site, Stage, pack};

/// Pictures come from a server of their own on most sites, made for many
/// requests; where they do not, they are asked for more gently.
const PICTURE_WORKERS: usize = 4;
const SAME_HOST_WORKERS: usize = 2;
/// The least time between pictures from a server made for them: eight a
/// second at most, whatever the line could take.
const PICTURE_GAP: Duration = Duration::from_millis(125);
/// After this many pictures in a row are refused by a server that sent some
/// before, it has had enough of us: it is left alone for a while, and then
/// asked for one a second.
const REFUSALS: u32 = 8;
const SLOW_GAP: Duration = Duration::from_secs(1);
/// How long that while is, in milliseconds (tests do not wait so long).
pub static REST_MS: AtomicU64 = AtomicU64::new(60_000);
/// After this many failures in a row, something is wrong with more than
/// the pages.
const GIVE_UP_AFTER: u64 = 25;
/// More failed pages than one in this many are not let pass.
const FEW: u64 = 50;

/// A page the wiki has.
#[derive(Debug, Clone)]
pub(crate) struct Listed {
    pub id: u64,
    pub title: String,
    pub revision: u64,
    /// Marked by the wiki as leading to pages of the same name.
    pub disambiguation: bool,
}

/// A redirect the wiki has.
#[derive(Debug, Clone)]
pub(crate) struct Redirect {
    pub title: String,
    pub to: String,
    pub section: Option<String>,
}

#[derive(Default)]
pub(crate) struct Contents {
    pub pages: Vec<Listed>,
    pub redirects: Vec<Redirect>,
}

/// Downloads `site` into `dir` as a ZIM file. Returning `false` from
/// `progress` cancels; a later call carries on. `progress` is called a few
/// times a second.
pub fn download(
    site: &Site,
    options: Options,
    dir: &Path,
    progress: &mut dyn FnMut(Progress) -> bool,
) -> Result<Saved> {
    let name = site.file_name(options);
    let part = dir.join(format!("{name}.part"));
    let date = pack::today();
    // Each month's download is kept under its month, as Kiwix's are.
    let stem = name.strip_suffix(".zim").unwrap_or(&name);
    let dest = dir.join(format!("{stem}_{}.zim", &date[..7]));

    let net = Net::new();
    let pace = site.pace();
    let mut store = Store::open(&part, &format!("{} {}", site.api, options.flavour()))?;

    let contents = watch(&net, progress, Stage::Listing, |count| {
        list(&net, site, &pace, count)
    })?;
    if contents.pages.is_empty() {
        return Err(Error::Format("it lists no pages".into()));
    }
    let got = get(&net, site, options, &pace, &contents, &mut store, progress)?;
    let saved = pack::pack(
        &net, site, options, &date, &contents, &mut store, &dest, got, progress,
    )?;
    drop(store);
    // Kept while there are pictures still to be had.
    if saved.pictures_missing == 0 {
        std::fs::remove_file(&part)?;
    }
    Ok(saved)
}

/// Runs `work` on another thread while `progress` is told of its count.
fn watch<T: Send>(
    net: &Net,
    progress: &mut dyn FnMut(Progress) -> bool,
    stage: Stage,
    work: impl FnOnce(&AtomicU64) -> Result<T> + Send,
) -> Result<T> {
    let count = AtomicU64::new(0);
    std::thread::scope(|s| {
        let worker = s.spawn(|| work(&count));
        while !worker.is_finished() {
            let go_on = progress(Progress {
                stage,
                pages: (count.load(Ordering::Relaxed), 0),
                pictures: (0, 0),
                bytes: net.bytes.load(Ordering::Relaxed),
                left: None,
            });
            if !go_on {
                net.stop.store(true, Ordering::Relaxed);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        worker.join().expect("the worker does not panic")
    })
}

/// Every page and redirect in the wiki's article namespaces.
fn list(net: &Net, site: &Site, pace: &Pace, count: &AtomicU64) -> Result<Contents> {
    let mut out = Contents::default();
    for ns in &site.namespaces {
        let ns = ns.to_string();
        let mut pages: HashMap<u64, Listed> = HashMap::new();
        each_batch(
            net,
            site,
            pace,
            &[
                ("generator", "allpages"),
                ("gapnamespace", &ns),
                ("gapfilterredir", "nonredirects"),
                ("gaplimit", "max"),
                ("prop", "info|pageprops"),
                ("ppprop", "disambiguation"),
            ],
            &mut |q| {
                for p in q["pages"].as_array().into_iter().flatten() {
                    // Scripts and data kept as pages are not for reading.
                    if p["contentmodel"].as_str().is_some_and(|m| m != "wikitext")
                        || p["length"] == 0
                    {
                        continue;
                    }
                    let (Some(id), Some(title)) = (p["pageid"].as_u64(), p["title"].as_str())
                    else {
                        continue;
                    };
                    let entry = pages.entry(id).or_insert_with(|| {
                        count.fetch_add(1, Ordering::Relaxed);
                        Listed {
                            id,
                            title: title.to_string(),
                            revision: 0,
                            disambiguation: false,
                        }
                    });
                    if let Some(r) = p["lastrevid"].as_u64() {
                        entry.revision = r;
                    }
                    entry.disambiguation |= p["pageprops"]["disambiguation"].is_string();
                }
            },
        )?;
        out.pages.extend(pages.into_values());

        // Redirects: their titles by page id, and where each id leads.
        let mut titles: HashMap<u64, String> = HashMap::new();
        each_batch(
            net,
            site,
            pace,
            &[
                ("list", "allpages"),
                ("apnamespace", &ns),
                ("apfilterredir", "redirects"),
                ("aplimit", "max"),
            ],
            &mut |q| {
                for p in q["allpages"].as_array().into_iter().flatten() {
                    if let (Some(id), Some(t)) = (p["pageid"].as_u64(), p["title"].as_str()) {
                        titles.insert(id, t.to_string());
                    }
                }
            },
        )?;
        if titles.is_empty() {
            continue;
        }
        each_batch(
            net,
            site,
            pace,
            &[
                ("list", "allredirects"),
                ("arnamespace", &ns),
                ("arprop", "ids|title|fragment|interwiki"),
                ("arlimit", "max"),
            ],
            &mut |q| {
                for r in q["allredirects"].as_array().into_iter().flatten() {
                    if r["interwiki"].as_str().is_some_and(|i| !i.is_empty()) {
                        continue;
                    }
                    let from = r["fromid"].as_u64().and_then(|id| titles.get(&id));
                    if let (Some(from), Some(to)) = (from, r["title"].as_str()) {
                        out.redirects.push(Redirect {
                            title: from.clone(),
                            to: to.to_string(),
                            section: r["fragment"]
                                .as_str()
                                .filter(|f| !f.is_empty())
                                .map(str::to_string),
                        });
                    }
                }
            },
        )?;
    }
    out.pages.sort_by(|a, b| a.title.cmp(&b.title));
    Ok(out)
}

/// Asks `query` until the wiki has given all it has.
fn each_batch(
    net: &Net,
    site: &Site,
    pace: &Pace,
    query: &[(&str, &str)],
    each: &mut dyn FnMut(&Value),
) -> Result<()> {
    let mut go_on: Vec<(String, String)> = Vec::new();
    loop {
        let mut q = vec![("action", "query")];
        q.extend_from_slice(query);
        q.extend(go_on.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        let v = net.api(&site.api, &q, pace)?;
        each(&v["query"]);
        let Some(next) = v["continue"].as_object() else {
            return Ok(());
        };
        let next: Vec<(String, String)> = next
            .iter()
            .map(|(k, v)| {
                let text = v.as_str().map_or_else(|| v.to_string(), str::to_string);
                (k.clone(), text)
            })
            .collect();
        if next == go_on {
            return Err(Error::Format("its list of pages does not end".into()));
        }
        go_on = next;
    }
}

/// Pictures waiting to be got.
#[derive(Default)]
struct Queue {
    waiting: VecDeque<Want>,
    /// The width each has been asked for at.
    asked: HashMap<String, u32>,
    /// How often each has been refused.
    refused: HashMap<String, u32>,
    /// How the picture server has been answering.
    in_a_row: u32,
    answered: bool,
    slowed: bool,
    /// The server that sends no more pictures, and its answer.
    given_up: Option<String>,
    /// No more will come.
    closed: bool,
}

struct Shared<'a> {
    store: Mutex<&'a mut Store>,
    queue: Mutex<Queue>,
    more: Condvar,
    pages: AtomicU64,
    pictures: AtomicU64,
    pictures_failed: AtomicU64,
    /// What stopped the download.
    failure: Mutex<Option<Error>>,
}

impl Shared<'_> {
    fn want(&self, wants: &[Want]) {
        let store = self.store.lock().unwrap_or_else(|e| e.into_inner());
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        for w in wants {
            if q.asked.get(&w.key).is_some_and(|&a| w.is_met_by(a)) {
                continue;
            }
            let before = q.asked.insert(w.key.clone(), w.width).is_some();
            if store
                .pictures
                .get(&w.key)
                .is_some_and(|p| w.is_met_by(p.width))
            {
                if !before {
                    self.pictures.fetch_add(1, Ordering::Relaxed);
                }
                continue;
            }
            if q.given_up.is_none() {
                q.waiting.push_back(w.clone());
            }
        }
        self.more.notify_all();
    }

    fn fail(&self, net: &Net, e: Error) {
        let mut f = self.failure.lock().unwrap_or_else(|e| e.into_inner());
        // Being told to stop follows from the first failure.
        if f.is_none() && !matches!(e, Error::Cancelled) {
            *f = Some(e);
        }
        net.stop.store(true, Ordering::Relaxed);
        self.more.notify_all();
    }
}

/// What could not be got.
#[derive(Default)]
pub(crate) struct Lacking {
    /// The titles of the pages the wiki could not give.
    pub pages: HashSet<String>,
    pub pictures: u64,
    /// The pictures a server would not send this time.
    pub refused: u64,
    pub refused_by: Option<String>,
}

/// Gets every page and picture not in the store yet.
fn get(
    net: &Net,
    site: &Site,
    options: Options,
    pace: &Pace,
    contents: &Contents,
    store: &mut Store,
    progress: &mut dyn FnMut(Progress) -> bool,
) -> Result<Lacking> {
    let total = contents.pages.len() as u64;
    let todo: Vec<&Listed> = contents
        .pages
        .iter()
        .filter(|p| {
            store
                .pages
                .get(&p.title)
                .is_none_or(|s| s.revision != p.revision)
        })
        .collect();
    let have = total - todo.len() as u64;
    let kept: Vec<Want> = if options.pictures {
        contents
            .pages
            .iter()
            .filter_map(|p| {
                store
                    .pages
                    .get(&p.title)
                    .filter(|s| s.revision == p.revision)
            })
            .flat_map(|s| s.wants.clone())
            .collect()
    } else {
        Vec::new()
    };
    let shared = Shared {
        store: Mutex::new(store),
        queue: Mutex::new(Queue::default()),
        more: Condvar::new(),
        pages: AtomicU64::new(have),
        pictures: AtomicU64::new(0),
        pictures_failed: AtomicU64::new(0),
        failure: Mutex::new(None),
    };
    shared.want(&kept);
    let started = Instant::now();
    // Which server the pictures come from shows with the first of them.
    let own_pace = site.pace();
    let picture_pace = Pace::new(PICTURE_GAP);
    let failed = std::thread::scope(|s| {
        let pages = s.spawn(|| {
            let r = get_pages(net, site, options, pace, &todo, &shared);
            let mut q = shared.queue.lock().unwrap_or_else(|e| e.into_inner());
            q.closed = true;
            drop(q);
            shared.more.notify_all();
            r.unwrap_or_else(|e| {
                shared.fail(net, e);
                HashSet::new()
            })
        });
        let workers: Vec<_> = (0..PICTURE_WORKERS)
            .map(|i| {
                let (shared, paces) = (&shared, (&own_pace, &picture_pace));
                s.spawn(move || {
                    if let Err(e) = get_pictures(net, site, i, paces, shared) {
                        shared.fail(net, e);
                    }
                })
            })
            .collect();
        while !(pages.is_finished() && workers.iter().all(|w| w.is_finished())) {
            let done = shared.pages.load(Ordering::Relaxed);
            let pictures = shared.pictures.load(Ordering::Relaxed);
            let known = shared.queue.lock().map_or(0, |q| q.asked.len() as u64);
            // The pages are the slow part; pictures keep up with them.
            let left = (done >= have + 20 && done < total).then(|| {
                started
                    .elapsed()
                    .mul_f64((total - done) as f64 / (done - have) as f64)
            });
            let go_on = progress(Progress {
                stage: Stage::Downloading,
                pages: (done, total),
                pictures: (pictures.min(known), known),
                bytes: net.bytes.load(Ordering::Relaxed),
                left,
            });
            if !go_on {
                net.stop.store(true, Ordering::Relaxed);
                shared.more.notify_all();
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        pages.join().expect("the worker does not panic")
    });
    if let Some(e) = shared.failure.into_inner().unwrap_or(None) {
        return Err(e);
    }
    if net.stop.load(Ordering::Relaxed) {
        return Err(Error::Cancelled);
    }
    if failed.len() as u64 > (total / FEW).max(3) {
        return Err(Error::Incomplete(failed.len() as u64));
    }
    let queue = shared.queue.into_inner().unwrap_or_else(|e| e.into_inner());
    let store = shared.store.into_inner().unwrap_or_else(|e| e.into_inner());
    let refused = queue
        .asked
        .keys()
        .filter(|k| !store.pictures.contains_key(*k))
        .count() as u64;
    Ok(Lacking {
        pages: failed,
        pictures: shared.pictures_failed.into_inner(),
        refused,
        refused_by: queue.given_up,
    })
}

fn get_pages(
    net: &Net,
    site: &Site,
    options: Options,
    pace: &Pace,
    todo: &[&Listed],
    shared: &Shared,
) -> Result<HashSet<String>> {
    let mut failed: Vec<&Listed> = Vec::new();
    let mut in_a_row = 0;
    for p in todo {
        match get_page(net, site, options, pace, p, shared) {
            Ok(()) => in_a_row = 0,
            Err(e @ (Error::Cancelled | Error::Refused(_) | Error::Io(_))) => return Err(e),
            Err(e) => {
                in_a_row += 1;
                failed.push(p);
                if in_a_row >= GIVE_UP_AFTER || matches!(e, Error::Network(_)) {
                    return Err(e);
                }
            }
        }
    }
    // Once more, for those that failed for a reason that passes.
    failed.retain(|p| get_page(net, site, options, pace, p, shared).is_err());
    Ok(failed.into_iter().map(|p| p.title.clone()).collect())
}

fn get_page(
    net: &Net,
    site: &Site,
    options: Options,
    pace: &Pace,
    p: &Listed,
    shared: &Shared,
) -> Result<()> {
    let id = p.id.to_string();
    let v = net.api(
        &site.api,
        &[
            ("action", "parse"),
            ("pageid", &id),
            ("prop", "text"),
            ("disableeditsection", "1"),
            ("disablelimitreport", "1"),
            ("disabletoc", "1"),
        ],
        pace,
    )?;
    let text = v["parse"]["text"]
        .as_str()
        .ok_or_else(|| Error::Format("a page without its text".into()))?;
    let wants = if options.pictures {
        html::pictures(text, site)
    } else {
        Vec::new()
    };
    shared
        .store
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .add_page(&p.title, p.revision, &wants, text)?;
    shared.want(&wants);
    shared.pages.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

/// One of several workers that get the pictures waiting. A server that will
/// not send them does not stop the pages: the pictures it withholds are
/// left for another time.
fn get_pictures(
    net: &Net,
    site: &Site,
    n: usize,
    (own, theirs): (&Pace, &Pace),
    shared: &Shared,
) -> Result<()> {
    loop {
        let w = {
            let mut q = shared.queue.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if net.stop.load(Ordering::Relaxed) {
                    return Err(Error::Cancelled);
                }
                if q.given_up.is_some() {
                    return Ok(());
                }
                // The wiki's own server gets fewer requests at a time, and
                // so does one that has had enough.
                let ours = q.waiting.front().is_some_and(|w| {
                    if q.slowed {
                        n == 0
                    } else {
                        n < SAME_HOST_WORKERS || host(&w.url) != site.host()
                    }
                });
                if ours && let Some(w) = q.waiting.pop_front() {
                    break w;
                }
                if q.closed && q.waiting.is_empty() {
                    return Ok(());
                }
                q = shared
                    .more
                    .wait_timeout(q, Duration::from_millis(200))
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
        };
        let pace = if host(&w.url) == site.host() {
            own
        } else {
            theirs
        };
        let (data, answer) = match net.get_patiently(&w.url, pace) {
            Ok(r) if r.status == 200 && pack::picture_type(&r.body).is_some() => {
                (Some(r.body), String::new())
            }
            // Not there, or not a picture that can be shown.
            Ok(r) if matches!(r.status, 200 | 404 | 410) => {
                shared.pictures_failed.fetch_add(1, Ordering::Relaxed);
                (Some(Vec::new()), String::new())
            }
            Err(e @ Error::Cancelled) => return Err(e),
            Ok(r) => (None, format!("answer {}", r.status)),
            Err(e) => (None, e.to_string()),
        };
        let data = match data {
            Some(data) => data,
            None if refused(&w, &answer, pace, shared) => {
                shared.pictures_failed.fetch_add(1, Ordering::Relaxed);
                Vec::new()
            }
            None => continue,
        };
        if !data.is_empty() {
            let mut q = shared.queue.lock().unwrap_or_else(|e| e.into_inner());
            q.in_a_row = 0;
            q.answered = true;
        }
        let mut store = shared.store.lock().unwrap_or_else(|e| e.into_inner());
        // A smaller copy got before is better than none.
        if !(data.is_empty() && store.pictures.contains_key(&w.key)) {
            store.add_picture(&w.key, w.width, &data)?;
        }
        drop(store);
        shared.pictures.fetch_add(1, Ordering::Relaxed);
    }
}

/// A picture was refused: it is asked for once more, later. When a server
/// refuses one after another, it is given a rest and then asked slowly; if
/// it still refuses, or never sent any, no more are asked for this time.
/// True for one refused time and again by a server that sends others: it is
/// that picture that cannot be had.
fn refused(w: &Want, answer: &str, pace: &Pace, shared: &Shared) -> bool {
    let mut q = shared.queue.lock().unwrap_or_else(|e| e.into_inner());
    if q.given_up.is_some() {
        return false;
    }
    let times = q.refused.entry(w.key.clone()).or_default();
    *times += 1;
    if *times >= 3 && q.answered {
        return true;
    }
    q.waiting.push_back(w.clone());
    q.in_a_row += 1;
    if q.in_a_row < REFUSALS {
        return false;
    }
    q.in_a_row = 0;
    if q.answered && !q.slowed {
        q.slowed = true;
        pace.slow_to(SLOW_GAP);
        pace.hold(Duration::from_millis(REST_MS.load(Ordering::Relaxed)));
    } else {
        q.given_up = Some(format!("{} ({answer})", host(&w.url)));
        q.waiting.clear();
        shared.more.notify_all();
    }
    false
}
