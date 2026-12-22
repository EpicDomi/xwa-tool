//! What has been downloaded so far: a `.part` file of records, each added
//! at its end when it arrives, so that a download that stops, even when
//! the computer does, carries on with everything that had come.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use serde_json::{Value, json};

use crate::Result;
use crate::html::Want;

const MAGIC: &[u8; 8] = b"XWAWIKI1";

/// Where a record's content is in the file.
#[derive(Debug, Clone, Copy)]
struct At {
    offset: u64,
    len: u32,
}

#[derive(Debug, Clone)]
pub struct Page {
    pub revision: u64,
    pub wants: Vec<Want>,
    at: At,
}

#[derive(Debug, Clone, Copy)]
pub struct Picture {
    /// The width it was asked for at.
    pub width: u32,
    at: Option<At>,
}

pub struct Store {
    file: File,
    end: u64,
    /// By title.
    pub pages: HashMap<String, Page>,
    /// By key; one the server does not have is kept as such.
    pub pictures: HashMap<String, Picture>,
}

impl Store {
    /// Opens the file at `path`, with what it holds if it is of the same
    /// download (`what`), or else starts it anew.
    pub fn open(path: &Path, what: &str) -> Result<Store> {
        let mut s = Store {
            file: File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(path)?,
            end: 0,
            pages: HashMap::new(),
            pictures: HashMap::new(),
        };
        if !s.load(what)? {
            s.file.set_len(0)?;
            s.file.seek(SeekFrom::Start(0))?;
            s.file.write_all(MAGIC)?;
            s.end = MAGIC.len() as u64;
            s.pages.clear();
            s.pictures.clear();
            s.append(&json!({ "of": what }), &[])?;
        }
        Ok(s)
    }

    fn load(&mut self, what: &str) -> Result<bool> {
        let size = self.file.metadata()?.len();
        let mut magic = [0u8; 8];
        if size < 8 || self.file.read_exact(&mut magic).is_err() || &magic != MAGIC {
            return Ok(false);
        }
        self.end = 8;
        let mut first = true;
        // Read up to the first record that is not whole: the last one, when
        // writing it was cut short.
        let mut reader = std::io::BufReader::with_capacity(1 << 20, self.file.try_clone()?);
        let mut head = [0u8; 12];
        while size - self.end >= 12 && reader.read_exact(&mut head).is_ok() {
            let n = |i: usize| u32::from_le_bytes(head[i..i + 4].try_into().unwrap());
            let (info_len, len, crc) = (n(0), n(4), n(8));
            if info_len as u64 + len as u64 > size - self.end - 12 {
                break;
            }
            let mut body = vec![0u8; (info_len + len) as usize];
            reader.read_exact(&mut body)?;
            if crc32fast::hash(&body) != crc {
                break;
            }
            let Ok(info) = serde_json::from_slice::<Value>(&body[..info_len as usize]) else {
                break;
            };
            if first {
                if info["of"] != what {
                    return Ok(false);
                }
                first = false;
            }
            let at = At {
                offset: self.end + 12 + info_len as u64,
                len,
            };
            self.note(&info, at);
            self.end += 12 + info_len as u64 + len as u64;
        }
        self.file.set_len(self.end)?;
        Ok(!first)
    }

    fn note(&mut self, info: &Value, at: At) {
        if let Some(title) = info["page"].as_str() {
            let wants = info["wants"].as_array().map_or(&[][..], Vec::as_slice);
            self.pages.insert(
                title.to_string(),
                Page {
                    revision: info["revision"].as_u64().unwrap_or(0),
                    wants: wants.iter().filter_map(Want::from_json).collect(),
                    at,
                },
            );
        } else if let Some(key) = info["picture"].as_str() {
            self.pictures.insert(
                key.to_string(),
                Picture {
                    width: info["width"].as_u64().unwrap_or(0) as u32,
                    at: (at.len > 0).then_some(at),
                },
            );
        }
    }

    fn append(&mut self, info: &Value, data: &[u8]) -> Result<()> {
        let info_bytes = info.to_string().into_bytes();
        let mut crc = crc32fast::Hasher::new();
        crc.update(&info_bytes);
        crc.update(data);
        let mut record = Vec::with_capacity(12 + info_bytes.len() + data.len());
        record.extend((info_bytes.len() as u32).to_le_bytes());
        record.extend((data.len() as u32).to_le_bytes());
        record.extend(crc.finalize().to_le_bytes());
        record.extend(&info_bytes);
        record.extend(data);
        self.file.seek(SeekFrom::Start(self.end))?;
        self.file.write_all(&record)?;
        let at = At {
            offset: self.end + 12 + info_bytes.len() as u64,
            len: data.len() as u32,
        };
        self.end += record.len() as u64;
        self.note(info, at);
        Ok(())
    }

    pub fn add_page(
        &mut self,
        title: &str,
        revision: u64,
        wants: &[Want],
        html: &str,
    ) -> Result<()> {
        let wants: Vec<Value> = wants.iter().map(Want::to_json).collect();
        let packed = zstd::bulk::compress(html.as_bytes(), 3)?;
        self.append(
            &json!({ "page": title, "revision": revision, "wants": wants }),
            &packed,
        )
    }

    /// Adds a picture; empty `data` says that the server does not have it.
    pub fn add_picture(&mut self, key: &str, width: u32, data: &[u8]) -> Result<()> {
        self.append(&json!({ "picture": key, "width": width }), data)
    }

    fn read(&mut self, at: At) -> Result<Vec<u8>> {
        let mut data = vec![0u8; at.len as usize];
        self.file.seek(SeekFrom::Start(at.offset))?;
        self.file.read_exact(&mut data)?;
        Ok(data)
    }

    pub fn page_html(&mut self, title: &str) -> Result<Option<String>> {
        let Some(at) = self.pages.get(title).map(|p| p.at) else {
            return Ok(None);
        };
        let html = zstd::decode_all(&self.read(at)?[..])?;
        Ok(Some(String::from_utf8_lossy(&html).into_owned()))
    }

    pub fn picture_data(&mut self, key: &str) -> Result<Option<Vec<u8>>> {
        match self.pictures.get(key).and_then(|p| p.at) {
            Some(at) => Ok(Some(self.read(at)?)),
            None => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_download_cut_short_carries_on_from_what_came_whole() {
        let path = std::env::temp_dir().join(format!("xwa-wiki-store-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let want = Want {
            key: "https://x/a.png".into(),
            url: "https://x/thumb/a.png/80px-a.png".into(),
            width: 80,
        };
        let mut s = Store::open(&path, "dune maxi").unwrap();
        s.add_page("Arrakis", 7, std::slice::from_ref(&want), "<p>Dune</p>")
            .unwrap();
        s.add_picture(&want.key, 80, b"png").unwrap();
        s.add_picture("https://x/gone.png", 80, b"").unwrap();
        s.add_page("Caladan", 9, &[], "<p>Sea</p>").unwrap();
        drop(s);
        // The last record loses its end.
        let len = std::fs::metadata(&path).unwrap().len();
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(len - 3)
            .unwrap();

        let mut s = Store::open(&path, "dune maxi").unwrap();
        assert_eq!(s.pages.len(), 1);
        assert_eq!(s.pages["Arrakis"].revision, 7);
        assert_eq!(
            s.pages["Arrakis"].wants[..],
            std::slice::from_ref(&want)[..]
        );
        assert_eq!(
            s.page_html("Arrakis").unwrap().as_deref(),
            Some("<p>Dune</p>")
        );
        assert_eq!(
            s.picture_data(&want.key).unwrap().as_deref(),
            Some(&b"png"[..])
        );
        assert!(s.pictures.contains_key("https://x/gone.png"));
        assert_eq!(s.picture_data("https://x/gone.png").unwrap(), None);
        // More goes after it, and is there next time.
        s.add_page("Caladan", 10, &[], "<p>Sea</p>").unwrap();
        drop(s);
        let s = Store::open(&path, "dune maxi").unwrap();
        assert_eq!(s.pages["Caladan"].revision, 10);
        drop(s);
        // Another download's file is not carried on with.
        assert!(Store::open(&path, "dune nopic").unwrap().pages.is_empty());
        std::fs::remove_file(&path).unwrap();
    }
}
