//! Replacing a program file that may be running.
//!
//! On Unix the new file is renamed over the old one, and whatever runs the
//! old one keeps it. Windows refuses that for a running program but lets it
//! be renamed, so there the old one goes aside first, as `<name>.old`, and a
//! later replacement removes it once nothing runs it.

use std::io;
use std::path::{Path, PathBuf};

/// Rename `new` over `dest`: a new file, never the old one rewritten.
/// `aside`: rename the old one aside first (Windows).
pub fn put(new: &Path, dest: &Path, aside: bool) -> io::Result<()> {
    if !aside || !dest.exists() {
        return std::fs::rename(new, dest);
    }
    let old = aside_name(dest);
    // A `.old` an earlier replacement left may still be running: then this
    // one goes aside under a name of its own.
    let old = if std::fs::remove_file(&old).is_ok() || !old.exists() {
        old
    } else {
        let mut name = old.into_os_string();
        name.push(format!(".{}", std::process::id()));
        PathBuf::from(name)
    };
    std::fs::rename(dest, &old)?;
    std::fs::rename(new, dest).inspect_err(|_| {
        let _ = std::fs::rename(&old, dest);
    })
}

/// Where the program that runs from `exe` was installed. Linux marks the
/// path once the file was replaced, as an update does; the next start is
/// from the same path without the mark.
pub fn installed_path(exe: PathBuf) -> PathBuf {
    #[cfg(target_os = "linux")]
    let exe = without_mark(exe);
    exe
}

#[cfg(any(target_os = "linux", all(unix, test)))]
fn without_mark(exe: PathBuf) -> PathBuf {
    use std::os::unix::ffi::OsStrExt as _;
    match exe.as_os_str().as_bytes().strip_suffix(b" (deleted)") {
        Some(path) => PathBuf::from(std::ffi::OsStr::from_bytes(path)),
        None => exe,
    }
}

/// Where [`put`] moves the program at `dest` aside.
pub fn aside_name(dest: &Path) -> PathBuf {
    let mut name = dest.as_os_str().to_owned();
    name.push(".old");
    PathBuf::from(name)
}

/// Remove what [`put`] moved aside for the program at `dest`, where nothing
/// runs it any more.
pub fn remove_aside(dest: &Path) {
    let (Some(dir), Some(name)) = (dest.parent(), dest.file_name()) else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let aside = format!("{}.old", name.to_string_lossy());
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name
            .to_string_lossy()
            .strip_prefix(&aside)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_program_goes_aside_and_is_removed_later() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("senate.exe");
        let new = dir.path().join("new");
        let write = |body: &str| std::fs::write(&new, body).unwrap();
        let read = |path: &Path| std::fs::read_to_string(path).unwrap();
        write("one");
        put(&new, &dest, true).unwrap();
        assert!(!aside_name(&dest).exists(), "nothing to move aside");
        write("two");
        put(&new, &dest, true).unwrap();
        assert_eq!(read(&dest), "two");
        assert_eq!(read(&aside_name(&dest)), "one");
        std::fs::write(dir.path().join("senate.exe.old.42"), "zero").unwrap();
        std::fs::write(dir.path().join("senate.exe.older"), "kept").unwrap();
        remove_aside(&dest);
        let mut left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["senate.exe", "senate.exe.older"]);
        // Without `aside` nothing is left behind.
        write("three");
        put(&new, &dest, false).unwrap();
        assert_eq!(read(&dest), "three");
        assert!(!aside_name(&dest).exists());
    }

    #[cfg(unix)]
    #[test]
    fn the_mark_of_a_replaced_file_is_not_part_of_the_path() {
        for (exe, installed) in [
            ("/x/bin/senated (deleted)", "/x/bin/senated"),
            ("/x/bin/senated", "/x/bin/senated"),
            ("/x (deleted)/senated", "/x (deleted)/senated"),
        ] {
            assert_eq!(without_mark(exe.into()), Path::new(installed));
        }
    }

    /// The old program is back when the new one cannot take its place.
    #[test]
    fn a_failed_replacement_puts_the_old_program_back() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("senate.exe");
        std::fs::write(&dest, "old").unwrap();
        put(&dir.path().join("missing"), &dest, true).unwrap_err();
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "old");
        assert!(!aside_name(&dest).exists());
    }
}
