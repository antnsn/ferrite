//! `.torrent` parsing (BEP 3, v1) and creation.

use std::collections::BTreeMap;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use ferrite_bencode::Value;
use sha1::{Digest, Sha1};

use crate::Error;

pub type InfoHash = [u8; 20];

const MAX_PIECE_LENGTH: i64 = 256 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct FileEntry {
    /// Path relative to the save directory (includes the torrent's root
    /// folder for multi-file torrents). Components are sanitized.
    pub path: PathBuf,
    pub length: u64,
    /// Offset of this file in the torrent's contiguous byte stream.
    pub offset: u64,
}

#[derive(Debug, Clone)]
pub struct Metainfo {
    pub info_hash: InfoHash,
    pub name: String,
    pub piece_length: u32,
    pub pieces: Vec<[u8; 20]>,
    pub files: Vec<FileEntry>,
    pub total_length: u64,
    /// Announce URLs, deduplicated, in tier order.
    pub trackers: Vec<String>,
    pub private: bool,
    /// The raw info dictionary, served to peers that only have a magnet link.
    pub info_bytes: Vec<u8>,
}

fn invalid(msg: &str) -> Error {
    Error::InvalidTorrent(msg.to_string())
}

/// Turn an untrusted path component into something safe to create on any OS.
/// Rejects traversal; replaces characters Windows forbids.
fn sanitize_component(raw: &[u8]) -> Result<String, Error> {
    let s = String::from_utf8_lossy(raw);
    if s.is_empty() || s == "." || s == ".." {
        return Err(invalid("illegal path component"));
    }
    let mut out: String = s
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    while out.ends_with('.') || out.ends_with(' ') {
        out.pop();
    }
    if out.is_empty() {
        out.push('_');
    }
    // Windows device names (CON, NUL, COM1...) are unusable as file names.
    let stem = out.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit());
    if reserved {
        out.insert(0, '_');
    }
    Ok(out)
}

impl Metainfo {
    pub fn from_bytes(buf: &[u8]) -> Result<Self, Error> {
        let (root, _) = ferrite_bencode::decode_prefix(buf)?;
        let span = ferrite_bencode::dict_value_span(buf, b"info")?
            .ok_or_else(|| invalid("missing info dictionary"))?;

        let mut trackers: Vec<String> = Vec::new();
        let mut add = |v: &Value| {
            if let Some(s) = v.as_str() {
                let s = s.trim().to_string();
                if !s.is_empty() && !trackers.contains(&s) {
                    trackers.push(s);
                }
            }
        };
        if let Some(a) = root.get(b"announce") {
            add(a);
        }
        if let Some(tiers) = root.get(b"announce-list").and_then(Value::as_list) {
            for url in tiers.iter().filter_map(Value::as_list).flatten() {
                add(url);
            }
        }
        Self::from_info_bytes(&buf[span], trackers)
    }

    /// Build from a raw bencoded info dictionary, e.g. one fetched from peers
    /// for a magnet link. The caller must have verified it against the hash
    /// it asked for.
    pub fn from_info_bytes(raw: &[u8], trackers: Vec<String>) -> Result<Self, Error> {
        let info = &ferrite_bencode::decode(raw)?;
        let info_hash: InfoHash = Sha1::digest(raw).into();

        let name = sanitize_component(
            info.get(b"name").and_then(Value::as_bytes).ok_or_else(|| invalid("missing name"))?,
        )?;

        let piece_length = info
            .get(b"piece length")
            .and_then(Value::as_int)
            .filter(|&l| l > 0 && l <= MAX_PIECE_LENGTH)
            .ok_or_else(|| invalid("bad piece length"))? as u32;

        let raw_pieces =
            info.get(b"pieces").and_then(Value::as_bytes).ok_or_else(|| invalid("missing pieces"))?;
        if raw_pieces.len() % 20 != 0 {
            return Err(invalid("pieces length is not a multiple of 20"));
        }
        let pieces: Vec<[u8; 20]> =
            raw_pieces.chunks_exact(20).map(|c| c.try_into().unwrap()).collect();

        let mut files = Vec::new();
        let mut offset = 0u64;
        let mut push = |path: PathBuf, length: i64| -> Result<(), Error> {
            let length = u64::try_from(length).map_err(|_| invalid("negative file length"))?;
            files.push(FileEntry { path, length, offset });
            offset = offset.checked_add(length).ok_or_else(|| invalid("size overflow"))?;
            Ok(())
        };
        if let Some(list) = info.get(b"files").and_then(Value::as_list) {
            for f in list {
                let length =
                    f.get(b"length").and_then(Value::as_int).ok_or_else(|| invalid("file length"))?;
                let comps =
                    f.get(b"path").and_then(Value::as_list).ok_or_else(|| invalid("file path"))?;
                if comps.is_empty() {
                    return Err(invalid("empty file path"));
                }
                let mut path = PathBuf::from(&name);
                for c in comps {
                    path.push(sanitize_component(
                        c.as_bytes().ok_or_else(|| invalid("file path"))?,
                    )?);
                }
                push(path, length)?;
            }
        } else {
            let length =
                info.get(b"length").and_then(Value::as_int).ok_or_else(|| invalid("missing length"))?;
            push(PathBuf::from(&name), length)?;
        }
        let total_length = offset;
        if total_length == 0 {
            return Err(invalid("torrent has no data"));
        }
        if pieces.len() as u64 != total_length.div_ceil(piece_length as u64) {
            return Err(invalid("piece count does not match total size"));
        }

        let private = info.get(b"private").and_then(Value::as_int) == Some(1);

        Ok(Metainfo {
            info_hash,
            name,
            piece_length,
            pieces,
            files,
            total_length,
            trackers,
            private,
            info_bytes: raw.to_vec(),
        })
    }

    /// Serialize back to a `.torrent` file.
    pub fn to_torrent_bytes(&self) -> Vec<u8> {
        let mut out = b"d".to_vec();
        if !self.trackers.is_empty() {
            let tiers = self.trackers.iter().map(|t| Value::List(vec![t.as_str().into()])).collect();
            out.extend_from_slice(b"13:announce-list");
            ferrite_bencode::encode_into(&Value::List(tiers), &mut out);
        }
        out.extend_from_slice(b"4:info");
        out.extend_from_slice(&self.info_bytes);
        out.push(b'e');
        out
    }

    pub fn piece_count(&self) -> u32 {
        self.pieces.len() as u32
    }

    pub fn piece_size(&self, index: u32) -> u32 {
        let start = index as u64 * self.piece_length as u64;
        (self.total_length - start).min(self.piece_length as u64) as u32
    }

    pub fn piece_offset(&self, index: u32) -> u64 {
        index as u64 * self.piece_length as u64
    }
}

/// Build a `.torrent` for a file or directory. Returns the bencoded metainfo.
pub fn create_torrent(path: &Path, piece_length: u32, trackers: &[String]) -> io::Result<Vec<u8>> {
    assert!(piece_length > 0);
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no file name"))?
        .to_string_lossy()
        .into_owned();

    // (path components relative to the root, absolute path, length)
    let mut entries: Vec<(Vec<String>, PathBuf, u64)> = Vec::new();
    let single = path.is_file();
    if single {
        entries.push((vec![], path.to_path_buf(), path.metadata()?.len()));
    } else {
        fn walk(
            dir: &Path,
            rel: &mut Vec<String>,
            out: &mut Vec<(Vec<String>, PathBuf, u64)>,
        ) -> io::Result<()> {
            let mut items: Vec<_> = std::fs::read_dir(dir)?.collect::<Result<_, _>>()?;
            items.sort_by_key(|e| e.file_name());
            for e in items {
                rel.push(e.file_name().to_string_lossy().into_owned());
                let ty = e.file_type()?;
                if ty.is_dir() {
                    walk(&e.path(), rel, out)?;
                } else if ty.is_file() {
                    out.push((rel.clone(), e.path(), e.metadata()?.len()));
                }
                rel.pop();
            }
            Ok(())
        }
        walk(path, &mut Vec::new(), &mut entries)?;
    }

    let mut pieces = Vec::new();
    let mut buf = vec![0u8; piece_length as usize];
    let mut filled = 0usize;
    for (_, abs, _) in &entries {
        let mut f = std::fs::File::open(abs)?;
        loop {
            let n = f.read(&mut buf[filled..])?;
            if n == 0 {
                break;
            }
            filled += n;
            if filled == buf.len() {
                pieces.extend_from_slice(&Sha1::digest(&buf));
                filled = 0;
            }
        }
    }
    if filled > 0 {
        pieces.extend_from_slice(&Sha1::digest(&buf[..filled]));
    }

    let mut info: BTreeMap<Vec<u8>, Value> = BTreeMap::new();
    info.insert(b"name".to_vec(), name.as_str().into());
    info.insert(b"piece length".to_vec(), Value::Int(piece_length as i64));
    info.insert(b"pieces".to_vec(), Value::Bytes(pieces));
    if single {
        info.insert(b"length".to_vec(), Value::Int(entries[0].2 as i64));
    } else {
        let files = entries
            .iter()
            .map(|(rel, _, len)| {
                let mut d = BTreeMap::new();
                d.insert(b"length".to_vec(), Value::Int(*len as i64));
                d.insert(
                    b"path".to_vec(),
                    Value::List(rel.iter().map(|c| c.as_str().into()).collect()),
                );
                Value::Dict(d)
            })
            .collect();
        info.insert(b"files".to_vec(), Value::List(files));
    }

    let mut root: BTreeMap<Vec<u8>, Value> = BTreeMap::new();
    root.insert(b"info".to_vec(), Value::Dict(info));
    if let Some(first) = trackers.first() {
        root.insert(b"announce".to_vec(), first.as_str().into());
        root.insert(
            b"announce-list".to_vec(),
            Value::List(trackers.iter().map(|t| Value::List(vec![t.as_str().into()])).collect()),
        );
    }
    Ok(ferrite_bencode::encode(&Value::Dict(root)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_paths() {
        assert!(sanitize_component(b"..").is_err());
        assert!(sanitize_component(b"").is_err());
        assert_eq!(sanitize_component(b"a/b\\c:d").unwrap(), "a_b_c_d");
        assert_eq!(sanitize_component(b"name. ").unwrap(), "name");
        assert_eq!(sanitize_component(b"con.txt").unwrap(), "_con.txt");
    }

    #[test]
    fn rejects_traversal_in_files() {
        let t = b"d4:infod5:filesld6:lengthi1e4:pathl2:..1:aeee4:name1:n12:piece lengthi1e6:pieces20:aaaaaaaaaaaaaaaaaaaaee";
        assert!(Metainfo::from_bytes(t).is_err());
    }
}
