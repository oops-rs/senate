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

/// Whether this user owns `path`: its owner SID is this user's or the
/// default owner of what this user creates.
#[cfg(windows)]
pub fn owned_by_me(path: &Path, _metadata: &std::fs::Metadata) -> bool {
    agentamer::win::file_owner(path)
        .and_then(|owner| {
            Ok(owner == agentamer::win::current_user()?
                || owner == agentamer::win::current_default_owner()?)
        })
        .unwrap_or(false)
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
