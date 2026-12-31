//! `senate update` as a person runs it, against a release server on
//! localhost. The `senate` that updates itself is a copy of this build in a
//! temp directory, so the copy (never the test's own binary) is replaced.
//! The service manager is a script and the daemon is the test itself: the
//! real ones are never asked.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use senate_bridge::ipc::{MachinesReply, Reply, Request, SessionsReply};
use senate_bridge::update::{
    ArchiveKind, Target, UpdateApplyReply, UpdatePhase, UpdateStateRecord,
};
use senate_bridge::{Paths, service, testenv};
use senate_core::Locale;
use serde_json::Value;
use sha2::{Digest, Sha256};

const BIN: &str = env!("CARGO_BIN_EXE_senate");
const THIS: &str = env!("CARGO_PKG_VERSION");
/// What the daemon runs before an update.
const BEFORE: &str = "0.36.0";

/// `exe update <args>`, isolated, with releases from `base`.
fn update_command(exe: &Path, home: &Path, base: &str, args: &[&str]) -> Command {
    let mut cmd = Command::new(exe);
    testenv::isolate(&mut cmd, home);
    cmd.env("HOME", home)
        .env("SENATE_HOME", home.join("senate"))
        .env("SENATE_DOWNLOAD_BASE_URL", base)
        .env_remove("SENATE_REPO")
        .env_remove("HOMEBREW_CELLAR")
        .arg("update")
        .args(args);
    cmd
}

fn update(exe: &Path, home: &Path, base: &str, args: &[&str]) -> Output {
    update_command(exe, home, base, args).output().unwrap()
}

fn json(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

/// A release's assets as the release workflow packs them for `target`:
/// `senate` and `senated` that are shell scripts saying their name.
fn release(tag: &str, target: Target) -> (String, Vec<u8>, String) {
    let says = |bin: &str| format!("echo {bin} {tag}");
    release_of(tag, target, &says("senate"), &says("senated"))
}

/// [`release`], with these scripts as its `senate` and `senated`.
fn release_of(tag: &str, target: Target, senate: &str, senated: &str) -> (String, Vec<u8>, String) {
    assert_eq!(target.archive, ArchiveKind::TarGz);
    let stem = format!("senate-{tag}-{}", target.triple);
    let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::fast(),
    ));
    for (bin, body) in [("senate", senate), ("senated", senated)] {
        let body = format!("#!/bin/sh\n{body}\n");
        let mut header = tar::Header::new_gnu();
        header.set_size(body.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        builder
            .append_data(&mut header, format!("{stem}/{bin}"), body.as_bytes())
            .unwrap();
    }
    let archive = builder.into_inner().unwrap().finish().unwrap();
    let name = format!("{stem}.tar.gz");
    let sums = format!("{}  {name}\n", hex::encode(Sha256::digest(&archive)));
    (name, archive, sums)
}

/// Serve `files` at `/<name>`; the base URL.
async fn serve(files: Vec<(String, Vec<u8>)>) -> (String, tokio::task::JoinHandle<()>) {
    use axum::extract::Path as UrlPath;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    let files = std::sync::Arc::new(files);
    let app = axum::Router::new().route(
        "/{*file}",
        axum::routing::get(move |UrlPath(file): UrlPath<String>| {
            let files = files.clone();
            async move {
                match files.iter().find(|(name, _)| *name == file) {
                    Some((_, body)) => body.clone().into_response(),
                    None => StatusCode::NOT_FOUND.into_response(),
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (url, task)
}

/// A copy of this build's `senate` alone in a new directory.
fn copied_senate(dir: &Path) -> PathBuf {
    let exe = dir.join("senate");
    std::fs::copy(BIN, &exe).unwrap();
    std::fs::write(dir.join("senated"), b"old senated").unwrap();
    exe
}

#[test]
fn check_and_dry_run_change_nothing_and_report_json() {
    let home = tempfile::tempdir().unwrap();
    let bin = tempfile::tempdir().unwrap();
    let exe = copied_senate(bin.path());
    let base = "http://127.0.0.1:9/mirror";
    let current = THIS;

    let newer = json(&update(
        &exe,
        home.path(),
        base,
        &["--check", "--version", "99.0.0", "--json"],
    ));
    assert_eq!(newer["status"], "update_available");
    assert_eq!(newer["current_version"], current);
    assert_eq!(newer["tag"], "v99.0.0");

    let same = json(&update(
        &exe,
        home.path(),
        base,
        &["--check", "--version", &format!("v{current}"), "--json"],
    ));
    assert_eq!(same["status"], "up_to_date");
    assert_eq!(same["update_available"], false);

    let dry = json(&update(
        &exe,
        home.path(),
        base,
        &["--dry-run", "--version", "v99.0.0", "--json"],
    ));
    let target = Target::current(Locale::En).unwrap();
    assert_eq!(dry["status"], "dry_run");
    assert_eq!(dry["target"], target.triple);
    assert_eq!(
        dry["archive_url"],
        format!("{base}/senate-v99.0.0-{}.tar.gz", target.triple)
    );
    assert_eq!(dry["checksums_url"], format!("{base}/SHA256SUMS.txt"));
    assert_eq!(
        Path::new(dry["install_dir"].as_str().unwrap()),
        bin.path().canonicalize().unwrap()
    );
    assert_eq!(dry["will_install"], true);

    let text = update(
        &exe,
        home.path(),
        base,
        &["--dry-run", "--version", "99.0.0"],
    );
    let text = String::from_utf8(text.stdout).unwrap();
    assert!(text.contains("senate update (dry run):"), "{text}");
    assert!(text.contains("would install: yes"), "{text}");

    assert_eq!(
        std::fs::read(bin.path().join("senated")).unwrap(),
        b"old senated"
    );
    assert_eq!(std::fs::read_dir(bin.path()).unwrap().count(), 2);
}

#[tokio::test]
async fn an_update_replaces_the_running_senate_and_senated_beside_it() {
    let Ok(target) = Target::current(Locale::En) else {
        return;
    };
    let home = tempfile::tempdir().unwrap();
    let bin = tempfile::tempdir().unwrap();
    let exe = copied_senate(bin.path());

    // A checksum that does not match: nothing changes.
    let (name, archive, _) = release("v99.0.0", target);
    let (bad, task) = serve(vec![
        (name.clone(), archive.clone()),
        (
            "SHA256SUMS.txt".into(),
            format!("{}  {name}\n", "0".repeat(64)).into_bytes(),
        ),
    ])
    .await;
    let exe_for = exe.clone();
    let home_path = home.path().to_path_buf();
    let output = tokio::task::spawn_blocking(move || {
        update(&exe_for, &home_path, &bad, &["--version", "99.0.0"])
    })
    .await
    .unwrap();
    task.abort();
    assert!(!output.status.success());
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(said.contains("SHA-256 mismatch"), "{said}");
    assert!(said.contains("nothing installed was changed"), "{said}");
    assert_eq!(std::fs::read(&exe).unwrap(), std::fs::read(BIN).unwrap());
    assert_eq!(
        std::fs::read(bin.path().join("senated")).unwrap(),
        b"old senated"
    );

    // The real release.
    let (name, archive, sums) = release("v99.0.0", target);
    let (good, task) = serve(vec![
        (name, archive),
        ("SHA256SUMS.txt".into(), sums.into_bytes()),
    ])
    .await;
    let exe_for = exe.clone();
    let home_path = home.path().to_path_buf();
    let output = tokio::task::spawn_blocking(move || {
        update(&exe_for, &home_path, &good, &["--version", "99.0.0"])
    })
    .await
    .unwrap();
    task.abort();
    let said = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "stdout: {said}\nstderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(said.contains("to v99.0.0"), "{said}");
    // The new `senate` was started to do the rest.
    assert!(said.ends_with("senate v99.0.0\n"), "{said}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("verified SHA-256"));
    for bin_name in ["senate", "senated"] {
        let out = Command::new(bin.path().join(bin_name)).output().unwrap();
        assert_eq!(
            String::from_utf8(out.stdout).unwrap(),
            format!("{bin_name} v99.0.0\n")
        );
    }
    assert_eq!(std::fs::read_dir(bin.path()).unwrap().count(), 2);
}

fn script(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// The old version hands over in its own process: the person's shell stays
/// the parent, and what the new version ends with is what the command does.
#[tokio::test]
async fn the_new_version_does_the_rest_in_the_same_process() {
    let Ok(target) = Target::current(Locale::En) else {
        return;
    };
    let home = tempfile::tempdir().unwrap();
    let bin = tempfile::tempdir().unwrap();
    let exe = copied_senate(bin.path());
    let took_over = home.path().join("took-over");
    let senate = format!(
        "if [ \"$1\" = --version ]; then echo senate 99.0.0; exit; fi\necho \"$$ $*\" > '{}'\necho '{{\"new\": true}}'\nexit 7",
        took_over.display()
    );
    let (name, archive, sums) = release_of("v99.0.0", target, &senate, "echo senated 99.0.0");
    let (base, task) = serve(vec![
        ("LATEST".into(), b"v99.0.0\n".to_vec()),
        (name, archive),
        ("SHA256SUMS.txt".into(), sums.into_bytes()),
    ])
    .await;
    let home_path = home.path().to_path_buf();
    let (pid, output) = tokio::task::spawn_blocking(move || {
        let child = update_command(&exe, &home_path, &base, &["--json"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        (child.id(), child.wait_with_output().unwrap())
    })
    .await
    .unwrap();
    task.abort();
    assert_eq!(output.status.code(), Some(7), "{output:?}");
    // Only the new version prints the result.
    assert_eq!(output.stdout, b"{\"new\": true}\n", "{output:?}");
    assert_eq!(
        std::fs::read_to_string(took_over).unwrap(),
        format!("{pid} update --after {THIS} --json\n")
    );
}

/// A release whose programs are not what it says replaces nothing.
#[tokio::test]
async fn a_program_of_another_version_is_not_installed() {
    let Ok(target) = Target::current(Locale::En) else {
        return;
    };
    let home = tempfile::tempdir().unwrap();
    let bin = tempfile::tempdir().unwrap();
    let exe = copied_senate(bin.path());
    let (name, archive, sums) = release_of(
        "v99.0.0",
        target,
        "echo senate 99.0.0",
        "echo senated 98.0.0",
    );
    let (base, task) = serve(vec![
        (name, archive),
        ("SHA256SUMS.txt".into(), sums.into_bytes()),
    ])
    .await;
    let home_path = home.path().to_path_buf();
    let output = tokio::task::spawn_blocking(move || {
        update(&exe, &home_path, &base, &["--version", "99.0.0"])
    })
    .await
    .unwrap();
    task.abort();
    assert!(!output.status.success());
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(said.contains("senated is v98.0.0, not v99.0.0"), "{said}");
    assert_eq!(
        std::fs::read(bin.path().join("senated")).unwrap(),
        b"old senated"
    );
    assert_eq!(
        std::fs::read(bin.path().join("senate")).unwrap(),
        std::fs::read(BIN).unwrap()
    );
}

/// A machine with this build's `senate`, a `senated` of its version beside
/// it, and a service: its manager is a script that notes what it is told,
/// its daemon this test.
struct Machine {
    dir: tempfile::TempDir,
    spec: service::Spec,
    daemon: tokio::task::JoinHandle<()>,
}

impl Machine {
    /// The daemon runs `before` (`None`: none answers) until the manager
    /// starts the service, and then `after`.
    fn new(before: Option<&'static str>, after: &'static str) -> Self {
        let dir = testenv::short_tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let senate_home = root.join("home/.senate");
        for made in [&senate_home, &root.join("bin"), &root.join("manager")] {
            std::fs::create_dir_all(made).unwrap();
        }
        std::fs::copy(BIN, root.join("bin/senate")).unwrap();
        script(&root.join("bin/senated"), &format!("echo senated {THIS}"));
        for manager in ["launchctl", "systemctl"] {
            script(
                &root.join("manager").join(manager),
                &format!(
                    "echo \"$*\" >> '{0}/told'\ncase \"$*\" in\n  *print*) exit 1 ;;\n  *bootstrap*|*restart*) : > '{0}/started' ;;\nesac",
                    root.display()
                ),
            );
        }
        let spec = service::Spec {
            platform: service::Platform::current().unwrap(),
            user_home: root.join("home"),
            config: senate_home.join("senate.toml"),
            senate_home,
            uid: service::current_uid(),
            windows_user: None,
            path: Some("/recorded/bin:/usr/bin".into()),
        };
        // A daemon that runs already listens before the command can ask it.
        let socket = Paths::new(&spec.senate_home).socket();
        let listener = before.map(|_| tokio::net::UnixListener::bind(&socket).unwrap());
        let daemon = tokio::spawn(daemon(root, socket, listener, before, after));
        Self { dir, spec, daemon }
    }

    fn root(&self) -> PathBuf {
        self.dir.path().canonicalize().unwrap()
    }

    /// Install the service for `spec`'s home, as an older Senate did.
    fn with_service(self, spec: &service::Spec) -> Self {
        let file = spec.file();
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let contents = service::service_file_contents(spec, &spec.managed_senated());
        std::fs::write(file, contents).unwrap();
        for copy in service::program_copies(spec, &self.root().join("bin/senated")) {
            std::fs::create_dir_all(copy.to.parent().unwrap()).unwrap();
            std::fs::copy(copy.from, copy.to).unwrap();
        }
        self
    }

    fn with_its_service(self) -> Self {
        let spec = self.spec.clone();
        self.with_service(&spec)
    }

    async fn update(&self, base: &str, args: &[&str]) -> Output {
        self.update_with(base, args, &[]).await
    }

    async fn update_with(&self, base: &str, args: &[&str], env: &[(&str, &Path)]) -> Output {
        let mut cmd = self.command(base, args);
        cmd.envs(env.iter().copied());
        tokio::task::spawn_blocking(move || cmd.output().unwrap())
            .await
            .unwrap()
    }

    fn command(&self, base: &str, args: &[&str]) -> Command {
        let root = self.root();
        let mut cmd = update_command(&root.join("bin/senate"), &root, base, args);
        // Nothing but the scripts: the real manager cannot even be found.
        cmd.env("HOME", root.join("home"))
            .env("SENATE_HOME", &self.spec.senate_home)
            .env("PATH", root.join("manager"));
        cmd
    }

    /// What the service manager was told, `print` aside.
    fn told(&self) -> Vec<String> {
        let told = std::fs::read_to_string(self.root().join("told")).unwrap_or_default();
        told.lines()
            .filter(|line| !line.contains("print"))
            .map(str::to_owned)
            .collect()
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        self.daemon.abort();
    }
}

/// The daemon of a control plane with one compute node, `mini`, which takes
/// an update from it when there is a file `<root>/allows`.
async fn daemon(
    root: PathBuf,
    socket: PathBuf,
    listener: Option<tokio::net::UnixListener>,
    before: Option<&'static str>,
    after: &'static str,
) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let started = root.join("started");
    let listener = match listener {
        Some(listener) => listener,
        None => {
            while !started.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            tokio::net::UnixListener::bind(socket).unwrap()
        }
    };
    loop {
        let (stream, _) = listener.accept().await.unwrap();
        let version = before.filter(|_| !started.exists()).unwrap_or(after);
        let (allows, asked) = (root.join("allows"), root.join("asked"));
        tokio::spawn(async move {
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            if stream.read_line(&mut line).await.is_err() || line.is_empty() {
                return;
            }
            let reply = match serde_json::from_str(&line).unwrap() {
                Request::Ping => Reply::ok(&serde_json::json!({
                    "protocol": 1, "pid": 1, "person": "alice", "locale": "en", "version": version,
                })),
                Request::VerifyHostOperator => Reply::ok(&()),
                Request::Sessions => Reply::ok(&SessionsReply::default()),
                Request::Machines => {
                    let reply: MachinesReply = serde_json::from_value(serde_json::json!({
                        "local": "studio",
                        "machines": [
                            {"name": "studio", "is_local": true, "online": true, "version": version},
                            {
                                "name": "mini", "online": true, "update_capable": allows.exists(),
                                "version": if asked.exists() { after } else { "0.38.0" },
                            },
                        ],
                    }))
                    .unwrap();
                    Reply::ok(&reply)
                }
                Request::UpdateApply {
                    version: wanted,
                    restart: true,
                    machines,
                } => {
                    // The control plane goes first.
                    assert_eq!((wanted.as_deref(), version), (Some(after), after));
                    assert_eq!(machines, ["mini"]);
                    std::fs::write(asked, "").unwrap();
                    Reply::ok(&UpdateApplyReply {
                        version: after.into(),
                        phase: UpdatePhase::Idle,
                        restart_required: false,
                        staged_app_path: None,
                        notes: vec!["mini: asked".into()],
                    })
                }
                other => panic!("the update asked {other:?}"),
            };
            let reply = format!("{}\n", serde_json::to_string(&reply).unwrap());
            let _ = stream.get_mut().write_all(reply.as_bytes()).await;
        });
    }
}

/// What a plain update of the control plane says of its compute node.
const MINI_BEHIND: &str =
    "These compute nodes are older: mini (v0.38.0). Run senate update on mini.\n";

/// No release server is asked: the new version knows what it is.
const NO_NETWORK: &str = "http://127.0.0.1:9/mirror";

fn text(output: &Output) -> String {
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout.clone()).unwrap()
}

#[tokio::test]
async fn the_new_version_brings_the_service_along() {
    let machine = Machine::new(Some(BEFORE), THIS).with_its_service();
    let output = machine.update(NO_NETWORK, &["--after", BEFORE]).await;
    assert_eq!(
        text(&output),
        format!(
            "senated restarted from v{BEFORE} to v{THIS}.\n\
             {MINI_BEHIND}"
        )
    );
    let told = machine.told();
    assert!(
        told.last()
            .is_some_and(|last| last.contains("bootstrap") || last.contains("restart")),
        "{told:?}"
    );
    // The service has its own copies of both programs.
    let root = machine.root();
    for name in ["senate", "senated"] {
        assert_eq!(
            std::fs::read(machine.spec.bin_dir().join(name)).unwrap(),
            std::fs::read(root.join("bin").join(name)).unwrap(),
            "{name}"
        );
    }
    // It finds the coding agents where it did before, not on the PATH of
    // the shell that ran the update.
    let platform = machine.spec.platform;
    let file = service::read_service_file(platform, &machine.spec.file()).unwrap();
    assert_eq!(
        service::path_in_file(platform, &file),
        machine.spec.path.clone()
    );

    // As JSON, and with the daemon there already.
    let output = machine
        .update(NO_NETWORK, &["--after", BEFORE, "--json"])
        .await;
    let report = json(&output);
    assert_eq!(report["status"], "installed");
    assert_eq!(report["current_version"], BEFORE);
    assert_eq!(report["target_version"], THIS);
    assert_eq!(report["service"], "up_to_date");
    assert_eq!(machine.told(), told, "nothing was restarted");
}

/// `senate` is current, so what is left is the daemon: one that is behind,
/// one that does not answer, one that is there.
#[tokio::test]
async fn with_nothing_to_install_only_the_daemon_is_put_right() {
    let (base, task) = serve(vec![("LATEST".into(), THIS.as_bytes().to_vec())]).await;
    let up_to_date = format!("senate {THIS} is up to date (latest release: v{THIS}).\n");

    let behind = Machine::new(Some(BEFORE), THIS).with_its_service();
    let stopped = Machine::new(None, THIS).with_its_service();
    let there = Machine::new(Some(THIS), THIS).with_its_service();
    let (one, two, three) = tokio::join!(
        behind.update(&base, &[]),
        stopped.update(&base, &[]),
        there.update(&base, &[]),
    );
    assert_eq!(
        text(&one),
        format!("{up_to_date}senated restarted from v{BEFORE} to v{THIS}.\n{MINI_BEHIND}")
    );
    assert_eq!(
        text(&two),
        format!("{up_to_date}senated did not run; v{THIS} was started.\n")
    );
    assert_eq!(text(&three), format!("{up_to_date}{MINI_BEHIND}"));
    assert!(!behind.told().is_empty() && !stopped.told().is_empty());
    assert_eq!(there.told(), Vec::<String>::new());
    task.abort();
}

/// Which version is the latest cannot be found out, or it cannot be
/// installed. The service is put right all the same, and the command still
/// says what it could not do. Where Cargo replaced one program and failed at
/// the other, the service does not get one of each version.
#[tokio::test]
async fn the_service_is_put_right_without_the_latest_release_too() {
    let index = br#"{"name":"senate","vers":"99.0.0","yanked":false}"#;
    let files = vec![
        ("LATEST".into(), b"v99.0.0".to_vec()),
        ("se/na/senate".into(), index.to_vec()),
    ];
    let (base, task) = serve(files).await;
    let half = Machine::new(Some(BEFORE), THIS).with_its_service();
    let root = half.root();
    let (cargo, new) = (root.join("cargo"), root.join("new"));
    script(&new, "echo senate 99.0.0");
    let moves = format!(
        "/bin/mv '{}' '{}'",
        new.display(),
        root.join("bin/senate").display()
    );
    script(&cargo, &format!("{moves}\nexit 101"));
    let mut cmd = half.command(&base, &[]);
    cmd.env_remove("SENATE_DOWNLOAD_BASE_URL")
        .env("SENATE_CRATES_INDEX_URL", &base)
        .env("CARGO_HOME", &root)
        .env("CARGO", &cargo);
    let output = tokio::task::spawn_blocking(move || cmd.output().unwrap());
    let output = output.await.unwrap();
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(said.contains("senate senated failed (exit"), "{said}");
    assert!(!new.exists() && !output.status.success());
    assert_eq!(half.told(), Vec::<String>::new());

    let stopped = Machine::new(None, THIS).with_its_service();
    let behind = Machine::new(Some(BEFORE), THIS).with_its_service();
    let (one, two) = tokio::join!(stopped.update(NO_NETWORK, &[]), behind.update(&base, &[]));
    task.abort();
    let started = format!("senated did not run; v{THIS} was started.\n");
    let restarted = format!("senated restarted from v{BEFORE} to v{THIS}.\n{MINI_BEHIND}");
    for (output, did, why) in [
        (one, started, "127.0.0.1:9"),
        (two, restarted, "nothing installed was changed"),
    ] {
        assert!(!output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout), did);
        let said = String::from_utf8_lossy(&output.stderr);
        assert!(said.contains(why), "{said}");
    }
}

/// Once launchd has let go of the service, neither Ctrl-C nor a terminal
/// that closes keeps the command from loading it again. After that they end
/// the command as ever.
#[cfg(target_os = "macos")]
#[tokio::test]
#[allow(unsafe_code)]
async fn nothing_interrupts_the_command_while_the_service_is_unloaded() {
    use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
    let machine = Machine::new(None, THIS).with_its_service();
    let root = machine.root();
    // The terminal signals every program in it.
    script(
        &root.join("manager/launchctl"),
        &format!(
            "echo \"$*\" >> '{0}/told'\ncase \"$*\" in\n  *print*) exit 1 ;;\n  *bootout*) for signal in INT HUP; do kill -$signal $PPID $$; done ;;\n  *bootstrap*) echo \"$PPID\" > '{0}/loaded.new' && /bin/mv '{0}/loaded.new' '{0}/loaded' ;;\nesac",
            root.display()
        ),
    );
    // The daemon it then waits for says nothing, and a second Ctrl-C comes.
    let interrupt = async {
        let loaded = root.join("loaded");
        while !loaded.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let socket = Paths::new(&machine.spec.senate_home).socket();
        let listener = tokio::net::UnixListener::bind(socket).unwrap();
        let _asked = listener.accept().await.unwrap();
        let pid = std::fs::read_to_string(loaded).unwrap();
        let sent = Command::new("kill").args(["-INT", pid.trim()]).status();
        assert!(sent.unwrap().success());
    };
    let mut command = machine.command(NO_NETWORK, &["--after", BEFORE]);
    // Whoever runs this test may ignore them, as a shell does for a program
    // it starts in the background.
    // SAFETY: `signal` may be called between `fork` and `exec`.
    unsafe {
        command.pre_exec(|| {
            for signal in [libc::SIGINT, libc::SIGHUP] {
                libc::signal(signal, libc::SIG_DFL);
            }
            Ok(())
        });
    }
    let mut update = tokio::task::spawn_blocking(move || command.output().unwrap());
    tokio::select! {
        ended = &mut update => panic!("it ended before the service was loaded: {ended:?}"),
        () = interrupt => {}
    }
    let output = update.await.unwrap();
    assert_eq!(output.status.signal(), Some(libc::SIGINT), "{output:?}");
    let told = machine.told();
    assert_eq!(told.len(), 2, "{told:?}");
}

/// The daemon's own update left the service newer programs than this
/// `senate`, which knows of no newer release. The service keeps them, and its
/// daemon starts from them when it does not run them yet.
#[tokio::test]
async fn the_newer_programs_of_the_service_stay() {
    const NEWER: &str = "99.0.0";
    let ahead = |before| {
        let machine = Machine::new(before, NEWER).with_its_service();
        let copy = machine.spec.managed_senated();
        script(&copy, &format!("echo senated {NEWER}"));
        machine
    };
    let (waits, stopped, runs) = (ahead(Some(THIS)), ahead(None), ahead(Some(NEWER)));
    let (one, two, three) = tokio::join!(
        waits.update(NO_NETWORK, &["--after", BEFORE]),
        stopped.update(NO_NETWORK, &["--after", BEFORE]),
        runs.update(NO_NETWORK, &["--after", BEFORE, "--machines", "--json"]),
    );
    assert_eq!(
        text(&one),
        format!("senated restarted from v{THIS} to v{NEWER}.\n{MINI_BEHIND}")
    );
    assert_eq!(
        text(&two),
        format!("senated did not run; v{NEWER} was started.\n")
    );
    // The compute nodes follow the daemon, not this `senate`.
    let report = json(&three);
    assert_eq!(report["control_plane"]["running"], NEWER, "{report}");
    assert_eq!(
        report["notes"],
        serde_json::json!([format!(
            "senated runs v{NEWER}, which is newer, and was left alone."
        )])
    );
    assert_eq!(runs.told(), Vec::<String>::new());
    for machine in [&waits, &stopped, &runs] {
        let copy = machine.spec.managed_senated();
        assert_eq!(
            std::fs::read_to_string(copy).unwrap(),
            format!("#!/bin/sh\necho senated {NEWER}\n")
        );
        let record = UpdateStateRecord::load(&machine.spec.senate_home).unwrap();
        assert_eq!(record.high_water_version, None);
    }
}

/// A step back takes the service along, also from where an earlier one or the
/// daemon's own update stopped. What was left does not return by itself.
#[tokio::test]
async fn a_step_back_reaches_the_service() {
    const NEWER: &str = "99.0.0";
    // The service has the newer programs, and its daemon was not restarted.
    let waits = Machine::new(Some(THIS), THIS).with_its_service();
    let copy = waits.spec.managed_senated();
    script(&copy, &format!("echo senated {NEWER}"));
    // Only `senate` went back.
    let ahead = Machine::new(Some(NEWER), THIS).with_its_service();
    let swapped = UpdateStateRecord {
        phase: UpdatePhase::Swapped {
            version: NEWER.into(),
            prior_daemon_cdhash: None,
            staged_app_path: None,
        },
        ..UpdateStateRecord::default()
    };
    swapped.save(&ahead.spec.senate_home).unwrap();
    let named = ["--version", THIS];
    let (one, two) = tokio::join!(
        waits.update(NO_NETWORK, &named),
        ahead.update(NO_NETWORK, &named),
    );
    let already = format!("Already on v{THIS}; pass --force to reinstall.\n");
    assert_eq!(
        text(&one),
        format!("{already}senated v{THIS} was started again.\n{MINI_BEHIND}")
    );
    let program = waits.root().join("bin/senated");
    assert_eq!(
        std::fs::read(copy).unwrap(),
        std::fs::read(program).unwrap()
    );
    assert_eq!(
        text(&two),
        format!("{already}senated restarted from v{NEWER} to v{THIS}.\n{MINI_BEHIND}")
    );
    let record = UpdateStateRecord::load(&ahead.spec.senate_home).unwrap();
    assert_eq!(record.phase, UpdatePhase::Idle);
    assert_eq!(record.high_water_version.as_deref(), Some(NEWER));
}

/// After a step back `senate` is the older one, whose update may leave the
/// service as it is: the way to retry is one it has too. Senate.app would
/// replace a copy that is marked older than itself, so the mark names what
/// was left, also when that never got to run.
#[tokio::test]
async fn a_step_back_holds_and_says_how_to_retry() {
    const OLDER: &str = "0.1.0";
    let Ok(target) = Target::current(Locale::En) else {
        return;
    };
    let (name, archive, sums) = release(&format!("v{OLDER}"), target);
    let sums = ("SHA256SUMS.txt".into(), sums.into_bytes());
    let (base, task) = serve(vec![(name, archive), sums]).await;
    let works = Machine::new(Some(THIS), OLDER).with_its_service();
    let stuck = Machine::new(Some(THIS), THIS).with_its_service();
    let marks = [(&works, THIS), (&stuck, OLDER)].map(|(machine, version)| {
        let mark = machine.root().join("bin/.managed-by-app");
        std::fs::write(&mark, format!("{version}\n")).unwrap();
        mark
    });
    let args = ["--version", OLDER];
    let (done, failed) = tokio::join!(works.update(&base, &args), stuck.update(&base, &args));
    task.abort();
    let said = text(&done);
    assert!(
        said.ends_with(&format!("senated restarted from v{THIS} to v{OLDER}.\n")),
        "{said}"
    );
    for mark in marks {
        assert_eq!(std::fs::read_to_string(mark).unwrap(), format!("{THIS}\n"));
    }
    let record = UpdateStateRecord::load(&works.spec.senate_home).unwrap();
    assert_eq!(record.high_water_version.as_deref(), Some(THIS));

    assert!(!failed.status.success());
    let said = String::from_utf8_lossy(&failed.stderr);
    for want in [
        format!("v{OLDER} is installed, but the service does not run it"),
        "Run senate setup service install --yes to retry".into(),
        format!("go back with senate update --version {THIS}"),
    ] {
        assert!(said.contains(&want), "{want:?} in\n{said}");
    }
}

/// The one service of this user runs another home's daemon: it is not this
/// home's to touch, nor is a daemon someone started by hand.
#[tokio::test]
async fn another_homes_service_and_a_daemon_started_by_hand_are_left_alone() {
    let machine = Machine::new(Some(BEFORE), THIS);
    let other = service::Spec {
        senate_home: machine.root().join("other"),
        ..machine.spec.clone()
    };
    let machine = machine.with_service(&other);
    let file = std::fs::read(other.file()).unwrap();
    let output = machine.update(NO_NETWORK, &["--after", BEFORE]).await;
    let said = text(&output);
    assert!(
        said.contains(&format!("started by hand and still runs v{BEFORE}")),
        "{said}"
    );
    assert_eq!(machine.told(), Vec::<String>::new());
    assert_eq!(std::fs::read(other.file()).unwrap(), file);
    assert!(!machine.spec.bin_dir().exists());
}

/// The daemon that answers after the restart is still the old one: the
/// command fails, and says how to go on and how to go back, also when an
/// earlier run installed the programs. Homebrew has no older version to go
/// back to, but its `senate` is the older one where the service had newer
/// programs of its own.
#[tokio::test]
async fn a_service_that_does_not_come_up_on_the_new_version_fails_the_update() {
    let machine = Machine::new(Some(BEFORE), BEFORE).with_its_service();
    let second = Machine::new(Some(BEFORE), BEFORE).with_its_service();
    let third = Machine::new(None, BEFORE).with_its_service();
    let brewed = Machine::new(Some(BEFORE), BEFORE).with_its_service();
    let ahead = Machine::new(Some(THIS), THIS).with_its_service();
    script(&ahead.spec.managed_senated(), "echo senated 99.0.0");
    let (root, args) = (brewed.root(), ["--after", BEFORE]);
    let cellar = [("HOMEBREW_CELLAR", root.as_path())];
    let ahead_root = ahead.root();
    let ahead_cellar = [("HOMEBREW_CELLAR", ahead_root.as_path())];
    let (output, second, third, brewed, ahead) = tokio::join!(
        machine.update(NO_NETWORK, &args),
        second.update(NO_NETWORK, &[]),
        third.update(NO_NETWORK, &[]),
        brewed.update_with(NO_NETWORK, &args, &cellar),
        ahead.update_with(NO_NETWORK, &args, &ahead_cellar),
    );
    assert!(!brewed.status.success() && !ahead.status.success());
    let said = String::from_utf8_lossy(&brewed.stderr);
    assert!(said.contains("Run senate update to retry"), "{said}");
    assert!(!said.contains("go back with"), "{said}");
    let said = String::from_utf8_lossy(&ahead.stderr);
    let back = format!("go back with senate update --version {THIS}");
    assert!(
        said.contains("v99.0.0 is installed, but") && said.contains(&back),
        "{said}"
    );
    for (output, back) in [
        (output, BEFORE),
        (second, BEFORE),
        (third, "<older version>"),
    ] {
        assert!(!output.status.success());
        let said = String::from_utf8_lossy(&output.stderr);
        for want in [
            format!("v{THIS} is installed, but the service does not run it"),
            "Run senate update to retry".into(),
            format!("go back with senate update --version {back}"),
            format!("v{BEFORE} still answers"),
        ] {
            assert!(said.contains(&want), "{want:?} in\n{said}");
        }
    }
}

/// `--machines` goes on to the compute nodes once this machine runs the new
/// version. A node is asked only when it allows that.
#[tokio::test]
async fn the_compute_nodes_follow_their_control_plane() {
    let refusing = Machine::new(Some(BEFORE), THIS).with_its_service();
    let allowing = Machine::new(Some(BEFORE), THIS).with_its_service();
    std::fs::write(allowing.root().join("allows"), "").unwrap();
    let args = ["--after", BEFORE, "--machines", "--json"];
    let (refused, updated) = tokio::join!(
        refusing.update(NO_NETWORK, &args),
        allowing.update(NO_NETWORK, &args),
    );
    for (output, outcome, version) in [
        (&refused, "not_opted_in", "0.38.0"),
        (&updated, "updated", THIS),
    ] {
        let report = json(output);
        assert_eq!(report["status"], "done", "{report}");
        assert_eq!(report["control_plane"]["from"], BEFORE);
        assert_eq!(report["control_plane"]["running"], THIS);
        let nodes = report["machines"].as_array().unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0]["outcome"], outcome, "{report}");
        assert_eq!(nodes[0]["version"], version);
    }
    // A name that is not a node's is refused before anything is changed.
    let told = allowing.told();
    let unknown = allowing
        .update(NO_NETWORK, &["--after", BEFORE, "--machine", "laptop"])
        .await;
    assert!(!unknown.status.success());
    let said = String::from_utf8_lossy(&unknown.stderr);
    assert!(said.contains("laptop"), "{said}");
    assert_eq!(allowing.told(), told);
}

/// A `senate` that Cargo or Homebrew installed is replaced by them, and the
/// one they leave does the rest.
#[tokio::test]
async fn cargo_and_homebrew_update_what_they_installed() {
    if Target::current(Locale::En).is_err() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let (cargo_bin, cellar) = (root.join("cargo/bin"), root.join("brew/Cellar"));
    let (old, new) = (
        cellar.join(format!("senate/{THIS}/bin")),
        cellar.join("senate/99.0.0/bin"),
    );
    let fresh = root.join("fresh");
    for made in [&cargo_bin, &old, &new, &fresh, &root.join("brew/bin")] {
        std::fs::create_dir_all(made).unwrap();
    }
    std::fs::create_dir_all(root.join("brew/opt")).unwrap();
    for bin in [&cargo_bin, &old] {
        std::fs::copy(BIN, bin.join("senate")).unwrap();
        script(&bin.join("senated"), &format!("echo senated {THIS}"));
    }
    for bin in [&new, &fresh] {
        script(
            &bin.join("senate"),
            "if [ \"$1\" = --version ]; then echo senate 99.0.0; else echo \"$*\"; fi",
        );
        script(&bin.join("senated"), "echo senated 99.0.0");
    }
    // What each installer prints is not the command's result. Cargo moves new
    // files into place: Linux lets nobody write to a program that runs.
    script(
        &root.join("cargo/fake"),
        &format!(
            "echo cargo \"$@\"\nmv '{}'/* '{}'",
            fresh.display(),
            cargo_bin.display()
        ),
    );
    script(
        &root.join("brew/bin/brew"),
        &format!(
            "echo brew \"$@\"\nif [ \"$1\" = upgrade ]; then ln -s '{}' '{}'; fi",
            cellar.join("senate/99.0.0").display(),
            root.join("brew/opt/senate").display()
        ),
    );
    let (base, task) = serve(vec![
        ("LATEST".into(), b"v99.0.0\n".to_vec()),
        (
            "se/na/senate".into(),
            br#"{"name":"senate","vers":"99.0.0","yanked":false}"#.to_vec(),
        ),
    ])
    .await;
    for (bin, ran) in [
        (
            &cargo_bin,
            "cargo install --locked --version 99.0.0 senate senated",
        ),
        (&old, "brew upgrade senate"),
    ] {
        let mut cmd = update_command(&bin.join("senate"), &root, &base, &["--json"]);
        cmd.env("CARGO_HOME", root.join("cargo"))
            .env("CARGO", root.join("cargo/fake"))
            .env("SENATE_CRATES_INDEX_URL", &base)
            .env("HOMEBREW_CELLAR", &cellar);
        if bin == &cargo_bin {
            // A mirror of the archives goes before Cargo.
            cmd.env_remove("SENATE_DOWNLOAD_BASE_URL");
        }
        let output = tokio::task::spawn_blocking(move || cmd.output().unwrap())
            .await
            .unwrap();
        assert_eq!(text(&output), format!("update --after {THIS} --json\n"));
        let said = String::from_utf8_lossy(&output.stderr);
        assert!(said.contains(&format!("\n{ran}")), "{ran:?} in\n{said}");
    }
    task.abort();
}
