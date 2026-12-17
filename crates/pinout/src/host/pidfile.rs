//! The pid file (spec §13.5, H-7b): written after daemonizing, removed at
//! exit.

use std::io;
use std::path::{Path, PathBuf};

/// A pid file this pinout has written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PidFile {
    path: PathBuf,
}

impl PidFile {
    /// Writes pinout's pid, and a newline, to `path`, replacing whatever
    /// was there. The write is atomic: a reader sees the old file or the
    /// whole new one.
    pub fn write(path: &Path) -> io::Result<Self> {
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(format!(".{}.tmp", std::process::id()));
        let tmp = PathBuf::from(tmp);
        std::fs::write(&tmp, format!("{}\n", std::process::id()))?;
        std::fs::rename(&tmp, path).inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })?;
        Ok(Self {
            path: path.to_owned(),
        })
    }

    /// Where it is, for the emergency cleanup.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Removes the file, if it still holds this pinout's pid. A pid file
    /// that another process has since written is left alone.
    pub fn remove(&self) -> io::Result<()> {
        match std::fs::read_to_string(&self.path) {
            Ok(text) if text.trim() == std::process::id().to_string() => {
                std::fs::remove_file(&self.path)
            }
            Ok(_) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// verifies: H-7b; spec: §13.5
    #[test]
    fn written_and_removed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pinout.pid");
        std::fs::write(&path, "stale 123\n").unwrap();
        let f = PidFile::write(&path).unwrap();
        assert_eq!(f.path(), path);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("{}\n", std::process::id())
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        f.remove().unwrap();
        assert!(!path.exists());
        // Removing twice is fine.
        f.remove().unwrap();

        // Someone else's pid file is not removed.
        std::fs::write(&path, "1\n").unwrap();
        f.remove().unwrap();
        assert!(path.exists());

        assert!(PidFile::write(Path::new("/nonexistent-dir/pinout.pid")).is_err());
    }
}
