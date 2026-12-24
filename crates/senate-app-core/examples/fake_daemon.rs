//! A fake daemon with canned threads for `claude` and `codex`, a Codex
//! thread, an approval, and the docket of the one Senate (`alice-desk`),
//! where `claude` presides, for working on the native app without a Senate
//! server. Its Senate is a busy one ([`common::busy_senate`]): four
//! committees and their chairs, agents under aliases beside long-gone ones,
//! a request and an escalation waiting on alice, and tasks her agents are on:
//!
//! ```sh
//! mkdir -p /tmp/sh && chmod 700 /tmp/sh
//! SENATE_HOME=/tmp/sh cargo run -p senate-app-core --example fake_daemon &
//! SENATE_HOME=/tmp/sh SENATE_APP_SHOW=1 apps/macos/build/Build/Products/Debug/Senate.app/Contents/MacOS/Senate
//! ```
//!
//! Every 20 s it asks for one more approval (`FAKE_APPROVAL_EVERY=<s>`,
//! 0 for never). Ctrl-C stops it.
//! `FAKE_THREADS=2000` adds that many threads (and a 5000-event thread 990,
//! `FAKE_EVENTS` to change it), to measure the app with a large inbox.
//! `FAKE_SESSIONS_EVERY_MS=50` says `sessions` that often, as twenty busy
//! agents' hooks do (`FAKE_INBOX_EVERY_MS` likewise for an inbox line). It only ever
//! writes under `SENATE_HOME`, which this example requires to be set.

#![allow(clippy::unwrap_used, clippy::expect_used)]

// The macOS app's fake daemon serves a Unix socket.
#[cfg(unix)]
#[path = "../tests/support/common.rs"]
mod common;

#[cfg(unix)]
use std::sync::{Arc, Mutex};
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
use senate_machine::Paths;
#[cfg(unix)]
use senate_machine::ipc::WatchEvent;

#[cfg(not(unix))]
fn main() {
    eprintln!("the fake daemon serves a Unix socket, for the macOS app");
}

#[cfg(unix)]
#[tokio::main]
async fn main() {
    assert!(
        std::env::var_os(senate_machine::paths::HOME_ENV).is_some_and(|v| !v.is_empty()),
        "set SENATE_HOME to a scratch directory: this fake must not run in the real home"
    );
    let paths = Paths::from_env().expect("a Senate home");
    paths.ensure_home().expect("creating the Senate home");
    let socket = paths.socket();
    let mut w = common::World::new();
    w.sessions = common::hosted_sessions();
    // FAKE_THREADS=N: N more threads waiting on alice, and thread 990 a
    // long one (FAKE_EVENTS events, default 5000), to measure the app.
    if let Some(n) = std::env::var("FAKE_THREADS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        let events = std::env::var("FAKE_EVENTS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(5000);
        common::scale(&mut w, n, events);
        println!("{n} more threads; thread 990 has {events} events");
    }
    w.status.roles = Some(common::roles());
    common::busy_senate(&mut w);
    // FAKE_QUIET=1: work nobody closed and decisions nobody voted on, days
    // old, beside what is current.
    if std::env::var("FAKE_QUIET").is_ok_and(|v| v == "1") {
        common::quiet(&mut w);
    }
    // Every session state on every committee, and their timelines, which
    // grow while watched (`FAKE_TIMELINE_EVERY=<s>`, 0 for never).
    common::session_tree(&mut w);
    let grow = std::env::var("FAKE_TIMELINE_EVERY")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(6);
    w.grow_every = (grow > 0).then(|| Duration::from_secs(grow));
    // FAKE_TIMELINE_EVERY_MS=<ms>: grow that often instead (a busy session).
    if let Some(ms) = std::env::var("FAKE_TIMELINE_EVERY_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        w.grow_every = (ms > 0).then(|| Duration::from_millis(ms));
    }
    // FAKE_BIG=N: one more session, `marathon`, with N items shaped like a
    // long chair session, growing while watched (`SENATE_APP_PERF=session`).
    if let Some(n) = std::env::var("FAKE_BIG")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
    {
        common::marathon(&mut w, n);
        println!("marathon-1: {n} items");
    }
    // FAKE_WORKING=N: N more sessions, all working (the sidebar's marks).
    if let Some(n) = std::env::var("FAKE_WORKING")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
    {
        common::working_sessions(&mut w, n);
        println!("{n} working sessions");
    }
    // FAKE_STREAM=1: one more session, `stream`, whose reply arrives as a
    // token stream while watched.
    if std::env::var("FAKE_STREAM").is_ok_and(|v| v == "1") {
        common::streaming(&mut w);
        println!("stream-1: a streamed reply");
    }
    // FAKE_SECRETARY=<state>: the default secretary already there
    // (running, paused, ended, stopped, elsewhere); none by default.
    if let Ok(v) = std::env::var("FAKE_SECRETARY") {
        use senate_machine::ipc::DefaultSecretaryState as St;
        let state = match v.as_str() {
            "running" => St::Running,
            "paused" => St::Paused,
            "ended" => St::Ended,
            "stopped" => St::Stopped,
            "elsewhere" => St::Elsewhere,
            _ => St::NotRecorded,
        };
        common::seat_secretary(&mut w, state);
    }
    // FAKE_A2A=1: add two external A2A secretaries (`ios-bugfix-bot`,
    // `data-query-bot`) and sample threads on `office` for GUI preview.
    if std::env::var("FAKE_A2A").is_ok_and(|v| v == "1") {
        use chrono::{Duration as ChronoDuration, Utc};
        use senate_core::{CommitteeId, Kind, Seq, StatusState};
        use senate_machine::ipc::{A2aCard, A2aConnection, A2aSecretaryRow};

        let office = CommitteeId::new("office").unwrap();
        let now = Utc::now();
        w.sessions.a2a_secretaries = vec![
            A2aSecretaryRow {
                name: "ios-bugfix-bot".parse().unwrap(),
                session_id: "a2a:secretary-ios-bugfix-bot".into(),
                url: "https://dial.internal/a2a/ios-bugfix".into(),
                committees: vec![office.clone()],
                allowed_committees: vec!["ios-*".into(), "ios-bugfix".into()],
                connection: A2aConnection::Connected,
                error: None,
                restarts: 0,
                active_turns: 1,
                connected_at: Some(now - ChronoDuration::minutes(24)),
                on_desk: true,
                duty: Some("多项目 iOS Bugfix 总调度（查旧会话、按单隔离派发 Codex）".into()),
                card: Some(A2aCard {
                    name: "iOS Bugfix Dispatcher".into(),
                    description: "Routes iOS bug tickets across projects".into(),
                    skills: vec![
                        "triage-ios-bug".into(),
                        "dispatch-fix".into(),
                        "list-topics".into(),
                    ],
                }),
            },
            A2aSecretaryRow {
                name: "data-query-bot".parse().unwrap(),
                session_id: "a2a:secretary-data-query-bot".into(),
                url: "https://dial.internal/a2a/data-query".into(),
                committees: vec![office.clone()],
                allowed_committees: vec!["data-*".into()],
                connection: A2aConnection::Reconnecting,
                error: Some("upstream 503: retrying in 8s".into()),
                restarts: 2,
                active_turns: 0,
                connected_at: None,
                on_desk: true,
                duty: Some("取数机器人总调度（按话题隔离 SQL 与报表校验）".into()),
                card: Some(A2aCard {
                    name: "Data Query Router".into(),
                    description: "Multi-topic data query coordinator".into(),
                    skills: vec!["sql-query".into(), "list-topics".into()],
                }),
            },
        ];

        let mut t1 = common::suspended(
            801,
            "[Lama Ludo iOS] #BUG-4421 房间内切换语言后头像框闪烁（base: release/2.8.4）",
            "ios-bugfix-bot",
        );
        t1.kind = Kind::Request;
        t1.state = StatusState::Active;
        t1.answered = true;
        t1.triage = None;
        t1.reason = None;
        t1.updated = Seq(805);
        t1.since_ts = now - ChronoDuration::minutes(18);
        w.threads.push(t1);
        w.committee_of.insert(801, office.clone());

        let mut t2 = common::suspended(
            810,
            "[Lama Ludo iOS] #BUG-4435 支付回调弱网重试偶发双弹窗（base: main）",
            "ios-bugfix-bot",
        );
        t2.kind = Kind::Request;
        t2.state = StatusState::Processing;
        t2.answered = false;
        t2.triage = None;
        t2.reason = None;
        t2.updated = Seq(813);
        t2.since_ts = now - ChronoDuration::minutes(6);
        w.threads.push(t2);
        w.committee_of.insert(810, office.clone());

        println!("FAKE_A2A: 2 A2A secretaries + 2 office threads");
    }
    // FAKE_HISTORY=N: ended and stopped sessions in History (36 by default).
    let history = std::env::var("FAKE_HISTORY")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(36);
    common::history(&mut w, history);
    // FAKE_ARCHIVED=a,b: archived committees, for "Show archived" (two by
    // default; empty for none).
    let archived = std::env::var("FAKE_ARCHIVED").unwrap_or_else(|_| "launch-2025,old-docs".into());
    w.archived = archived
        .split(',')
        .filter(|c| !c.trim().is_empty())
        .filter_map(|c| senate_core::CommitteeId::new(c.trim()).ok())
        .collect();
    // FAKE_SAY_HOLD=1: notes said to a session are not delivered.
    w.hold_says = std::env::var("FAKE_SAY_HOLD").is_ok_and(|v| v == "1");
    let world = Arc::new(Mutex::new(w));
    let daemon = common::FakeDaemon::start_unproven(&socket, Arc::clone(&world));
    println!("fake daemon on {}", socket.display());
    let every_ms = |name: &str| {
        std::env::var(name)
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|ms| *ms > 0)
            .map(Duration::from_millis)
    };
    // FAKE_SESSIONS_EVERY_MS=<ms>: that often a hosted session did something
    // (each in turn) and the daemon says `sessions`, as it does on every hook
    // of every session: 50 is twenty busy agents' worth, to measure the app.
    if let Some(every) = every_ms("FAKE_SESSIONS_EVERY_MS") {
        let mut turn = 0;
        daemon.emit_every(every, move |w| {
            let rows = &mut w.sessions.rows;
            if !rows.is_empty() {
                turn = (turn + 1) % rows.len();
                rows[turn].last_activity = chrono::Utc::now();
            }
            WatchEvent::Sessions
        });
        println!("a sessions line every {} ms", every.as_millis());
    }
    // FAKE_INBOX_EVERY_MS=<ms>: that often the daemon says something was
    // delivered to `claude` on refund-v2 (its inbox and the docket are read
    // again; the threads are the same ones).
    if let Some(every) = every_ms("FAKE_INBOX_EVERY_MS") {
        let mut seq = 100_000;
        daemon.emit_every(every, move |_| {
            seq += 1;
            WatchEvent::Inbox {
                agent: common::path("claude"),
                committee: common::committee(),
                seq: senate_core::Seq(seq),
                kind: senate_core::Kind::Note,
            }
        });
        println!("an inbox line every {} ms", every.as_millis());
    }
    // FAKE_APPROVAL_EVERY=<s>: how often another approval arrives (0:
    // never, which the UI tests use so the lists hold still).
    let every = std::env::var("FAKE_APPROVAL_EVERY")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(20);
    let mut n = 8;
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            _ = tokio::time::sleep(Duration::from_secs(every.max(1))), if every > 0 => {
                let a = common::approval(&format!("019a-thread:{n}"));
                n += 1;
                world.lock().unwrap().approvals.push(a.clone());
                daemon.emit(WatchEvent::ApprovalRequested(Box::new(a)));
            }
        }
    }
    for r in daemon.requests() {
        println!("{}", serde_json::to_string(&r).unwrap());
    }
}
