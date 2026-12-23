//! Device profile and local notifications.
mod store;
use senate_core::Locale;
pub use store::*;

pub fn store_dir(paths: &crate::Paths) -> std::path::PathBuf {
    paths.home().join("remote-authority")
}

/// Read the protected history even while the remote listener is disabled.
pub(crate) fn history(paths: &crate::Paths) -> anyhow::Result<Vec<History>> {
    Ok(super::authority_for(paths)?.read()?.history)
}

fn history_line(entry: &History, locale: Locale) -> Option<String> {
    let action = match entry.action.as_str() {
        "join" => {
            let mut parts = entry.subject.split_whitespace();
            let (name, kind, id, count) =
                (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
            let action = locale.pick("设备已加入", "Device joined");
            let replaced = locale.pick("已替换", "Replaced");
            return Some(format!(
                "{action} · {name} · {kind} · {id:.16} · {replaced} {count}"
            ));
        }
        "revoke" if entry.subject.contains(' ') => {
            return Some(format!(
                "{} · {}",
                locale.pick("设备已移除", "Device removed"),
                entry.subject
            ));
        }
        "enable" => locale.pick("已启用远程监听", "The remote listener was enabled"),
        "disable" => locale.pick("已关闭远程监听", "The remote listener was disabled"),
        "enroll" => locale.pick("已添加远程设备", "A remote device was enrolled"),
        "revoke" => locale.pick("已移除远程设备", "A remote device was revoked"),
        "enrollment_rejected" => {
            locale.pick("已拒绝远程设备注册", "A remote enrollment was rejected")
        }
        _ => return None,
    };
    let time = chrono::DateTime::from_timestamp(entry.at, 0)?;
    Some(format!("{action} · {time}"))
}

pub fn latest_history(paths: &crate::Paths) -> Option<String> {
    let locale = crate::BridgeConfig::locale_at(&paths.config());
    history(paths)
        .ok()?
        .iter()
        .rev()
        .find_map(|entry| history_line(entry, locale))
}

async fn notify_entries_once(
    mut entries: Vec<History>,
    notifier: &std::sync::Arc<dyn crate::notify::Notifier>,
    cursor: &std::path::Path,
    seen: &mut u64,
    locale: Locale,
) {
    entries.sort_by_key(|entry| entry.generation);
    let previous = *seen;
    for entry in entries {
        if entry.generation <= *seen {
            continue;
        }
        if let Some(line) = history_line(&entry, locale) {
            let notifier = notifier.clone();
            match tokio::task::spawn_blocking(move || {
                notifier.post(
                    locale.pick("Senate 远程设备", "Senate remote devices"),
                    &line,
                )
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
    let locale = crate::BridgeConfig::locale_at(&paths.config());
    let mut seen: u64 = super::read(&cursor).unwrap_or_default();
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            _ = tick.tick() => {
                let Ok(entries) = history(&paths) else { continue };
                notify_entries_once(entries, &notifier, &cursor, &mut seen,locale).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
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
        let locale = senate_core::Locale::En;

        super::notify_entries_once(entries.clone(), &notifier_dyn, &cursor, &mut seen, locale)
            .await;
        assert_eq!(seen, 7);
        assert_eq!(notifier.0.load(Ordering::SeqCst), 1);
        assert_eq!(crate::remote::read::<u64>(&cursor).unwrap(), 7);

        super::notify_entries_once(entries, &notifier_dyn, &cursor, &mut seen, locale).await;
        assert_eq!(seen, 7);
        assert_eq!(notifier.0.load(Ordering::SeqCst), 1);
    }
}
