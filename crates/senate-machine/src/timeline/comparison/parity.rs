//! Shareable parity scenarios for the Agentamer transcript contract (#6530).
//! Each scenario replays one synthetic source through a list of operations
//! and records, after every operation, what the native reader shows (the
//! current authority), and whether the combined reader and an Agentamer
//! 0.3.2 content-only view agree. Run with an empty SENATE_PARITY_DIR:
//! --ignored --exact timeline::comparison::parity::export --nocapture
use super::*;
use content::Shadow;
use db::{field, number};

enum Op {
    Rows(Vec<Value>),
    /// Bytes appended as is, to split a record across polls.
    Raw(String),
    /// Same-length rewrite of the first occurrence of a marker.
    Rewrite(&'static str, &'static str),
    /// A same-length rewrite and an append between two polls.
    RewriteGrow(&'static str, &'static str, Vec<Value>),
    /// Truncate to half, then grow past the old length.
    TruncateRegrow(Vec<Value>),
    /// Write the current bytes to a new file and rename it over the source.
    Replace,
    /// Drop every reader and the search index handle.
    Restart,
    Agy(&'static str, fn(&rusqlite::Connection)),
}

impl Op {
    fn name(&self) -> String {
        match self {
            Op::Rows(rows) => format!("append {} rows", rows.len()),
            Op::Raw(raw) => format!("append {} raw bytes", raw.len()),
            Op::Rewrite(from, to) => format!("rewrite {from:?} as {to:?} in place"),
            Op::RewriteGrow(from, to, rows) => {
                format!(
                    "rewrite {from:?} as {to:?}, then append {} rows",
                    rows.len()
                )
            }
            Op::TruncateRegrow(_) => "truncate to half, then grow past the old length".into(),
            Op::Replace => "replace the file (new inode, same bytes)".into(),
            Op::Restart => "restart (drop readers, reopen the search index)".into(),
            Op::Agy(name, _) => (*name).into(),
        }
    }
}

const DELIVERY: &str = "[senate] The messages below come from the Senate committee log for demo.\n\n\
    [senate · demo · seq 50 · from [senator::alex] · note]\n│ A delivered note\n";

fn codex(row: Value) -> Value {
    json!({"type": "response_item", "payload": row})
}

fn event(row: Value) -> Value {
    json!({"type": "event_msg", "payload": row})
}

fn tokens(input: u64, output: u64) -> Value {
    event(
        json!({"type": "token_count", "info": {"total_token_usage": {"input_tokens": input, "output_tokens": output}}}),
    )
}

fn codex_lifecycle() -> Vec<Op> {
    let message = |role: &str, ty: &str, text: &str| {
        codex(json!({"type": "message", "role": role, "content": [{"type": ty, "text": text}]}))
    };
    vec![
        Op::Rows(vec![
            json!({"type": "turn_context", "payload": {"cwd": "/work/sub"}}),
            message("user", "input_text", "first prompt MIDDLE-EDIT-ME"),
            codex(json!({"type": "reasoning", "summary": [{"type": "summary_text", "text": "VISIBLE-SUMMARY codex"}],
                "encrypted_content": "CANARY-HIDDEN-codex-encrypted"})),
            codex(json!({"type": "function_call", "name": "exec_command", "call_id": "call-1", "arguments": "{\"cmd\":\"ls src\"}"})),
            codex(json!({"type": "function_call_output", "call_id": "call-1", "output": "Chunk ID: c1\nWall time: 0.0 seconds\nProcess exited with code 0\nOriginal token count: 1\nOutput:\nok"})),
            event(json!({"type": "item_completed", "item": {"type": "CommandExecution", "id": "cmd-1",
                "command": "cargo test", "aggregated_output": "passed", "exit_code": 0, "status": "completed"}})),
            tokens(100, 10),
            tokens(100, 10),
            message("assistant", "output_text", "first reply"),
            event(json!({"type": "agent_message", "message": "first reply"})),
            codex(json!({"type": "message", "role": "user", "thread_id": "foreign-thread",
                "content": [{"type": "input_text", "text": "FOREIGN-THREAD prompt"}]})),
            tokens(90, 9),
            event(json!({"type": "turn_aborted"})),
            event(json!({"type": "error", "message": "boom"})),
            json!({"type": "compacted", "payload": {"message": "summary"}}),
        ]),
        Op::Raw(r#"{"type":"response_item","timestamp":"2025-06-07T08:09:10.123Z","payload":{"type":"message","role":"user","con"#.into()),
        Op::Raw("tent\":[{\"type\":\"input_text\",\"text\":\"split prompt\"}]}}\n".into()),
        Op::Rows(vec![message("assistant", "output_text", "split reply"), tokens(150, 20)]),
        Op::Restart,
        Op::Rows(vec![message("user", "input_text", "after restart")]),
        Op::Rewrite("MIDDLE-EDIT-ME", "MIDDLE-EDITED!"),
        Op::Rows(vec![message("user", "input_text", "after middle edit")]),
        Op::Rewrite("after middle edit", "AFTER MIDDLE EDIT"),
        Op::Rewrite("first reply", "FIRST REPLY"),
        Op::RewriteGrow("FIRST REPLY", "first reply", vec![message("user", "input_text", "after a true middle edit")]),
        Op::TruncateRegrow(vec![message("user", "input_text", &"regrown ".repeat(400))]),
        Op::Replace,
    ]
}

fn codex_scope(f: &Fixture) -> Vec<Op> {
    let message = |thread: Option<&str>, text: &str| {
        let mut row = json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]});
        if let Some(thread) = thread {
            row["thread_id"] = json!(thread);
        }
        codex(row)
    };
    // A child header, a sparse repeat without child markers, then rows from
    // this thread, another thread, and no thread at all.
    std::fs::write(&f.path, "").unwrap();
    vec![
        Op::Rows(vec![
            json!({"type": "session_meta", "payload": {"id": ID, "cwd": "/work",
                "source": {"subagent": {"thread_spawn": {"parent_thread_id": "parent-thread"}}}}}),
            message(Some(ID), "child prompt"),
            json!({"type": "session_meta", "payload": {"id": ID, "cwd": "/work"}}),
            message(Some(ID), "after sparse header"),
            message(Some("other-thread"), "OTHER-THREAD prompt"),
            message(None, "unscoped prompt"),
        ]),
        Op::Restart,
        Op::Rows(vec![message(Some(ID), "after restart")]),
    ]
}

fn codex_headerless(f: &Fixture) -> Vec<Op> {
    let message = |thread: Option<&str>, text: &str| {
        let mut row = json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]});
        if let Some(thread) = thread {
            row["thread_id"] = json!(thread);
        }
        codex(row)
    };
    // No header. A foreign thread comes first, so adopting the first-seen
    // thread hides this session. Scoping by the registered session keeps
    // its own and unscoped rows and drops the others.
    std::fs::write(&f.path, "").unwrap();
    vec![Op::Rows(vec![
        message(Some("thread-a"), "FOREIGN first thread A"),
        message(Some(ID), "own thread prompt"),
        message(Some("thread-b"), "FOREIGN thread B"),
        message(None, "unscoped prompt"),
        message(Some("thread-a"), "FOREIGN second thread A"),
    ])]
}

fn claude_lifecycle() -> Vec<Op> {
    let usage = |output: u64| json!({"input_tokens": 10, "cache_creation_input_tokens": 2, "cache_read_input_tokens": 8, "output_tokens": output});
    let assistant = |id: &str, content: Value, output: u64| json!({"type": "assistant", "message": {"id": id, "role": "assistant", "content": content, "usage": usage(output)}});
    let user = |text: &str| json!({"type": "user", "message": {"role": "user", "content": text}});
    vec![
        Op::Rows(vec![
            user("first prompt MIDDLE-EDIT-ME"),
            json!({"type": "user", "isMeta": true, "message": {"role": "user", "content": DELIVERY}}),
            assistant(
                "msg-1",
                json!([{"type": "thinking", "thinking": "VISIBLE-THINKING claude",
                "signature": "CANARY-HIDDEN-claude-signature"}]),
                3,
            ),
            assistant(
                "msg-1",
                json!([{"type": "redacted_thinking", "data": "CANARY-HIDDEN-claude-redacted"}]),
                3,
            ),
            assistant(
                "msg-1",
                json!([{"type": "text", "text": "first reply"},
                {"type": "tool_use", "id": "toolu-1", "name": "Bash", "input": {"command": "ls src"}}]),
                9,
            ),
            json!({"type": "user", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu-1", "content": "ok"}]},
                "toolUseResult": {"stdout": "ok", "stderr": ""}}),
            json!({"type": "assistant", "isSidechain": true, "message": {"id": "msg-side", "role": "assistant",
                "content": [{"type": "text", "text": "SIDECHAIN reply"}], "usage": usage(4)}}),
            json!({"type": "system", "subtype": "compact_boundary", "content": "Conversation compacted"}),
            json!({"type": "user", "isCompactSummary": true, "message": {"role": "user", "content": "compact summary"}}),
            json!({"type": "attachment", "attachment": {"type": "queued_command", "prompt": DELIVERY, "isMeta": true}}),
            json!({"type": "system", "subtype": "api_error", "content": "rate limited"}),
            json!({"type": "system", "subtype": "informational", "content": "info note"}),
        ]),
        Op::Raw(format!(
            r#"{{"type":"user","sessionId":"{ID}","timestamp":"2025-06-07T08:09:10.123Z","message":{{"role":"user","con"#
        )),
        Op::Raw("tent\":\"split prompt\"}}\n".into()),
        Op::Rows(vec![assistant(
            "msg-2",
            json!([{"type": "text", "text": "split reply"}]),
            5,
        )]),
        Op::Restart,
        Op::Rows(vec![user("after restart")]),
        Op::Rewrite("MIDDLE-EDIT-ME", "MIDDLE-EDITED!"),
        Op::Rows(vec![user("after middle edit")]),
        Op::Rewrite("after middle edit", "AFTER MIDDLE EDIT"),
        Op::Rewrite("first reply", "FIRST REPLY"),
        Op::RewriteGrow(
            "FIRST REPLY",
            "first reply",
            vec![user("after a true middle edit")],
        ),
        Op::TruncateRegrow(vec![user(&"regrown ".repeat(400))]),
        Op::Replace,
    ]
}

fn agy_lifecycle() -> Vec<Op> {
    vec![
        Op::Agy(
            "steps 0-8: prompts, delivery, replies, redacted thinking, a running tool, checkpoint, error, cleared and unknown steps",
            |c| {
                db::user(c, 0, 4, "first prompt");
                db::user(c, 1, 6, DELIVERY);
                db::planner(c, 2, "first reply", "VISIBLE-THINKING agy");
                db::step(
                    c,
                    3,
                    15,
                    3,
                    2,
                    vec![],
                    field(
                        20,
                        [
                            field(1, "redacted reply"),
                            field(3, "CANARY-HIDDEN-agy-redacted"),
                            number(5, 1),
                        ]
                        .concat(),
                    ),
                );
                db::tool(
                    c,
                    4,
                    2,
                    "run_command",
                    r#"{"CommandLine":"cargo test","Cwd":"/work"}"#,
                    None,
                );
                db::step(c, 5, 23, 3, 2, vec![], field(30, field(5, "omitted")));
                db::step(
                    c,
                    6,
                    17,
                    3,
                    2,
                    vec![],
                    field(24, [field(3, field(1, "issue")), number(5, 1)].concat()),
                );
                db::step(
                    c,
                    7,
                    14,
                    5,
                    4,
                    vec![],
                    field(19, field(3, field(1, "cleared"))),
                );
                db::step(c, 8, 999, 3, 2, vec![], vec![]);
            },
        ),
        Op::Agy("complete the running tool at step 4", |c| {
            db::tool(
                c,
                4,
                3,
                "run_command",
                r#"{"CommandLine":"cargo test","Cwd":"/work"}"#,
                Some(db::shell_result(0, "passed")),
            );
        }),
        Op::Agy("append steps 9-10", |c| {
            db::user(c, 9, 4, "second prompt");
            db::planner(c, 10, "second reply", "");
        }),
        Op::Restart,
        Op::Agy("revise the last step's reply in place", |c| {
            db::planner(c, 10, "second reply, revised", "")
        }),
        Op::Agy("append step 11", |c| db::user(c, 11, 4, "third prompt")),
        Op::Agy("delete step 9", |c| {
            c.execute("DELETE FROM steps WHERE idx = 9", []).unwrap();
        }),
    ]
}

fn apply(f: &Fixture, op: &Op) {
    match op {
        Op::Rows(rows) => f.append(rows),
        Op::Raw(raw) => {
            let mut file = OpenOptions::new().append(true).open(&f.path).unwrap();
            file.write_all(raw.as_bytes()).unwrap();
        }
        Op::RewriteGrow(from, to, rows) => {
            apply(f, &Op::Rewrite(from, to));
            f.append(rows);
        }
        Op::Rewrite(from, to) => {
            assert_eq!(from.len(), to.len());
            let mut bytes = std::fs::read(&f.path).unwrap();
            let at = bytes
                .windows(from.len())
                .position(|w| w == from.as_bytes())
                .unwrap();
            bytes[at..at + to.len()].copy_from_slice(to.as_bytes());
            let mut file = OpenOptions::new().write(true).open(&f.path).unwrap();
            file.write_all(&bytes).unwrap();
        }
        Op::TruncateRegrow(rows) => {
            let len = std::fs::metadata(&f.path).unwrap().len();
            let bytes = std::fs::read(&f.path).unwrap();
            let half = bytes[..len as usize / 2]
                .iter()
                .rposition(|b| *b == b'\n')
                .map_or(0, |at| at + 1);
            OpenOptions::new()
                .write(true)
                .open(&f.path)
                .unwrap()
                .set_len(half as u64)
                .unwrap();
            f.append(rows);
            assert!(std::fs::metadata(&f.path).unwrap().len() > len);
        }
        Op::Replace => {
            let next = f.path.with_extension("next");
            std::fs::copy(&f.path, &next).unwrap();
            std::fs::rename(&next, &f.path).unwrap();
        }
        Op::Restart => {}
        Op::Agy(_, write) => write(f.db.as_ref().unwrap()),
    }
}

enum Live {
    Jsonl(Box<Transcript>),
    Agy(Box<agy::Watch>),
}

impl Live {
    fn open(f: &Fixture, combined: bool) -> Self {
        let runtime = f.session.runtime;
        let mut live = if runtime == Runtime::Agy {
            Live::Agy(Box::new(agy::Watch::open(f.path.clone(), 0).unwrap()))
        } else {
            Live::Jsonl(Box::new(Transcript::open(f.path.clone(), runtime).unwrap()))
        };
        // A source the content reader declines stays native, as in the daemon.
        if combined && let Live::Jsonl(t) = &mut live {
            t.enable_content(f.home.path(), &f.session, true);
        }
        live
    }

    // As the daemon's Watch does: a failed identity or anchor check is a
    // reset, and the person's app then pages again.
    fn poll(&mut self, f: &Fixture) -> Result<Vec<TimelineItem>, &'static str> {
        let mut all = Vec::new();
        loop {
            let batch = match self {
                Live::Jsonl(t) => {
                    let Some(end) = t.refreshed_len(&f.path, f.session.runtime).ok().flatten()
                    else {
                        return Err("reset");
                    };
                    t.updates(end, 0).map_err(|_| "error")?
                }
                Live::Agy(w) => match w.updates(&f.path) {
                    Ok(items) => items,
                    Err(agy::Error::Busy) => Vec::new(),
                    Err(agy::Error::Reset) => return Err("reset"),
                    Err(_) => return Err("error"),
                },
            };
            if batch.is_empty() {
                return Ok(all);
            }
            all.extend(batch);
        }
    }
}

fn state(f: &Fixture, combined: bool) -> Vec<TimelineItem> {
    if f.session.runtime == Runtime::Agy || !combined {
        return f
            .read_page(TimelineDirection::Tail, None, MAX_ITEMS, combined)
            .items;
    }
    let mut transcript = Transcript::open(f.path.clone(), f.session.runtime).unwrap();
    transcript.enable_content(f.home.path(), &f.session, true);
    transcript
        .page_for(TimelineDirection::Tail, None, MAX_ITEMS, Some("alex"))
        .unwrap()
        .items
}

fn documents(index: &Index, table: &str) -> Value {
    let sql = match table {
        "documents" => "SELECT seq, kind, ts, body FROM documents ORDER BY seq",
        _ => "SELECT key, at, kind, input, output FROM stat_points ORDER BY key",
    };
    let mut query = index.0.prepare(sql).unwrap();
    let rows: Vec<Value> = query
        .query_map([], |r| {
            Ok(if table == "documents" {
                json!([
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                    r.get::<_, String>(3)?
                ])
            } else {
                json!([
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?
                ])
            })
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    json!(rows)
}

fn compare(native: &[TimelineItem], other: &[TimelineItem]) -> Value {
    let seqs = |items: &[TimelineItem]| items.iter().map(|i| i.seq).collect::<Vec<_>>();
    if native == other {
        return json!({"matches_native": true});
    }
    // Agentamer 0.3.2 supplies only reasoning placeholders. Compare
    // everything else, sequence numbers included, with reasoning text blank.
    let blank = |items: &[TimelineItem]| -> Vec<TimelineItem> {
        items
            .iter()
            .cloned()
            .map(|mut i| {
                if let TimelineKind::Reasoning { text } = &mut i.kind {
                    text.clear();
                }
                i
            })
            .collect()
    };
    let theirs: BTreeMap<_, _> = other.iter().map(|i| (i.seq, i)).collect();
    let ours: BTreeMap<_, _> = native.iter().map(|i| (i.seq, i)).collect();
    json!({
        "matches_native": false,
        "matches_except_reasoning": blank(native) == blank(other),
        "missing": seqs(native).into_iter().filter(|s| !theirs.contains_key(s)).collect::<Vec<_>>(),
        "extra": seqs(other).into_iter().filter(|s| !ours.contains_key(s)).collect::<Vec<_>>(),
        "changed": native.iter().filter(|i| theirs.get(&i.seq).is_some_and(|o| *o != *i)).map(|i| i.seq).collect::<Vec<_>>(),
        "items": other,
    })
}

fn scenario(dir: &Path, runtime: Runtime, name: &str, ops: impl FnOnce(&Fixture) -> Vec<Op>) {
    let f = Fixture::new(runtime);
    let ops = ops(&f);
    // Readers open before the first record, as a Watch on a new session does.
    OpenOptions::new()
        .append(true)
        .create(true)
        .open(&f.path)
        .unwrap();
    let out = dir.join(format!("{}-{name}", format!("{runtime:?}").to_lowercase()));
    std::fs::create_dir_all(&out).unwrap();
    let extension = if runtime == Runtime::Agy {
        "db"
    } else {
        "jsonl"
    };
    let mut native = Live::open(&f, false);
    let mut combined = Live::open(&f, true);
    let mut shadow = Shadow::open(&f).unwrap().following();
    let mut index = Index::open(f.home.path()).unwrap();
    let mut steps = Vec::new();
    for (n, op) in ops.iter().enumerate() {
        apply(&f, op);
        if matches!(op, Op::Restart) {
            native = Live::open(&f, false);
            combined = Live::open(&f, true);
            index = Index::open(f.home.path()).unwrap();
        }
        if let Some(db) = &f.db {
            db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
                .unwrap();
        }
        let source = format!("step-{n:02}.{extension}");
        std::fs::copy(&f.path, out.join(&source)).unwrap();
        let watch = |live: &mut Live, combined: bool| match live.poll(&f) {
            Ok(items) => json!({"updates": items}),
            Err(why) => {
                *live = Live::open(&f, combined);
                json!({"watch": why})
            }
        };
        let native_watch = watch(&mut native, false);
        let combined_watch = watch(&mut combined, true);
        let content = match shadow.refresh(&f, Default::default()) {
            Ok(_) => json!("ok"),
            Err(error) => {
                shadow = Shadow::open(&f).unwrap().following();
                let again = shadow.refresh(&f, Default::default());
                json!(format!("{error:?}, rebuilt: {}", again.is_ok()))
            }
        };
        let authority = state(&f, false);
        let agentamer: Vec<_> = shadow.items.values().cloned().collect();
        while index.refresh_one(&f.session).unwrap().1 {}
        let docs = documents(&index, "documents");
        let agentamer_docs: Vec<Value> = agentamer
            .iter()
            .filter_map(|item| {
                let (kind, body) = search::text(&item.kind)?;
                Some(json!([
                    item.seq,
                    kind,
                    item.ts.map(|t| t.timestamp_millis()),
                    body
                ]))
            })
            .collect();
        steps.push(json!({
            "op": op.name(),
            "source": source,
            "native": {"watch": native_watch, "state": authority},
            "combined": {"watch": combined_watch, "state": compare(&authority, &state(&f, true))},
            "agentamer_0_3_2": {"poll": content, "state": compare(&authority, &agentamer)},
            "search": {
                "native_documents": docs,
                "native_usage_points": documents(&index, "stat_points"),
                "agentamer_documents_match": json!(agentamer_docs) == docs,
            },
        }));
    }
    let text = serde_json::to_string_pretty(&json!({
        "harness": format!("{runtime:?}"),
        "scenario": name,
        "session_id": ID,
        "fixture_timestamp": "2025-06-07T08:09:10.123Z",
        "steps": steps,
    }))
    .unwrap();
    // Hidden reasoning must never reach any reader's output, and visible
    // reasoning never reaches the search index.
    assert!(
        !text.contains("CANARY-HIDDEN"),
        "{name}: hidden reasoning leaked"
    );
    for step in text.split("\"native_documents\"").skip(1) {
        let docs = step.split("\"native_usage_points\"").next().unwrap();
        assert!(
            !docs.contains("VISIBLE-"),
            "{name}: reasoning reached search"
        );
    }
    std::fs::write(out.join("expected.json"), text).unwrap();
}

#[test]
#[ignore = "writes shareable parity fixtures"]
fn export() {
    let dir = PathBuf::from(std::env::var("SENATE_PARITY_DIR").expect("SENATE_PARITY_DIR"));
    scenario(&dir, Runtime::Codex, "lifecycle", |_| codex_lifecycle());
    scenario(&dir, Runtime::Codex, "scope", codex_scope);
    scenario(&dir, Runtime::Codex, "headerless", codex_headerless);
    scenario(&dir, Runtime::Claude, "lifecycle", |_| claude_lifecycle());
    scenario(&dir, Runtime::Agy, "lifecycle", |_| agy_lifecycle());
}

/// Agentamer H6 (agentamer#672): replay both lifecycles; after every step
/// Watch, reopened on a reset, and Search equal a clean read of the same
/// bytes, and a withdrawn grant shows nothing until it is restored.
#[test]
fn h6_watch_and_search_match_a_clean_read_after_every_step() {
    use std::collections::HashMap;
    for (runtime, ops) in [
        (Runtime::Codex, codex_lifecycle()),
        (Runtime::Claude, claude_lifecycle()),
    ] {
        let f = Fixture::new(runtime);
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&f.path)
            .unwrap();
        let mut live = Live::open(&f, true);
        let mut index = Index::open(f.home.path()).unwrap();
        let mut visible = BTreeMap::new();
        for (n, op) in ops.iter().enumerate() {
            apply(&f, op);
            if matches!(op, Op::Restart) {
                live = Live::open(&f, true);
                visible.clear();
                index = Index::open(f.home.path()).unwrap();
            }
            let fresh = state(&f, true);
            let updates = live.poll(&f).unwrap_or_else(|why| {
                // A typed reset: drop what was shown and read again.
                let _ = why;
                visible.clear();
                live = Live::open(&f, true);
                live.poll(&f).unwrap()
            });
            for item in updates {
                visible.insert(item.seq, item);
            }
            assert_eq!(
                visible.values().collect::<Vec<_>>(),
                fresh.iter().collect::<Vec<_>>(),
                "{runtime:?} {n}"
            );
            while index.refresh_one(&f.session).unwrap().1 {}
            // Compare against an independent clean index for the same bytes:
            // the first refresh after a rewrite already matches, never empty.
            let other = Fixture::new(runtime);
            std::fs::copy(&f.path, &other.path).unwrap();
            let mut clean = Index::open(other.home.path()).unwrap();
            while clean.refresh_one(&other.session).unwrap().1 {}
            let expected = documents(&clean, "documents");
            assert_eq!(documents(&index, "documents"), expected, "{runtime:?} {n}");
            assert_eq!(
                documents(&index, "stat_points"),
                documents(&clean, "stat_points")
            );
            if n == 10 {
                assert_eq!(
                    expected
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter(|d| d[0] == 5 && d[3] == "first reply")
                        .count(),
                    1
                );
                let allowed = HashMap::from([(f.session.session_id.as_str(), true)]);
                let denied = HashMap::new();
                let hits = |scope| {
                    index
                        .search("first reply", None, None, 10, scope)
                        .unwrap()
                        .hits
                        .len()
                };
                assert_eq!(hits(&allowed), 1);
                // Simulate host ACL withdrawal. The SDK itself has no ACL.
                // Never page or deliver a queued delta under the old grant.
                let page = |scope: &HashMap<&str, bool>| {
                    scope
                        .contains_key(f.session.session_id.as_str())
                        .then(|| state(&f, true))
                };
                assert_eq!(hits(&denied), 0);
                assert!(page(&denied).is_none());
                visible.clear();
                live = Live::open(&f, true);
                for item in live.poll(&f).unwrap() {
                    visible.insert(item.seq, item);
                }
                assert_eq!(
                    visible.values().cloned().collect::<Vec<_>>(),
                    page(&allowed).unwrap()
                );
                assert_eq!(
                    visible.values().collect::<Vec<_>>(),
                    fresh.iter().collect::<Vec<_>>()
                );
                assert_eq!(hits(&allowed), 1);
            }
        }
    }
}
