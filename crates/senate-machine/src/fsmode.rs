//! File modes where they exist. On Unix these are std's own extension
//! traits, so call sites read `.mode(0o600)` as before. On Windows there are
//! no modes: privacy comes from the DACL of Senate's home, which grants the
//! person alone and is inherited by everything created inside it
//! ([`crate::paths::Paths::ensure_home`]), and from the profile's own
//! ACL for the agents' configuration files. Setting a mode is then a no-op;
//! reading one is not offered, so no check can pass on an invented mode.

use std::io;
use std::path::Path;

#[cfg(unix)]
pub use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

#[cfg(windows)]
pub trait OpenOptionsExt {
    fn mode(&mut self, mode: u32) -> &mut Self;
}

#[cfg(windows)]
impl OpenOptionsExt for std::fs::OpenOptions {
    fn mode(&mut self, _mode: u32) -> &mut Self {
        self
    }
}

#[cfg(windows)]
pub trait DirBuilderExt {
    fn mode(&mut self, mode: u32) -> &mut Self;
}

#[cfg(windows)]
impl DirBuilderExt for std::fs::DirBuilder {
    fn mode(&mut self, _mode: u32) -> &mut Self {
        self
    }
}

/// `chmod`; nothing on Windows.
pub(crate) fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    return std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(mode));
    #[cfg(windows)]
    {
        let _ = (path, mode);
        Ok(())
    }
}

/// Whether `meta` belongs to a file the OS will run: an execute bit on
/// Unix, an executable extension on Windows (`.exe`, `.cmd`, `.bat`,
/// `.com`).
pub(crate) fn runnable(path: &Path, meta: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        let _ = path;
        meta.is_file() && std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o111 != 0
    }
    #[cfg(windows)]
    {
        meta.is_file()
            && path.extension().is_some_and(|ext| {
                ["exe", "cmd", "bat", "com"]
                    .iter()
                    .any(|known| ext.eq_ignore_ascii_case(known))
            })
    }
}

pub use senate_keystore::private::owner_only;
pub(crate) use senate_keystore::private::{no_follow, private};

#[cfg(unix)]
pub(crate) use std::os::unix::fs::{FileExt, MetadataExt};

/// Positional reads. `seek_read` also moves the file's cursor, which no
/// caller here relies on: they read only through `read_at`.
#[cfg(windows)]
pub(crate) trait FileExt {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize>;
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()>;
}

#[cfg(windows)]
impl FileExt for std::fs::File {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        std::os::windows::fs::FileExt::seek_read(self, buf, offset)
    }

    fn read_exact_at(&self, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
        while !buf.is_empty() {
            match self.read_at(buf, offset) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => {
                    buf = &mut buf[n..];
                    offset += n as u64;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

/// `dev()` and `ino()` for code that has only a `Metadata`. Stable Rust
/// exposes no file index on Windows, so `ino()` there is the creation time,
/// which NTFS tunnelling hands on to a file created under the same name
/// within 15 seconds of a rename or delete. To tell whether a path now names
/// another file, use [`identity`] or [`path_identity`].
#[cfg(windows)]
pub(crate) trait MetadataExt {
    fn dev(&self) -> u64;
    fn ino(&self) -> u64;
}

#[cfg(windows)]
impl MetadataExt for std::fs::Metadata {
    fn dev(&self) -> u64 {
        0
    }

    fn ino(&self) -> u64 {
        std::os::windows::fs::MetadataExt::creation_time(self)
    }
}

/// The identity of the file `file` is open on, for noticing that a path now
/// names another file: its device and inode, on Windows its volume serial
/// number and file index.
pub(crate) fn identity(file: &std::fs::File) -> io::Result<(u64, u64)> {
    #[cfg(unix)]
    {
        let meta = file.metadata()?;
        Ok((meta.dev(), meta.ino()))
    }
    #[cfg(windows)]
    {
        crate::safe_path::file_id(file)
    }
}

/// The [`identity`] of the file `path` names, not following a link at it.
/// Windows keeps a file index only on a handle, so there this opens `path`
/// for its attributes alone, sharing everything with the file's writers.
pub(crate) fn path_identity(path: &Path) -> io::Result<(u64, u64)> {
    #[cfg(unix)]
    {
        let meta = std::fs::symlink_metadata(path)?;
        Ok((meta.dev(), meta.ino()))
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
            FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };
        let file = std::fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)?;
        identity(&file)
    }
}

#[cfg(test)]
#[test]
fn runnable_requires_a_regular_file_with_native_executable_permissions() -> std::io::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir
        .path()
        .join(format!("senate{}", std::env::consts::EXE_SUFFIX));
    std::fs::write(&path, b"fixture")?;
    set_mode(&path, 0o700)?;
    assert!(runnable(&path, &path.metadata()?));
    assert!(!runnable(&path, &dir.path().metadata()?));
    Ok(())
}
