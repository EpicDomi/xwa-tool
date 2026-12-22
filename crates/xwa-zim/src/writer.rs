//! Writing ZIM files (openZIM format 6.3, as libzim 9 writes them), for the
//! wikis xwa-tool downloads itself. Kiwix's own apps read them too.
//!
//! Content is written as it is added, text in Zstandard clusters and
//! pictures in clusters of their own, uncompressed; only the directory is
//! kept in memory. [`ZimWriter::finish`] writes the directory, the list of
//! articles by title, the pointers and the checksum, and only then the
//! header, so an unfinished file never passes for a ZIM.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

use md5::{Digest, Md5};

use crate::{Error, Result};

/// Content gathered into a cluster before it is written.
const CLUSTER: usize = 2 << 20;
const HEADER: u64 = 80;
const LEVEL: i32 = 15;
const NONE: u32 = u32::MAX;
const LISTING: &str = "listing/titleOrdered/v1";
const LISTING_MIME: &str = "application/octet-stream+zimlisting";
const TEXT_MIME: &str = "text/plain";

enum Place {
    Blob { mime: u16, cluster: u32, blob: u32 },
    Redirect { to: (u8, String) },
}

struct Dirent {
    /// Empty when it is the path.
    title: String,
    place: Place,
    /// An article (or a redirect to one), found by its title.
    front: bool,
}

/// A cluster being filled.
struct Filling {
    number: u32,
    compressed: bool,
    ends: Vec<u32>,
    data: Vec<u8>,
}

impl Filling {
    /// The cluster as stored: what kind it is, then where each blob starts,
    /// then the blobs.
    fn pack(&self) -> Result<Vec<u8>> {
        let table = (self.ends.len() as u32 + 1) * 4;
        let mut body = Vec::with_capacity(table as usize + self.data.len());
        body.extend(table.to_le_bytes());
        for end in &self.ends {
            body.extend((table + end).to_le_bytes());
        }
        body.extend(&self.data);
        let mut out = vec![if self.compressed { 5u8 } else { 1 }];
        if self.compressed {
            out.extend(zstd::bulk::compress(&body, LEVEL)?);
        } else {
            out.extend(body);
        }
        Ok(out)
    }
}

/// How an entry's content is stored and listed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// An article: compressed, and listed by its title.
    Article,
    /// Other text (styles, redirect pages): compressed.
    Text,
    /// Already compressed content, such as pictures.
    Media,
}

pub struct ZimWriter {
    file: BufWriter<File>,
    at: u64,
    mimes: Vec<String>,
    counts: BTreeMap<u16, u64>,
    entries: BTreeMap<(u8, String), Dirent>,
    text: Option<Filling>,
    media: Option<Filling>,
    /// Full text clusters, compressed together on several threads.
    full: Vec<Filling>,
    threads: usize,
    /// Where each cluster is, in the order they were begun.
    clusters: Vec<u64>,
    main: Option<String>,
}

impl ZimWriter {
    /// Starts a ZIM holding content of these MIME types.
    pub fn create(path: impl AsRef<Path>, mimes: &[&str]) -> Result<Self> {
        let mut list: Vec<String> = Vec::new();
        for m in mimes.iter().copied().chain([TEXT_MIME, LISTING_MIME]) {
            if !list.iter().any(|l| l == m) {
                list.push(m.to_string());
            }
        }
        let mut head = vec![0u8; HEADER as usize];
        for m in &list {
            head.extend(m.as_bytes());
            head.push(0);
        }
        head.push(0);
        let mut file = BufWriter::with_capacity(
            1 << 20,
            File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(path)?,
        );
        file.write_all(&head)?;
        Ok(Self {
            file,
            at: head.len() as u64,
            mimes: list,
            counts: BTreeMap::new(),
            entries: BTreeMap::new(),
            text: None,
            media: None,
            full: Vec::new(),
            threads: std::thread::available_parallelism().map_or(1, |n| n.get()),
            clusters: Vec::new(),
            main: None,
        })
    }

    /// Adds content at `path`. A path added before keeps its first content.
    pub fn add(
        &mut self,
        path: &str,
        title: &str,
        mime: &str,
        data: &[u8],
        kind: Kind,
    ) -> Result<()> {
        self.put(b'C', path, title, mime, data, kind)
    }

    /// Adds a metadata value (`Title`, `Language` and so on).
    pub fn add_metadata(&mut self, name: &str, value: &str) -> Result<()> {
        self.put(b'M', name, "", TEXT_MIME, value.as_bytes(), Kind::Text)
    }

    /// Adds the picture that stands for the whole ZIM, a 48 by 48 PNG.
    pub fn add_illustration(&mut self, png: &[u8]) -> Result<()> {
        let mime = "image/png";
        self.put(b'M', "Illustration_48x48@1", "", mime, png, Kind::Media)
    }

    /// Adds a redirect to the content at path `to`, which may be added
    /// later; one that leads nowhere in the end is left out.
    pub fn add_redirect(&mut self, path: &str, title: &str, to: &str) {
        self.entries
            .entry((b'C', path.to_string()))
            .or_insert_with(|| Dirent {
                title: stored_title(path, title),
                place: Place::Redirect {
                    to: (b'C', to.to_string()),
                },
                front: true,
            });
    }

    pub fn set_main_page(&mut self, path: &str) {
        self.main = Some(path.to_string());
    }

    pub fn contains(&self, path: &str) -> bool {
        self.entries.contains_key(&(b'C', path.to_string()))
    }

    fn put(
        &mut self,
        namespace: u8,
        path: &str,
        title: &str,
        mime: &str,
        data: &[u8],
        kind: Kind,
    ) -> Result<()> {
        let key = (namespace, path.to_string());
        if self.entries.contains_key(&key) {
            return Ok(());
        }
        let mime = self
            .mimes
            .iter()
            .position(|m| m == mime)
            .ok_or_else(|| Error::Unsupported(format!("a MIME type not declared: {mime}")))?
            as u16;
        let compressed = kind != Kind::Media;
        let slot = if compressed {
            &mut self.text
        } else {
            &mut self.media
        };
        let filling = slot.get_or_insert_with(|| {
            self.clusters.push(0);
            Filling {
                number: self.clusters.len() as u32 - 1,
                compressed,
                ends: Vec::new(),
                data: Vec::new(),
            }
        });
        filling.data.extend(data);
        filling.ends.push(filling.data.len() as u32);
        let place = Place::Blob {
            mime,
            cluster: filling.number,
            blob: filling.ends.len() as u32 - 1,
        };
        if filling.data.len() >= CLUSTER {
            let done = slot.take().expect("just filled");
            if compressed {
                self.full.push(done);
                if self.full.len() >= self.threads {
                    self.write_full()?;
                }
            } else {
                self.write_cluster(done.number, &done.pack()?)?;
            }
        }
        if namespace == b'C' {
            *self.counts.entry(mime).or_default() += 1;
        }
        self.entries.insert(
            key,
            Dirent {
                title: stored_title(path, title),
                place,
                front: kind == Kind::Article,
            },
        );
        Ok(())
    }

    fn write_cluster(&mut self, number: u32, packed: &[u8]) -> Result<()> {
        self.clusters[number as usize] = self.at;
        self.write(packed)
    }

    fn write_full(&mut self) -> Result<()> {
        let full = std::mem::take(&mut self.full);
        let packed: Vec<Result<Vec<u8>>> = std::thread::scope(|s| {
            let work: Vec<_> = full.iter().map(|f| s.spawn(|| f.pack())).collect();
            work.into_iter()
                .map(|w| w.join().expect("compressing does not panic"))
                .collect()
        });
        for (f, p) in full.iter().zip(packed) {
            self.write_cluster(f.number, &p?)?;
        }
        Ok(())
    }

    fn write(&mut self, data: &[u8]) -> Result<()> {
        self.file.write_all(data)?;
        self.at += data.len() as u64;
        Ok(())
    }

    /// Writes what is left and closes the file. Returns its size.
    pub fn finish(mut self) -> Result<u64> {
        let counter: Vec<String> = self
            .counts
            .iter()
            .map(|(m, n)| format!("{}={n}", self.mimes[*m as usize]))
            .collect();
        self.add_metadata("Counter", &counter.join(";"))?;
        self.drop_dangling();
        if let Some(main) = self.main.take()
            && self.contains(&main)
        {
            self.entries.insert(
                (b'W', "mainPage".into()),
                Dirent {
                    title: String::new(),
                    place: Place::Redirect { to: (b'C', main) },
                    front: false,
                },
            );
        }
        // The title listing is an entry itself: its place in the directory
        // counts, though it comes after everything it lists.
        self.entries.insert(
            (b'X', LISTING.into()),
            Dirent {
                title: String::new(),
                place: Place::Redirect {
                    to: (b'X', LISTING.into()),
                },
                front: false,
            },
        );
        let index: BTreeMap<&(u8, String), u32> = self.entries.keys().zip(0..).collect();
        let mut by_title: Vec<(&str, u32)> = self
            .entries
            .iter()
            .filter(|(_, d)| d.front)
            .map(|(k, d)| {
                let title = if d.title.is_empty() { &k.1 } else { &d.title };
                (title.as_str(), index[k])
            })
            .collect();
        by_title.sort_unstable();
        let listing: Vec<u8> = by_title.iter().flat_map(|(_, i)| i.to_le_bytes()).collect();
        self.entries.remove(&(b'X', LISTING.to_string()));
        // Uncompressed, as readers expect to map it.
        self.put(b'X', LISTING, "", LISTING_MIME, &listing, Kind::Media)?;

        for slot in [self.text.take(), self.media.take()].into_iter().flatten() {
            self.full.push(slot);
        }
        self.write_full()?;

        let index: BTreeMap<(u8, String), u32> = self.entries.keys().cloned().zip(0..).collect();
        let entries = std::mem::take(&mut self.entries);
        // Clusters are numbered in the order they lie in the file, as
        // readers may expect, not that in which they were begun.
        let mut order: Vec<(u64, usize)> = std::mem::take(&mut self.clusters)
            .into_iter()
            .zip(0..)
            .collect();
        order.sort_unstable();
        let mut renumbered = vec![0u32; order.len()];
        for (new, (_, old)) in order.iter().enumerate() {
            renumbered[*old] = new as u32;
        }
        let mut places = Vec::with_capacity(entries.len());
        for ((namespace, path), d) in &entries {
            places.push(self.at);
            let mut b = Vec::with_capacity(20 + path.len() + d.title.len());
            match &d.place {
                Place::Blob {
                    mime,
                    cluster,
                    blob,
                } => {
                    b.extend(mime.to_le_bytes());
                    b.extend([0, *namespace]);
                    b.extend(0u32.to_le_bytes());
                    b.extend(renumbered[*cluster as usize].to_le_bytes());
                    b.extend(blob.to_le_bytes());
                }
                Place::Redirect { to } => {
                    b.extend(0xFFFFu16.to_le_bytes());
                    b.extend([0, *namespace]);
                    b.extend(0u32.to_le_bytes());
                    b.extend(index[to].to_le_bytes());
                }
            }
            b.extend(path.as_bytes());
            b.push(0);
            b.extend(d.title.as_bytes());
            b.push(0);
            self.write(&b)?;
        }
        let path_ptrs = self.at;
        self.write(
            &places
                .iter()
                .flat_map(|p| p.to_le_bytes())
                .collect::<Vec<_>>(),
        )?;
        let cluster_ptrs = self.at;
        self.write(
            &order
                .iter()
                .flat_map(|p| p.0.to_le_bytes())
                .collect::<Vec<_>>(),
        )?;
        let checksum = self.at;

        let mut h = Vec::with_capacity(HEADER as usize);
        h.extend(crate::MAGIC.to_le_bytes());
        h.extend(6u16.to_le_bytes());
        h.extend(3u16.to_le_bytes());
        // Told apart from other ZIMs by when it was made and what it holds.
        let mut id = Md5::new();
        id.update(checksum.to_le_bytes());
        for (_, path) in entries.keys() {
            id.update(path.as_bytes());
        }
        if let Ok(t) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
            id.update(t.as_nanos().to_le_bytes());
        }
        h.extend(id.finalize());
        h.extend((entries.len() as u32).to_le_bytes());
        h.extend((order.len() as u32).to_le_bytes());
        h.extend(path_ptrs.to_le_bytes());
        h.extend(crate::NO_POSITION.to_le_bytes());
        h.extend(cluster_ptrs.to_le_bytes());
        h.extend(HEADER.to_le_bytes());
        let main = index.get(&(b'W', "mainPage".to_string()));
        h.extend(main.copied().unwrap_or(NONE).to_le_bytes());
        h.extend(NONE.to_le_bytes());
        h.extend(checksum.to_le_bytes());

        self.file.flush()?;
        let mut file = self.file.into_inner().map_err(|e| e.into_error())?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&h)?;
        file.seek(SeekFrom::Start(0))?;
        let mut sum = Md5::new();
        let mut buf = vec![0u8; 1 << 20];
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            sum.update(&buf[..n]);
        }
        file.write_all(&sum.finalize())?;
        file.sync_all()?;
        Ok(checksum + 16)
    }

    /// Takes out redirects that end nowhere: at a missing path, or in a
    /// circle.
    fn drop_dangling(&mut self) {
        let lost: Vec<(u8, String)> = self
            .entries
            .iter()
            .filter(|(_, d)| {
                let mut place = &d.place;
                for _ in 0..16 {
                    match place {
                        Place::Blob { .. } => return false,
                        Place::Redirect { to } => match self.entries.get(to) {
                            Some(next) => place = &next.place,
                            None => return true,
                        },
                    }
                }
                true
            })
            .map(|(k, _)| k.clone())
            .collect();
        for k in &lost {
            self.entries.remove(k);
        }
    }
}

fn stored_title(path: &str, title: &str) -> String {
    if title == path {
        String::new()
    } else {
        title.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Archive, Compression, Target};

    fn build(name: &str, fill: impl FnOnce(&mut ZimWriter)) -> (std::path::PathBuf, Archive) {
        let path =
            std::env::temp_dir().join(format!("xwa-zim-write-{name}-{}.zim", std::process::id()));
        let mut w = ZimWriter::create(&path, &["text/html", "image/png", "image/webp"]).unwrap();
        fill(&mut w);
        let size = w.finish().unwrap();
        assert_eq!(size, std::fs::metadata(&path).unwrap().len());
        let zim = Archive::open(&path).unwrap();
        (path, zim)
    }

    #[test]
    fn what_is_written_reads_back() {
        // Enough text for several clusters, and pictures between.
        let page = |i: usize| format!("<p>{}</p>", format!("Page {i}. ").repeat(9000));
        let (path, zim) = build("roundtrip", |w| {
            for i in 0..60 {
                let title = format!("Page {i}");
                let at = title.replace(' ', "_");
                w.add(&at, &title, "text/html", page(i).as_bytes(), Kind::Article)
                    .unwrap();
                w.add(
                    &format!("_a/{i}"),
                    "",
                    "image/png",
                    &[i as u8; 9],
                    Kind::Media,
                )
                .unwrap();
            }
            w.add_redirect("Zed", "Zed", "Page_7");
            w.add_redirect("Twice", "Twice", "Zed");
            w.add_redirect("Lost", "Lost", "Nowhere");
            w.add_redirect("Round", "Round", "About");
            w.add_redirect("About", "About", "Round");
            w.set_main_page("Page_3");
            w.add_metadata("Title", "Tëst").unwrap();
        });
        let h = zim.header();
        assert_eq!((h.major_version, h.minor_version), (6, 3));
        for i in [0, 31, 59] {
            let e = zim.find(b'C', &format!("Page_{i}")).unwrap().unwrap();
            assert_eq!(e.display_title(), format!("Page {i}"));
            assert_eq!(zim.mime_type(&e), Some("text/html"));
            assert_eq!(zim.content(&e).unwrap(), page(i).as_bytes());
            let e = zim.find(b'C', &format!("_a/{i}")).unwrap().unwrap();
            assert_eq!(zim.content(&e).unwrap(), [i as u8; 9]);
            let Target::Blob { cluster, .. } = e.target else {
                panic!("a picture")
            };
            let info = zim.cluster_info(cluster).unwrap();
            assert_eq!(info.compression, Compression::None);
        }
        assert!(zim.cluster_count() > 3);
        let follow = |p: &str| {
            zim.find(b'C', p)
                .unwrap()
                .map(|e| zim.resolve(e).unwrap().path)
        };
        assert_eq!(follow("Twice").as_deref(), Some("Page_7"));
        for lost in ["Lost", "Round", "About"] {
            assert_eq!(follow(lost), None, "{lost} leads nowhere");
        }
        let main = zim.entry(h.main_page.unwrap()).unwrap();
        assert_eq!(zim.resolve(main).unwrap().path, "Page_3");
        assert_eq!(
            zim.metadata("Title").unwrap().as_deref(),
            Some("Tëst".as_bytes())
        );
        assert_eq!(
            zim.metadata("Counter").unwrap().as_deref(),
            Some(&b"text/html=60;image/png=60"[..])
        );
        // Articles and their redirects by title; not the pictures.
        let titles: Vec<String> = zim
            .title_listing()
            .unwrap()
            .unwrap()
            .iter()
            .map(|&i| zim.entry(i).unwrap().display_title().to_string())
            .collect();
        assert_eq!(titles.len(), 62);
        assert!(titles.is_sorted());
        assert_eq!(titles.last().map(String::as_str), Some("Zed"));

        // The checksum is the MD5 of all before it.
        let bytes = std::fs::read(&path).unwrap();
        let (body, sum) = bytes.split_at(bytes.len() - 16);
        assert_eq!(h.checksum_pos as usize, body.len());
        assert_eq!(&Md5::digest(body)[..], sum);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn an_unfinished_file_is_not_a_zim() {
        let path =
            std::env::temp_dir().join(format!("xwa-zim-unfinished-{}.zim", std::process::id()));
        let mut w = ZimWriter::create(&path, &["text/html"]).unwrap();
        w.add("A", "A", "text/html", b"<p>A</p>", Kind::Article)
            .unwrap();
        assert!(
            w.add("B", "B", "image/tiff", b"", Kind::Media).is_err(),
            "only the types declared"
        );
        drop(w);
        assert!(matches!(Archive::open(&path), Err(Error::BadMagic)));
        std::fs::remove_file(path).unwrap();
    }
}
