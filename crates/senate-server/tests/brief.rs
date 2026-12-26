//! `Admin::brief`'s per-committee cache.

#![allow(clippy::unwrap_used)]

#[path = "support/common.rs"]
mod common;

use common::*;
use senate_core::api::brief_path;
use senate_core::{
    Brief, CheckpointFiles, CheckpointPayload, CheckpointTrigger, Kind, NewEvent, Seq, meta,
};

fn decision(body: &str) -> NewEvent {
    NewEvent::new(committee(), Kind::Decision, person_addr("alice"), body)
}

#[tokio::test]
async fn concurrent_briefs_agree_with_a_full_scan() {
    let server = TestServer::start().await;
    let hub = server
        .running
        .admin()
        .expect("test host administration")
        .clone();
    let f = committee();
    let mut tasks = Vec::new();
    for n in 0..20 {
        hub.append(decision(&format!("d{n}"))).await.unwrap();
        let hub = hub.clone();
        let f = f.clone();
        tasks.push(tokio::spawn(async move { hub.brief(&f).await.unwrap() }));
    }
    for task in tasks {
        let brief = task.await.unwrap();
        let log = hub
            .read(&f, Seq::ZERO, brief.head.0 as usize)
            .await
            .unwrap();
        assert_eq!(brief, Brief::from_events(f.clone(), &log), "a prefix");
    }
    let log = hub.read(&f, Seq::ZERO, 100).await.unwrap();
    assert_eq!(
        hub.brief(&f).await.unwrap(),
        Brief::from_events(f.clone(), &log)
    );
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn cached_brief_serves_copied_chair_decisions_once() {
    let server = TestServer::start().await;
    let hub = server.running.admin().expect("test host administration");
    let committee = committee();
    let get_brief = || async {
        server
            .request(reqwest::Method::GET, &brief_path(&committee), ALICE)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Brief>()
            .await
            .unwrap()
    };
    let checkpoint = |agent: &str, decisions: &str| {
        let payload = CheckpointPayload {
            branch: "main".into(),
            commit: "a".repeat(40),
            pushed: true,
            remote_url: None,
            files: CheckpointFiles {
                decisions: Some(decisions.into()),
                ..CheckpointFiles::default()
            },
            session_transcript: false,
            trigger: CheckpointTrigger::Handoff,
        };
        NewEvent::new(
            committee.clone(),
            Kind::Checkpoint,
            agent_addr(agent),
            "progress",
        )
        .with_meta(meta::CHECKPOINT, payload.value())
    };

    let release = "# Decisions\n- v0.16.x released on main\n  - Verified release tags";
    hub.append(checkpoint("alice-review", "- Preserve the release gate"))
        .await
        .unwrap();
    for chair in ["agy-first", "agy-second"] {
        hub.append(checkpoint(chair, release)).await.unwrap();
    }
    // Warm the incremental fold before the next chair writes the same notes.
    get_brief().await;
    let latest = hub
        .append(checkpoint("agy-third", release))
        .await
        .unwrap()
        .event
        .seq;

    let brief = get_brief().await;
    assert_eq!(brief.decision_notes.len(), 2);
    assert_eq!(brief.decision_notes[0].seq, latest);
    assert_eq!(brief.decision_notes[1].notes, "- Preserve the release gate");
    let prior = hub
        .latest_checkpoint(&committee, &path("agy-second"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(prior.checkpoint.files.decisions.as_deref(), Some(release));
    server.running.shutdown().await.unwrap();
}
