use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// One writer per log path. The tracing subscriber holds its mutex for the
/// whole formatted event, including any retry after a partial write.
pub(super) struct RotatingLog {
    path: PathBuf,
    backup: PathBuf,
    max_bytes: u64,
    file: Option<File>,
    len: u64,
}

impl RotatingLog {
    pub(super) fn open(path: &Path, max_bytes: u64) -> io::Result<Self> {
        let mut backup = path.as_os_str().to_owned();
        backup.push(".1");
        let backup = PathBuf::from(backup);
        let mut len = file_len(path)?;
        let backup_len = file_len(&backup)?;
        if len > max_bytes {
            // Migrate an append-only log by saving its newest bytes. Keep the
            // original intact until the backup copy succeeds.
            let mut source = File::open(path)?;
            source.seek(SeekFrom::Start(len - max_bytes))?;
            let mut saved = File::create(&backup)?;
            io::copy(&mut source.take(max_bytes), &mut saved)?;
            File::options().write(true).open(path)?.set_len(0)?;
            len = 0;
        } else if backup_len > max_bytes {
            File::options()
                .write(true)
                .open(&backup)?
                .set_len(max_bytes)?;
        }
        let mut log = Self {
            path: path.to_owned(),
            backup,
            max_bytes,
            file: None,
            len,
        };
        log.file()?;
        Ok(log)
    }

    fn file(&mut self) -> io::Result<&mut File> {
        match self.file {
            Some(ref mut file) => Ok(file),
            None => {
                let file = File::options().append(true).create(true).open(&self.path)?;
                Ok(self.file.insert(file))
            }
        }
    }
}

fn file_len(path: &Path) -> io::Result<u64> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(meta.len()),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "daemon log paths must be regular files",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(error),
    }
}

impl Write for RotatingLog {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let bytes = buf.len() as u64;
        if bytes > self.max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "log event exceeds the log file size limit",
            ));
        }
        if bytes > self.max_bytes - self.len {
            fs::rename(&self.path, &self.backup)?;
            self.file = None;
            self.len = 0;
        }
        let written = self.file()?.write(buf)?;
        self.len += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file()?.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_before_crossing_the_cap_and_keeps_one_backup() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("senated.log");
        let backup = dir.path().join("senated.log.1");
        fs::write(&path, b"old\n")?;
        let mut log = RotatingLog::open(&path, 8)?;
        log.write_all(b"123\n")?;
        assert_eq!(fs::read(&path)?, b"old\n123\n");
        assert!(!backup.exists());
        log.write_all(b"456\n")?;
        log.write_all(b"789\n")?;
        assert_eq!(fs::read(&backup)?, b"old\n123\n");
        log.write_all(b"abc\n")?;
        assert_eq!(fs::read(&path)?, b"abc\n");
        assert_eq!(fs::read(&backup)?, b"456\n789\n");
        assert_eq!(fs::read_dir(dir.path())?.count(), 2);
        assert_eq!(
            log.write_all(b"too long\n")
                .expect_err("oversized event")
                .kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(fs::read(&path)?, b"abc\n");
        assert_eq!(fs::read(&backup)?, b"456\n789\n");
        Ok(())
    }

    #[test]
    fn startup_migrates_an_oversized_log() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("senated.log");
        let backup = dir.path().join("senated.log.1");
        fs::write(&path, b"000\n111\n222\n")?;
        fs::write(&backup, b"previous backup\n")?;
        let mut log = RotatingLog::open(&path, 8)?;
        assert_eq!(fs::metadata(&path)?.len(), 0);
        assert_eq!(fs::read(&backup)?, b"111\n222\n");
        log.write_all(b"new\n")?;
        assert_eq!(fs::read(&path)?, b"new\n");
        Ok(())
    }

    #[test]
    fn a_failed_rotation_keeps_the_active_log_and_can_retry() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("senated.log");
        let backup = dir.path().join("senated.log.1");
        let mut log = RotatingLog::open(&path, 4)?;
        log.write_all(b"old\n")?;
        fs::create_dir(&backup)?;
        assert!(log.write_all(b"new\n").is_err());
        assert_eq!(fs::read(&path)?, b"old\n");
        fs::remove_dir(&backup)?;
        log.write_all(b"new\n")?;
        assert_eq!(fs::read(&path)?, b"new\n");
        assert_eq!(fs::read(&backup)?, b"old\n");
        Ok(())
    }
}
