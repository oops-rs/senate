//! `senate senator list --offline`, `senate senator cleanup --offline` and
//! `senate committee bots` act on the Senate the machine serves, through its
//! daemon: under a parent that is the machine's own Senate, never the one
//! above; on a machine of a remote Senate, that server.
//!
//! Real daemon, real servers and the real command: nothing here is a mock.
//! The Senate above is the real `acme`, reached through a loopback relay
//! that writes down every request line that gets to it.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use common::*;
use senate_bridge::ipc::{Registration, Request, RosterCommittee};
use senate_core::{CommitteeSeatAction, CommitteeSeatChange, Event, Locale};
use std::io::{Read as _, Write as _};
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

const CLI: &str = env!("CARGO_BIN_EXE_senate-e2e-cli");

/// What the confirmation asks, in English.
const PROMPT: &str = "or press Enter to cancel";

/// A Senate behind a loopback relay: its address, and the request line of
/// every HTTP request that reached it through the relay.
pub(crate) struct Relay {
    pub(crate) url: String,
    lines: Arc<Mutex<Vec<String>>>,
}

impl Relay {
    pub(crate) async fn to(upstream: &str) -> Self {
        let upstream = upstream
            .trim_start_matches("http://")
            .trim_end_matches('/')
            .to_owned();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let lines = Arc::new(Mutex::new(Vec::new()));
        let seen = lines.clone();
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let (upstream, seen) = (upstream.clone(), seen.clone());
                tokio::spawn(async move {
                    let Ok(server) = tokio::net::TcpStream::connect(&upstream).await else {
                        return;
                    };
                    let (mut from_client, mut to_client) = client.into_split();
                    let (mut from_server, mut to_server) = server.into_split();
                    let down = tokio::spawn(async move {
                        let _ = tokio::io::copy(&mut from_server, &mut to_client).await;
                    });
                    let (mut pending, mut buf) = (Vec::new(), [0u8; 8192]);
                    loop {
                        let n = match from_client.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };
                        pending.extend_from_slice(&buf[..n]);
                        while let Some(end) = pending.windows(2).position(|w| w == b"\r\n") {
                            let line: Vec<u8> = pending.drain(..end + 2).collect();
                            let line = String::from_utf8_lossy(&line[..end]).into_owned();
                            if line.ends_with(" HTTP/1.1") && line.split(' ').count() == 3 {
                                seen.lock().unwrap().push(line);
                            }
                        }
                        if to_server.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                    }
                    let _ = to_server.shutdown().await;
                    let _ = down.await;
                });
            }
        });
        Self { url, lines }
    }

    pub(crate) fn lines(&self) -> Vec<String> {
        self.lines.lock().unwrap().clone()
    }
}

/// `senate <args>` as the person runs it in a terminal of their own: on a
/// PTY (`script`), and not below this test's process, where the daemon
/// lives (its guard refuses a caller there). The outer shell has exited
/// before anything is typed, so what the command asks after the answer
/// comes from no process below the test. `answer` is typed once the
/// confirmation shows. The exit code and what the terminal showed.
fn on_a_terminal(home: &Path, root: &Path, args: &[&str], answer: Option<&str>) -> (i32, String) {
    let quote = |s: &str| format!("'{}'", s.replace('\'', r"'\''"));
    let line = std::iter::once(CLI)
        .chain(args.iter().copied())
        .map(quote)
        .collect::<Vec<_>>()
        .join(" ");
    // util-linux `script` takes the command with -c; BSD `script` after the file.
    let script = if cfg!(target_os = "linux") {
        r#"exec 3<&0; ( exec /usr/bin/script -q -c "$SENATE_E2E_LINE" /dev/null <&3 3<&- ) &"#
    } else {
        r#"exec 3<&0; ( exec /usr/bin/script -q /dev/null /bin/sh -c "$SENATE_E2E_LINE" <&3 3<&- ) &"#
    };
    let mut cmd = std::process::Command::new("/bin/sh");
    senate_bridge::testenv::isolate(&mut cmd, root);
    let mut shell = cmd
        .env("HOME", root)
        .env("SENATE_HOME", home)
        .env("TERM", "dumb")
        .env("SENATE_E2E_LINE", format!(r#"{line}; echo "[exit $?]""#))
        .current_dir(root)
        .arg("-c")
        .arg(script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = shell.stdin.take().unwrap();
    let mut stdout = shell.stdout.take().unwrap();
    assert!(shell.wait().unwrap().success());
    let (chunks, read) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n) = stdout.read(&mut buf) {
            if n == 0 || chunks.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let (mut shown, mut answer) = (Vec::new(), answer);
    loop {
        match read.recv_timeout(Duration::from_secs(60)) {
            Ok(chunk) => shown.extend(chunk),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => panic!(
                "senate {args:?} stalled:\n{}",
                String::from_utf8_lossy(&shown)
            ),
        }
        if let Some(typed) = answer
            && String::from_utf8_lossy(&shown).contains(PROMPT)
        {
            stdin.write_all(format!("{typed}\n").as_bytes()).unwrap();
            answer = None;
        }
    }
    drop(stdin);
    let shown = String::from_utf8_lossy(&shown).replace('\r', "");
    let code = shown
        .rsplit_once("[exit ")
        .and_then(|(_, rest)| rest.split(']').next()?.parse().ok())
        .unwrap_or_else(|| panic!("senate {args:?} did not finish:\n{shown}"));
    (code, shown)
}

/// [`on_a_terminal`], which must succeed: what it showed.
pub(crate) fn senate(home: &Path, root: &Path, args: &[&str], answer: Option<&str>) -> String {
    let (code, shown) = tokio::task::block_in_place(|| on_a_terminal(home, root, args, answer));
    assert_eq!(code, 0, "senate {args:?}\n{shown}");
    shown
}

/// The unseats in a log: (senator, by).
fn unseats(events: &[Event]) -> Vec<(String, String)> {
    events
        .iter()
        .filter_map(CommitteeSeatChange::of)
        .filter(|c| c.action == CommitteeSeatAction::Unseat)
        .map(|c| (c.senator.to_string(), c.by.to_string()))
        .collect()
}

/// The senators seated on the committee, as the machine's daemon lists them.
async fn members(laptop: &Laptop) -> Vec<String> {
    let roster: Vec<RosterCommittee> = laptop.ipc(Request::Roster).await;
    roster
        .into_iter()
        .find(|row| row.committee == committee())
        .map(|row| {
            row.members
                .into_iter()
                .map(|m| m.senator.to_string())
                .collect()
        })
        .unwrap_or_default()
}

/// codex-live and codex-dead join on `laptop`; codex-dead's session ends.
/// The fake app-server they run on, to keep while they are asked of it.
async fn one_live_one_gone(
    laptop: &Laptop,
    connected: impl AsyncFn(&str, bool),
) -> fake_codex::FakeCodex {
    let codex = laptop.codex_app_server();
    for id in ["live", "dead"] {
        codex.idle(id);
        laptop.codex_start_with_identity(id, true).await.unwrap();
        connected(&format!("codex-{id}"), true).await;
    }
    laptop.codex_end("dead").await;
    connected("codex-dead", false).await;
    codex
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn under_a_parent_the_machines_own_senate_is_read_and_cleaned_and_the_parent_never_asked() {
    let world = team_above().await;
    let parent = Relay::to(&world.server_url()).await;
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let mut desk = Desk::new(
        dir.path(),
        "alice",
        Locale::En,
        &format!(
            "server_url = \"{}\"\ntoken = \"tok-alice\"\n\n[local]\n",
            parent.url
        ),
    );
    desk.start().await;
    // A parent-child machine indeed: its Senate is registered above, through the relay.
    assert_eq!(
        desk.wait_registration().await.registration,
        Registration::Registered
    );
    assert!(!parent.lines().is_empty());
    let _codex = one_live_one_gone(&desk, async |agent, on| {
        desk.wait_connected(agent, on).await
    })
    .await;
    let (home, root, c) = (
        desk.paths.home().to_path_buf(),
        desk.home.clone(),
        committee(),
    );
    let c = c.as_str();

    let listed = senate(
        &home,
        &root,
        &["senator", "list", "--offline", "--committee", c],
        None,
    );
    assert!(
        listed.contains(&format!("{c} · offline seats 1")),
        "{listed}"
    );
    assert!(
        listed.contains("codex-dead") && !listed.contains("codex-live"),
        "{listed}"
    );

    let json = senate(
        &home,
        &root,
        &["senator", "list", "--offline", "--committee", c, "--json"],
        None,
    );
    assert!(json.contains("\"agent\": \"codex-dead\""), "{json}");

    let bots = senate(&home, &root, &["committee", "bots", c], None);
    assert!(bots.contains(&format!("{c} · bot seats 0")), "{bots}");

    let preview = senate(
        &home,
        &root,
        &["senator", "cleanup", "--offline", "--committee", c],
        None,
    );
    assert!(preview.contains("Preview only."), "{preview}");
    assert_eq!(unseats(&desk.events_of(&committee()).await), []);

    let applied = senate(
        &home,
        &root,
        &[
            "senator",
            "cleanup",
            "--offline",
            "--committee",
            c,
            "--apply",
        ],
        Some(c),
    );
    assert!(applied.contains("Removed codex-dead"), "{applied}");

    // Unseated in alice's own Senate, by alice, and only codex-dead.
    assert_eq!(
        unseats(&desk.events_of(&committee()).await),
        [("codex-dead".into(), "alice".into())]
    );
    assert_eq!(members(&desk).await, ["codex-live"]);

    // The Senate above was never asked for presence, bots or a seat change.
    let asked_above = parent.lines();
    let reached: Vec<&String> = asked_above
        .iter()
        .filter(|line| {
            line.contains("/presence")
                || line.contains("/bot-seats")
                || line.contains("/committee-aliases")
                || (line.starts_with("PUT ") && line.contains("/seat "))
        })
        .collect();
    assert_eq!(reached, Vec::<&String>::new(), "{asked_above:#?}");
    assert_eq!(unseats(&world.events().await), []);

    desk.stop().await;
    world.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn on_a_machine_of_a_remote_senate_the_commands_reach_its_server_through_the_daemon() {
    let world = Setup::new().start().await;
    let mut alice = world.laptop("alice");
    // Its senate.toml names no server and holds no token: only the daemon
    // (given both) can reach the Senate.
    let toml = std::fs::read_to_string(alice.paths.config()).unwrap();
    assert!(
        !toml.contains("server_url") && !toml.contains("token"),
        "{toml}"
    );
    std::fs::write(alice.paths.config(), format!("locale = \"en\"\n{toml}")).unwrap();
    alice.open().await;
    let _codex = one_live_one_gone(&alice, async |agent, on| {
        world.wait_connected(agent, on).await
    })
    .await;
    let (home, root, c) = (
        alice.paths.home().to_path_buf(),
        alice.home.clone(),
        committee(),
    );
    let c = c.as_str();

    let listed = senate(
        &home,
        &root,
        &["senator", "list", "--offline", "--committee", c],
        None,
    );
    assert!(
        listed.contains(&format!("{c} · offline seats 1")),
        "{listed}"
    );
    assert!(listed.contains("codex-dead"), "{listed}");
    let bots = senate(&home, &root, &["committee", "bots", c], None);
    assert!(bots.contains(&format!("{c} · bot seats 0")), "{bots}");

    // A mistyped committee cancels: nothing is unseated.
    let cancelled = senate(
        &home,
        &root,
        &[
            "senator",
            "cleanup",
            "--offline",
            "--committee",
            c,
            "--apply",
        ],
        Some("refund"),
    );
    assert!(cancelled.contains("Cancelled"), "{cancelled}");
    assert_eq!(unseats(&world.events().await), []);

    let applied = senate(
        &home,
        &root,
        &[
            "senator",
            "cleanup",
            "--offline",
            "--committee",
            c,
            "--apply",
        ],
        Some(c),
    );
    assert!(applied.contains("Removed codex-dead"), "{applied}");
    assert_eq!(
        unseats(&world.events().await),
        [("codex-dead".into(), "alice".into())]
    );
    assert_eq!(members(&alice).await, ["codex-live"]);

    alice.close().await;
    world.stop().await;
}
