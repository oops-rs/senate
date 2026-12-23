//! Windows Job Object containment and OpenSSH ancestry checks.
//!
//! Hosted sessions on Windows run inside per-host Win32 Job Objects with
//! breakaway disabled (`crate::win::JobObject`). Because Job Object membership
//! is inherited across child spawning and reparenting without Administrator
//! privileges, `Scope::contains_process` reliably identifies whether an IPC
//! named-pipe peer belongs to a hosted agent tree via `IsProcessInJob`.

#[cfg(windows)]
use std::collections::HashMap;
use std::collections::HashSet;
#[cfg(windows)]
use std::io;
use std::path::Path;
#[cfg(windows)]
use std::path::PathBuf;
#[cfg(windows)]
use std::sync::{Arc, Mutex};

use sha2::{Digest, Sha256};

#[cfg(windows)]
use crate::Paths;
#[cfg(windows)]
use crate::host;
#[cfg(windows)]
use crate::win::{self, JobObject, OwnerOnly};

/// Deterministic per-home, per-host kernel Job Object name (`Local\senate-host-…`).
pub(crate) fn host_job_name(home: &Path, host_id: &str) -> String {
    let canonical = home.canonicalize().unwrap_or_else(|_| home.to_path_buf());
    let home_text = canonical.to_string_lossy();
    let digest = Sha256::digest(home_text.as_bytes());
    format!(
        "Local\\senate-host-{}-{host_id}",
        hex::encode(&digest[..12])
    )
}

/// Whether an executable file name (with or without `.exe`) belongs to OpenSSH
/// (`sshd` or `sshd-session`).
pub(crate) fn is_sshd_name(name: &str) -> bool {
    let base = name
        .strip_suffix(".exe")
        .or_else(|| name.strip_suffix(".EXE"))
        .unwrap_or(name);
    base.eq_ignore_ascii_case("sshd") || base.eq_ignore_ascii_case("sshd-session")
}

/// Snapshot entry used by `ssh_in_snapshot` so Windows SSH ancestry logic can
/// be unit-tested across platforms.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ProcessSnapshotEntry {
    pub pid: u32,
    pub parent: u32,
    pub name: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ParentLink {
    /// Both child and parent are readable and `parent_birth < child_birth`.
    Verified,
    /// Parent is owned by another user / `SYSTEM` (`ERROR_ACCESS_DENIED`).
    Foreign,
    /// Parent is gone, unreadable, or recycled (`parent_birth >= child_birth`).
    Invalid,
}

/// Determine whether `pid` (with kernel-verified user-owned `verified_ancestors`)
/// runs beneath an OpenSSH `sshd` / `sshd-session` process.
///
/// On Windows, `sshd.exe` commonly runs as `NT AUTHORITY\SYSTEM`, which causes
/// `OpenProcess` on `sshd.exe` to fail with `ERROR_ACCESS_DENIED` (`Foreign`).
/// `CreateToolhelp32Snapshot` still exposes the parent PID and image name
/// (`sshd.exe` / `sshd-session.exe`) across that privilege boundary.
pub(crate) fn ssh_in_snapshot<F>(
    pid: u32,
    verified_ancestors: &[u32],
    entries: &[ProcessSnapshotEntry],
    mut parent_link: F,
) -> bool
where
    F: FnMut(u32, u32) -> ParentLink,
{
    let name_of = |target: u32| -> Option<&str> {
        entries
            .iter()
            .find(|entry| entry.pid == target)
            .map(|entry| entry.name.as_str())
    };
    if std::iter::once(pid)
        .chain(verified_ancestors.iter().copied())
        .any(|p| name_of(p).is_some_and(is_sshd_name))
    {
        return true;
    }
    let mut cur = verified_ancestors.last().copied().unwrap_or(pid);
    let mut seen = HashSet::new();
    for _ in 0..64 {
        if !seen.insert(cur) {
            break;
        }
        let Some(entry) = entries.iter().find(|entry| entry.pid == cur) else {
            break;
        };
        if entry.parent <= 1 {
            break;
        }
        let Some(parent) = entries
            .iter()
            .find(|candidate| candidate.pid == entry.parent)
        else {
            break;
        };
        match parent_link(cur, parent.pid) {
            ParentLink::Verified => {
                if is_sshd_name(&parent.name) {
                    return true;
                }
                cur = parent.pid;
            }
            ParentLink::Foreign => {
                return is_sshd_name(&parent.name);
            }
            ParentLink::Invalid => break,
        }
    }
    false
}

/// Walk `entries` upward from `pid` (up to 64 hops, stopping on cycles,
/// missing entries, or `pid <= 1`) checking `is_sshd_name`. Used as a
/// fallback when `OpenProcess` on a higher-IL peer returns `ERROR_ACCESS_DENIED`.
pub(crate) fn ssh_by_snapshot_walk(pid: u32, entries: &[ProcessSnapshotEntry]) -> bool {
    let mut cur = pid;
    let mut seen = HashSet::new();
    for _ in 0..64 {
        if cur <= 1 || !seen.insert(cur) {
            break;
        }
        let Some(entry) = entries.iter().find(|entry| entry.pid == cur) else {
            break;
        };
        if is_sshd_name(&entry.name) {
            return true;
        }
        cur = entry.parent;
    }
    false
}

/// Whether `pid` runs under a Windows OpenSSH (`sshd` / `sshd-session`) login.
/// Returns `None` when `pid` cannot be read or changed during the check.
///
/// Runs on every IPC request. Listing all processes, or the birth of an
/// elevated one, costs over 10 ms each, so the walk uses one snapshot and
/// reads each birth once.
#[cfg(windows)]
pub(crate) fn behind_ssh(pid: u32) -> Option<bool> {
    let born = match win::birth(pid) {
        Ok(born) => Some(born),
        Err(error) if win::foreign(&error) => None,
        Err(_) => return None,
    };
    let snapshot: Vec<ProcessSnapshotEntry> = win::processes()
        .ok()?
        .into_iter()
        .map(|entry| ProcessSnapshotEntry {
            pid: entry.pid,
            parent: entry.parent,
            name: entry.name,
        })
        .collect();
    let Some(born) = born else {
        return Some(ssh_by_snapshot_walk(pid, &snapshot));
    };
    if !snapshot.iter().any(|entry| entry.pid == pid) {
        return None;
    }
    let mut known = (pid, born);
    let behind = ssh_in_snapshot(pid, &[], &snapshot, |child, parent| {
        if known.0 != child {
            return ParentLink::Invalid;
        }
        match win::birth(parent) {
            Ok(parent_birth) if parent_birth < known.1 => {
                known = (parent, parent_birth);
                ParentLink::Verified
            }
            Err(error) if win::foreign(&error) => ParentLink::Foreign,
            _ => ParentLink::Invalid,
        }
    });
    // The answer is about the process that connected, not a later one that
    // was given its pid.
    (win::alive(pid) && win::birth(pid).ok()? == born).then_some(behind)
}

/// Active hosted Job Objects tracked by the daemon on Windows.
#[cfg(windows)]
pub(crate) struct Scope {
    home: PathBuf,
    jobs: Mutex<HashMap<String, Arc<JobObject>>>,
}

#[cfg(windows)]
// These stdio agents run inside this daemon and have no terminal-host record.
static MANAGED_JOBS: std::sync::Mutex<Vec<std::sync::Weak<JobObject>>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(windows)]
pub(crate) fn managed_job() -> io::Result<Arc<JobObject>> {
    let job = Arc::new(JobObject::create(true)?);
    let mut active = MANAGED_JOBS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    active.retain(|job| job.strong_count() > 0);
    active.push(Arc::downgrade(&job));
    Ok(job)
}

#[cfg(windows)]
impl Scope {
    /// Start a Windows scope tracker for `home`, adopting any surviving named
    /// host Job Objects currently recorded under `home`.
    pub(crate) fn start(home: &Path) -> Arc<Self> {
        let scope = Arc::new(Self {
            home: home.to_path_buf(),
            jobs: Mutex::new(HashMap::new()),
        });
        scope.sync_running_hosts();
        scope
    }

    /// Return the kernel Job Object name for `host_id` under this home.
    pub(crate) fn job_name(&self, host_id: &str) -> String {
        host_job_name(&self.home, host_id)
    }

    /// Create and track a named, owner-only Job Object for `host_id` with
    /// breakaway disabled.
    #[allow(dead_code)]
    pub(crate) fn create_host_job(
        &self,
        host_id: &str,
        kill_on_close: bool,
    ) -> io::Result<Arc<JobObject>> {
        let security = OwnerOnly::current()?;
        let job = Arc::new(JobObject::create_named(
            &self.job_name(host_id),
            &security,
            kill_on_close,
        )?);
        self.register_job(host_id.to_owned(), job.clone());
        Ok(job)
    }

    /// Track an active Job Object handle under `id`.
    pub(crate) fn register_job(&self, id: impl Into<String>, job: Arc<JobObject>) {
        self.jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id.into(), job);
    }

    /// Stop tracking the Job Object for `id` (e.g. after host exit).
    #[allow(dead_code)]
    pub(crate) fn unregister(&self, id: &str) -> Option<Arc<JobObject>> {
        self.jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(id)
    }

    /// Return the tracked Job Object for `id`, if any.
    #[allow(dead_code)]
    pub(crate) fn get(&self, id: &str) -> Option<Arc<JobObject>> {
        self.jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(id)
            .cloned()
    }

    /// Open any named Job Objects for live hosts recorded on disk that are not
    /// yet tracked in memory (for example after a daemon restart).
    pub(crate) fn sync_running_hosts(&self) {
        let paths = Paths::new(&self.home);
        let Ok(ids) = host::running_ids(&paths) else {
            return;
        };
        let missing: Vec<String> = {
            let guard = self
                .jobs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            ids.into_iter()
                .map(|id| id.to_string())
                .filter(|id| !guard.contains_key(id))
                .collect()
        };
        for id in missing {
            if let Ok(job) = JobObject::open_query(&self.job_name(&id)) {
                self.register_job(id, Arc::new(job));
            }
        }
    }

    /// Whether `pid` is contained in any active hosted Job Object.
    pub(crate) fn contains_process(&self, pid: u32) -> io::Result<bool> {
        self.sync_running_hosts();
        let mut jobs: Vec<Arc<JobObject>> = self
            .jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect();
        jobs.extend(
            MANAGED_JOBS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .filter_map(std::sync::Weak::upgrade),
        );
        win::any_job_contains_pid(jobs.iter().map(Arc::as_ref), pid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_job_name_is_local_and_home_scoped() {
        let a = host_job_name(Path::new("/tmp/senate-a"), "host-1");
        let b = host_job_name(Path::new("/tmp/senate-b"), "host-1");
        assert!(a.starts_with("Local\\senate-host-"), "{a}");
        assert!(a.ends_with("-host-1"), "{a}");
        assert_ne!(a, b);
        assert_eq!(a, host_job_name(Path::new("/tmp/senate-a"), "host-1"));
    }

    #[test]
    fn is_sshd_name_matches_windows_openssh_binaries() {
        for name in [
            "sshd",
            "sshd.exe",
            "SSHD.EXE",
            "sshd-session.exe",
            "sshd-session",
        ] {
            assert!(is_sshd_name(name), "{name}");
        }
        for other in ["powershell.exe", "cmd.exe", "sshd-helper.exe", "codex.exe"] {
            assert!(!is_sshd_name(other), "{other}");
        }
    }

    #[test]
    fn ssh_in_snapshot_detects_foreign_system_sshd_and_rejects_pid_reuse() {
        let entries = vec![
            ProcessSnapshotEntry {
                pid: 400,
                parent: 300,
                name: "senate.exe".into(),
            },
            ProcessSnapshotEntry {
                pid: 300,
                parent: 200,
                name: "powershell.exe".into(),
            },
            ProcessSnapshotEntry {
                pid: 200,
                parent: 100,
                name: "sshd-session.exe".into(),
            },
            ProcessSnapshotEntry {
                pid: 100,
                parent: 4,
                name: "sshd.exe".into(),
            },
        ];
        assert!(ssh_in_snapshot(400, &[300], &entries, |child, parent| {
            match (child, parent) {
                (300, 200) => ParentLink::Foreign,
                _ => ParentLink::Verified,
            }
        }));
        // Direct user-owned sshd-session in verified ancestry.
        assert!(ssh_in_snapshot(300, &[200, 100], &entries, |_, _| {
            ParentLink::Verified
        }));
        // PID reuse at the parent link blocks false attribution.
        assert!(!ssh_in_snapshot(400, &[300], &entries, |child, parent| {
            match (child, parent) {
                (300, 200) => ParentLink::Invalid,
                _ => ParentLink::Verified,
            }
        }));
        // Normal Windows Terminal -> PowerShell -> senate.exe is not SSH.
        let local = vec![
            ProcessSnapshotEntry {
                pid: 400,
                parent: 300,
                name: "senate.exe".into(),
            },
            ProcessSnapshotEntry {
                pid: 300,
                parent: 200,
                name: "powershell.exe".into(),
            },
            ProcessSnapshotEntry {
                pid: 200,
                parent: 100,
                name: "WindowsTerminal.exe".into(),
            },
            ProcessSnapshotEntry {
                pid: 100,
                parent: 4,
                name: "explorer.exe".into(),
            },
        ];
        assert!(!ssh_in_snapshot(400, &[300, 200, 100], &local, |_, _| {
            ParentLink::Verified
        }));
    }

    /// Each link check reads a process birth, which is slow on Windows.
    #[test]
    fn ssh_in_snapshot_checks_each_link_once_and_stops_at_sshd() {
        let names = [
            "senate.exe",
            "powershell.exe",
            "cmd.exe",
            "sshd.exe",
            "sshd.exe",
            "services.exe",
            "wininit.exe",
        ];
        let entries: Vec<ProcessSnapshotEntry> = (0u32..)
            .zip(names)
            .map(|(i, name)| ProcessSnapshotEntry {
                pid: 100 + i,
                parent: 101 + i,
                name: name.into(),
            })
            .collect();
        let mut links = Vec::new();
        assert!(ssh_in_snapshot(100, &[], &entries, |child, parent| {
            links.push((child, parent));
            ParentLink::Verified
        }));
        assert_eq!(links, [(100, 101), (101, 102), (102, 103)]);
    }

    #[cfg(windows)]
    #[test]
    fn behind_ssh_reads_this_process_and_refuses_a_missing_one() {
        // CI has no sshd above the tests; a login over SSH does.
        let expected = {
            let entries: Vec<ProcessSnapshotEntry> = win::processes()
                .unwrap()
                .into_iter()
                .map(|entry| ProcessSnapshotEntry {
                    pid: entry.pid,
                    parent: entry.parent,
                    name: entry.name,
                })
                .collect();
            ssh_by_snapshot_walk(std::process::id(), &entries)
        };
        assert_eq!(behind_ssh(std::process::id()), Some(expected));
        let mut child = std::process::Command::new("cmd")
            .args(["/c", "exit 0"])
            .spawn()
            .unwrap();
        let gone = child.id();
        child.wait().unwrap();
        drop(child);
        assert_eq!(behind_ssh(gone), None);
    }

    #[test]
    fn ssh_by_snapshot_walk_detects_sshd_and_stops_on_missing_or_cycle() {
        let entries = vec![
            ProcessSnapshotEntry {
                pid: 400,
                parent: 300,
                name: "senate.exe".into(),
            },
            ProcessSnapshotEntry {
                pid: 300,
                parent: 200,
                name: "powershell.exe".into(),
            },
            ProcessSnapshotEntry {
                pid: 200,
                parent: 100,
                name: "sshd.exe".into(),
            },
        ];
        assert!(ssh_by_snapshot_walk(400, &entries));
        assert!(!ssh_by_snapshot_walk(999, &entries));

        let cycle = vec![
            ProcessSnapshotEntry {
                pid: 10,
                parent: 20,
                name: "a.exe".into(),
            },
            ProcessSnapshotEntry {
                pid: 20,
                parent: 10,
                name: "b.exe".into(),
            },
        ];
        assert!(!ssh_by_snapshot_walk(10, &cycle));
    }

    #[cfg(windows)]
    #[test]
    fn scope_tracks_job_objects_and_detects_contained_processes() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let scope = Scope::start(dir.path());
        let me = std::process::id();
        assert!(!scope.contains_process(me)?);

        let job = scope.create_host_job("host-test", true)?;
        let mut child = std::process::Command::new("cmd")
            .args(["/c", "ping -n 10 127.0.0.1 >nul"])
            .spawn()?;
        job.assign_pid(child.id())?;

        assert!(scope.contains_process(child.id())?);
        assert!(!scope.contains_process(me)?);

        scope.unregister("host-test");
        assert!(!scope.contains_process(child.id())?);
        drop(job);
        let _ = child.wait()?;
        Ok(())
    }
}
