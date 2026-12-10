//! `senate update` as a person runs it, against a release server on
//! localhost. The `senate` that updates itself is a copy of this build in a
//! temp directory, so the copy (never the test's own binary) is replaced.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use senate_bridge::update::{ArchiveKind, Target};
use senate_core::Locale;
use serde_json::Value;
use sha2::{Digest, Sha256};

const BIN: &str = env!("CARGO_BIN_EXE_senate");

/// `exe update <args>`, isolated, with releases from `base`.
fn update(exe: &Path, home: &Path, base: &str, args: &[&str]) -> Output {
    let mut cmd = Command::new(exe);
    senate_bridge::testenv::isolate(&mut cmd, home);
    cmd.env("HOME", home)
        .env("SENATE_HOME", home.join("senate"))
        .env("SENATE_DOWNLOAD_BASE_URL", base)
        .env_remove("SENATE_REPO")
        .env_remove("HOMEBREW_CELLAR")
        .arg("update")
        .args(args);
    cmd.output().unwrap()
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
    assert_eq!(target.archive, ArchiveKind::TarGz);
    let stem = format!("senate-{tag}-{}", target.triple);
    let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::fast(),
    ));
    for bin in ["senate", "senated"] {
        let body = format!("#!/bin/sh\necho {bin} {tag}\n");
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
        "/{file}",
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
    let current = env!("CARGO_PKG_VERSION");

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

    // Off a terminal, installing needs --yes; nothing is fetched first.
    let refused = update(&exe, home.path(), base, &["--version", "99.0.0"]);
    assert!(!refused.status.success());
    let said = String::from_utf8_lossy(&refused.stderr);
    assert!(said.contains("add --yes"), "{said}");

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
        update(
            &exe_for,
            &home_path,
            &bad,
            &["--version", "99.0.0", "--yes"],
        )
    })
    .await
    .unwrap();
    task.abort();
    assert!(!output.status.success());
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(said.contains("SHA-256 mismatch"), "{said}");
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
        update(
            &exe_for,
            &home_path,
            &good,
            &["--version", "99.0.0", "--yes"],
        )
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
    assert!(said.contains("senate setup doctor"), "{said}");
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
