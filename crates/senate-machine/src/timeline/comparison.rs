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
mod parity;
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
        if self.session.runtime == Runtime::Agy {
            return agy::page_for(&self.path, direction, cursor, limit, Some("alex")).unwrap();
        }
        let mut transcript = Transcript::open(self.path.clone(), self.session.runtime).unwrap();
        #[cfg(feature = "transcript-content")]
        if staged {
            assert!(transcript.enable_content(self.home.path(), &self.session, true));
        }
        #[cfg(not(feature = "transcript-content"))]
        let _ = staged;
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

impl Fixture {
    // One mixed turn: a prompt, reasoning, a shell call with its result and
    // a reply, so complex rows are compared as well as plain messages.
    fn turn(&self, i: i64) {
        let prompt = format!("{i:04}{}", "x".repeat(4092));
        let (thought, reply) = ("r".repeat(512), "a".repeat(1024));
        let out = format!("{i:04}{}", "o".repeat(1020));
        let cmd = format!("echo {i}");
        match self.session.runtime {
            Runtime::Codex => self.append(&[
                json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":prompt}]}}),
                json!({"type":"response_item","payload":{"type":"reasoning","summary":[{"type":"summary_text","text":thought}],"encrypted_content":"e".repeat(512)}}),
                json!({"type":"response_item","payload":{"type":"function_call","name":"exec_command","call_id":format!("call-{i}"),"arguments":json!({"cmd":cmd}).to_string()}}),
                json!({"type":"response_item","payload":{"type":"function_call_output","call_id":format!("call-{i}"),"output":format!("Chunk ID: c{i}\nWall time: 0.0 seconds\nProcess exited with code 0\nOriginal token count: 1\nOutput:\n{out}")}}),
                json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":reply}]}}),
            ]),
            Runtime::Claude => self.append(&[
                json!({"type":"user","message":{"role":"user","content":prompt}}),
                json!({"type":"assistant","message":{"role":"assistant","content":[{"type":"thinking","thinking":thought},{"type":"tool_use","id":format!("toolu-{i}"),"name":"Bash","input":{"command":cmd}}]}}),
                json!({"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":format!("toolu-{i}"),"content":out}]},"toolUseResult":{"stdout":out,"stderr":""}}),
                json!({"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":reply}]}}),
            ]),
            Runtime::Agy => {
                let conn = self.db.as_ref().unwrap();
                db::user(conn, 3 * i, 4, &prompt);
                db::planner(conn, 3 * i + 1, &reply, &thought);
                let args = json!({"CommandLine":cmd,"Cwd":"/tmp/fixtures"}).to_string();
                db::tool(conn, 3 * i + 2, 3, "run_command", &args, Some(db::shell_result(0, &out)));
            }
            Runtime::Acp => unreachable!(),
        }
    }
}

// Mark a phase for an optional read counter preloaded with
// DYLD_INSERT_LIBRARIES. It counts the bytes read(2) and pread(2) return
// from the transcript source and reports them at each marker.
fn mark(label: &str) {
    // One write(2), so the counter sees the whole marker.
    let line = format!("BENCH-MARK {label}\n");
    std::io::stderr().write_all(line.as_bytes()).unwrap();
}

// One harness, path and reader per process. SENATE_BENCH_READER=build
// measures the build's own path: default features read twice and compare,
// --no-default-features reads natively. SENATE_BENCH_READER=agentamer
// derives the same output from Agentamer 0.3.2 content alone (default
// build). SENATE_BENCH_RUNTIME=codex|claude|agy,
// SENATE_BENCH_PATH=page|watch|search, SENATE_BENCH_TURNS (default 240),
// SENATE_BENCH_APPENDS (single-turn appends a Watch times, default 10) and
// SENATE_BENCH_AGY_AUTOCHECKPOINT (the agy writer's wal_autocheckpoint,
// default SQLite's 1000 pages).
// The digest must match across readers wherever the reader can produce it.
// `visible` leaves out reasoning, whose text Agentamer 0.3.2 does not supply.
#[test]
#[ignore = "synthetic path measurement"]
fn measure_paths() {
    use sha2::{Digest, Sha256};
    let runtime = match std::env::var("SENATE_BENCH_RUNTIME").as_deref() {
        Ok("claude") => Runtime::Claude,
        Ok("agy") => Runtime::Agy,
        Ok("codex") | Err(_) => Runtime::Codex,
        _ => panic!("unknown runtime"),
    };
    let path = std::env::var("SENATE_BENCH_PATH").unwrap_or_else(|_| "page".into());
    let reader = std::env::var("SENATE_BENCH_READER").unwrap_or_else(|_| "build".into());
    let turns: i64 = std::env::var("SENATE_BENCH_TURNS").map_or(240, |n| n.parse().unwrap());
    let f = Fixture::new(runtime);
    if let Ok(pages) = std::env::var("SENATE_BENCH_AGY_AUTOCHECKPOINT") {
        f.db.as_ref()
            .unwrap()
            .pragma_update(None, "wal_autocheckpoint", pages.parse::<i64>().unwrap())
            .unwrap();
    }
    let extra: i64 = std::env::var("SENATE_BENCH_APPENDS").map_or(10, |n| n.parse().unwrap());
    for i in 0..turns {
        f.turn(i);
    }
    let mut digest = Sha256::new();
    let mut visible = Sha256::new();
    let mut seen = |items: &[TimelineItem]| {
        let shown: Vec<_> = items
            .iter()
            .filter(|i| !matches!(i.kind, TimelineKind::Reasoning { .. }))
            .collect();
        visible.update(serde_json::to_vec(&shown).unwrap());
    };
    let mut appends = std::time::Duration::ZERO;
    let mut idle = std::time::Duration::ZERO;
    let mut initial = None;
    mark("setup");
    let start = Instant::now();
    // Drain the history, time ten single-turn appends, then one idle poll.
    let mut follow = |poll: &mut dyn FnMut()| {
        poll();
        initial = Some(start.elapsed());
        mark("initial");
        for i in turns..turns + extra {
            f.turn(i);
            mark("append-setup");
            let at = Instant::now();
            poll();
            appends += at.elapsed();
            mark("append");
        }
        let at = Instant::now();
        poll();
        idle = at.elapsed();
        mark("idle");
    };
    let count = match (reader.as_str(), path.as_str()) {
        ("build", "page") => {
            let page = f.read_page(TimelineDirection::Tail, None, MAX_ITEMS, true);
            digest.update(serde_json::to_vec(&page.items).unwrap());
            digest.update(serde_json::to_vec(&page.turns).unwrap());
            seen(&page.items);
            page.items.len()
        }
        ("build", "watch") => {
            let mut items = BTreeMap::new();
            let mut drain = |poll: &mut dyn FnMut() -> Vec<TimelineItem>| loop {
                let batch = poll();
                if batch.is_empty() {
                    break;
                }
                items.extend(batch.into_iter().map(|item| (item.seq, item)));
            };
            if runtime == Runtime::Agy {
                let mut watch = agy::Watch::open(f.path.clone(), 0).unwrap();
                follow(&mut || drain(&mut || watch.updates(&f.path).unwrap()));
                // The first append after a quiet Watch released its cache.
                watch.release();
                f.turn(turns + extra);
                mark("release-setup");
                while !watch.updates(&f.path).unwrap().is_empty() {}
                mark("released-append");
            } else {
                let mut watch = Transcript::open(f.path.clone(), runtime).unwrap();
                #[cfg(feature = "transcript-content")]
                assert!(watch.enable_content(f.home.path(), &f.session, true));
                follow(&mut || {
                    drain(&mut || {
                        let end = watch.snapshot_len().unwrap();
                        watch.updates(end, 0).unwrap()
                    });
                });
            }
            let items: Vec<_> = items.into_values().collect();
            digest.update(serde_json::to_vec(&items).unwrap());
            seen(&items);
            items.len()
        }
        ("build", "search") => {
            let mut index = Index::open(f.home.path()).unwrap();
            while index.refresh_one(&f.session).unwrap().1 {}
            let mut query = index
                .0
                .prepare("SELECT seq, kind, ts, body FROM documents ORDER BY seq")
                .unwrap();
            let rows: Vec<(i64, i64, Option<i64>, String)> = query
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            digest.update(serde_json::to_vec(&rows).unwrap());
            visible.update(serde_json::to_vec(&rows).unwrap());
            rows.len()
        }
        // Agentamer 0.3.2 alone, through the same Senate projection and
        // reducer. Search covers documents only: statistics are a gap.
        #[cfg(feature = "transcript-content")]
        ("agentamer", "page") => {
            let mut view = content::Shadow::open(&f).unwrap();
            view.refresh(&f, Default::default()).unwrap();
            let page = view.page(TimelineDirection::Tail, None, MAX_ITEMS);
            digest.update(serde_json::to_vec(&page.items).unwrap());
            digest.update(serde_json::to_vec(&page.turns).unwrap());
            seen(&page.items);
            page.items.len()
        }
        #[cfg(feature = "transcript-content")]
        ("agentamer", "watch") => {
            let mut view = content::Shadow::open(&f).unwrap().following();
            follow(&mut || {
                view.refresh(&f, Default::default()).unwrap();
            });
            let items: Vec<_> = view.items.values().cloned().collect();
            digest.update(serde_json::to_vec(&items).unwrap());
            seen(&items);
            items.len()
        }
        #[cfg(feature = "transcript-content")]
        ("agentamer", "search") => {
            let mut view = content::Shadow::open(&f).unwrap();
            view.refresh(&f, Default::default()).unwrap();
            let rows: Vec<(i64, i64, Option<i64>, String)> = view
                .items
                .values()
                .filter_map(|item| {
                    let (kind, body) = search::text(&item.kind)?;
                    let ts = item.ts.map(|t| t.timestamp_millis());
                    Some((item.seq as i64, i64::from(kind), ts, body))
                })
                .collect();
            digest.update(serde_json::to_vec(&rows).unwrap());
            visible.update(serde_json::to_vec(&rows).unwrap());
            rows.len()
        }
        _ => panic!("unknown or disabled reader and path"),
    };
    let micros = initial.unwrap_or_else(|| start.elapsed()).as_micros();
    if initial.is_none() {
        mark("initial");
    }
    println!(
        "runtime={runtime:?} path={path} reader={reader} turns={turns} items={count} micros={micros} append_micros={} idle_micros={} source={} digest={} visible={}",
        appends.as_micros() / 10,
        idle.as_micros(),
        std::fs::metadata(&f.path).unwrap().len(),
        hex::encode(&digest.finalize()[..8]),
        hex::encode(&visible.finalize()[..8]),
    );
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
