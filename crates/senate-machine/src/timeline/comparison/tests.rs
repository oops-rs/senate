use super::*;
use crate::timeline::content::SELECTED;
use agentamer::transcript::{Error, Limits};
use content::Shadow;
use std::fs;

const ONE: Limits = Limits {
    records: 1,
    record_bytes: 1 << 20,
    bytes: 2 << 20,
};

fn compare_page(
    f: &Fixture,
    shadow: &Shadow,
    dir: TimelineDirection,
    cursor: Option<u64>,
    limit: usize,
) {
    let old = f.page(dir, cursor, limit);
    let staged = f.read_page(dir, cursor, limit, true);
    assert!(
        old.items == staged.items
            && old.turns == staged.turns
            && old.has_older == staged.has_older
            && old.has_newer == staged.has_newer,
        "staged page mismatch at {dir:?} {cursor:?}"
    );
    let new = shadow.page(dir, cursor, limit);
    assert_eq!(old.has_older, new.has_older);
    assert_eq!(old.has_newer, new.has_newer);
    assert_eq!(old.items.len(), new.items.len(), "{dir:?} {cursor:?}");
    for (a, b) in old.items.iter().zip(&new.items) {
        assert!(a == b, "Timeline mismatch at seq {}", a.seq);
    }
    assert!(old.turns == new.turns, "turn previews differ");
}

#[test]
fn paged_replay_matches_legacy() {
    for runtime in [Runtime::Codex, Runtime::Claude, Runtime::Agy] {
        let f = Fixture::new(runtime);
        f.prompt(0, "first");
        f.prompt(2, "second");
        let mut view = Shadow::reverse(&f, ONE).unwrap();
        compare_page(&f, &view, TimelineDirection::Tail, None, 60);
        f.prompt(3, "third");
        view.refresh(&f, ONE).unwrap();
        compare_page(&f, &view, TimelineDirection::Tail, None, 60);
    }
}

use crate::ipc::{
    SessionSearchHit,
    TimelineDirection::{After, Before, Tail},
};

fn indexed(f: &Fixture) -> Index {
    let mut index = Index::open(f.home.path()).unwrap();
    while index.refresh_one(&f.session).unwrap().1 {}
    index
}

fn hits(index: &Index, id: &str, needle: &str) -> Vec<SessionSearchHit> {
    let mut all = vec![];
    let mut cursor = None;
    loop {
        let reply = index
            .search(
                needle,
                None,
                cursor.as_deref(),
                1,
                &HashMap::from([(id, true)]),
            )
            .unwrap();
        all.extend(reply.hits);
        cursor = reply.next_cursor;
        if cursor.is_none() {
            return all;
        }
    }
}

fn compare_search(f: &Fixture, shadow: &Shadow) {
    let id = &f.session.session_id;
    let old = indexed(f);
    // Use a separate, disposable FTS database. No production source,
    // checkpoint, history writer or counter is updated by the candidate.
    let temp = tempfile::tempdir().unwrap();
    let new = Index::open(temp.path()).unwrap();
    for item in shadow.items.values() {
        if let Some((kind, body)) = search::text(&item.kind) {
            new.0
                .execute(
                    "INSERT INTO documents(session_id,seq,kind,ts,body) VALUES (?1,?2,?3,?4,?5)",
                    rusqlite::params![
                        id,
                        i64::try_from(item.seq).unwrap(),
                        kind,
                        item.ts.map(|t| t.timestamp_millis()),
                        body
                    ],
                )
                .unwrap();
        }
    }
    let documents = |idx: &Index| {
        idx.0
            .prepare("SELECT seq,kind,ts,body FROM documents ORDER BY seq")
            .unwrap()
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, u8>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    };
    assert!(
        documents(&old) == documents(&new),
        "search documents differ"
    );
    for needle in ["needle", "输出", "fixture.rs", "omitted"] {
        let expected = hits(&old, id, needle);
        assert!(expected == hits(&new, id, needle), "search results differ");
        match needle {
            "needle" => assert!(expected.len() >= 2),
            "omitted" => assert!(expected.is_empty()),
            _ => assert_eq!(expected.len(), 1),
        }
    }
    assert!(
        new.search("needle", None, None, 5, &HashMap::new())
            .unwrap()
            .hits
            .is_empty()
    );
}

fn verify(f: &Fixture) -> Shadow {
    let mut view = Shadow::open(f).unwrap();
    assert!(!view.refresh(f, ONE).unwrap());
    let back = Shadow::reverse(f, ONE).unwrap();
    assert!(back.items == view.items, "reverse and forward folds differ");
    compare_page(f, &view, Tail, None, MAX_ITEMS);
    compare_page(f, &view, Tail, None, 2);
    for &seq in view.items.keys() {
        compare_page(f, &view, Before, Some(seq), 2);
        compare_page(f, &view, After, Some(seq), 2);
    }
    compare_search(f, &view);
    view
}

#[test]
fn codex_filters_mirrors_and_foreign_threads_and_folds_native_tools() {
    let f = Fixture::new(Runtime::Codex);
    f.prompt(0, "needle prompt");
    f.append(&[
        json!({"type":"event_msg","payload":{"type":"user_message","message":"needle prompt"}}),
        json!({"type":"response_item","payload":{"type":"function_call","name":"exec_command","call_id":"a","arguments":r#"{"cmd":"false"}"#}}),
        json!({"type":"response_item","payload":{"thread_id":"child","type":"function_call_output","call_id":"a","output":"omitted"}}),
        json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"a","output":"Chunk ID: xyz\nProcess exited with code 9\nOutput:\n输出"}}),
        json!({"type":"event_msg","payload":{"type":"item_started","item":{"type":"CommandExecution","id":"a","command":["echo","needle"],"cwd":"/work"}}}),
        json!({"type":"event_msg","payload":{"type":"item_completed","item":{"type":"CommandExecution","id":"a","command":["echo","needle"],"cwd":"/work","exit_code":0,"aggregated_output":"ok"}}}),
        json!({"type":"event_msg","payload":{"type":"item_completed","item":{"type":"FileChange","id":"diff","status":"completed","changes":{"fixture.rs":{"type":"update","unified_diff":"-a\n+b"},"file2":{"type":"add","content":"new"}}}}}),
        json!({"type":"response_item","payload":{"type":"custom_tool_call","name":"apply_patch","call_id":"b","input":"*** Begin Patch\n*** Add File: more.rs\n+line\n*** End Patch"}}),
        json!({"type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"b","output":"ok"}}),
        json!({"type":"event_msg","payload":{"type":"task_complete","error":{"message":"stopped","codex_error_info":{"unavailable":{}}}}}),
        json!({"type":"compacted","payload":{"message":"omitted","replacement_history":[{"text":"omitted"}]}}),
        json!({"type":"event_msg","payload":{"type":"context_compacted"}}),
        json!({"type":"event_msg","payload":{"type":"turn_aborted"}}),
        json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"needle reply"}]}}),
        json!({"type":"event_msg","payload":{"type":"agent_message","message":"needle reply"}}),
    ]);
    let view = verify(&f);
    assert!(matches!(
        &view.items[&2].kind,
        TimelineKind::ToolCall {
            status: TimelineToolStatus::Failed,
            detail: TimelineToolDetail::Shell {
                exit_code: Some(9),
                ..
            },
            ..
        }
    ));
    assert_eq!(view.items.len(), 11);
}

#[test]
fn claude_selects_main_chain_filters_envelopes_and_preserves_block_order() {
    let f = Fixture::new(Runtime::Claude);
    let delivery = "[senate · demo · seq 42 · from [senator::alex] · note]\n│ omitted\n";
    f.append(&[
        json!({"type":"user","uuid":"a","message":{"content":"needle prompt"}}),
        json!({"type":"attachment","attachment":{"type":"queued_command","prompt":"omitted"}}),
        json!({"type":"attachment","attachment":{"type":"hook_additional_context","content":[delivery]}}),
        json!({"type":"assistant","parentUuid":"a","uuid":"b","cwd":"/work","message":{"content":[
            {"type":"text","text":"needle reply"},
            {"type":"tool_use","name":"Bash","id":"call","input":{"command":"printf test"}},
            {"type":"tool_use","name":"Edit","id":"edit","input":{"file_path":"fixture.rs","old_string":"old","new_string":"new"}}
        ]}}),
        json!({"type":"user","isSidechain":true,"sessionId":"other","message":{"content":[{"type":"tool_result","tool_use_id":"call","content":"omitted"}]}}),
        json!({"type":"user","uuid":"c","parentUuid":"b","toolUseResult":{"stdout":"输出","stderr":"issue","exit_code":3},"message":{"content":[{"type":"tool_result","tool_use_id":"call","content":"omitted"}]}}),
        json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"edit","content":"ok"}]}}),
        json!({"type":"system","subtype":"api_error","content":"server error"}),
        json!({"type":"system","subtype":"compact_boundary"}),
        json!({"type":"system","subtype":"microcompact_boundary"}),
        json!({"type":"user","isMeta":true,"message":{"content":"omitted"}}),
    ]);
    let view = verify(&f);
    assert!(matches!(
        &view.items[&2].kind,
        TimelineKind::SenateMessage { seq: Some(42), .. }
    ));
}

const SHELL: &str = r#"{"CommandLine":"echo needle","Cwd":"/tmp/fixtures"}"#;

#[test]
fn agy_sparse_slots_tool_pairs_checkpoints_and_visible_errors() {
    use db::{field, number};
    let f = Fixture::new(Runtime::Agy);
    let conn = f.db.as_ref().unwrap();
    f.prompt(0, "needle prompt");
    db::user(conn, 1, 6, "omitted");
    db::step(conn, 2, 14, 3, 4, vec![], field(19, field(1, "omitted")));
    db::tool(
        conn,
        8,
        3,
        "run_command",
        SHELL,
        Some(db::shell_result(7, "输出")),
    );
    db::tool(
        conn,
        9,
        3,
        "edit_file",
        r#"{"Path":"fixture.rs","Target":"old","Replacement":"new"}"#,
        Some(field(1, "ok")),
    );
    db::step(conn, 10, 23, 3, 2, vec![], field(30, field(5, "omitted")));
    db::step(
        conn,
        11,
        17,
        3,
        2,
        vec![],
        field(24, [field(3, field(1, "issue")), number(5, 1)].concat()),
    );
    db::step(
        conn,
        12,
        17,
        3,
        2,
        vec![],
        field(24, field(3, field(1, "omitted"))),
    );
    db::planner(conn, 16, "needle reply", "");
    let view = verify(&f);
    assert_eq!(view.items.len(), 6);
    assert!(view.items.contains_key(&(17 * agy::SLOTS + 1)));
}

#[test]
fn jsonl_partial_result_completes_once_across_live_and_search_cursors() {
    for runtime in [Runtime::Codex, Runtime::Claude] {
        let f = Fixture::new(runtime);
        let (call, result) = match runtime {
            Runtime::Codex => (
                json!({"type":"response_item","payload":{"type":"function_call","name":"exec_command","call_id":"x","arguments":{"cmd":"echo"}}}),
                json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"x","output":"输出"}}),
            ),
            _ => (
                json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"x","name":"Bash","input":{"command":"echo"}}]}}),
                json!({"sessionId":ID,"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"x","content":"输出"}]}}),
            ),
        };
        f.append(&[call]);
        f.prompt(1, "later");
        let mut view = Shadow::reverse(&f, ONE).unwrap();
        let mut watch = Transcript::open(f.path.clone(), runtime).unwrap();
        watch.enable_content(f.home.path(), &f.session, true);
        let mut index = indexed(&f);
        let id = &f.session.session_id;
        let mut out = OpenOptions::new().append(true).open(&f.path).unwrap();
        let bytes = serde_json::to_vec(&result).unwrap();
        let cut = bytes.windows(3).position(|w| w == "输".as_bytes()).unwrap() + 1;
        for chunk in [&bytes[..cut], &bytes[cut..]] {
            out.write_all(chunk).unwrap();
            assert!(view.refresh(&f, ONE).unwrap());
            assert!(
                watch
                    .updates(watch.snapshot_len().unwrap(), 2)
                    .unwrap()
                    .is_empty()
            );
            assert!(matches!(
                view.items[&1].kind,
                TimelineKind::ToolCall {
                    status: TimelineToolStatus::Running,
                    ..
                }
            ));
            index.refresh_one(&f.session).unwrap();
            assert!(hits(&index, id, "输出").is_empty());
        }
        writeln!(out).unwrap();
        assert!(!view.refresh(&f, ONE).unwrap());
        let delta = watch.updates(watch.snapshot_len().unwrap(), 2).unwrap();
        assert!(delta.len() == 1 && delta[0] == view.items[&1]);
        compare_page(&f, &view, Tail, None, 60);
        assert!(matches!(
            view.items[&1].kind,
            TimelineKind::ToolCall {
                status: TimelineToolStatus::Completed,
                ..
            }
        ));
        let checkpoint = || {
            Index::open_read(f.home.path())
                .unwrap()
                .0
                .query_row(
                    "SELECT checkpoint FROM sources WHERE session_id=?1",
                    [id],
                    |r| r.get::<_, Vec<u8>>(0),
                )
                .unwrap()
        };
        let before = checkpoint();
        let second = Shadow::reverse(&f, ONE).unwrap();
        assert!(second.items == view.items);
        assert!(before == checkpoint(), "content read changed search state");
        index.refresh_one(&f.session).unwrap();
        let updated = hits(&index, id, "输出");
        assert_eq!(updated.len(), 1);
        assert_eq!(updated[0].seq, 1);
        assert!(!view.refresh(&f, ONE).unwrap());
        assert!(view.items == second.items);
        assert!(
            watch
                .updates(watch.snapshot_len().unwrap(), 2)
                .unwrap()
                .is_empty()
        );
    }
}

#[test]
fn identity_and_registration_changes_discard_existing_content() {
    for runtime in [Runtime::Claude, Runtime::Codex, Runtime::Agy] {
        let mut f = Fixture::new(runtime);
        f.prompt(0, "before");
        let mut view = Shadow::reverse(&f, ONE).unwrap();
        f.session.incarnation += 1;
        assert_eq!(view.refresh(&f, ONE), Err(Error::Reset));
        assert!(view.items.is_empty());
        let mut view = Shadow::reverse(&f, ONE).unwrap();
        match runtime {
            Runtime::Codex => {
                f.append(&[json!({"type":"session_meta","payload":{"id":"unrelated"}})])
            }
            Runtime::Claude => f.append(&[
                json!({"sessionId":"unrelated","type":"user","message":{"content":"other"}}),
            ]),
            Runtime::Agy => {
                f.db.as_ref()
                    .unwrap()
                    .execute_batch("UPDATE trajectory_meta SET cascade_id='unrelated'")
                    .unwrap()
            }
            _ => unreachable!(),
        }
        assert_eq!(view.refresh(&f, ONE), Err(Error::SessionMismatch));
        assert!(view.items.is_empty());
    }
}

#[test]
fn jsonl_regrowth_and_rotation_invalidate_both_readers() {
    for runtime in [Runtime::Claude, Runtime::Codex] {
        for replace in [false, true] {
            let f = Fixture::new(runtime);
            f.prompt(0, "before");
            let mut view = Shadow::reverse(&f, ONE).unwrap();
            let watch = Transcript::watch_from_end(f.path.clone(), runtime).unwrap();
            let mut index = indexed(&f);
            if replace {
                fs::rename(&f.path, f.path.with_extension("old")).unwrap();
            } else {
                fs::write(&f.path, []).unwrap();
            }
            if runtime == Runtime::Codex {
                f.append(&[json!({"type":"session_meta","payload":{"id":ID}})]);
            }
            f.prompt(0, &"after".repeat(100));
            assert_eq!(view.refresh(&f, ONE), Err(Error::Reset));
            assert!(view.items.is_empty());
            assert!(watch.refreshed_len(&f.path, runtime).unwrap().is_none());
            let rebuilt = Shadow::reverse(&f, ONE).unwrap();
            compare_page(&f, &rebuilt, Tail, None, MAX_ITEMS);
            index.refresh_one(&f.session).unwrap();
            assert!(hits(&index, &f.session.session_id, "before").is_empty());
            assert_eq!(hits(&index, &f.session.session_id, "after").len(), 1);
        }
    }
}

#[test]
fn agy_changes_outside_the_step_window_require_rescan() {
    for (window, distance) in [(2, 0), (2, 1), (2, 2), (3, 2), (3, 3)] {
        let f = Fixture::new(Runtime::Agy);
        let conn = f.db.as_ref().unwrap();
        db::tool(conn, 0, 2, "run_command", SHELL, None);
        for idx in 1..=distance {
            f.prompt(idx, "next");
        }
        let mut watch = agy::Watch::open(f.path.clone(), 0).unwrap();
        assert!(watch.enable_content(f.home.path(), &f.session));
        let mut view = Shadow::open(&f).unwrap();
        view.agy_window = window as usize;
        let initial = watch.updates(&f.path).unwrap();
        let reader = view.reader(&f).unwrap();
        let edge = reader.content().latest(ONE).unwrap().next;
        view.refresh(&f, ONE).unwrap();
        assert!(view.items.values().eq(initial.iter()));
        let mut index = indexed(&f);
        db::tool(
            conn,
            0,
            3,
            "run_command",
            SHELL,
            Some(db::shell_result(0, "settled")),
        );
        let changes = watch.updates(&f.path).unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].seq, agy::SLOTS);
        let result = view.refresh(&f, ONE);
        let check = reader.content().verify_agy_steps(&edge, ONE);
        if distance < window {
            assert_eq!(check, Err(Error::Reset));
            assert_eq!(result, Err(Error::Reset));
            assert!(view.items.is_empty());
        } else {
            assert!(check.is_ok());
            assert_eq!(result, Ok(false));
            assert!(
                view.items[&agy::SLOTS] != changes[0],
                "review agy correction support"
            );
        }
        let rebuilt = Shadow::reverse(&f, ONE).unwrap();
        assert!(rebuilt.items[&agy::SLOTS] == changes[0]);
        compare_page(&f, &rebuilt, Tail, None, MAX_ITEMS);
        assert!(watch.updates(&f.path).unwrap().is_empty());
        index.refresh_one(&f.session).unwrap();
        assert_eq!(hits(&index, &f.session.session_id, "settled").len(), 1);
    }
}

#[test]
fn claude_siblings_need_an_explicit_leaf_before_correlating_shared_call_ids() {
    let f = Fixture::new(Runtime::Claude);
    f.append(&[
        json!({"type":"user","uuid":"root","message":{"content":"prompt"}}),
        json!({"type":"assistant","uuid":"left","parentUuid":"root","message":{"content":[{"type":"tool_use","id":"x","name":"Bash","input":{"command":"left"}}]}}),
        json!({"type":"assistant","uuid":"right","parentUuid":"root","message":{"content":[{"type":"tool_use","id":"x","name":"Bash","input":{"command":"right"}}]}}),
        json!({"type":"user","uuid":"selected","parentUuid":"left","message":{"content":[{"type":"tool_result","tool_use_id":"x","content":"done"}]}}),
        json!({"type":"user","uuid":"unrelated","parentUuid":"right","message":{"content":"different"}}),
    ]);
    let branch = Shadow::branch(&f, "selected").unwrap();
    assert_eq!(branch.len(), 2);
    assert!(
        matches!(&branch[1].kind,TimelineKind::ToolCall{status:TimelineToolStatus::Completed,
        detail:TimelineToolDetail::Shell{command,output:Some(output),..},..} if command=="left" && output=="done")
    );
    let right = Shadow::branch(&f, "unrelated").unwrap();
    assert!(matches!(
        right[1].kind,
        TimelineKind::ToolCall {
            status: TimelineToolStatus::Running,
            ..
        }
    ));
    assert!(matches!(
        Shadow::branch(&f, "absent"),
        Err(Error::Unsupported)
    ));
    // Both physical readers include both siblings. Their non-sidechain
    // selection cannot establish authority to choose a particular leaf.
    let physical = Shadow::reverse(&f, ONE).unwrap();
    compare_page(&f, &physical, Tail, None, MAX_ITEMS);
    assert_eq!(physical.items.len(), 4);
    assert_eq!(hits(&indexed(&f), &f.session.session_id, "done")[0].seq, 3);
    f.append(&[json!({"type":"user","uuid":"root","message":{"content":"duplicate"}})]);
    assert!(matches!(
        Shadow::branch(&f, "selected"),
        Err(Error::Unsupported)
    ));
}

#[test]
fn reasoning_placeholders_keep_search_positions() {
    for runtime in [Runtime::Claude, Runtime::Codex, Runtime::Agy] {
        let f = Fixture::new(runtime);
        match runtime {
            Runtime::Codex=>f.append(&[
                json!({"type":"response_item","payload":{"type":"reasoning","summary":[{"type":"summary_text","text":"hidden"}]}}),
                json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"public"}]}})
            ]),
            // A provider summary from a reviewed model, as Agentamer requires,
            // after a stored summary without a session ID.
            Runtime::Claude=>f.append(&[
                json!({"type":"summary","summary":"earlier","leafUuid":"leaf"}),
                json!({"type":"assistant","sessionId":ID,"message":{"role":"assistant","model":"claude-opus-4-5","content":[{"type":"thinking","thinking":"hidden"},{"type":"text","text":"public"}]}})
            ]),
            Runtime::Agy=>db::planner(f.db.as_ref().unwrap(),0,"public","hidden"),
            _=>unreachable!()
        }
        let mut old = f.page(Tail, None, MAX_ITEMS);
        SELECTED.set(0);
        let staged = f.read_page(Tail, None, MAX_ITEMS, true);
        assert!(
            matches!(&staged.items[0].kind, TimelineKind::Reasoning { text } if text == "hidden")
        );
        if runtime == Runtime::Claude {
            // Only the authorized Timeline shows the summary. The hook's
            // path keeps the slot hidden.
            assert_eq!(old.items.len(), 1);
            old.items.insert(0, staged.items[0].clone());
        } else {
            assert_eq!(
                SELECTED.get(),
                if runtime == Runtime::Codex { 3 } else { 1 }
            );
        }
        assert!(
            old.items == staged.items,
            "{runtime:?} hidden positions changed"
        );
        let view = Shadow::reverse(&f, ONE).unwrap();
        assert_eq!(old.items.len(), 2);
        // JSONL placeholders and agy's reserved slot keep the reply's seq.
        // Agentamer has no agy placeholder, so its slot stays empty.
        assert_eq!(
            view.items.len(),
            if runtime == Runtime::Agy { 1 } else { 2 }
        );
        let reply = view.items.values().last().unwrap();
        assert!(reply.kind == old.items[1].kind);
        let index = indexed(&f);
        let id = &f.session.session_id;
        assert!(hits(&index, id, "hidden").is_empty());
        let hit = hits(&index, id, "public");
        assert_eq!(hit[0].seq, old.items[1].seq);
        assert_eq!(reply.seq, hit[0].seq);
    }
}

#[test]
fn native_source_gaps_are_detectable_before_cutover() {
    // Claude summary origins match the Timeline: a notice for the injected
    // compact summary and nothing for the stored summary record.
    let f = Fixture::new(Runtime::Claude);
    f.append(&[
        json!({"type":"user","uuid":"a","isCompactSummary":true,"message":{"content":"summary"}}),
        json!({"type":"summary","summary":"stored","leafUuid":"a"}),
    ]);
    let view = Shadow::reverse(&f, ONE).unwrap();
    let reader = view.reader(&f).unwrap();
    let page = reader.content().latest(Default::default()).unwrap();
    use agentamer::transcript::ContentOrigin;
    assert_eq!(page.records[0].origin, ContentOrigin::ClaudeCompactSummary);
    assert_eq!(page.records[1].origin, ContentOrigin::ClaudeSummary);
    assert_eq!(page.records[1].leaf_id.as_deref(), Some("a"));
    assert!(matches!(
        view.items.values().collect::<Vec<_>>()[..],
        [TimelineItem {
            kind: TimelineKind::Notice { .. },
            ..
        }]
    ));
    compare_page(&f, &view, Tail, None, MAX_ITEMS);

    // Codex scope is inherited even when the selected file itself describes
    // a child. Agentamer marks its records as a sidechain; the Timeline, and
    // this projection with it, still shows the selected file.
    let f = Fixture::new(Runtime::Codex);
    fs::write(&f.path, []).unwrap();
    f.append(&[json!({"type":"session_meta","payload":{"id":ID,"parent_thread_id":"parent"}})]);
    f.prompt(0, "child");
    assert_eq!(f.page(Tail, None, 1).items.len(), 1);
    SELECTED.set(0);
    assert!(f.page(Tail, None, 1).items == f.read_page(Tail, None, 1, true).items);
    assert!(SELECTED.get() >= 1);
    assert_eq!(hits(&indexed(&f), &f.session.session_id, "child").len(), 1);
    let view = Shadow::reverse(&f, ONE).unwrap();
    assert!(view.items.values().eq(f.page(Tail, None, 1).items.iter()));
    let latest = view.reader(&f).unwrap().content().latest(ONE).unwrap();
    assert!(latest.records.iter().all(|r| r.event.sidechain));

    // The typed agy result can carry a cwd absent from the original input.
    // Content pages expose it as a working-directory block.
    let f = Fixture::new(Runtime::Agy);
    db::tool(
        f.db.as_ref().unwrap(),
        0,
        3,
        "run_command",
        r#"{"CommandLine":"echo"}"#,
        Some(db::shell_result(0, "done")),
    );
    let view = Shadow::reverse(&f, ONE).unwrap();
    assert!(matches!(
        &view.items[&agy::SLOTS].kind,
        TimelineKind::ToolCall {
            detail: TimelineToolDetail::Shell { cwd: Some(cwd), .. },
            ..
        } if cwd == "/tmp/fixtures"
    ));
    compare_page(&f, &view, Tail, None, MAX_ITEMS);
    assert_eq!(
        hits(&indexed(&f), &f.session.session_id, "/tmp/fixtures").len(),
        1
    );
}

#[test]
fn metadata_cursor_and_uncommitted_content_replay_are_independent() {
    use agentamer::transcript::{ContentCursor, Cursor};
    for runtime in [Runtime::Codex, Runtime::Claude, Runtime::Agy] {
        let f = Fixture::new(runtime);
        for i in 0..3 {
            f.prompt(i, "private-marker");
        }
        let mut view = Shadow::open(&f).unwrap();
        let reader = view.reader(&f).unwrap();
        let metadata = reader.poll(&Cursor::default(), ONE).unwrap();
        let next = reader.poll(&metadata.next, ONE).unwrap();
        let first = reader
            .content()
            .poll(&ContentCursor::default(), ONE)
            .unwrap();
        let replay = reader.content().poll(&first.next, ONE).unwrap();
        let serialized = serde_json::to_vec(&first.next).unwrap();
        assert!(!String::from_utf8_lossy(&serialized).contains("private-marker"));
        let edge = serde_json::from_slice(&serialized).unwrap();
        let repeated = reader.content().poll(&edge, ONE).unwrap();
        assert!(repeated.records == replay.records && !replay.records.is_empty());
        assert!(!format!("{:?}", repeated.records).contains("private-marker"));
        assert!(!view.refresh(&f, ONE).unwrap());
        assert_eq!(view.items.len(), 3);
        let after = reader.poll(&metadata.next, ONE).unwrap();
        assert!(after.events == next.events);
        assert!(
            serde_json::to_vec(&after.next).unwrap() == serde_json::to_vec(&next.next).unwrap()
        );
    }
}

#[test]
fn staged_watch_and_index_keep_native_positions_across_content_pages_and_reset() {
    {
        let runtime = Runtime::Codex;
        let f = Fixture::new(runtime);
        for i in 0..305 {
            f.prompt(i, "needle");
        }
        let mut control = Transcript::open(f.path.clone(), runtime).unwrap();
        let mut staged = Transcript::open(f.path.clone(), runtime).unwrap();
        assert!(staged.enable_content(f.home.path(), &f.session, true));
        let end = control.snapshot_len().unwrap();
        for size in [MAX_ITEMS, 5, 0] {
            let expected = control.updates(end, 0).unwrap();
            assert_eq!(expected.len(), size);
            assert!(expected == staged.updates(end, 0).unwrap());
        }
        let mut index = indexed(&f);
        // A noncanonical string is projected as assistant text by Agentamer,
        // but occupies no Timeline position. Fallback must not renumber
        // the subsequent valid update or lose it on checkpoint resume.
        f.append(&[json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":"omitted"}})]);
        f.prompt(305, "last");
        let end = staged.refreshed_len(&f.path, runtime).unwrap().unwrap();
        let delta = staged.updates(end, 305).unwrap();
        assert!(delta == control.updates(end, 305).unwrap());
        assert_eq!(delta.len(), 1);
        assert_eq!(delta[0].seq, 306);
        SELECTED.set(0);
        index.refresh_one(&f.session).unwrap();
        assert_eq!(
            SELECTED.get(),
            1,
            "only the valid appended row should be selected"
        );
        let id = &f.session.session_id;
        assert_eq!(hits(&index, id, "last")[0].seq, 306);
        assert!(hits(&index, id, "omitted").is_empty());
        assert_eq!(index.refresh_one(&f.session).unwrap(), (false, false));
        // The native search checkpoint keeps its original shape and positions.
        let checkpoint: Vec<u8> = index
            .0
            .query_row(
                "SELECT checkpoint FROM sources WHERE session_id=?1",
                [id],
                |row| row.get(0),
            )
            .unwrap();
        let mut resumed = Transcript::open(f.path.clone(), runtime).unwrap();
        assert!(
            resumed
                .resume_search(serde_json::from_slice(&checkpoint).unwrap())
                .unwrap()
        );
        assert!(resumed.enable_content(f.home.path(), &f.session, true));
        f.prompt(306, "resumed");
        let resumed_end = resumed.snapshot_len().unwrap();
        assert!(
            resumed.updates(resumed_end, 306).unwrap() == staged.updates(resumed_end, 306).unwrap()
        );
        fs::write(&f.path, []).unwrap();
        assert!(staged.refreshed_len(&f.path, runtime).unwrap().is_none());
        assert!(control.refreshed_len(&f.path, runtime).unwrap().is_none());
    }
}

#[test]
fn settled_agy_revision_beyond_a_page_resets_watch_and_rebuilds_search() {
    let f = Fixture::new(Runtime::Agy);
    f.prompt(0, "obsolete");
    for i in 1..=70 {
        f.prompt(i, "later");
    }
    let mut watch = agy::Watch::open(f.path.clone(), 0).unwrap();
    assert!(watch.enable_content(f.home.path(), &f.session));
    SELECTED.set(0);
    while !watch.updates(&f.path).unwrap().is_empty() {}
    let live = SELECTED.replace(0);
    let index = indexed(&f);
    assert_eq!((live, SELECTED.get()), (71, 71));
    let id = &f.session.session_id;
    assert_eq!(hits(&index, id, "obsolete").len(), 1);
    // No process-local edge survives. The private checkpoint must catch
    // an offline edit outside the recent window on the very next refresh.
    drop(index);
    f.prompt(0, "revised");
    f.prompt(71, "appended");
    let mut index = Index::open(f.home.path()).unwrap();
    while index.refresh_one(&f.session).unwrap().1 {}
    assert!(hits(&index, id, "obsolete").is_empty());
    assert_eq!(hits(&index, id, "revised")[0].seq, agy::SLOTS);
    assert_eq!(hits(&index, id, "appended").len(), 1);
    assert_eq!(index.refresh_one(&f.session).unwrap(), (false, false));
    assert!(matches!(watch.updates(&f.path), Err(agy::Error::Reset)));
    // A legacy checkpoint has no follow. Join at high without replaying
    // historical effects, then persist the new opaque continuation.
    let mut old = agy::Watch::open(f.path.clone(), 0).unwrap();
    while old.index_batch(&f.path).unwrap().1 {}
    index
        .0
        .execute(
            "UPDATE sources SET checkpoint=?1 WHERE session_id=?2",
            rusqlite::params![serde_json::to_vec(&old).unwrap(), id],
        )
        .unwrap();
    assert_eq!(index.refresh_one(&f.session).unwrap(), (false, false));
    let checkpoint: Vec<u8> = index
        .0
        .query_row(
            "SELECT checkpoint FROM sources WHERE session_id=?1",
            [id],
            |r| r.get(0),
        )
        .unwrap();
    let checkpoint: Value = serde_json::from_slice(&checkpoint).unwrap();
    let follow: agentamer::transcript::AgyFollow =
        serde_json::from_value(checkpoint["follow"].clone()).unwrap();
    assert_eq!(follow.step(), Some(71));
    assert!(!checkpoint["follow"].to_string().contains("revised"));
    assert_eq!(index.refresh_one(&f.session).unwrap(), (false, false));
    let count: i64 = index
        .0
        .query_row(
            "SELECT count(*) FROM stat_points WHERE session=?1 AND kind='prompt'",
            [id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 72);
}

#[test]
fn agy_checks_revisions_before_draining_a_split_frame() {
    let f = Fixture::new(Runtime::Agy);
    // A single native batch also spans two 16 MiB content polls.
    let large = "z".repeat(820_000);
    for i in 0..192 {
        f.prompt(
            i,
            if (128..149).contains(&i) {
                &large
            } else {
                "small"
            },
        );
    }
    // The queued edit is outside the tracked steps.
    let mut watch = agy::Watch::open(f.path.clone(), 128 * agy::SLOTS).unwrap();
    assert!(watch.enable_content(f.home.path(), &f.session));
    let first = watch.updates(&f.path).unwrap();
    assert!((1..19).contains(&first.len()));
    f.prompt(146, "corrected");
    assert!(matches!(watch.updates(&f.path), Err(agy::Error::Reset)));
}

#[test]
fn agy_watch_falls_back_on_content_failure_without_replaying_or_stalling() {
    for error in [Error::Io, Error::Unsupported, Error::Reset] {
        let f = Fixture::new(Runtime::Agy);
        f.prompt(0, "anchor");
        f.prompt(1, "next");
        let mut watch = agy::Watch::open(f.path.clone(), agy::SLOTS).unwrap();
        assert!(watch.enable_content(f.home.path(), &f.session));
        agy::POLL_ERROR.set(Some(Error::Busy));
        assert!(watch.updates(&f.path).unwrap().is_empty());
        assert!(watch.content.is_some());
        agy::POLL_ERROR.set(Some(error));
        let mut native = agy::Watch::open(f.path.clone(), agy::SLOTS).unwrap();
        let first = native.updates(&f.path).unwrap();
        assert_eq!(first.len(), 2);
        assert_eq!(watch.updates(&f.path).unwrap(), first);
        assert!(watch.content.is_none());
        f.prompt(2, "more");
        assert_eq!(
            watch.updates(&f.path).unwrap(),
            native.updates(&f.path).unwrap()
        );
        assert!(watch.updates(&f.path).unwrap().is_empty());
        agy::POLL_ERROR.set(None);
    }
}

#[test]
fn agy_fallback_while_draining_a_frame_keeps_new_rows_due() {
    let f = Fixture::new(Runtime::Agy);
    let large = "z".repeat(62_000);
    for i in 0..21 {
        f.prompt(i, &large);
    }
    let mut watch = agy::Watch::open(f.path.clone(), 0).unwrap();
    assert!(watch.enable_content(f.home.path(), &f.session));
    let (mut items, mut more) = watch.index_batch(&f.path).unwrap();
    assert!(more);
    f.prompt(21, "appended");
    agy::POLL_ERROR.set(Some(Error::Io));
    while more {
        let (frame, continuing) = watch.index_batch(&f.path).unwrap();
        items.extend(frame);
        more = continuing;
    }
    agy::POLL_ERROR.set(None);
    assert!(
        items
            .iter()
            .map(|item| item.seq)
            .eq((1..=22).map(|i| i * agy::SLOTS))
    );
}

#[test]
fn agy_search_falls_back_on_persistent_content_errors_and_reset_during_rebuild() {
    for error in [Error::Unsupported, Error::Io, Error::Reset] {
        let f = Fixture::new(Runtime::Agy);
        f.prompt(0, "original");
        let mut index = indexed(&f);
        agy::POLL_ERROR.set(Some(error));
        // Reset on a saved follow must still invalidate the old index.
        // Reset again on the fresh scan must keep the native rebuild.
        if error == Error::Reset {
            f.prompt(0, "corrected");
        }
        for i in 1..=65 {
            f.prompt(i, "appended");
        }
        while index.refresh_one(&f.session).unwrap().1 {}
        let id = &f.session.session_id;
        assert_eq!(hits(&index, id, "appended").len(), 65);
        assert_eq!(
            hits(&index, id, "original").len(),
            usize::from(error != Error::Reset)
        );
        assert_eq!(
            hits(&index, id, "corrected").len(),
            usize::from(error == Error::Reset)
        );
        assert_eq!(index.refresh_one(&f.session).unwrap(), (false, false));
        agy::POLL_ERROR.set(None);
        f.prompt(66, "recovered");
        SELECTED.set(0);
        assert_eq!(index.refresh_one(&f.session).unwrap(), (true, false));
        assert!(SELECTED.get() > 0);
        assert_eq!(hits(&index, id, "recovered").len(), 1);
    }
}

#[test]
fn agy_follow_reuses_the_reader_and_replaces_revised_slots_once() {
    use crate::timeline::content::OPENS;
    let f = Fixture::new(Runtime::Agy);
    let db = f.db.as_ref().unwrap();
    for i in 0..500 {
        if i == 400 {
            db::tool(db, i, 2, "run_command", SHELL, None);
        } else {
            f.prompt(i, "prior");
        }
    }
    let mut watch = agy::Watch::open(f.path.clone(), 0).unwrap();
    assert!(watch.enable_content(f.home.path(), &f.session));
    while !watch.updates(&f.path).unwrap().is_empty() {}
    let mut index = indexed(&f);
    OPENS.set(0);
    SELECTED.set(0);
    // An old pending step settles while the tail grows.
    db::tool(
        db,
        400,
        3,
        "run_command",
        SHELL,
        Some(db::shell_result(0, "done")),
    );
    for i in 500..502 {
        // The history worker opens the index afresh on each pass.
        let reader = index.agy_reader().take();
        index = Index::open(f.home.path()).unwrap();
        *index.agy_reader() = reader;
        f.prompt(i, "tick");
        let updates = watch.updates(&f.path).unwrap();
        assert_eq!(updates.len(), if i == 500 { 2 } else { 1 });
        assert!(index.refresh_one(&f.session).unwrap().0);
    }
    // Two new rows plus the revised pending tool in both readers.
    assert_eq!(SELECTED.get(), 6);
    assert_eq!(OPENS.get(), 0);
    assert_eq!(hits(&index, &f.session.session_id, "done").len(), 1);
    // A recent equal-length revision must replace its slot immediately.
    f.prompt(500, "tock");
    let changed = watch.updates(&f.path).unwrap();
    assert_eq!(changed.len(), 1);
    assert_eq!(changed[0].seq, 501 * agy::SLOTS);
    assert!(watch.updates(&f.path).unwrap().is_empty());
    assert!(index.refresh_one(&f.session).unwrap().0);
    assert_eq!(hits(&index, &f.session.session_id, "tock").len(), 1);
    assert_eq!(hits(&index, &f.session.session_id, "tick").len(), 1);
    // Older metadata-only writes are deliberately outside the shape.
    db.execute(
        "UPDATE steps SET metadata=CAST(metadata || ?1 AS BLOB) WHERE idx=12",
        [db::number(90, 1)],
    )
    .unwrap();
    assert!(watch.updates(&f.path).unwrap().is_empty());
    assert_eq!(index.refresh_one(&f.session).unwrap(), (false, false));
    f.prompt(12, "corrected");
    assert!(matches!(watch.updates(&f.path), Err(agy::Error::Reset)));
    assert!(index.refresh_one(&f.session).unwrap().0);
    assert_eq!(hits(&index, &f.session.session_id, "corrected").len(), 1);
    assert_eq!(OPENS.get(), 0);
}

#[test]
fn agy_irrelevant_metadata_and_equivalent_status_do_not_reset() {
    let f = Fixture::new(Runtime::Agy);
    f.prompt(0, "stable");
    let mut watch = agy::Watch::open(f.path.clone(), 0).unwrap();
    assert!(watch.enable_content(f.home.path(), &f.session));
    assert_eq!(watch.updates(&f.path).unwrap().len(), 1);
    let mut index = indexed(&f);
    let db = f.db.as_ref().unwrap();
    // Unknown protobuf metadata, followed by a status that does not
    // change the rendered user message. Keep mirrored status in sync.
    db.execute(
        "UPDATE steps SET metadata=CAST(metadata || ?1 AS BLOB)",
        [db::number(90, 1)],
    )
    .unwrap();
    assert!(watch.updates(&f.path).unwrap().is_empty());
    assert_eq!(index.refresh_one(&f.session).unwrap(), (false, false));
    db::step(
        db,
        0,
        14,
        4,
        4,
        vec![],
        db::field(19, db::field(3, db::field(1, "stable"))),
    );
    assert!(watch.updates(&f.path).unwrap().is_empty());
    assert_eq!(index.refresh_one(&f.session).unwrap(), (false, false));
    // A recent step becoming pending again must have only one owner.
    db::step(
        db,
        0,
        14,
        2,
        4,
        vec![],
        db::field(19, db::field(3, db::field(1, "updated"))),
    );
    assert_eq!(watch.updates(&f.path).unwrap().len(), 1);
    db.execute(
        "UPDATE steps SET metadata=CAST(metadata || ?1 AS BLOB)",
        [db::number(91, 1)],
    )
    .unwrap();
    assert!(watch.updates(&f.path).unwrap().is_empty());
    db.execute("UPDATE steps SET status=5", []).unwrap();
    assert!(matches!(watch.updates(&f.path), Err(agy::Error::Reset)));
    assert!(index.refresh_one(&f.session).unwrap().0);
    assert!(hits(&index, &f.session.session_id, "stable").is_empty());
}

#[test]
fn stale_plain_message_cannot_override_native_scope_or_injection() {
    let f = Fixture::new(Runtime::Codex);
    f.prompt(0, "same");
    let lines = fs::read_to_string(&f.path).unwrap();
    let original = lines.lines().last().unwrap();
    let position = lines.rfind(original).unwrap() as u64;
    let mut context = codex::Context::default();
    codex::events(
        &serde_json::from_str(lines.lines().next().unwrap()).unwrap(),
        &mut context,
    );
    let mut reader = crate::timeline::content::Jsonl::open(
        f.home.path(),
        &f.session,
        identity(&fs::metadata(&f.path).unwrap()),
        0,
    )
    .unwrap();
    let mut raw: Value = serde_json::from_str(original).unwrap();
    raw["payload"]["thread_id"] = json!("foreign");
    let got = reader.select(position, &raw, &mut context).unwrap();
    assert!(got == native_events(Runtime::Codex, &raw, &mut context));
}

// The same append feeds both warmed readers. Alternate which one observes
// the write first, and exclude fixture generation and the write itself.
#[test]
#[ignore = "synthetic release measurement"]
fn measure_agy_append() {
    for n in [500, 2000] {
        let f = Fixture::new(Runtime::Agy);
        let body = "w".repeat(4096);
        for i in 0..n {
            f.prompt(i, &body);
        }
        let mut watches = [false, true].map(|enabled| {
            let mut watch = agy::Watch::open(f.path.clone(), 0).unwrap();
            if enabled {
                assert!(watch.enable_content(f.home.path(), &f.session));
            }
            while !watch.updates(&f.path).unwrap().is_empty() {}
            watch
        });
        let mut elapsed = [std::time::Duration::ZERO; 2];
        for i in 0..10 {
            f.prompt(n + i, "tick");
            for j in if i % 2 == 0 { [0, 1] } else { [1, 0] } {
                let start = Instant::now();
                let items = watches[j].updates(&f.path).unwrap();
                elapsed[j] += start.elapsed();
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].seq, (n + i + 1) as u64 * agy::SLOTS);
            }
        }
        println!(
            "steps={n} mean native={:?} content={:?}",
            elapsed[0] / 10,
            elapsed[1] / 10
        );
    }
}

#[test]
fn agy_steps_the_reader_cannot_decode_keep_the_native_notice() {
    let f = Fixture::new(Runtime::Agy);
    db::user(f.db.as_ref().unwrap(), 0, 4, "prompt");
    db::step(f.db.as_ref().unwrap(), 1, 999, 3, 2, vec![], vec![]);
    SELECTED.set(0);
    let view = Shadow::reverse(&f, ONE).unwrap();
    compare_page(&f, &view, Tail, None, MAX_ITEMS);
    assert!(SELECTED.get() >= 1);
    assert!(matches!(
        &view.items.values().last().unwrap().kind,
        TimelineKind::Notice { text, .. } if text == "Unsupported Antigravity record"
    ));
}

// A checkpoint the native reader wrote has revision 2 and no Agentamer
// cursor. Either rebuilds once at Agentamer's positions, then resumes.
#[test]
fn claude_search_rebuilds_native_checkpoints_once() {
    let f = Fixture::new(Runtime::Claude);
    f.append(&[json!({"type":"assistant","message":{"content":[{"type":"redacted_thinking","data":"x"},{"type":"text","text":"needle"}]}})]);
    let mut index = indexed(&f);
    let id = &f.session.session_id;
    // The redacted block keeps Agentamer's slot.
    assert_eq!(hits(&index, id, "needle")[0].seq, 2);
    let legacy = |index: &Index, revision: u32| {
        let (stamp, checkpoint): (Vec<u8>, Vec<u8>) = index
            .0
            .query_row(
                "SELECT stamp, checkpoint FROM sources WHERE session_id=?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        let mut stamp: Value = serde_json::from_slice(&stamp).unwrap();
        stamp["parser_revision"] = json!(revision);
        let mut checkpoint: Value = serde_json::from_slice(&checkpoint).unwrap();
        assert!(
            checkpoint
                .as_object_mut()
                .unwrap()
                .remove("cursor")
                .is_some()
        );
        index
            .0
            .execute(
                "UPDATE sources SET stamp=?2, checkpoint=?3 WHERE session_id=?1",
                rusqlite::params![
                    id,
                    serde_json::to_vec(&stamp).unwrap(),
                    serde_json::to_vec(&checkpoint).unwrap()
                ],
            )
            .unwrap();
    };
    for (revision, prompt, seq) in [(3, "second", 3), (2, "third", 4)] {
        legacy(&index, revision);
        f.prompt(0, prompt);
        assert_eq!(index.refresh_one(&f.session).unwrap(), (true, false));
        assert_eq!(hits(&index, id, "needle")[0].seq, 2);
        assert_eq!(hits(&index, id, prompt)[0].seq, seq);
    }
    f.prompt(0, "resumed");
    assert_eq!(index.refresh_one(&f.session).unwrap(), (true, false));
    assert_eq!(hits(&index, id, "resumed")[0].seq, 5);
}
