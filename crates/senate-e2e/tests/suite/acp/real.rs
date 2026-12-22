//! Real ACP over a hosted PTY and temporary daemon with no model account.
use super::*;
use senate_bridge::{acp::state, state::Store};
use std::{fs, path::Path};
use tokio::process::Command;

const SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/suite/acp/agy.py");

fn locate(name: &str) -> String {
    std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
        .unwrap_or_else(|| panic!("missing {name}"))
        .to_string_lossy()
        .into_owned()
}

fn helper(root: &Path, role: &str) -> Command {
    let mut cmd = Command::new(locate("python3"));
    cmd.env_clear()
        .kill_on_drop(true)
        .current_dir(root)
        .args(["-I", SCRIPT, role])
        .arg(root);
    cmd
}

async fn decide(bench: &Bench, seat: &SpawnReply, decision: Decision) -> String {
    let approval = bench.wait_approval(&seat.session_id).await;
    let _: serde_json::Value = bench
        .laptop()
        .ipc(Request::ApproveSession {
            senator: "probe".parse().unwrap(),
            decision,
            notice: None,
        })
        .await;
    approval.id
}

async fn cleaned(bench: &Bench, seat: &SpawnReply, phase: &str, native: Option<&str>) {
    let root = bench.root.path();
    let store = Store::open(&bench.laptop().paths.state_db()).unwrap();
    let (logical, requested, pid): (String, Option<String>, u32) =
        serde_json::from_slice(&fs::read(root.join(format!("{phase}.binding"))).unwrap()).unwrap();
    assert_eq!(logical, seat.session_id);
    assert_eq!(requested.as_deref(), native);
    let exit = root.join(format!("{phase}.exit"));
    eventually("session and child exit", || {
        (!store
            .session(&logical)
            .unwrap()
            .is_some_and(|s| s.is_live())
            && exit.exists())
        .then_some(())
    })
    .await;
    assert_eq!(
        fs::read_to_string(exit).unwrap(),
        if phase == "new" { "0" } else { "-9" }
    );
    assert!(
        helper(root, "check")
            .arg(pid.to_string())
            .status()
            .await
            .unwrap()
            .success()
    );
    assert!(store.undelivered().unwrap().is_empty());
    bench.no_approvals().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires local agy, macOS sandbox-exec and Python 3"]
async fn isolated_agy_round_trip() {
    let bench = bench().await;
    let root = bench.root.path().canonicalize().unwrap();
    let agy = std::env::var("SENATE_TEST_AGY").unwrap_or_else(|_| locate("agy"));
    let mut gateway = helper(&root, "gateway")
        .arg(&agy)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut output = BufReader::new(gateway.stdout.take().unwrap()).lines();
    let first = output.next_line().await.unwrap().expect("gateway startup");
    let (port, version) = first.split_once(' ').unwrap();
    eprintln!("isolated agy {version}");
    assert!(version.starts_with("1."));
    let model = HostedModel::default().with_acp(AcpLaunch {
        command: vec![
            locate("python3"),
            "-I".into(),
            SCRIPT.into(),
            "agent".into(),
            root.to_string_lossy().into_owned(),
            agy,
            port.into(),
        ],
        require_resume: true,
        ..Default::default()
    });
    let seat = bench.spawn("probe", model).await;
    let paths = &bench.laptop().paths;
    let record = eventually("native session readiness", || {
        state::load(paths, &seat.session_id)
    })
    .await;
    assert!(record.load_session && record.launch.require_resume);
    let native = record.agent_session.unwrap();
    assert!(!native.is_empty());
    eprintln!("1–5 hosted, initialized, registered, created, MCP injected");
    bench.request(&seat, "Run the isolated probes").await;
    let first_id = decide(&bench, &seat, Decision::Allow).await;
    decide(&bench, &seat, Decision::Allow).await;
    bench
        .wait_timeline(&seat.session_id, &["verified-turn-2"])
        .await;
    let events = bench
        .world
        .hub()
        .read(&committee(), senate_core::Seq::ZERO, 100)
        .await
        .unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|e| e.from == Address::senator(&seat.senator)
                && e.kind == Kind::Note
                && e.body == "isolated ACP post")
            .count(),
        1
    );
    eprintln!(
        "6–13 discovered tools, allowed calls, verified nonce and Senate post, completed turn"
    );
    let senator: AliasName = "probe".parse().unwrap();
    let _: StopReply = bench
        .laptop()
        .ipc(Request::Stop {
            session: Default::default(),
            senator: senator.clone(),
            cleanup_worktree: false,
            force: false,
        })
        .await;
    cleaned(&bench, &seat, "new", None).await;
    let _: serde_json::Value = bench
        .laptop()
        .ipc(Request::Restore {
            session: Default::default(),
            senator,
            model: Default::default(),
        })
        .await;
    bench
        .world
        .wait_connected(seat.senator.as_str(), true)
        .await;
    assert_eq!(
        state::load(paths, &seat.session_id)
            .unwrap()
            .agent_session
            .as_ref(),
        Some(&native)
    );
    bench.request(&seat, "Run a fresh probe").await;
    let next_id = decide(&bench, &seat, Decision::Allow).await;
    assert_ne!(first_id, next_id);
    bench
        .wait_timeline(&seat.session_id, &["verified-turn-4"])
        .await;
    assert_ne!(
        fs::read(root.join("new")).unwrap(),
        fs::read(root.join("load")).unwrap()
    );
    eprintln!(
        "14–17 closed, strictly loaded same native session, reinjected MCP, verified second nonce"
    );
    bench.request(&seat, "Cancel this probe").await;
    let cancelled = decide(&bench, &seat, Decision::Cancel).await;
    bench
        .wait_timeline(&seat.session_id, &["Turn interrupted"])
        .await;
    assert!(
        bench
            .laptop()
            .try_ipc::<ApproveReply>(Request::Approve {
                id: cancelled,
                decision: Decision::Allow,
            })
            .await
            .is_err()
    );
    bench.request(&seat, "Interrupt this probe").await;
    bench.wait_approval(&seat.session_id).await;
    std::os::unix::net::UnixDatagram::unbound()
        .unwrap()
        .send_to(b"exit", root.join("interrupt"))
        .unwrap();
    cleaned(&bench, &seat, "load", Some(&native)).await;
    gateway.kill().await.unwrap();
    let mut calls = 0;
    let mut proofs = 0;
    while let Some(line) = output.next_line().await.unwrap() {
        calls += usize::from(line.starts_with("loopback model request"));
        proofs += usize::from(line.starts_with("verified function response"));
    }
    assert_eq!((calls, proofs), (7, 2));
    assert_eq!(
        fs::read_to_string(root.join("calls")).unwrap(),
        "new\nload\n"
    );
    eprintln!("18–20 cancelled pending approval, killed disposable agy, verified cleanup");
}
