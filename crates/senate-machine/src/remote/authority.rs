//! Bridge-side access to the minimal administrator crate.
pub use senate_remote_admin::*;

pub fn store_dir(paths: &crate::Paths) -> std::path::PathBuf {
    paths.home().join("remote-authority")
}

pub fn installation_checks(paths: &crate::Paths) -> Vec<crate::doctor::Check> {
    use crate::doctor::Check;

    fn missing(error: &anyhow::Error) -> bool {
        error
            .downcast_ref::<std::io::Error>()
            .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    }

    if cfg!(windows) {
        let dir = store_dir(paths);
        let authority = match check_user_store(&dir) {
            Ok(()) => Check::warn(
                "remote.authority",
                format!(
                    "advisory user-owned store at {} (OwnerOnly SID DACL; weaker than Unix root-owned /etc/senate)",
                    dir.display()
                ),
                None::<String>,
            ),
            Err(error) if missing(&error) => Check::ok(
                "remote.authority",
                format!(
                    "not installed (Windows uses an advisory user-owned store at {})",
                    dir.display()
                ),
            ),
            Err(error) => Check::fail("remote.authority", error.to_string(), None::<String>),
        };
        return vec![
            Check::ok(
                "remote.helper",
                "not required on Windows (uses user-owned authority store)",
            ),
            authority,
        ];
    }
    let helper = match installed_helper_hash() {
        Ok(sha) => match option_env!("SENATE_REMOTE_ADMIN_SHA256") {
            Some(expected) if sha == expected => Check::ok(
                "remote.helper",
                format!("root-owned 0755, SHA-256 {sha} matches this build"),
            ),
            // A helper built by hand differs too, and works.
            Some(expected) => Check::warn(
                "remote.helper",
                format!(
                    "root-owned 0755, SHA-256 {sha} is not the release's own helper ({expected}). Expected if you built it yourself"
                ),
                None::<String>,
            ),
            None => Check::warn(
                "remote.helper",
                format!(
                    "root-owned 0755, SHA-256 {sha}. Compare it with a trusted release checksum"
                ),
                None::<String>,
            ),
        },
        Err(error) if missing(&error) => Check::ok("remote.helper", "not installed"),
        Err(error) => Check::fail("remote.helper", error.to_string(), None::<String>),
    };
    let authority = match check_store() {
        Ok(()) => Check::ok(
            "remote.authority",
            "root-owned directories and profile, no group or other write access",
        ),
        Err(error) if missing(&error) => Check::ok("remote.authority", "not installed"),
        Err(error) => Check::fail("remote.authority", error.to_string(), None::<String>),
    };
    vec![helper, authority]
}

/// Read the protected history even while the remote listener is disabled.
pub(crate) fn history(paths: &crate::Paths) -> anyhow::Result<Vec<History>> {
    Ok(super::authority_for(paths)?.read()?.history)
}

pub(crate) fn history_line(entry: &History) -> Option<String> {
    let action = match entry.action.as_str() {
        "enable" => "The remote listener was enabled",
        "disable" => "The remote listener was disabled",
        "enroll" => "A remote device was enrolled",
        "revoke" => "A remote device was revoked",
        "enrollment_rejected" => "A remote enrollment was rejected",
        _ => return None,
    };
    let time = chrono::DateTime::from_timestamp(entry.at, 0)?;
    Some(format!("{action} at {time}."))
}

pub fn latest_history(paths: &crate::Paths) -> Option<String> {
    history(paths).ok()?.iter().rev().find_map(history_line)
}

async fn notify_entries_once(
    mut entries: Vec<History>,
    notifier: &std::sync::Arc<dyn crate::notify::Notifier>,
    cursor: &std::path::Path,
    seen: &mut u64,
) {
    entries.sort_by_key(|entry| entry.generation);
    let previous = *seen;
    for entry in entries {
        if entry.generation <= *seen {
            continue;
        }
        if let Some(line) = history_line(&entry) {
            let notifier = notifier.clone();
            match tokio::task::spawn_blocking(move || {
                notifier.post("Senate remote administration", &line)
            })
            .await
            {
                Ok(Ok(())) => {}
                _ => {
                    tracing::warn!("could not post a remote administration notification");
                    // Advance past this generation so unsupported notification
                    // backends (such as Windows) do not warn every second.
                    *seen = entry.generation;
                    break;
                }
            }
        }
        *seen = entry.generation;
    }
    if *seen != previous
        && let Ok(file) = super::durable(cursor, seen)
    {
        let _ = file.persist(cursor);
    }
}

pub(crate) async fn notify_history(
    paths: crate::Paths,
    notifier: std::sync::Arc<dyn crate::notify::Notifier>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let cursor = paths.home().join("remote-history-seen");
    let mut seen: u64 = super::read(&cursor).unwrap_or_default();
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            _ = tick.tick() => {
                let Ok(entries) = history(&paths) else { continue };
                notify_entries_once(entries, &notifier, &cursor, &mut seen).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::doctor::Status;

    #[test]
    fn windows_reports_user_owned_remote_authority_as_advisory_warning() {
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::Paths::new(dir.path());
        let checks = super::installation_checks(&paths);
        let ids: Vec<&str> = checks.iter().map(|check| check.id.as_str()).collect();
        assert_eq!(ids, ["remote.helper", "remote.authority"]);
        if cfg!(windows) {
            assert_eq!(checks[0].status, Status::Ok, "{:?}", checks[0]);
            assert_eq!(checks[1].status, Status::Ok, "{:?}", checks[1]);
            assert!(checks[1].found.contains("not installed"), "{:?}", checks[1]);
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_doctor_warns_when_user_owned_remote_authority_exists() {
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::Paths::new(dir.path());
        paths.ensure_home().unwrap();
        let store_dir = super::store_dir(&paths);
        std::fs::create_dir(&store_dir).unwrap();
        crate::win::OwnerOnly::current()
            .unwrap()
            .apply(&store_dir)
            .unwrap();
        let checks = super::installation_checks(&paths);
        assert_eq!(checks[1].id, "remote.authority");
        assert_eq!(checks[1].status, Status::Warn, "{:?}", checks[1]);
        assert!(
            checks[1].found.contains("advisory user-owned store")
                && checks[1].found.contains("OwnerOnly SID DACL"),
            "{:?}",
            checks[1]
        );
    }

    #[tokio::test]
    async fn failing_notifier_advances_seen_generation_and_does_not_re_notify() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Debug)]
        struct FailingNotifier(AtomicUsize);

        impl crate::notify::Notifier for FailingNotifier {
            fn post(&self, _title: &str, _body: &str) -> Result<(), String> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Err("desktop notifications are not supported on this system".into())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let paths = crate::Paths::new(dir.path());
        paths.ensure_home().unwrap();
        let cursor = paths.home().join("remote-history-seen");
        let notifier = Arc::new(FailingNotifier(AtomicUsize::new(0)));
        let notifier_dyn: Arc<dyn crate::notify::Notifier> = notifier.clone();

        let entries = vec![super::History {
            generation: 7,
            at: 1_700_000_000,
            action: "enroll".into(),
            subject: "laptop".into(),
        }];
        let mut seen = 0;

        super::notify_entries_once(entries.clone(), &notifier_dyn, &cursor, &mut seen).await;
        assert_eq!(seen, 7);
        assert_eq!(notifier.0.load(Ordering::SeqCst), 1);
        assert_eq!(crate::remote::read::<u64>(&cursor).unwrap(), 7);

        super::notify_entries_once(entries, &notifier_dyn, &cursor, &mut seen).await;
        assert_eq!(seen, 7);
        assert_eq!(notifier.0.load(Ordering::SeqCst), 1);
    }
}
