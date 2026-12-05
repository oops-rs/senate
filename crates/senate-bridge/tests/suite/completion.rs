#![allow(clippy::unwrap_used)]
use senate_bridge::testenv;
use serde_json::json;
use std::{
    path::Path,
    time::{Duration, Instant},
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const BIN: &str = env!("CARGO_BIN_EXE_senate");

async fn complete(home: &Path, shell: &str, words: &[&str]) -> String {
    let mut cmd = tokio::process::Command::new(BIN);
    testenv::isolate_async(&mut cmd, home);
    let out = tokio::time::timeout(
        Duration::from_secs(2),
        cmd.env("SENATE_HOME", home)
            .env("SENATE_COMPLETE", shell)
            .env("_CLAP_COMPLETE_INDEX", (words.len() - 1).to_string())
            .env("_CLAP_IFS", "\n")
            .arg("--")
            .args(words)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

#[tokio::test]
async fn bash_zsh_and_fish_complete_the_same_cli_and_live_choices() {
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let paired = home.path().join("remote/machines");
    std::fs::create_dir_all(&paired).unwrap();
    std::fs::write(paired.join("wyak.json"), "{}").unwrap();
    let listener = tokio::net::UnixListener::bind(home.path().join("bridge.sock")).unwrap();
    let daemon = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let mut socket = BufReader::new(socket);
            let mut line = String::new();
            socket.read_line(&mut line).await.unwrap();
            let req: serde_json::Value = serde_json::from_str(&line).unwrap();
            let payload = match req["op"].as_str().unwrap() {
                "session_role_names" => json!(["webway::chair", "secretary", "speaker"]),
                "session_history" => json!({"rows": []}),
                "sessions" => json!({"rows": [{
                    "host_id":"01ARZ3NDEKTSV4RRFFQ69G5FAV","session_id":"test-session",
                    "primary":"claude-aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
                    "alias":"reviewer","committee":"webway",
                    "runtime":"claude","dir":"/work","state":"stopped","tty":"/tmp/host"
                }]}),
                "roster" => {
                    json!([{"committee":"webway","chair":"remote-member","chair_display_name":"remote-member",
                                     "chair_live":true,"members":[{"senator":"remote-member","display_name":"remote-member","active":true}],"pending":0}])
                }
                "aliases" => json!({"scoped":{"webway":{"reviewer":"remote-member"}}}),
                "archived_committees" => json!(["old-project"]),
                "committee_threads" => {
                    assert_eq!(req["committee"], "webway");
                    json!({"rows":[{"committee":"webway","root":42,"title":"Review scope","kind":"request",
                        "opener":"speaker","addressees":[],"state":"active","last_seq":49}],"next_cursor":null})
                }
                "conference_list" => {
                    json!({"conferences":[{"id":"conf-design","topic":"Design review","convener":"speaker","state":"convening","seats":[],"floor":{"round":0,"agent_hops_remaining":1},"created_at":"2026-01-01T00:00:00Z"}]})
                }
                "inbox" => json!({"committee":"webway","agents":[],"person":"bob","threads":[]}),
                "profiles" => {
                    json!({"review":{"runtime":"codex","note":"review","model":"test-model"}})
                }
                op => panic!("unexpected completion request: {op}"),
            };
            let mut reply = serde_json::to_vec(&json!({"ok":true,"result":payload})).unwrap();
            reply.push(b'\n');
            socket.write_all(&reply).await.unwrap();
        }
    });
    for shell in ["bash", "zsh", "fish"] {
        for (words, expected) in [
            (vec!["senate", "wat"], "watch"),
            (vec!["senate", "watch", "--committee", "web"], "webway"),
            (vec!["senate", "watch", "--machine", "w"], "wyak"),
        ] {
            assert!(
                complete(home.path(), shell, &words)
                    .await
                    .contains(expected)
            );
        }
        assert!(
            complete(
                home.path(),
                shell,
                &["senate", "session", "list", "--machine", "w"]
            )
            .await
            .contains("wyak")
        );
        assert!(
            complete(home.path(), shell, &["senate", "spa"])
                .await
                .contains("spawn")
        );
        assert!(
            complete(home.path(), shell, &["senate", "spawn", "co"])
                .await
                .contains("codex")
        );
        assert!(
            complete(home.path(), shell, &["senate", "spawn", "codex", "--att"])
                .await
                .contains("--attach")
        );
        let codex = complete(
            home.path(),
            shell,
            &["senate", "spawn", "codex", "--effort", ""],
        )
        .await;
        assert!(
            codex.contains("xhigh") && !codex.contains("max") && !codex.contains("none"),
            "{codex}"
        );
        let claude = complete(
            home.path(),
            shell,
            &["senate", "spawn", "claude", "--effort", "m"],
        )
        .await;
        assert!(claude.contains("max"), "{claude}");
        let approve = complete(home.path(), shell, &["senate", "session", "approve", "--"]).await;
        for flag in ["--once", "--always", "--deny"] {
            assert!(approve.contains(flag), "{approve}");
        }
        for args in [
            vec!["senate", "stop", "webway::"],
            vec!["senate", "sessions", "stop", "webway::"],
            vec!["senate", "attach", "webway::"],
            vec!["senate", "session", "restart", "webway::"],
            vec!["senate", "restore", "webway::"],
            vec!["senate", "session", "stop", "webway::"],
            vec!["senate", "session", "pause", "webway::"],
            vec!["senate", "session", "resume", "webway::"],
            vec!["senate", "session", "approve", "webway::"],
            vec!["senate", "session", "replace", "webway::"],
        ] {
            let names = complete(home.path(), shell, &args)
                .await
                .replace("\\:", ":");
            assert!(
                names.contains("webway::reviewer") && names.contains("webway::chair"),
                "{shell} {args:?}: {names}"
            );
        }
        let primary = "webway::claude-aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
        let wire = complete(home.path(), shell, &["senate", "stop", "webway::cl"]).await;
        match shell {
            "bash" => assert_eq!(wire, primary),
            "zsh" => assert_eq!(
                wire,
                format!("{}:claude · stopped", primary.replace(':', "\\:"))
            ),
            _ => assert_eq!(wire, format!("{primary}\tclaude · stopped\n")),
        }
        for command in ["ask", "tell", "request"] {
            let names = complete(home.path(), shell, &["senate", command, "webway::"])
                .await
                .replace("\\:", ":");
            for target in ["chair", "speaker", "reviewer", "remote-member"] {
                assert!(
                    names.contains(&format!("webway::{target}")),
                    "{command} {shell}: {names}"
                );
            }
        }
        for (words, expected) in [
            (vec!["alias", "r"], "rm"),
            (vec!["sessions", "st"], "stop"),
            (
                vec!["open", "session/webway::r"],
                "session/webway::reviewer",
            ),
            (vec!["app", "open", "thread/webway/4"], "thread/webway/42"),
            (vec!["thread", "conference", "show", "conf-"], "conf-design"),
            (vec!["session", "acp", "--agent", "open"], "opencode"),
            (vec!["alias", "rm", "webway::r"], "webway::reviewer"),
            (vec!["senator", "unalias", "webway::r"], "webway::reviewer"),
            (vec!["alias", "webway::r"], "webway::reviewer"),
            (
                vec!["senator", "alias", "fresh", "--session", "test-"],
                "test-session",
            ),
            (
                vec!["senator", "duty", "triage", "--session", "test-"],
                "test-session",
            ),
            (
                vec!["senator", "seat", "--committee", "webway", "remo"],
                "remote-member",
            ),
            (
                vec!["desk", "secretary", "appoint", "--session", "test-"],
                "test-session",
            ),
            (vec!["open", "committee/web"], "committee/webway"),
            (vec!["where", "--a"], "--all"),
            (vec!["leave", "--a"], "--alias"),
            (vec!["committee", "unarchive", "old-"], "old-project"),
            (vec!["thread", "show", "--committee", "webway", "4"], "42"),
            (vec!["thread", "--committee", "webway", "4"], "42"),
            (vec!["reply", "--committee=webway", "4"], "42"),
            (vec!["spawn", "codex", "--model", "test-"], "test-model"),
            (vec!["restore", "webway::reviewer", "--effort", "m"], "max"),
        ] {
            let words: Vec<_> = ["senate"].into_iter().chain(words).collect();
            let values = complete(home.path(), shell, &words)
                .await
                .replace("\\:", ":");
            assert!(values.contains(expected), "{shell} {words:?}: {values}");
        }
        let show = complete(
            home.path(),
            shell,
            &["senate", "session", "show", "webway::"],
        )
        .await
        .replace("\\:", ":");
        assert!(show.contains("webway::chair"), "{shell}: {show}");
        assert!(
            complete(home.path(), shell, &["senate", "join", "web"])
                .await
                .contains("webway")
        );
        assert!(
            complete(
                home.path(),
                shell,
                &["senate", "spawn", "--committee", "web"]
            )
            .await
            .contains("webway")
        );
        assert!(
            complete(home.path(), shell, &["senate", "spawn", "--profile", "rev"])
                .await
                .contains("review")
        );
    }
    sourced_adapters(home.path()).await;
    daemon.abort();
}

// Exercise the sourced adapters as well as their on-wire formats. Bash 3
// supplies one COMP_WORD, while Bash 4+ can split it at each word break.
async fn sourced_adapters(home: &Path) {
    let bin_dir = Path::new(BIN).parent().unwrap();
    let paths = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(
        std::iter::once(bin_dir.to_owned()).chain(std::env::split_paths(&paths)),
    )
    .unwrap();
    let bash = r#"
        eval "$(senate setup completions bash)"
        eval "$(senate setup completions bash)"
        spec=$(complete -p senate)
        func=${spec#* -F }
        func=${func%% *}
        COMP_LINE='senate stop webway::ch'; COMP_POINT=${#COMP_LINE}
        COMP_WORDS=(senate stop webway :: ch); COMP_CWORD=4
        "$func" senate ch ::
        [[ ${COMPREPLY[*]} == chair ]] || exit 1
        COMP_WORDS=(senate stop webway::ch); COMP_CWORD=2
        "$func" senate ch stop
        [[ ${COMPREPLY[*]} == chair ]] || exit 2
        COMP_LINE='senate session stop webway::'; COMP_POINT=${#COMP_LINE}
        COMP_WORDS=(senate session stop webway ::); COMP_CWORD=4
        "$func" senate '' ::
        [[ " ${COMPREPLY[*]} " == *' chair '* ]] || exit 3
        COMP_LINE='senate ask --committee=webway webway::r'; COMP_POINT=${#COMP_LINE}
        COMP_WORDS=(senate ask --committee = webway webway :: r); COMP_CWORD=7
        "$func" senate r ::
        [[ " ${COMPREPLY[*]} " == *' reviewer '* ]] || exit 4
    "#;
    let fish = r#"
        senate setup completions fish | source
        senate setup completions fish | source
        test (complete -c senate | string match '*SENATE_COMPLETE*' | count) -eq 1; or exit 1
        complete -C 'senate stop webway::ch' | string match -rq '^webway::chair(\t|$)'
    "#;
    for (shell, flags, script) in [
        ("bash", &["--noprofile", "--norc"][..], bash),
        ("fish", &["--no-config"][..], fish),
    ] {
        let mut cmd = tokio::process::Command::new(shell);
        testenv::isolate_async(&mut cmd, home);
        let output = cmd
            .env("HOME", home)
            .env("SENATE_HOME", home)
            .env("PATH", &path)
            .args(flags)
            .args(["-c", script])
            .output()
            .await;
        if output
            .as_ref()
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        {
            continue;
        }
        let out = output.unwrap();
        assert!(
            out.status.success(),
            "{shell} {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[tokio::test]
async fn completion_timeout_is_silent() {
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let listener = tokio::net::UnixListener::bind(home.path().join("bridge.sock")).unwrap();
    for shell in ["zsh", "bash", "fish"] {
        let started = Instant::now();
        let (out, socket) = tokio::join!(
            complete(home.path(), shell, &["senate", "attach", "not-a-session"]),
            tokio::time::timeout(Duration::from_secs(1), listener.accept()),
        );
        // Keep the accepted connection open without replying.
        drop(socket.unwrap().unwrap());
        assert_eq!(out, "");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "{shell}: {:?}",
            started.elapsed()
        );
    }
}

#[tokio::test]
async fn subcommand_and_static_value_completion_works_without_a_daemon() {
    let home = tempfile::tempdir_in("/tmp").unwrap();
    for (group, prefix, expected) in [
        ("committee", "un", "unarchive"),
        ("thread", "con", "conference"),
        ("session", "re", "restart"),
        ("senator", "du", "duty"),
        ("desk", "sec", "secretary"),
        ("app", "op", "open"),
        ("setup", "comp", "completions"),
    ] {
        let values = complete(home.path(), "bash", &["senate", group, prefix]).await;
        assert!(values.lines().any(|v| v == expected), "{group}: {values}");
    }
    for (args, flag) in [
        (vec!["senate", "spawn", "--work"], "--worktree"),
        (vec!["senate", "session", "start", "--bas"], "--base"),
        (vec!["senate", "session", "start", "--bran"], "--branch"),
        (vec!["senate", "stop", "--cleanup"], "--cleanup-worktree"),
    ] {
        let values = complete(home.path(), "bash", &args).await;
        assert!(values.lines().any(|row| row == flag), "{args:?}: {values}");
    }
    for group in ["thread", "inbox"] {
        let list = complete(home.path(), "bash", &["senate", group, ""]).await;
        assert!(
            list.lines().any(|v| v == "close") && list.lines().any(|v| v == "archive"),
            "{list}"
        );
    }
    for shell in ["bash", "zsh", "fish"] {
        assert_eq!(
            complete(home.path(), shell, &["senate", "stop", "webway::"]).await,
            ""
        );
        assert!(
            complete(home.path(), shell, &["senate", "ask", "spe"])
                .await
                .contains("speaker")
        );
    }
}
