//! Maps the torrent's contiguous byte stream onto files on disk.
//! All methods block; call them from `spawn_blocking`.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::metainfo::Metainfo;

struct StoreFile {
    path: PathBuf,
    length: u64,
    offset: u64,
    handle: Mutex<Option<Arc<File>>>,
}

pub struct Storage {
    root: PathBuf,
    files: Vec<StoreFile>,
}

impl Storage {
    pub fn new(root: &Path, meta: &Metainfo) -> Self {
        let files = meta
            .files
            .iter()
            .map(|f| StoreFile {
                path: root.join(&f.path),
                length: f.length,
                offset: f.offset,
                handle: Mutex::new(None),
            })
            .collect();
        Storage { root: root.to_path_buf(), files }
    }

    pub fn any_file_exists(&self) -> bool {
        self.files.iter().any(|f| f.path.exists())
    }

    /// Create zero-length files, which no piece write would ever touch.
    /// Zero-length files never see a write, so they are created up front
    /// (unless excluded from the download).
    pub fn create_empty_files(&self, skip: &[bool]) -> io::Result<()> {
        let wanted = self.files.iter().enumerate().filter(|(i, _)| !skip.get(*i).copied().unwrap_or(false));
        for (_, f) in wanted.filter(|(_, f)| f.length == 0) {
            if let Some(dir) = f.path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            OpenOptions::new().write(true).create(true).truncate(false).open(&f.path)?;
        }
        Ok(())
    }

    /// Index of the first file containing byte `offset`.
    fn first_file(&self, offset: u64) -> usize {
        self.files.partition_point(|f| f.offset + f.length <= offset)
    }

    /// The open handle for `f`, opening (and for writes, creating) it on
    /// first use. The lock only guards the handle, never the I/O itself.
    fn handle(f: &StoreFile, create: bool) -> io::Result<Arc<File>> {
        let mut guard = f.handle.lock().unwrap();
        if let Some(file) = guard.as_ref() {
            return Ok(file.clone());
        }
        if create {
            if let Some(dir) = f.path.parent() {
                std::fs::create_dir_all(dir)?;
            }
        }
        let file =
            Arc::new(OpenOptions::new().read(true).write(true).create(create).truncate(false).open(&f.path)?);
        *guard = Some(file.clone());
        Ok(file)
    }

    pub fn read(&self, mut offset: u64, mut buf: &mut [u8]) -> io::Result<()> {
        let mut i = self.first_file(offset);
        while !buf.is_empty() {
            let f = self.files.get(i).ok_or(io::ErrorKind::UnexpectedEof)?;
            let in_file = offset - f.offset;
            let n = ((f.length - in_file) as usize).min(buf.len());
            let (head, tail) = buf.split_at_mut(n);
            read_exact_at(&*Self::handle(f, false)?, head, in_file)?;
            buf = tail;
            offset += n as u64;
            i += 1;
        }
        Ok(())
    }

    pub fn write(&self, mut offset: u64, mut data: &[u8]) -> io::Result<()> {
        let mut i = self.first_file(offset);
        while !data.is_empty() {
            let f = self.files.get(i).ok_or(io::ErrorKind::UnexpectedEof)?;
            let in_file = offset - f.offset;
            let n = ((f.length - in_file) as usize).min(data.len());
            write_all_at(&*Self::handle(f, true)?, &data[..n], in_file)?;
            data = &data[n..];
            offset += n as u64;
            i += 1;
        }
        Ok(())
    }

    pub fn close(&self) {
        for f in &self.files {
            *f.handle.lock().unwrap() = None;
        }
    }

    /// Delete the torrent's files and any directories left empty under the root.
    pub fn delete_files(&self) {
        self.close();
        for f in &self.files {
            let _ = std::fs::remove_file(&f.path);
            let mut dir = f.path.parent();
            while let Some(d) = dir {
                // remove_dir fails on non-empty directories, which is what we want.
                if d == self.root || !d.starts_with(&self.root) || std::fs::remove_dir(d).is_err() {
                    break;
                }
                dir = d.parent();
            }
        }
    }
}

// Positional I/O: no shared file cursor, so any number of threads can read
// and write the same file concurrently.

#[cfg(windows)]
fn read_at(f: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    std::os::windows::fs::FileExt::seek_read(f, buf, offset)
}
#[cfg(windows)]
fn write_at(f: &File, buf: &[u8], offset: u64) -> io::Result<usize> {
    std::os::windows::fs::FileExt::seek_write(f, buf, offset)
}
#[cfg(unix)]
fn read_at(f: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(f, buf, offset)
}
#[cfg(unix)]
fn write_at(f: &File, buf: &[u8], offset: u64) -> io::Result<usize> {
    std::os::unix::fs::FileExt::write_at(f, buf, offset)
}

fn read_exact_at(f: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    while !buf.is_empty() {
        match read_at(f, buf, offset) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                buf = &mut buf[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn write_all_at(f: &File, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
    while !buf.is_empty() {
        match write_at(f, buf, offset) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => {
                buf = &buf[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

impl Storage {
    /// Move the torrent's files to `new_root`, keeping their relative paths.
    /// Nothing is overwritten: if a file is already there, or anything else
    /// fails, the files moved so far are put back and the error returned.
    pub fn move_to(&self, new_root: &Path) -> io::Result<()> {
        self.close();
        let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
        let result = (|| {
            for f in &self.files {
                if !f.path.exists() {
                    continue;
                }
                let rel = f.path.strip_prefix(&self.root).map_err(io::Error::other)?;
                let to = new_root.join(rel);
                if to.exists() {
                    return Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("{} already exists", to.display())));
                }
                if let Some(dir) = to.parent() {
                    std::fs::create_dir_all(dir)?;
                }
                move_file(&f.path, &to)?;
                moved.push((f.path.clone(), to));
            }
            Ok(())
        })();
        if result.is_err() {
            for (from, to) in moved.iter().rev() {
                let _ = move_file(to, from);
            }
            return result;
        }
        // Tidy up the directories the files left behind.
        for f in &self.files {
            let mut dir = f.path.parent();
            while let Some(d) = dir {
                if d == self.root || !d.starts_with(&self.root) || std::fs::remove_dir(d).is_err() {
                    break;
                }
                dir = d.parent();
            }
        }
        Ok(())
    }
}

/// Rename, or copy and delete when the target is on another volume.
fn move_file(from: &Path, to: &Path) -> io::Result<()> {
    if std::fs::rename(from, to).is_ok() {
        return Ok(());
    }
    if let Err(e) = std::fs::copy(from, to) {
        let _ = std::fs::remove_file(to);
        return Err(e);
    }
    std::fs::remove_file(from)
}
