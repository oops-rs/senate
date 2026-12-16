//! Real CLI and a fixture IPC server returning Senate's own context projection.
#![cfg(unix)]
use senate_machine::{
    agent::AgentSource,
    context::*,
    session::{Runtime, Session, SessionState},
    testenv,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

#[tokio::test]
async fn cli_context_current_named_history_and_json() -> anyhow::Result<()> {
    let Some(profile) = std::env::var_os("CONTEXT_FIXTURE_CHILD") else {
        let home = testenv::short_tempdir()?;
        let root = home.path();
        std::fs::create_dir(root.join("sessions"))?;
        let mut child = std::process::Command::new(std::env::current_exe()?);
        testenv::isolate(&mut child, root);
        let status = child
            .env("CONTEXT_FIXTURE_CHILD", root)
            .env("CODEX_HOME", root)
            .env("HOME", root)
            .env("TMPDIR", root)
            .args([
                "--exact",
                "cli_context_current_named_history_and_json",
                "--nocapture",
            ])
            .status()?;
        anyhow::ensure!(status.success(), "isolated context CLI fixture failed");
        return Ok(());
    };
    for key in [testenv::CONFINE_ENV, "CODEX_HOME", "HOME", "TMPDIR"] {
        anyhow::ensure!(
            std::env::var_os(key).as_ref() == Some(&profile),
            "unconfined context fixture"
        );
    }
    let root = std::path::Path::new(&profile);
    let secret = uuid::Uuid::new_v4().to_string();
    let sessions = tempfile::tempdir_in(root.join("sessions"))?;
    let path = sessions.path().join("private.jsonl");
    let rows = [
        json!({"type":"session_meta","payload":{"id":"demo"}}),
        json!({"type":"event_msg","payload":{"type":"token_count","info":{
            "total_token_usage":{"input_tokens":50,"output_tokens":5},"last_token_usage":{"input_tokens":50,"output_tokens":5}}}}),
        json!({"type":"compacted","payload":{"message":secret}}),
    ];
    std::fs::write(
        &path,
        rows.iter().map(|v| format!("{v}\n")).collect::<String>(),
    )?;
    let now = chrono::Utc::now();
    let s = Session {
        session_id: "demo".into(),
        runtime: Runtime::Codex,
        incarnation: 1,
        cwd: root.into(),
        agent: "demo".parse()?,
        agent_source: AgentSource::Session,
        git_root: None,
        branch: None,
        inferred_committee: None,
        committee_source: None,
        joined_committee: None,
        socket: None,
        token: None,
        claude_pid: None,
        transcript_path: Some(path.display().to_string()),
        state: SessionState::Live,
        started_at: now,
        last_seen: now,
        socket_ok: None,
    };
    let listener = tokio::net::UnixListener::bind(root.join("bridge.sock"))?;
    for args in [
        &[][..],
        &[], // Repeat the same query after the first process and index open.
        &["demo", "--history", "--window", "2", "--window", "5"],
        &["chair"],
        &["project::chair", "--json"],
        &["project::reviewer"],
        &["--history"],
        &["--json"],
        &["team::chair", "--json"],
    ] {
        let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_senate"));
        testenv::isolate_async(&mut cmd, root);
        cmd.env("SENATE_HOME", root)
            .env("HOME", root)
            .current_dir(root)
            .arg("context")
            .args(args)
            .kill_on_drop(true);
        let started = std::time::Instant::now();
        let child = tokio::spawn(async move { cmd.output().await });
        for op in ["caller_session", "session_context"] {
            let (socket, _) =
                tokio::time::timeout(std::time::Duration::from_secs(10), listener.accept())
                    .await??;
            if op == "caller_session" {
                eprintln!("CLI to first IPC {:?}", started.elapsed());
            }
            let mut reader = BufReader::new(socket);
            let mut line = String::new();
            reader.read_line(&mut line).await?;
            let req: Value = serde_json::from_str(&line)?;
            assert_eq!(req["op"], op);
            let data = if op == "caller_session" {
                json!({"session_id":"demo","senator":"demo","committee":"team"})
            } else {
                assert_eq!(req["session"]["session_id"], "demo");
                assert_eq!(
                    req["target"],
                    json!(args.first().filter(|arg| !arg.starts_with("--")))
                );
                let history = args.contains(&"--history");
                assert_eq!(req["history"], history);
                if args.contains(&"--window") {
                    assert_eq!(req["windows"], json!([2, 5]));
                }
                serde_json::to_value(observe_session(
                    root,
                    &s,
                    RefreshOptions {
                        config: Default::default(),
                        seat: Default::default(),
                        limits: Default::default(),
                        max_batches: 1,
                        include_history: history,
                        requested_windows: if args.contains(&"--window") {
                            &[2, 5]
                        } else {
                            &[]
                        },
                        now,
                    },
                    || false,
                )?)?
            };
            reader
                .write_all(format!("{}\n", json!({"ok":true,"result":data})).as_bytes())
                .await?;
        }
        let output = child.await??;
        eprintln!("CLI and fixture query {:?}", started.elapsed());
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let body = String::from_utf8(output.stdout)?;
        assert!(!body.contains(&secret) && !body.contains("private.jsonl"));
        println!("senate context {}\n{body}", args.join(" "));
        if args.contains(&"--json") {
            let report: SessionContextReport = serde_json::from_str(&body)?;
            assert_eq!(report.requests.observed_requests, 1);
            assert_eq!(report.compaction.semantic_compactions, 1);
        } else {
            assert!(body.contains("Context: Unknown"));
            assert_eq!(body.contains("WINDOW"), args.contains(&"--history"));
        }
    }
    Ok(())
}
