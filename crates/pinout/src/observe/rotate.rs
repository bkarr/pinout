//! A file that rotates by size (O-1a, O-3): `app.log` becomes `app.log.1`,
//! `app.log.1` becomes `app.log.2`, and so on up to `keep` old files.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Default rotation size: 10 MiB.
#[allow(dead_code, reason = "used by tests and by later milestones")]
pub const DEFAULT_MAX_SIZE: u64 = 10 * 1024 * 1024;
/// Default number of old files kept.
#[allow(dead_code, reason = "used by tests and by later milestones")]
pub const DEFAULT_KEEP: u32 = 3;

/// An append-only file with size rotation.
#[derive(Debug)]
pub struct RotatingFile {
    path: PathBuf,
    max_size: u64,
    keep: u32,
    file: File,
    size: u64,
}

fn open_append(path: &Path) -> io::Result<(File, u64)> {
    let file = OpenOptions::new().create(true).append(true).open(path)?;
    let size = file.metadata()?.len();
    Ok((file, size))
}

impl RotatingFile {
    /// Opens (creating or appending to) `path`. The file is rotated before
    /// a write that would take it past `max_size` bytes; 0 means never.
    /// `keep` old files are kept; with 0 the file is emptied instead.
    pub fn open(path: impl Into<PathBuf>, max_size: u64, keep: u32) -> io::Result<Self> {
        let path = path.into();
        let (file, size) = open_append(&path)?;
        Ok(Self {
            path,
            max_size,
            keep,
            file,
            size,
        })
    }

    /// The path of the `n`th old file.
    #[must_use]
    pub fn rotated_path(&self, n: u32) -> PathBuf {
        let mut name = self.path.clone().into_os_string();
        name.push(format!(".{n}"));
        PathBuf::from(name)
    }

    /// The current size of the live file.
    #[must_use]
    #[allow(dead_code, reason = "used by tests and by later milestones")]
    pub const fn size(&self) -> u64 {
        self.size
    }

    fn rotate(&mut self) -> io::Result<()> {
        self.file.flush()?;
        if self.keep == 0 {
            self.file = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&self.path)?;
            // Reopen for appending, so concurrent writers interleave whole
            // lines.
            let (file, size) = open_append(&self.path)?;
            self.file = file;
            self.size = size;
            return Ok(());
        }
        // The oldest file falls off the end; a missing file in the chain is
        // not an error.
        for n in (1..self.keep).rev() {
            let from = self.rotated_path(n);
            if from.exists() {
                std::fs::rename(&from, self.rotated_path(n.saturating_add(1)))?;
            }
        }
        std::fs::rename(&self.path, self.rotated_path(1))?;
        let (file, size) = open_append(&self.path)?;
        self.file = file;
        self.size = size;
        Ok(())
    }

    /// Appends `bytes` in one write, rotating first if they would not fit.
    /// A record larger than `max_size` is written to a file of its own.
    pub fn write_record(&mut self, bytes: &[u8]) -> io::Result<()> {
        let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if self.max_size > 0 && self.size > 0 && self.size.saturating_add(len) > self.max_size {
            self.rotate()?;
        }
        self.file.write_all(bytes)?;
        self.size = self.size.saturating_add(len);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::arithmetic_side_effects, reason = "test code")]
    use super::*;

    fn read(p: &Path) -> String {
        std::fs::read_to_string(p).unwrap()
    }

    /// verifies: O-1a; spec: §12.1
    #[test]
    fn rotates_by_size_and_keeps_n_old_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.log");
        // Each record is 10 bytes; two fit in 25.
        let mut f = RotatingFile::open(&path, 25, 2).unwrap();
        for i in 0..9 {
            f.write_record(format!("record {i:02}\n").as_bytes())
                .unwrap();
        }
        // 9 records: [0,1] [2,3] [4,5] [6,7] [8]; the two newest full files
        // are kept, older ones are gone.
        assert_eq!(read(&path), "record 08\n");
        assert_eq!(read(&f.rotated_path(1)), "record 06\nrecord 07\n");
        assert_eq!(read(&f.rotated_path(2)), "record 04\nrecord 05\n");
        assert!(!f.rotated_path(3).exists());
        assert_eq!(f.size(), 10);
        // No file ever exceeds the limit.
        for p in [path.clone(), f.rotated_path(1), f.rotated_path(2)] {
            assert!(std::fs::metadata(p).unwrap().len() <= 25);
        }
    }

    /// verifies: O-1a; spec: §12.1
    #[test]
    fn reopening_appends_and_counts_existing_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.log");
        std::fs::write(&path, "0123456789012345678\n").unwrap();
        let mut f = RotatingFile::open(&path, 25, 3).unwrap();
        assert_eq!(f.size(), 20);
        f.write_record(b"next one\n").unwrap();
        assert_eq!(read(&f.rotated_path(1)), "0123456789012345678\n");
        assert_eq!(read(&path), "next one\n");
    }

    /// verifies: O-1a; spec: §12.1
    #[test]
    fn keep_zero_truncates_and_zero_size_never_rotates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.log");
        let mut f = RotatingFile::open(&path, 12, 0).unwrap();
        f.write_record(b"aaaaaaaa\n").unwrap();
        f.write_record(b"bbbbbbbb\n").unwrap();
        assert_eq!(read(&path), "bbbbbbbb\n");
        assert!(!f.rotated_path(1).exists());

        let path = dir.path().join("b.log");
        let mut f = RotatingFile::open(&path, 0, 3).unwrap();
        for _ in 0..100 {
            f.write_record(b"0123456789\n").unwrap();
        }
        assert_eq!(f.size(), 1100);
        assert!(!f.rotated_path(1).exists());
    }

    /// verifies: O-1a; spec: §12.1
    #[test]
    fn an_oversized_record_gets_a_file_of_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.log");
        let mut f = RotatingFile::open(&path, 8, 3).unwrap();
        f.write_record(b"short\n").unwrap();
        f.write_record(b"a very long record\n").unwrap();
        f.write_record(b"tail\n").unwrap();
        assert_eq!(read(&path), "tail\n");
        assert_eq!(read(&f.rotated_path(1)), "a very long record\n");
        assert_eq!(read(&f.rotated_path(2)), "short\n");
    }
}
