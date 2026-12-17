//! Strict opt-in macOS acceptance against loopback providers. The Python
//! orchestrator re-enters this binary with a disposable, validated fixture.
use senate_machine::{
    agent::AgentSource,
    context::*,
    session::{Runtime, Session, SessionState},
};
use std::path::PathBuf;

#[test]
fn native_context() {
    if std::env::var("SENATE_REQUIRE_REAL_HARNESSES").as_deref() != Ok("1") {
        eprintln!("Skip native context acceptance without SENATE_REQUIRE_REAL_HARNESSES=1");
        return;
    }
    let driver = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/context_real.py");
    let run = std::process::Command::new("python3")
        .arg("-I")
        .arg(driver)
        .arg(std::env::current_exe().unwrap())
        .status()
        .unwrap();
    assert!(run.success());
}

#[test]
#[ignore = "private child of native_context"]
fn verify_fixture() -> anyhow::Result<()> {
    let root = PathBuf::from(std::env::var("CONTEXT_FIXTURE")?).canonicalize()?;
    let path = PathBuf::from(std::env::var("CONTEXT_SOURCE")?).canonicalize()?;
    assert!(path.starts_with(&root) && root.join("isolated-fixture").is_file());
    let id = std::env::var("CONTEXT_NATIVE_ID")?;
    let runtime = Runtime::parse(&std::env::var("CONTEXT_RUNTIME")?).unwrap();
    let stage: u64 = std::env::var("CONTEXT_STAGE")?.parse()?;
    let now = chrono::Utc::now();
    let session = Session {
        session_id: runtime.session_key(&id),
        runtime,
        incarnation: 1,
        cwd: root.clone(),
        agent: "test".parse()?,
        agent_source: AgentSource::Session,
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
        started_at: now,
        last_seen: now,
        socket_ok: None,
    };
    let ResolvedSessionSource::Transcript(src) =
        resolve_authorized_source(&root, &session, None)
            .map_err(|_| anyhow::anyhow!("unauthorized fixture"))?
    else {
        unreachable!()
    };
    #[cfg(feature = "transcript-content")]
    verify_content(&src, &id)?;
    let full = scan_full(&src, Default::default(), || false, now)?;
    let refresh = || {
        observe_session(
            &root,
            &session,
            RefreshOptions {
                config: Default::default(),
                seat: Default::default(),
                limits: agentamer::transcript::Limits {
                    records: 1,
                    ..Default::default()
                },
                max_batches: 1,
                include_history: true,
                requested_windows: &[],
                now,
            },
            || false,
        )
    };
    let mut report = refresh()?;
    for _ in 0..2048 {
        if !report.quality.more_pending
            || (runtime != Runtime::Agy
                && stage <= 2
                && report.compaction.semantic_compactions >= stage)
        {
            break;
        }
        report = refresh()?;
    }
    if runtime != Runtime::Agy && stage <= 2 {
        assert_eq!(report.compaction.semantic_compactions, stage);
        return Ok(());
    }
    assert!(!report.quality.more_pending);
    let (requests, input, output) = match runtime {
        Runtime::Codex => (5, 185, 15),
        Runtime::Claude => (3, 111, 9),
        Runtime::Agy => (stage * 2, stage * 202, stage * 28),
        _ => unreachable!(),
    };
    let reference = reconcile_report(ReconcileInput {
        identity: &src.identity,
        seat: Default::default(),
        config: Default::default(),
        native: Some(&full.state),
        acp: None,
        unavailable_reason: None,
        discontinuities: report.quality.discontinuities,
        last_discontinuity_at: report.quality.last_discontinuity_at,
        include_history: true,
        requested_windows: &[],
    });
    assert_eq!(report.requests, reference.requests);
    assert_eq!(report.tools, reference.tools);
    assert_eq!(report.compaction, reference.compaction);
    assert_eq!(report.recent_windows, reference.recent_windows);
    assert_eq!(report.boundary_comparisons, reference.boundary_comparisons);
    assert_eq!(report.requests.observed_requests, requests);
    assert_eq!(
        report.requests.recorded_cumulative,
        TokenUsageView::from_agentamer(full.state.snapshot.recorded)
    );
    assert_eq!(report.requests.recorded_cumulative.input, Some(input));
    assert_eq!(report.requests.recorded_cumulative.output, Some(output));
    assert_eq!(report.context.occupancy_tokens, None);
    if runtime == Runtime::Agy {
        assert_eq!(report.quality.discontinuities, stage - 1);
        assert_eq!(report.tools.tool_calls, stage);
        assert_eq!(report.tools.result_bytes, stage * 64);
    } else {
        assert_eq!(report.compaction.semantic_compactions, 2);
        assert_eq!(report.compaction.boundaries.len(), 2);
        assert_eq!(
            report.requests.recorded_cumulative.cached_input,
            Some(requests * 7)
        );
        if runtime == Runtime::Claude {
            assert_eq!(
                report.requests.recorded_cumulative.cache_creation_input,
                Some(requests * 10)
            );
        }
    }
    assert_eq!(refresh()?, report);
    println!(
        "{runtime:?} observed {requests} requests, {input}/{output}, {} resets",
        report.quality.discontinuities
    );
    Ok(())
}

// This opt-in check runs only against the local provider fixtures. No
// content, cursor or identity is emitted or added to the metadata index.
#[cfg(feature = "transcript-content")]
fn verify_content(src: &AuthorizedTranscriptSource, id: &str) -> anyhow::Result<()> {
    use agentamer::transcript::{Block, ContentCursor, Limits, Source, Transcript};
    let path = &src.source_identity.path;
    let (source, marker) = match src.identity.runtime {
        Runtime::Codex => (Source::codex(path), "Reply ok"),
        Runtime::Claude => (Source::claude(path), "Reply ok"),
        Runtime::Agy => (Source::agy_database(path), "Run the probe."),
        _ => unreachable!(),
    };
    let file = Transcript::open(source.expect_session(id))?;
    let view = file.content();
    let mut cursor = ContentCursor::default();
    let mut found = false;
    let limits = Limits {
        records: 1,
        ..Default::default()
    };
    for _ in 0..2048 {
        let page = view.poll(&cursor, limits)?;
        found |= page.records.iter().any(|record| {
            record.blocks.iter().any(|block| {
                matches!(block, Block::Text(text) | Block::Query(text) if text.contains(marker))
            })
        });
        cursor = page.next;
        if !page.more {
            anyhow::ensure!(
                cursor.session_id() == Some(id),
                "unexpected content identity"
            );
            anyhow::ensure!(found, "missing synthetic prompt");
            let tail = view.poll(&cursor, limits)?;
            anyhow::ensure!(
                tail.records.is_empty() && !tail.more,
                "unstable fixture tail"
            );
            return Ok(());
        }
    }
    anyhow::bail!("fixture exceeded content page budget")
}
