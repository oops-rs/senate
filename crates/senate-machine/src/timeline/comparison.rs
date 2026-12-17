//! Isolated Timeline and search controls. Only synthetic files under a fresh
//! home are accepted, even for the ignored measurement. Keep the legacy
//! controls available with the content feature disabled.
#![allow(clippy::unwrap_used)]

use super::*;
use crate::context::{agy_fixture as db, transcript_fixture};
use db::ID;
use serde_json::json;
use std::{io::Write, time::Instant};

#[cfg(feature = "transcript-content")]
mod content;
#[cfg(feature = "transcript-content")]
mod tests;

struct Fixture {
    db: Option<rusqlite::Connection>,
    home: tempfile::TempDir,
    session: Session,
    path: PathBuf,
}

impl Fixture {
    fn new(runtime: Runtime) -> Self {
        let (home, session, path) = transcript_fixture(runtime);
        let db = (runtime == Runtime::Agy).then(|| db::create(&path));
        let f = Self {
            home,
            session,
            path,
            db,
        };
        if runtime == Runtime::Codex {
            f.append(&[json!({"type":"session_meta","payload":{"id":ID,"cwd":"/work"}})]);
        }
        f
    }

    fn append(&self, rows: &[Value]) {
        let mut file = OpenOptions::new()
            .append(true)
            .create(true)
            .open(&self.path)
            .unwrap();
        for row in rows {
            let mut row = row.clone();
            if self.session.runtime == Runtime::Claude && row.get("sessionId").is_none() {
                row["sessionId"] = json!(ID);
            }
            row["timestamp"] = json!("2025-06-07T08:09:10.123Z");
            writeln!(file, "{row}").unwrap();
        }
    }

    fn prompt(&self, i: i64, text: &str) {
        match self.session.runtime {
            Runtime::Codex => self.append(&[json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":text}]}})]),
            Runtime::Claude => self.append(&[json!({"type":"user","message":{"content":text}})]),
            Runtime::Agy => db::user(self.db.as_ref().unwrap(),i,4,text),
            Runtime::Acp => unreachable!(),
        }
    }

    fn page(&self, direction: TimelineDirection, cursor: Option<u64>, limit: usize) -> Page {
        self.read_page(direction, cursor, limit, false)
    }

    fn read_page(
        &self,
        direction: TimelineDirection,
        cursor: Option<u64>,
        limit: usize,
        staged: bool,
    ) -> Page {
        let view = staged.then_some((self.home.path(), &self.session));
        if self.session.runtime == Runtime::Agy {
            return agy::page_for(&self.path, direction, cursor, limit, Some("alex"), view)
                .unwrap();
        }
        let mut transcript = Transcript::open(self.path.clone(), self.session.runtime).unwrap();
        #[cfg(feature = "timeline-content")]
        if let Some((home, session)) = view {
            assert!(transcript.enable_content(home, session));
        }
        transcript
            .page_for(direction, cursor, limit, Some("alex"))
            .unwrap()
    }
}

// One sample per process, so an external RSS reading cannot include a
// preceding reader's high water mark. Both paths return the complete same
// page, including turn previews, and derive the same search bodies in memory.
// Generation, warm file-cache effects and process setup are outside timing.
// Run with --ignored --exact timeline::comparison::measure --nocapture and
// SENATE_BENCH_RUNTIME=codex|claude|agy, SENATE_BENCH_READER=legacy|staged|content.
#[test]
#[ignore = "synthetic release measurement"]
fn measure() {
    let runtime = match std::env::var("SENATE_BENCH_RUNTIME").as_deref() {
        Ok("claude") => Runtime::Claude,
        Ok("agy") => Runtime::Agy,
        Ok("codex") | Err(_) => Runtime::Codex,
        _ => panic!("unknown runtime"),
    };
    let f = Fixture::new(runtime);
    let reader = std::env::var("SENATE_BENCH_READER").unwrap_or_else(|_| "legacy".into());
    let count = 240;
    for i in 0..count {
        f.prompt(i, &format!("{i:04}{}", "x".repeat(4092)));
    }
    let start = Instant::now();
    let page = match reader.as_str() {
        "legacy" => f.page(TimelineDirection::Tail, None, MAX_ITEMS),
        #[cfg(feature = "transcript-content")]
        "staged" => f.read_page(TimelineDirection::Tail, None, MAX_ITEMS, true),
        #[cfg(feature = "transcript-content")]
        "content" => {
            let mut view = content::Shadow::open(&f).unwrap();
            assert!(!view.refresh(&f, Default::default()).unwrap());
            view.page(TimelineDirection::Tail, None, MAX_ITEMS)
        }
        _ => panic!("unknown or disabled reader"),
    };
    let docs: Vec<_> = page
        .items
        .iter()
        .filter_map(|i| search::text(&i.kind))
        .collect();
    std::hint::black_box((&page, &docs));
    let micros = start.elapsed().as_micros();
    assert!(f.home.path().is_dir());
    assert_eq!(page.turns.len(), count as usize);
    assert_eq!(docs.len(), count as usize);
    for (i, (kind, body)) in docs.iter().enumerate() {
        assert!(*kind == 0 && *body == format!("{i:04}{}", "x".repeat(4092)));
    }
    println!("runtime={runtime:?} reader={reader} count={count} micros={micros}");
}

#[test]
fn draining_a_split_agy_frame_does_not_exhaust_the_next_sql_page() {
    let f = Fixture::new(Runtime::Agy);
    let large = "z".repeat(62000);
    for i in 0..64 {
        f.prompt(i, if i < 21 { &large } else { "small" });
    }
    f.prompt(64, "beyond");
    let mut watch = agy::Watch::open(f.path.clone(), 0).unwrap();
    let mut items = Vec::new();
    loop {
        let (frame, more) = watch.index_batch(&f.path).unwrap();
        items.extend(frame);
        if !more {
            break;
        }
    }
    assert_eq!(items.len(), 65);
}
