//! Requests to the wiki: one name, patience, and the pace it asks for.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::Value;

use crate::{Error, Result};

const USER_AGENT: &str = concat!(
    "xwa-tool/",
    env!("CARGO_PKG_VERSION"),
    " (",
    env!("CARGO_PKG_REPOSITORY"),
    ")"
);

/// What a query value may hold as it is.
const VALUE: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

/// How often a request is tried before it is given up.
const TRIES: u32 = 6;
/// The longest wait a server is given before its request is given up.
const LONGEST_WAIT: Duration = Duration::from_secs(300);

pub struct Net {
    agent: ureq::Agent,
    /// Set to stop: waits end, and nothing more is asked for.
    pub stop: AtomicBool,
    pub bytes: AtomicU64,
}

pub struct Reply {
    pub status: u16,
    pub body: Vec<u8>,
    retry_after: Option<Duration>,
}

/// A pace to keep: no request sooner than `gap` after the one before.
pub struct Pace {
    gap: Mutex<Duration>,
    next: Mutex<Instant>,
}

impl Pace {
    pub fn new(gap: Duration) -> Self {
        Self {
            gap: Mutex::new(gap),
            next: Mutex::new(Instant::now()),
        }
    }

    /// How long to wait before the next request, whose turn this takes.
    fn turn(&self) -> Duration {
        let now = Instant::now();
        let gap = *self.gap.lock().unwrap_or_else(|e| e.into_inner());
        let mut next = self.next.lock().unwrap_or_else(|e| e.into_inner());
        let at = (*next).max(now);
        *next = at + gap;
        at - now
    }

    /// From now on, at least `gap` between requests.
    pub fn slow_to(&self, gap: Duration) {
        let mut g = self.gap.lock().unwrap_or_else(|e| e.into_inner());
        *g = (*g).max(gap);
    }

    /// No request before `wait` is over.
    pub fn hold(&self, wait: Duration) {
        let mut next = self.next.lock().unwrap_or_else(|e| e.into_inner());
        *next = (*next).max(Instant::now() + wait);
    }
}

impl Net {
    pub fn new() -> Self {
        // The system's certificates and proxy, as for other downloads.
        let tls = ureq::tls::TlsConfig::builder()
            .root_certs(ureq::tls::RootCerts::PlatformVerifier)
            .build();
        let config = ureq::Agent::config_builder()
            .tls_config(tls)
            .user_agent(USER_AGENT)
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(30)))
            .timeout_global(Some(Duration::from_secs(120)))
            .build();
        Self {
            agent: config.into(),
            stop: AtomicBool::new(false),
            bytes: AtomicU64::new(0),
        }
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// Waits, unless stopped.
    fn wait(&self, time: Duration) -> Result<()> {
        let until = Instant::now() + time;
        loop {
            if self.stopped() {
                return Err(Error::Cancelled);
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            std::thread::sleep(left.min(Duration::from_millis(100)));
        }
    }

    /// Asks once.
    pub fn get(&self, url: &str) -> Result<Reply> {
        let network = |e: ureq::Error| Error::Network(e.to_string());
        let mut resp = self.agent.get(url).call().map_err(network)?;
        let retry_after = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok()?.trim().parse().ok())
            .map(Duration::from_secs);
        let body = resp
            .body_mut()
            .with_config()
            .limit(64 << 20)
            .read_to_vec()
            .map_err(network)?;
        self.bytes.fetch_add(body.len() as u64, Ordering::Relaxed);
        Ok(Reply {
            status: resp.status().as_u16(),
            body,
            retry_after,
        })
    }

    /// Asks at `pace`, again after a while when the server is busy or the
    /// network fails. Any other answer, good or bad, is returned.
    pub fn get_patiently(&self, url: &str, pace: &Pace) -> Result<Reply> {
        let mut last = None;
        for attempt in 0..TRIES {
            self.wait(pace.turn())?;
            let pause = Duration::from_secs(2 << attempt);
            match self.get(url) {
                Ok(r) if r.status == 429 || r.status >= 500 => {
                    let wait = r.retry_after.unwrap_or(pause);
                    last = Some(Error::Network(format!("the server answered {}", r.status)));
                    if wait > LONGEST_WAIT {
                        break;
                    }
                    // A busy server is left alone by every request.
                    pace.hold(wait);
                }
                Ok(r) => return Ok(r),
                Err(e) => {
                    last = Some(e);
                    pace.hold(pause);
                }
            }
        }
        Err(last.expect("it was tried"))
    }

    /// Asks the API at `api`, waiting when the wiki says it is busy.
    pub fn api(&self, api: &str, query: &[(&str, &str)], pace: &Pace) -> Result<Value> {
        let mut url = format!("{api}?format=json&formatversion=2");
        for (k, v) in query {
            url += &format!("&{k}={}", utf8_percent_encode(v, VALUE));
        }
        let mut tries = 0;
        loop {
            // "maxlag" has a wiki whose databases are behind say so, rather
            // than fall further behind for our sake.
            let lag = if tries < TRIES { "&maxlag=5" } else { "" };
            let r = self.get_patiently(&format!("{url}{lag}"), pace)?;
            if matches!(r.status, 401 | 403) {
                return Err(Error::Refused(host(api).to_string()));
            }
            let v: Value = serde_json::from_slice(&r.body)
                .map_err(|_| Error::Format(format!("not JSON (status {})", r.status)))?;
            match v["error"]["code"].as_str() {
                Some("maxlag" | "ratelimited" | "readonly") if tries < TRIES => {
                    tries += 1;
                    pace.hold(r.retry_after.unwrap_or(Duration::from_secs(5)));
                }
                Some("readapidenied") => return Err(Error::Refused(host(api).to_string())),
                Some(code) => {
                    let info = v["error"]["info"].as_str().unwrap_or("");
                    return Err(Error::Format(format!("{code}: {info}")));
                }
                None => return Ok(v),
            }
        }
    }
}

/// The host in a URL.
pub fn host(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    rest.split(['/', '?', '#']).next().unwrap_or(rest)
}

/// A URL's scheme and host, `https://dune.fandom.com`.
pub fn origin(url: &str) -> &str {
    let start = url.find("://").map_or(0, |i| i + 3);
    &url[..start + host(url).len()]
}
