//! Synthetic transcripts only. Never consult default native profiles.
use super::*;
use crate::{
    config::ContextConfig,
    session::{Runtime, Session, SessionState},
    timeline::Index,
};
use chrono::Utc;
use rusqlite::Connection;
use serde_json::{Value, json};
use shadow::shadow_compare_stats;
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};
#[allow(dead_code)]
#[path = "../../../senate/tests/support/agy_timeline.rs"]
mod agy;
use agy::{ID, field, number};

fn fixture(runtime: Runtime) -> (tempfile::TempDir, Session, PathBuf) {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join(format!(
        "{ID}.{}",
        if runtime == Runtime::Agy {
            "db"
        } else {
            "jsonl"
        }
    ));
    let s = Session {
        session_id: runtime.session_key(ID),
        runtime,
        incarnation: 1,
        cwd: home.path().to_owned(),
        agent: "test".parse().unwrap(),
        agent_source: crate::agent::AgentSource::Session,
        git_root: None,
        branch: None,
        inferred_committee: None,
        committee_source: None,
        joined_committee: None,
        socket: None,
        token: None,
        claude_pid: None,
        transcript_path: Some(path.to_str().unwrap().to_string()),
        state: SessionState::Ended,
        started_at: Utc::now(),
        last_seen: Utc::now(),
        socket_ok: None,
    };
    (home, s, path)
}

fn opts() -> RefreshOptions<'static> {
    RefreshOptions {
        config: Default::default(),
        seat: Default::default(),
        limits: Default::default(),
        max_batches: 4,
        include_history: true,
        requested_windows: &[],
        now: Utc::now(),
    }
}
fn report(home: &Path, s: &Session) -> SessionContextReport {
    observe_session(home, s, opts(), || false).unwrap()
}
fn append(path: &Path, values: &[Value]) {
    let mut out = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    for mut value in values.iter().cloned() {
        value["timestamp"] = json!("2026-01-01T00:00:00Z");
        writeln!(out, "{value}").unwrap();
    }
}
fn meta() -> Value {
    json!({"type":"session_meta","payload":{"id":ID}})
}
fn count(total: u64, out: u64, input: u64, output: u64) -> Value {
    json!({"type":"event_msg","payload":{"type":"token_count","info":{"model_context_window":300,
         "total_token_usage":{"input_tokens":total,"output_tokens":out},
         "last_token_usage":{"input_tokens":input,"output_tokens":output}}}})
}
fn compact(id: &str) -> Value {
    json!({"type":"compacted","payload":{"window_id":id,"message":"summary"}})
}
fn assistant(id: &str, out: u64) -> Value {
    json!({"type":"assistant","sessionId":ID,"uuid":id,"message":{"id":"message","model":"example",
    "content":[{"type":"text","text":"response"}],"usage":{"input_tokens":10,"cache_creation_input_tokens":2,
    "cache_read_input_tokens":8,"output_tokens":out}}})
}
fn generation(db: &Connection, idx: i64, input: u64, anchor: Option<u64>, provider: u64) {
    let counts = [
        number(2, input),
        number(3, 8),
        number(4, 2),
        number(5, 4),
        number(6, provider),
        number(9, 3),
        number(10, 5),
        field(11, format!("gen{idx}")),
    ]
    .concat();
    let mut data = field(1, field(4, counts));
    if let Some(n) = anchor {
        data.extend(number(2, n));
    }
    db.execute(
        "INSERT OR REPLACE INTO gen_metadata(idx,data) VALUES(?1,?2)",
        rusqlite::params![idx, data],
    )
    .unwrap();
}

#[test]
fn codex_duplicates_compactions_windows_and_model_change() {
    let (home, s, path) = fixture(Runtime::Codex);
    let mirror = json!({"type":"event_msg","payload":{"type":"context_compacted"}});
    append(
        &path,
        &[
            meta(),
            json!({"type":"turn_context","payload":{"model":"one"}}),
            count(100, 20, 100, 20),
            count(100, 20, 100, 20),
            compact("a"),
            mirror.clone(),
            count(150, 35, 50, 15),
        ],
    );
    let r = report(home.path(), &s);
    assert_eq!(r.requests.observed_requests, 2);
    assert_eq!(r.requests.recorded_cumulative.input, Some(150));
    assert_eq!(r.context.capacity_tokens, Some(300));
    assert_eq!(r.compaction.usage_since_last_boundary.input, Some(50));
    assert_eq!(r.compaction.usage_since_last_boundary.output, Some(15));
    assert!(r.context.occupancy_tokens.is_none() && r.context.remaining_tokens.is_none());
    let b = r.compaction.last_boundary.unwrap();
    assert_eq!(
        (
            b.before_input_tokens,
            b.after_input_tokens,
            b.previous_peak_input_tokens
        ),
        (Some(100), Some(50), Some(100))
    );
    assert_eq!(b.native_session_id.as_deref(), Some(ID));
    assert_eq!(r.compaction.semantic_compactions, 1);
    assert_eq!(r.boundary_comparisons.len(), 3);
    assert_eq!(r.boundary_comparisons[0].before.input_tokens, Some(100));
    assert_eq!(r.boundary_comparisons[0].after.input_tokens, Some(50));
    let diff = shadow_compare_stats(s.runtime, &path, Some(ID)).unwrap();
    assert_eq!(
        (diff.legacy_input_tokens, diff.legacy_output_tokens),
        (150, 35)
    );
    assert_eq!(
        (
            diff.legacy_compaction_notices,
            diff.agentamer_semantic_compactions
        ),
        (2, 1)
    );
    append(
        &path,
        &[
            compact("b"),
            compact("b"),
            mirror,
            json!({"type":"turn_context","payload":{"model":"two"}}),
        ],
    );
    let r = report(home.path(), &s);
    assert_eq!(r.context.capacity_tokens, None);
    assert_eq!(r.compaction.semantic_compactions, 2);
    assert_eq!(r.compaction.requests_since_last_boundary, 0);
    assert_eq!(r.requests.model.as_deref(), Some("two"));
    assert!(r.compaction.usage_since_last_boundary.is_empty());
}

#[test]
fn bounded_windows_compare_last_before_first_after_and_trailing_requests() {
    let (home, s, path) = fixture(Runtime::Codex);
    let mut rows = vec![meta()];
    for i in 1..=600 {
        if i == 301 {
            rows.push(compact("split"));
        }
        rows.push(count(i * (i + 1) / 2, i, i, 1));
    }
    append(&path, &rows);
    let r = observe_session(
        home.path(),
        &s,
        RefreshOptions {
            requested_windows: &[128, 1, 1, 20],
            ..opts()
        },
        || false,
    )
    .unwrap();
    assert_eq!(r.requests.observed_requests, 600);
    assert_eq!(r.compaction.requests_since_last_boundary, 300);
    assert_eq!(r.compaction.usage_since_last_boundary.input, Some(135150));
    assert_eq!(r.boundary_comparisons.len(), 3);
    assert_eq!(r.boundary_comparisons[0].before.input_tokens, Some(300));
    assert_eq!(r.boundary_comparisons[0].after.input_tokens, Some(301));
    assert_eq!(r.recent_windows[0].input_tokens, Some(600));
    assert_eq!(r.recent_windows[2].observed_requests, 128);
    assert_eq!(r.boundary_comparisons[2].before.observed_requests, 128);
    assert_eq!(r.boundary_comparisons[2].after.observed_requests, 128);
}

#[test]
fn codex_shadow_prefix_reset_total_only_foreign_thread() {
    let (_home, s, path) = fixture(Runtime::Codex);
    let mut totals = count(150, 35, 50, 15);
    totals["payload"]["info"]
        .as_object_mut()
        .unwrap()
        .remove("last_token_usage");
    append(&path, &[meta(), totals]);
    let diff = shadow_compare_stats(s.runtime, &path, Some(ID)).unwrap();
    assert_eq!(
        (diff.legacy_input_tokens, diff.legacy_output_tokens),
        (150, 35)
    );
    assert_eq!(
        (
            diff.agentamer_observed_requests,
            diff.agentamer_reported_input
        ),
        (0, Some(150))
    );
    let mut foreign = count(999, 99, 9, 9);
    foreign["payload"]["thread_id"] = json!("foreign");
    append(&path, &[foreign]);
    let diff = shadow_compare_stats(s.runtime, &path, Some(ID)).unwrap();
    assert_eq!(
        (diff.legacy_input_tokens, diff.agentamer_reported_input),
        (999, Some(150))
    );
    fs::write(&path, "").unwrap();
    append(
        &path,
        &[
            meta(),
            count(150, 35, 50, 15),
            count(10, 2, 10, 2),
            count(20, 4, 10, 2),
        ],
    );
    let diff = shadow_compare_stats(s.runtime, &path, Some(ID)).unwrap();
    assert_eq!(
        (diff.legacy_input_tokens, diff.legacy_output_tokens),
        (150, 35)
    );
    assert_eq!(
        (
            diff.agentamer_recorded_input,
            diff.agentamer_recorded_output,
            diff.agentamer_counter_resets
        ),
        (Some(70), Some(19), 1)
    );
}

#[test]
fn claude_late_id_correction_cache_and_sidechains() {
    let (home, s, path) = fixture(Runtime::Claude);
    let mut late = assistant("b", 9);
    late["requestId"] = json!("provider");
    let mut side = assistant("c", 90);
    side["isSidechain"] = json!(true);
    append(
        &path,
        &[
            assistant("a", 6),
            late,
            side,
            json!({"type":"system","sessionId":ID,"subtype":"compact_boundary"}),
            json!({"type":"user","sessionId":ID,"isCompactSummary":true,"message":{"content":"summary"}}),
        ],
    );
    let diff = shadow_compare_stats(s.runtime, &path, Some(ID)).unwrap();
    assert_eq!(
        (diff.legacy_input_tokens, diff.legacy_output_tokens),
        (20, 9)
    );
    assert_eq!(
        (
            diff.legacy_compaction_notices,
            diff.agentamer_semantic_compactions
        ),
        (2, 1)
    );
    assert_eq!(diff.agentamer_observed_requests, 1);
    assert!(diff.agentamer_sidechains_excluded > 0);
    let r = report(home.path(), &s);
    assert_eq!(r.requests.recorded_cumulative.cached_input, Some(8));
    assert_eq!(r.requests.recorded_cumulative.cache_creation_input, Some(2));
    assert_eq!(r.requests.recorded_cumulative.input, Some(20));
    let mut correction = assistant("d", 4);
    correction["message"]["usage"]["cache_read_input_tokens"] = json!(3);
    append(&path, &[correction]);
    let r = report(home.path(), &s);
    assert_eq!(r.requests.observed_requests, 1);
    assert_eq!(r.requests.recorded_cumulative.input, Some(15));
    assert_eq!(r.boundary_comparisons[0].before.input_tokens, Some(15));
    assert_eq!(
        r.compaction.last_boundary.unwrap().before_input_tokens,
        Some(15)
    );
    let diff = shadow_compare_stats(s.runtime, &path, Some(ID)).unwrap();
    assert_eq!(
        (diff.legacy_input_tokens, diff.legacy_output_tokens),
        (20, 9)
    );
    assert_eq!(
        (
            diff.agentamer_recorded_input,
            diff.agentamer_recorded_output
        ),
        (Some(15), Some(4))
    );
    append(
        &path,
        &[json!({"type":"system","sessionId":ID,"subtype":"microcompact_boundary"})],
    );
    assert_eq!(report(home.path(), &s).compaction.micro_compactions, 1);
}

#[test]
fn claude_unknown_usage_and_timestamp() {
    let (home, s, path) = fixture(Runtime::Claude);
    let mut row = assistant("a", 9);
    row["message"]["usage"]["input_tokens"] = json!(12);
    row["message"]["usage"]
        .as_object_mut()
        .unwrap()
        .remove("cache_creation_input_tokens");
    append(&path, &[row]);
    let diff = shadow_compare_stats(s.runtime, &path, Some(ID)).unwrap();
    assert_eq!(
        (diff.legacy_input_tokens, diff.legacy_output_tokens),
        (20, 9)
    );
    assert_eq!(
        (
            diff.agentamer_recorded_input,
            diff.agentamer_recorded_output
        ),
        (None, Some(9))
    );
    assert!(report(home.path(), &s).quality.missing_usage);
    fs::write(&path, format!("{}\n", assistant("b", 9))).unwrap();
    let diff = shadow_compare_stats(s.runtime, &path, Some(ID)).unwrap();
    assert_eq!(
        (diff.legacy_input_tokens, diff.agentamer_recorded_input),
        (0, Some(20))
    );
    assert!(report(home.path(), &s).quality.missing_timestamp);
}

#[test]
fn empty_and_arbitrary_append_boundaries_including_split_utf8() {
    let (home, s, path) = fixture(Runtime::Codex);
    fs::write(&path, "").unwrap();
    assert_eq!(
        report(home.path(), &s).quality.unavailable_reason,
        Some(ContextUnavailableReason::MissingIdentity)
    );
    append(&path, &[meta()]);
    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    let mut row = count(10, 2, 10, 2);
    row["extra"] = json!("π好");
    let bytes = format!("{row}\n");
    let split = bytes.find('好').unwrap() + 1;
    let mut start = 0;
    for end in [2, split, split + 1, bytes.len() - 1, bytes.len()] {
        file.write_all(&bytes.as_bytes()[start..end]).unwrap();
        let r = report(home.path(), &s);
        assert_eq!(r.quality.pending_tail, end < bytes.len());
        assert_eq!(r.requests.observed_requests, u64::from(end == bytes.len()));
        start = end;
    }
}

#[test]
fn agy_wal_correction_resume_checkpoint_and_unsupported_schema() {
    let (home, mut s, path) = fixture(Runtime::Agy);
    let db = agy::create(&path);
    agy::user(&db, 0, 4, "fixture");
    agy::step(&db, 1, 23, 3, 2, vec![], field(30, ""));
    generation(&db, 0, 50, Some(0), 24);
    let diff = shadow_compare_stats(s.runtime, &path, Some(ID)).unwrap();
    assert_eq!(
        (diff.legacy_input_tokens, diff.legacy_output_tokens),
        (56, 8)
    );
    assert_eq!(
        (
            diff.agentamer_recorded_input,
            diff.agentamer_recorded_output
        ),
        (Some(56), Some(8))
    );
    assert_eq!(
        (diff.legacy_compaction_notices, diff.agentamer_checkpoints),
        (1, 1)
    );
    let r = report(home.path(), &s);
    assert_eq!(
        (r.compaction.checkpoints, r.compaction.semantic_compactions),
        (1, 0)
    );
    assert_eq!(
        r.compaction.last_boundary.unwrap().kind,
        CompactionBoundaryKind::Checkpoint
    );
    agy::user(&db, 2, 4, "append");
    generation(&db, 1, 30, Some(2), 24);
    assert!(path.with_extension("db-wal").exists());
    let r = report(home.path(), &s);
    assert_eq!(r.requests.recorded_cumulative.input, Some(92));
    assert_eq!(r.compaction.usage_since_last_boundary.input, Some(36));
    assert_eq!(r.compaction.requests_since_last_boundary, 1);
    s.incarnation += 1;
    generation(&db, 1, 20, Some(2), 24);
    let r = report(home.path(), &s);
    assert_eq!(r.quality.discontinuities, 1);
    assert_eq!(r.requests.observed_requests, 2);
    assert_eq!(r.requests.recorded_cumulative.input, Some(82));
    assert_eq!(r.native_session_id.as_deref(), Some(ID));
    assert_eq!(r, report(home.path(), &s));
    generation(&db, 2, 10, None, 99);
    let unsupported = report(home.path(), &s);
    assert!(
        unsupported.quality.diagnostics_count > 0
            || unsupported.quality.unavailable_reason.is_some()
    );
    db.execute_batch("PRAGMA user_version=999").unwrap();
    assert_eq!(
        report(home.path(), &s).quality.unavailable_reason,
        Some(ContextUnavailableReason::UnsupportedSchema)
    );
}

#[test]
fn agy_unknown_order_suppresses_boundary_sizes() {
    let (home, s, path) = fixture(Runtime::Agy);
    let db = agy::create(&path);
    agy::step(&db, 0, 23, 3, 2, vec![], field(30, ""));
    generation(&db, 0, 50, None, 24);
    let r = report(home.path(), &s);
    assert!(r.quality.order_uncertain);
    let b = r.compaction.last_boundary.unwrap();
    assert!(
        b.order_uncertain
            && b.before_input_tokens.is_none()
            && b.after_input_tokens.is_none()
            && b.previous_peak_input_tokens.is_none()
    );
    assert!(r.boundary_comparisons.is_empty());
}

fn committed(db: &Connection, id: &str) -> Vec<u8> {
    db.query_row(
        "SELECT committed FROM context_observations WHERE session_id=?1",
        [id],
        |row| row.get(0),
    )
    .unwrap()
}

#[test]
fn private_projections_exclude_content_keys_and_cursors() {
    for runtime in [Runtime::Codex, Runtime::Claude, Runtime::Agy] {
        let (home, s, path) = fixture(runtime);
        let secret = hex::encode(cursor::random::<32>().unwrap());
        match runtime {
            Runtime::Agy => {
                let db = agy::create(&path);
                agy::user(&db, 0, 4, &secret);
                agy::planner(&db, 1, &secret, &secret);
                agy::tool(
                    &db,
                    2,
                    3,
                    "Read",
                    &secret,
                    Some(agy::shell_result(0, &secret)),
                );
                generation(&db, 0, 10, Some(0), 24);
            }
            Runtime::Claude => {
                let mut row = assistant(&secret, 9);
                row["message"]["content"] =
                    json!([{"type":"text","text":secret},{"type":"thinking","thinking":secret}]);
                append(&path, &[row]);
                for id in ["a", "b"] {
                    append(
                        &path,
                        &[
                            json!({"type":"assistant","sessionId":ID,"message":{"content":[{"type":"tool_use","name":"Read","id":id,"input":{"file_path":secret}}]}}),
                            json!({"type":"user","sessionId":ID,"message":{"content":[{"type":"tool_result","tool_use_id":id,"content":secret,"is_error":false}]}}),
                        ],
                    );
                }
            }
            Runtime::Codex => append(
                &path,
                &[
                    meta(),
                    count(10, 2, 10, 2),
                    json!({"type":"response_item","payload":{"type":"function_call","name":"exec_command","call_id":secret,"arguments":secret}}),
                    json!({"type":"response_item","payload":{"type":"function_call_output","call_id":secret,"output":secret}}),
                    json!({"type":"compacted","payload":{"message":secret,"window_id":secret}}),
                ],
            ),
            _ => unreachable!(),
        }
        let home = home.path();
        let index = Index::open(home).unwrap();
        let vault = cursor::Vault::open(home).unwrap();
        let mut prior_key = None;
        for fp in [false, true, false, true] {
            let opts = RefreshOptions {
                config: ContextConfig {
                    enabled: true,
                    fingerprints: fp,
                },
                ..opts()
            };
            let r = observe_session(home, &s, opts, || false).unwrap();
            assert!(r.quality.native_transcript_present);
            if runtime == Runtime::Claude {
                assert_eq!(r.tools.repeated_read_equal_results, fp.then_some(1));
                assert_eq!(r.tools.repeated_result_calls, fp.then_some(1));
            }
            let blob = committed(&index.0, &s.session_id);
            assert!(vault.decode::<Value>("another", blob.clone()).is_none());
            let decoded = vault.decode::<Value>(&s.session_id, blob).unwrap();
            let mut banned = vec![
                secret.as_bytes().to_vec(),
                serde_json::to_vec(&decoded["cursor"]).unwrap(),
                b"\"binding\":".to_vec(),
            ];
            assert_eq!(decoded["key"].is_array(), fp);
            if fp {
                let key: Vec<u8> = serde_json::from_value(decoded["key"].clone()).unwrap();
                assert_eq!(key.len(), 32);
                assert!(prior_key.as_ref() != Some(&key));
                prior_key = Some(key.clone());
                banned.push(key);
                banned.push(serde_json::to_vec(&decoded["key"]).unwrap());
            }
            let outputs = [
                serde_json::to_vec(&r).unwrap(),
                format_context_report(&r, true, None, Utc::now(), senate_core::Locale::En)
                    .into_bytes(),
                format_context_report(&r, true, None, Utc::now(), senate_core::Locale::Zh)
                    .into_bytes(),
                fs::read(home.join("history/session-search.sqlite")).unwrap(),
                fs::read(home.join("history/session-search.sqlite-wal")).unwrap(),
            ];
            for bytes in outputs {
                for needle in &banned {
                    assert!(!bytes.windows(needle.len()).any(|w| w == needle));
                }
            }
            let mut invalid = s.clone();
            invalid.transcript_path = Some(home.join(&secret).display().to_string());
            let error = resolve_authorized_source(home, &invalid, None)
                .err()
                .unwrap();
            assert!(!format!("{error:?}").contains(&secret));
        }
        let disabled = ContextConfig {
            enabled: false,
            fingerprints: true,
        };
        let r = observe_session(
            home,
            &s,
            RefreshOptions {
                config: disabled,
                ..opts()
            },
            || panic!("disabled poll"),
        )
        .unwrap();
        assert_eq!(r.quality.coverage, CoverageState::Disabled);
        assert_eq!(
            index
                .0
                .query_row(
                    "SELECT count(committed) FROM context_observations",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
            0
        );
    }
}

#[test]
fn source_cache_revalidates_hints_and_rejects_mismatched_native_ids() {
    for runtime in [Runtime::Codex, Runtime::Claude, Runtime::Agy] {
        let (home, mut s, path) = fixture(runtime);
        match runtime {
            Runtime::Agy => drop(agy::create(&path)),
            Runtime::Claude => append(&path, &[assistant("a", 3)]),
            _ => append(&path, &[meta(), count(15, 4, 15, 4)]),
        }
        assert!(report(home.path(), &s).quality.native_transcript_present);
        s.transcript_path = Some("relative.jsonl".into());
        assert!(!report(home.path(), &s).quality.native_transcript_present);
        let other = home.path().join("other.jsonl");
        append(
            &other,
            &[json!({"type":"session_meta","payload":{"id":"wrong"}})],
        );
        s.transcript_path = Some(other.display().to_string());
        let r = report(home.path(), &s);
        assert_eq!(
            r.quality.unavailable_reason,
            Some(ContextUnavailableReason::SessionMismatch)
        );
        assert!(!r.quality.native_transcript_present);
    }
}

#[test]
fn rotated_and_truncated_sources_stage_across_restarts_and_rollback() {
    let (home, s, path) = fixture(Runtime::Codex);
    let home = home.path();
    append(&path, &[meta(), count(100, 20, 100, 20)]);
    assert_eq!(
        report(home, &s).requests.recorded_cumulative.input,
        Some(100)
    );
    let db = Index::open(home).unwrap().0;
    let old = committed(&db, ID);
    fs::rename(&path, home.join("old")).unwrap();
    append(&path, &[meta(), count(15, 3, 15, 3), count(25, 5, 10, 2)]);
    let one = || {
        observe_session(
            home,
            &s,
            RefreshOptions {
                max_batches: 1,
                limits: agentamer::transcript::Limits {
                    records: 1,
                    ..Default::default()
                },
                ..opts()
            },
            || false,
        )
        .unwrap()
    };
    for _ in 0..2 {
        assert!(one().quality.more_pending);
        assert_eq!(committed(&db, ID), old);
    }
    db.execute_batch("CREATE TRIGGER fail_publish BEFORE UPDATE OF committed ON context_observations BEGIN SELECT RAISE(ABORT,'interrupted'); END;").unwrap();
    assert!(observe_session(home, &s, opts(), || false).is_err());
    assert_eq!(committed(&db, ID), old);
    db.execute_batch("DROP TRIGGER fail_publish").unwrap();
    drop(db);
    let r = report(home, &s);
    assert_eq!(r.requests.recorded_cumulative.input, Some(25));
    assert_eq!(r.quality.discontinuities, 1);
    fs::write(&path, "").unwrap();
    append(&path, &[meta(), count(7, 2, 7, 2)]);
    let r = report(home, &s);
    assert_eq!(r.requests.recorded_cumulative.input, Some(7));
    assert_eq!(r.quality.discontinuities, 2);
}

#[test]
fn cursor_corruption_version_change_and_cancellation_preserve_other_state() {
    let (home, s, path) = fixture(Runtime::Codex);
    let home = home.path();
    append(&path, &[meta(), count(100, 20, 100, 20)]);
    let initial = report(home, &s);
    let db = Index::open(home).unwrap().0;
    let vault = cursor::Vault::open(home).unwrap();
    let mut value = vault.decode::<Value>(ID, committed(&db, ID)).unwrap();
    value["cursor"]["version"] = json!(77);
    db.execute(
        "UPDATE context_observations SET committed=?1",
        [vault.seal(ID, &value).unwrap()],
    )
    .unwrap();
    append(&path, &[count(120, 24, 20, 4)]);
    let r = report(home, &s);
    assert_eq!(r.quality.discontinuities, 1);
    assert_eq!(
        r.requests.observed_requests,
        initial.requests.observed_requests + 1
    );
    db.execute_batch("UPDATE context_observations SET committed=x'00'")
        .unwrap();
    let r = report(home, &s);
    assert_eq!(r.requests.recorded_cumulative.input, Some(120));
    let before = committed(&db, ID);
    append(&path, &[count(150, 30, 30, 6)]);
    let calls = std::cell::Cell::new(0);
    observe_session(home, &s, opts(), || {
        calls.set(calls.get() + 1);
        calls.get() > 1
    })
    .unwrap();
    assert_eq!(committed(&db, ID), before);
    assert_eq!(
        report(home, &s).requests.recorded_cumulative.input,
        Some(150)
    );
}

#[test]
fn concurrent_readers_and_append_between_eof_and_commit() {
    let (home, s, path) = fixture(Runtime::Codex);
    let home = home.path();
    append(&path, &[meta(), count(10, 2, 10, 2)]);
    let calls = std::cell::Cell::new(0);
    let r = observe_session(home, &s, opts(), || {
        calls.set(calls.get() + 1);
        if calls.get() == 2 {
            append(&path, &[count(20, 4, 10, 2)]);
        }
        false
    })
    .unwrap();
    assert_eq!(r.requests.observed_requests, 1);
    let barrier = std::sync::Barrier::new(4);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                barrier.wait();
                assert_eq!(report(home, &s).requests.observed_requests, 2);
            });
        }
    });
    assert_eq!(
        report(home, &s).requests.recorded_cumulative.input,
        Some(20)
    );
}

#[test]
fn migration_old_rows_idempotence_forget_and_retention() {
    let (home, s, path) = fixture(Runtime::Codex);
    let home = home.path();
    let mut index = Index::open(home).unwrap();
    index
        .0
        .execute_batch(
            "DROP TABLE context_observations;
        INSERT INTO sources(session_id) VALUES ('acp:legacy'), ('native');
        INSERT INTO stat_sessions VALUES ('native',1,'codex','team','repo'); BEGIN IMMEDIATE;
        CREATE TABLE context_observations (session_id TEXT PRIMARY KEY); ROLLBACK;",
        )
        .unwrap();
    drop(index);
    append(&path, &[meta(), count(10, 2, 10, 2)]);
    for retain in [false, true] {
        observe_session(
            home,
            &s,
            RefreshOptions {
                config: ContextConfig {
                    enabled: true,
                    fingerprints: true,
                },
                ..opts()
            },
            || false,
        )
        .unwrap();
        index = Index::open(home).unwrap();
        for (name, expected) in [("auto_vacuum", 2), ("secure_delete", 1)] {
            assert_eq!(
                index
                    .0
                    .pragma_query_value(None, name, |r| r.get::<_, i64>(0))
                    .unwrap(),
                expected
            );
        }
        if retain {
            index
                .retain(&["native", "acp:legacy"].into_iter().collect())
                .unwrap();
        } else {
            index.remove(&[ID.to_owned()]).unwrap();
        }
        for (table, n) in [
            ("context_observations", 0),
            ("sources", 2),
            ("stat_sessions", 1),
        ] {
            assert_eq!(
                index
                    .0
                    .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r
                        .get::<_, i64>(0))
                    .unwrap(),
                n
            );
        }
        drop(index);
    }
}

#[test]
fn draft_and_partially_created_observation_tables_are_rebuilt_in_isolation() {
    let (home, s, path) = fixture(Runtime::Codex);
    let home = home.path();
    append(&path, &[meta(), count(10, 2, 10, 2)]);
    let db = Index::open(home).unwrap().0;
    db.execute_batch("INSERT INTO sources(session_id) VALUES ('old');
        DROP TABLE context_observations;
        CREATE TABLE context_observations(session_id TEXT PRIMARY KEY, native_session_id TEXT, runtime TEXT,
            incarnation INTEGER, reader_version INTEGER, source_stamp BLOB, cursor BLOB, snapshot BLOB,
            boundaries BLOB, window_ring BLOB, tool_summary BLOB, diagnostics BLOB, acp_occupancy BLOB,
            updated_at INTEGER, last_discontinuity_at INTEGER, discontinuities INTEGER);
        CREATE TABLE context_keys(session_id TEXT PRIMARY KEY,hmac_key BLOB NOT NULL,created_at INTEGER NOT NULL);
        INSERT INTO context_keys VALUES ('old', randomblob(32), 0);
        INSERT INTO context_observations(session_id,reader_version) VALUES ('old',1);").unwrap();
    drop(db);
    assert_eq!(report(home, &s).requests.observed_requests, 1);
    let db = Index::open(home).unwrap().0;
    assert!(!db.table_exists(None, "context_keys").unwrap());
    db.execute_batch(
        "DROP TABLE context_observations;
        CREATE TABLE context_observations(session_id TEXT PRIMARY KEY);",
    )
    .unwrap();
    drop(db);
    assert_eq!(report(home, &s).requests.observed_requests, 1);
    let db = Index::open(home).unwrap().0;
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM sources WHERE session_id='old'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
}

#[test]
fn acp_replay_and_native_accounting_have_independent_scopes() {
    for runtime in [Runtime::Codex, Runtime::Acp] {
        let (home, mut s, path) = fixture(runtime);
        let home = home.path();
        if runtime == Runtime::Acp {
            crate::acp::state::save(
                &crate::paths::Paths::new(home),
                &s.session_id,
                &crate::acp::state::Record {
                    agent_session: Some(ID.to_string()),
                    ..Default::default()
                },
            )
            .unwrap();
        }
        append(&path, &[meta(), count(100, 20, 100, 20)]);
        let rec = AcpOccupancyRecord {
            logical_session_id: s.session_id.clone(),
            incarnation: 1,
            native_session_id: Some(ID.into()),
            used_tokens: 82,
            window_size_tokens: 200,
            model: None,
            observed_at: Utc::now(),
        };
        let update = |r, replay| record_acp_occupancy(home, r, Default::default(), replay).unwrap();
        assert!(!update(rec.clone(), true));
        assert!(!update(
            AcpOccupancyRecord {
                window_size_tokens: 0,
                ..rec.clone()
            },
            false
        ));
        assert_eq!(report(home, &s).context.occupancy_tokens, None);
        assert!(update(rec.clone(), false));
        assert!(!update(
            AcpOccupancyRecord {
                used_tokens: 19,
                ..rec.clone()
            },
            true
        ));
        let r = report(home, &s);
        assert_eq!(r.context.occupancy_tokens, Some(82));
        assert_eq!(r.context.remaining_tokens, Some(118));
        assert_eq!(
            r.requests.recorded_cumulative.input,
            (runtime == Runtime::Codex).then_some(100)
        );
        assert!(!update(
            AcpOccupancyRecord {
                native_session_id: Some("wrong".into()),
                ..rec.clone()
            },
            false
        ));
        s.incarnation = 2;
        assert_eq!(report(home, &s).context.occupancy_tokens, None);
    }
}

/// Opt-in cost comparison. No wall-clock assertions or production inputs.
#[test]
#[ignore = "writes a synthetic 100 MiB transcript"]
fn context_poll_costs() {
    use std::time::Instant;
    let (home, s, path) = fixture(Runtime::Codex);
    let home = home.path();
    append(&path, &[meta(), count(10, 1, 10, 1)]);
    let body = "x".repeat(64 << 10);
    let mut writer =
        std::io::BufWriter::new(fs::OpenOptions::new().append(true).open(&path).unwrap());
    for i in 0..1600 {
        writeln!(writer, r#"{{"type":"response_item","payload":{{"type":"function_call_output","call_id":"call{i}","output":"{body}"}}}}"#).unwrap();
    }
    drop(writer);
    let ResolvedSessionSource::Transcript(src) = resolve_authorized_source(home, &s, None).unwrap()
    else {
        unreachable!()
    };
    let start = Instant::now();
    let baseline = scan_full(&src, Default::default(), || false, Utc::now()).unwrap();
    eprintln!(
        "full {:?} in {} batches",
        start.elapsed(),
        baseline.batches_polled
    );
    assert_eq!(baseline.state.snapshot.tool_results, 1600);
    let mut index = Index::open(home).unwrap();
    for (enabled, fingerprints) in [(false, false), (true, false), (true, true)] {
        let config = ContextConfig {
            enabled,
            fingerprints,
        };
        let mut refresh =
            || store::refresh_background_slice(home, &mut index.0, &s, config, || false).unwrap();
        let start = Instant::now();
        let mut slices = 1;
        while refresh() {
            slices += 1;
            assert!(slices < 20);
        }
        eprintln!(
            "enabled {enabled} fingerprints {fingerprints} persisted {:?} slices {slices}",
            start.elapsed()
        );
        let start = Instant::now();
        for _ in 0..20 {
            assert!(!refresh());
        }
        eprintln!("unchanged per call {:?}", start.elapsed() / 20);
        if enabled {
            let i = if fingerprints { 3 } else { 2 };
            append(&path, &[count(i * 10, i, 10, 1)]);
            let start = Instant::now();
            assert!(!refresh());
            eprintln!("one append {:?}", start.elapsed());
            let r =
                observe_session(home, &s, RefreshOptions { config, ..opts() }, || false).unwrap();
            assert_eq!(r.requests.observed_requests, i);
            assert_eq!(r.tools.tool_results, 1600);
        }
    }
    // Simulate one minute of metadata checks with unchanged files. Reuse
    // the identical workload at each cadence without waiting on wall time.
    let files: Vec<_> = (0..50)
        .map(|i| {
            let p = home.join(format!("idle{i}.jsonl"));
            fs::write(&p, []).unwrap();
            p
        })
        .collect();
    for interval in [1, 5, 10] {
        let start = Instant::now();
        for _ in 0..60 / interval {
            for p in &files {
                std::hint::black_box(
                    TranscriptSourceIdentity::peek(p.clone(), Runtime::Codex, false).unwrap(),
                );
            }
        }
        eprintln!(
            "50 idle files every {interval}s per simulated minute {:?}",
            start.elapsed()
        );
    }
}
