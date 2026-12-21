use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use chrono::{DateTime, Utc};

use super::{Event, agy, content};
use crate::ipc::TimelineKind;
use crate::session::Runtime;

#[derive(Default)]
pub(crate) struct TitleCache {
    entries: HashMap<PathBuf, TitleEntry>,
    agy: HashMap<PathBuf, agy::Title>,
}

pub(crate) struct SidebarTranscript {
    pub modified: Option<DateTime<Utc>>,
    pub title: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    identity: (u64, u64),
    len: u64,
    modified: Option<SystemTime>,
}

struct TitleEntry {
    runtime: Runtime,
    stamp: Option<Stamp>,
    /// Agentamer's reader, from the hook's path.
    content: Option<Box<content::Jsonl>>,
    offset: u64,
    title: Option<String>,
}

impl TitleCache {
    pub(crate) fn refresh(
        &mut self,
        sessions: Vec<(String, Runtime, PathBuf)>,
    ) -> HashMap<String, SidebarTranscript> {
        let visible: HashSet<_> = sessions.iter().map(|(_, _, path)| path.as_path()).collect();
        self.entries
            .retain(|path, _| visible.contains(path.as_path()));
        self.agy.retain(|path, _| visible.contains(path.as_path()));
        sessions
            .into_iter()
            .filter_map(|(id, runtime, path)| {
                self.metadata(&path, runtime).map(|metadata| (id, metadata))
            })
            .collect()
    }

    pub(crate) fn metadata(&mut self, path: &Path, runtime: Runtime) -> Option<SidebarTranscript> {
        if runtime == Runtime::Agy {
            let metadata = self.agy.entry(path.to_owned()).or_default().read(path);
            if metadata.is_none() {
                self.agy.remove(path);
            }
            return metadata;
        }
        let Ok(metadata) = std::fs::symlink_metadata(path) else {
            self.entries.remove(path);
            return None;
        };
        if !metadata.is_file() {
            self.entries.remove(path);
            return None;
        }
        let Ok(identity) = crate::fsmode::path_identity(path) else {
            self.entries.remove(path);
            return None;
        };
        let stamp = Stamp {
            identity,
            len: metadata.len(),
            modified: metadata.modified().ok(),
        };
        let entry = self
            .entries
            .entry(path.to_owned())
            .or_insert_with(|| TitleEntry::new(runtime));
        // A changed inode or a non-append modification invalidates even a
        // previously found title. For appends the first prompt is immutable.
        if entry.runtime != runtime
            || entry.stamp.is_some_and(|old| {
                old.identity != stamp.identity
                    || stamp.len < old.len
                    || (stamp.len == old.len && stamp.modified != old.modified)
            })
        {
            *entry = TitleEntry::new(runtime);
        }
        if entry.stamp != Some(stamp)
            && (entry.title.is_some() || entry.continue_search(path, stamp).is_ok())
        {
            entry.stamp = Some(stamp);
        }
        Some(SidebarTranscript {
            modified: stamp.modified.map(DateTime::<Utc>::from),
            title: entry.title.clone(),
        })
    }
}

impl TitleEntry {
    fn new(runtime: Runtime) -> Self {
        Self {
            runtime,
            stamp: None,
            content: None,
            offset: 0,
            title: None,
        }
    }

    /// The first prompt, reading only what was appended since the last call.
    fn continue_search(&mut self, path: &Path, stamp: Stamp) -> io::Result<()> {
        if self.offset == stamp.len {
            return Ok(());
        }
        if self.content.is_none() {
            self.content = content::Jsonl::at_path(path, self.runtime)?;
        }
        let Some(reader) = &mut self.content else {
            return Ok(());
        };
        loop {
            let row = match reader.pull(stamp.len, &mut None) {
                Ok(Some((row, boundary))) => {
                    self.offset = boundary;
                    row
                }
                Ok(None) => return Ok(()),
                Err(error) => {
                    // Start over: the next refresh reads the new file.
                    self.content = None;
                    self.offset = 0;
                    return Err(io::Error::other(error));
                }
            };
            let events = content::row_events(self.runtime, &row, &mut None);
            if let Some(title) = first_line(events) {
                self.title = Some(title);
                self.content = None;
                return Ok(());
            }
        }
    }
}

fn first_line(events: Vec<Event>) -> Option<String> {
    events.into_iter().find_map(|event| match event {
        Event::Item(TimelineKind::UserMessage { text }) => text
            .lines()
            .next()
            .map(|first| first.chars().take(60).collect()),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::io::Write;

    use super::*;

    #[test]
    fn cached_title_search_reads_only_appends_and_drops_removed_sessions() {
        let mut cache = TitleCache::default();
        // Kept, so the writer can close it before it is replaced: Windows
        // replaces no file another handle holds.
        let (mut file, path) = tempfile::NamedTempFile::new().unwrap().keep().unwrap();
        let record = r#"{"type":"user","isMeta":true,"message":{"content":"injected"}}"#;
        writeln!(file, "{record}").unwrap();
        let session = || vec![("test".to_string(), Runtime::Claude, path.clone())];

        assert!(cache.refresh(session())["test"].title.is_none());
        let first = cache.entries[&path].offset;
        assert_eq!(first, (record.len() + 1) as u64);

        // An unfinished line waits at the last line boundary.
        let prompt = r#"{"type":"user","message":{"content":"First prompt\ncontinued"}}"#;
        let split = prompt.len() / 2;
        write!(file, "{}", &prompt[..split]).unwrap();
        for _ in 0..2 {
            assert!(cache.refresh(session())["test"].title.is_none());
            assert_eq!(cache.entries[&path].offset, first);
        }
        writeln!(file, "{}", &prompt[split..]).unwrap();
        assert_eq!(
            cache.refresh(session())["test"].title.as_deref(),
            Some("First prompt")
        );
        let titled = first + (prompt.len() + 1) as u64;
        assert_eq!(cache.entries[&path].offset, titled);

        writeln!(
            file,
            r#"{{"type":"user","message":{{"content":"Second prompt"}}}}"#
        )
        .unwrap();
        assert_eq!(
            cache.refresh(session())["test"].title.as_deref(),
            Some("First prompt")
        );
        assert_eq!(cache.entries[&path].offset, titled);

        drop(file);
        let mut replacement = tempfile::NamedTempFile::new_in(path.parent().unwrap()).unwrap();
        writeln!(
            replacement,
            r#"{{"type":"user","message":{{"content":"New conversation"}}}}"#
        )
        .unwrap();
        replacement.persist(&path).unwrap();
        assert_eq!(
            cache.refresh(session())["test"].title.as_deref(),
            Some("New conversation")
        );

        assert!(cache.refresh(Vec::new()).is_empty());
        assert!(cache.entries.is_empty());
        std::fs::remove_file(&path).unwrap();
    }
}
