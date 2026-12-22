//! Downloads a whole wiki from its own site, for wikis the Kiwix library
//! does not have: Fandom's, and any other that runs MediaWiki and lets
//! programs read it.
//!
//! [`Site::find`] finds a wiki from whatever address someone gives for it.
//! [`download`] then lists its articles and redirects, gets each article
//! as the wiki renders it and the pictures in it, and writes them to a ZIM
//! file, which the converter (and Kiwix's apps) read like any other.
//!
//! Everything comes through MediaWiki's API, which is there for programs.
//! It asks for one page at a time, says who it is, waits when told to, and
//! keeps to the site's `robots.txt`; a site that turns programs away is
//! left alone. What has arrived is kept in a `.part` file, so a download
//! that stops carries on from there.

mod fetch;
mod html;
mod net;
mod pack;
mod robots;
mod site;
mod store;

use std::path::PathBuf;
use std::time::Duration;

#[doc(hidden)]
pub use fetch::REST_MS;
pub use fetch::download;
pub use site::Site;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("network error: {0}")]
    Network(String),
    #[error("{0} is not an address")]
    Address(String),
    #[error("no wiki was found at {0} (it must run MediaWiki, as Wikipedia and Fandom do)")]
    NoWiki(String),
    #[error("{0} does not let programs download its pages")]
    Refused(String),
    #[error("{0} asks programs not to download its pages (in its robots.txt)")]
    Robots(String),
    #[error("unexpected reply from the wiki: {0}")]
    Format(String),
    #[error("{0} pages could not be downloaded; try again to carry on with them")]
    Incomplete(u64),
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("could not write the ZIM file: {0}")]
    Zim(#[from] xwa_zim::Error),
    #[error("cancelled")]
    Cancelled,
}

pub type Result<T> = std::result::Result<T, Error>;

/// What to download.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    pub pictures: bool,
}

impl Options {
    /// The kind of ZIM this makes, as Kiwix names them.
    pub fn flavour(self) -> &'static str {
        if self.pictures { "maxi" } else { "nopic" }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// Asking the wiki what pages it has.
    Listing,
    /// Getting pages and pictures.
    Downloading,
    /// Writing the ZIM file.
    Packing,
}

#[derive(Debug, Clone, Copy)]
pub struct Progress {
    pub stage: Stage,
    /// Pages got (or written), and in all.
    pub pages: (u64, u64),
    /// Pictures got, and known of so far: each page may bring more.
    pub pictures: (u64, u64),
    /// Received this time.
    pub bytes: u64,
    /// How long is left, once there is enough to go on.
    pub left: Option<Duration>,
}

/// What a download made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Saved {
    pub path: PathBuf,
    pub size: u64,
    pub pages: u64,
    /// Pages the wiki could not give.
    pub pages_failed: u64,
    pub pictures: u64,
    /// Pictures the server does not have.
    pub pictures_failed: u64,
    /// Pictures it would not send this time. What was downloaded is kept,
    /// so downloading again gets only these.
    pub pictures_missing: u64,
    /// Which server that was, and its answer.
    pub refused_by: Option<String>,
}
