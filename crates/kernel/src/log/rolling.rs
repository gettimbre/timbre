//! Size-bounded rolling log file writer (`<path>`, `<path>.1`, `<path>.2`, ...).

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Default maximum byte size of the active log file before rotation (5 MiB).
pub const DEFAULT_LOG_MAX_BYTES: u64 = 5 * 1024 * 1024;
/// Default total number of rolling log files kept on disk (active + 2 backups).
pub const DEFAULT_LOG_MAX_FILES: usize = 3;

/// Append-only file writer that rotates once writes would exceed `max_bytes`,
/// keeping at most `max_files` generations (`file`, `file.1`, ..., `file.(N-1)`).
pub struct RollingLogFile {
    path: PathBuf,
    max_bytes: u64,
    max_files: usize,
    file: Option<File>,
    written: u64,
}

impl RollingLogFile {
    /// Open or create a rolling log file at `path`.
    ///
    /// # Errors
    /// Returns an I/O error if the parent directory cannot be created or the
    /// log file cannot be opened for append.
    pub fn open(path: impl Into<PathBuf>, max_bytes: u64, max_files: usize) -> io::Result<Self> {
        let path = path.into();
        ensure_parent_dir(&path)?;
        let file = open_private_append(&path)?;
        let written = file.metadata().map_or(0, |meta| meta.len());
        Ok(Self {
            path,
            max_bytes: max_bytes.max(1024),
            max_files: max_files.max(1),
            file: Some(file),
            written,
        })
    }

    fn rotated_path(&self, index: usize) -> PathBuf {
        let mut os = self.path.as_os_str().to_os_string();
        os.push(format!(".{index}"));
        PathBuf::from(os)
    }

    fn rotate(&mut self) -> io::Result<()> {
        if let Some(mut handle) = self.file.take() {
            let _ = handle.flush();
        }
        if self.max_files <= 1 {
            let _ = fs::remove_file(&self.path);
        } else {
            let oldest = self.rotated_path(self.max_files - 1);
            let _ = fs::remove_file(&oldest);
            for idx in (1..self.max_files - 1).rev() {
                let src = self.rotated_path(idx);
                let dst = self.rotated_path(idx + 1);
                if src.exists() {
                    let _ = fs::remove_file(&dst);
                    let _ = fs::rename(&src, &dst);
                }
            }
            let first_backup = self.rotated_path(1);
            if self.path.exists() {
                let _ = fs::remove_file(&first_backup);
                let _ = fs::rename(&self.path, &first_backup);
            }
        }
        let fresh = open_private_append(&self.path)?;
        self.written = fresh.metadata().map_or(0, |meta| meta.len());
        self.file = Some(fresh);
        Ok(())
    }
}

impl Write for RollingLogFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let incoming = u64::try_from(buf.len()).unwrap_or(u64::MAX);
        if self.written > 0 && self.written.saturating_add(incoming) > self.max_bytes {
            self.rotate()?;
        }
        if self.file.is_none() {
            let fresh = open_private_append(&self.path)?;
            self.written = fresh.metadata().map_or(0, |meta| meta.len());
            self.file = Some(fresh);
        }
        let Some(file) = self.file.as_mut() else {
            return Err(io::Error::other("rolling log file handle unavailable"));
        };
        let n = file.write(buf)?;
        self.written = self
            .written
            .saturating_add(u64::try_from(n).unwrap_or(u64::MAX));
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        match self.file.as_mut() {
            Some(file) => file.flush(),
            None => Ok(()),
        }
    }
}

fn ensure_parent_dir(path: &Path) -> io::Result<()> {
    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Ok(());
    };
    let existed = parent.try_exists()?;
    fs::create_dir_all(parent)?;
    #[cfg(unix)]
    if !existed {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    let _ = existed;
    Ok(())
}

fn open_private_append(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn rolling_log_file_rotates_and_caps_generation_count() {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "timbre-rolling-log-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        let log_path = dir.join("logs").join("timbre-server.log");

        let mut writer = RollingLogFile::open(&log_path, 1024, 3).expect("open rolling log");
        let chunk = format!("{}\n", "x".repeat(400));
        for _ in 0..12 {
            writer.write_all(chunk.as_bytes()).expect("write chunk");
        }
        writer.flush().expect("flush");
        drop(writer);

        assert!(log_path.exists());
        assert!(PathBuf::from(format!("{}.1", log_path.display())).exists());
        assert!(PathBuf::from(format!("{}.2", log_path.display())).exists());
        assert!(!PathBuf::from(format!("{}.3", log_path.display())).exists());
        assert!(fs::metadata(&log_path).expect("meta").len() <= 1024);

        let _ = fs::remove_dir_all(&dir);
    }
}
