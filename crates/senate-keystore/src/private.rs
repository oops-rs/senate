//! Private files and directories: owned by this user and open to no one
//! else (no group or other bits on Unix; on Windows a DACL that admits
//! this user's SID alone). The file backend keeps keys in them, and
//! Senate's remote state (`host.json`, `machines/`) shares them.

use std::path::Path;

use anyhow::{Context, ensure};
use serde::{Serialize, de::DeserializeOwned};

fn dir_builder() -> std::fs::DirBuilder {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
}

/// No numeric user ids on Windows. Nothing uses one there: the Task
/// Scheduler task uses the user's SID instead.
#[cfg(windows)]
pub fn current_uid() -> u32 {
    u32::MAX
}

/// The current user's numeric id.
#[cfg(unix)]
#[allow(unsafe_code)]
pub fn current_uid() -> u32 {
    // SAFETY: getuid(2) takes no arguments, cannot fail and touches no
    // memory of ours.
    unsafe { libc::getuid() }
}

/// Whether only the owner may read `meta`'s file. Windows answers no: a
/// DACL is not checked here, so a check that needs this fails closed.
/// `private` checks one.
pub fn owner_only(meta: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    return std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o077 == 0;
    #[cfg(windows)]
    {
        let _ = meta;
        false
    }
}

/// Whether nobody but its owner may open `path`: no group or other bits
/// on Unix; on Windows a DACL that admits this user's SID alone.
pub fn private(path: &Path, meta: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        let _ = path;
        owner_only(meta)
    }
    #[cfg(windows)]
    {
        let _ = meta;
        agentamer::win::admits_only_me(path).unwrap_or(false)
    }
}

/// Open without following a link at the last component, and without
/// waiting on a FIFO (Unix). On Windows a reparse point is opened as
/// itself, and so is never a regular file to the caller's check.
pub fn no_follow(options: &mut std::fs::OpenOptions) -> &mut std::fs::OpenOptions {
    #[cfg(unix)]
    return std::os::unix::fs::OpenOptionsExt::custom_flags(
        options,
        libc::O_NONBLOCK | libc::O_NOFOLLOW,
    );
    #[cfg(windows)]
    return std::os::windows::fs::OpenOptionsExt::custom_flags(
        options,
        windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT,
    );
}

/// Whether this user owns `path` (`metadata` is its own).
#[cfg(unix)]
pub fn owned_by_me(_path: &Path, metadata: &std::fs::Metadata) -> bool {
    std::os::unix::fs::MetadataExt::uid(metadata) == current_uid()
}

/// Whether `path` is owned by this user or by the Administrators group.
/// An elevated process gives that group what it creates, so state written
/// from an elevated shell or over SSH has it as its owner, and the service,
/// which runs without elevation, must still read it. Only an administrator
/// can make the group an owner. Who may open the file is `private`'s check,
/// and every caller makes both.
#[cfg(windows)]
pub fn owned_by_me(path: &Path, _metadata: &std::fs::Metadata) -> bool {
    agentamer::win::file_owner(path)
        .and_then(|owner| {
            Ok(accepted_owner(
                &owner.string()?,
                &agentamer::win::current_user()?.string()?,
            ))
        })
        .unwrap_or(false)
}

/// `owner` and `me` are SID strings.
#[cfg(any(windows, test))]
fn accepted_owner(owner: &str, me: &str) -> bool {
    /// `BUILTIN\Administrators`, the same on every machine and in every
    /// language.
    const ADMINISTRATORS: &str = "S-1-5-32-544";
    owner == me || owner == ADMINISTRATORS
}

/// Create directory `path` private to this user (`0700`), or find it
/// so; anything else there is an error.
pub fn create_private_dir(path: &Path) -> anyhow::Result<()> {
    match dir_builder().create(path) {
        Ok(()) => {
            #[cfg(windows)]
            agentamer::win::OwnerOnly::current()?.apply(path)?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    let metadata = std::fs::symlink_metadata(path)?;
    ensure!(
        metadata.is_dir() && owned_by_me(path, &metadata) && private(path, &metadata),
        "remote state directory must be private"
    );
    Ok(())
}

/// Read the JSON in private file `path`, which this user owns; not
/// through a link.
pub fn read<T: DeserializeOwned>(path: &Path) -> anyhow::Result<T> {
    let file = no_follow(std::fs::OpenOptions::new().read(true)).open(path)?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && owned_by_me(path, &meta) && private(path, &meta),
        "remote state file must be private"
    );
    Ok(serde_json::from_reader(file)?)
}

/// `value` as JSON in a new private temporary file beside `path`, synced:
/// persist it to put it in place atomically.
pub fn durable<T: Serialize>(path: &Path, value: &T) -> anyhow::Result<tempfile::NamedTempFile> {
    let dir = path
        .parent()
        .context("remote state file has no directory")?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(file.as_file_mut(), value)?;
    file.as_file().sync_all()?;
    Ok(file)
}

/// Write `value` as JSON to `path` atomically, only if nothing is there.
pub fn save_new<T: Serialize>(path: &Path, value: &T) -> anyhow::Result<()> {
    durable(path, value)?.persist_noclobber(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: &str = "S-1-5-21-1-2-3-1001";

    #[test]
    fn state_written_by_an_elevated_shell_is_accepted_without_elevation() {
        assert!(accepted_owner(ME, ME));
        assert!(accepted_owner("S-1-5-32-544", ME));
        // Another user, SYSTEM, Everyone, Users.
        for other in ["S-1-5-21-1-2-3-1002", "S-1-5-18", "S-1-1-0", "S-1-5-32-545"] {
            assert!(!accepted_owner(other, ME), "{other}");
        }
    }

    /// The Administrators group as owner admits nobody: a file others may
    /// open is refused whoever owns it.
    #[cfg(windows)]
    #[test]
    fn a_file_others_may_open_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("remote");
        create_private_dir(&dir).unwrap();
        let path = dir.join("machine.json");
        save_new(&path, &1).unwrap();
        assert_eq!(read::<u8>(&path).unwrap(), 1);
        let opened = std::process::Command::new("icacls")
            .arg(&path)
            .args(["/grant", "*S-1-1-0:R"])
            .output()
            .unwrap();
        assert!(opened.status.success());
        assert!(read::<u8>(&path).is_err());
    }
}
