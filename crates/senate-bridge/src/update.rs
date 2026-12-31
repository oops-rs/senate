//! `senate update`: the release engine lives in senate-machine
//! (`senate_machine::update`, the `updater` feature), shared with
//! `senated`; this is its old home, so `senate_bridge::update::*` names
//! the same things it always did.

pub use senate_machine::update::*;

// What the tests below read through `use super::*`, as when the engine
// lived here (some only on Unix).
#[cfg(test)]
#[allow(unused_imports)]
use {
    semver::Version,
    senate_core::Locale,
    sha2::{Digest, Sha256},
    std::io::{Cursor, Read},
    std::path::{Path, PathBuf},
};

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::io::Write as _;

    const EN: Locale = Locale::En;

    #[test]
    fn versions_compare_as_semver_and_take_an_optional_v() {
        let (tag, v) = normalize_tag("0.18.0", EN).unwrap();
        assert_eq!(
            (tag.as_str(), v.to_string().as_str()),
            ("v0.18.0", "0.18.0")
        );
        let (tag, v2) = normalize_tag(" v0.18.0 ", EN).unwrap();
        assert_eq!(tag, "v0.18.0");
        assert_eq!(v, v2);
        assert!(Version::parse("0.17.2").unwrap() < v);
        assert!(Version::parse("0.9.0").unwrap() < Version::parse("0.10.0").unwrap());
        assert!(
            normalize_tag("v0.18.0-rc.1", EN).unwrap().1 < normalize_tag("0.18.0", EN).unwrap().1
        );
        for bad in ["latest", "", "v", "0.18", "vv0.18.0"] {
            assert!(normalize_tag(bad, EN).is_err(), "{bad:?}");
        }
        let zh = normalize_tag("nope", Locale::Zh).unwrap_err().to_string();
        assert!(zh.contains("版本号"), "{zh}");
    }

    #[test]
    fn targets_match_the_release_matrix_and_intel_macs_are_sent_to_cargo() {
        let t = |os, arch, env| Target::for_platform(os, arch, env, EN);
        assert_eq!(t("macos", "aarch64", "").unwrap(), Target::MACOS_ARM);
        assert_eq!(t("linux", "x86_64", "gnu").unwrap(), Target::LINUX_X64);
        assert_eq!(t("linux", "aarch64", "gnu").unwrap(), Target::LINUX_ARM);
        assert_eq!(t("windows", "x86_64", "msvc").unwrap(), Target::WINDOWS_X64);
        assert_eq!(Target::WINDOWS_X64.archive, ArchiveKind::Zip);
        assert_eq!(Target::WINDOWS_X64.exe("senated"), "senated.exe");
        let intel = t("macos", "x86_64", "").unwrap_err().to_string();
        assert!(intel.contains("Intel macOS"), "{intel}");
        assert!(intel.contains("cargo install senate senated"), "{intel}");
        let musl = t("linux", "x86_64", "musl").unwrap_err().to_string();
        assert!(musl.contains("linux/x86_64/musl"), "{musl}");
        assert!(t("freebsd", "x86_64", "").is_err());
        Target::current(EN).ok();
    }

    #[test]
    fn homebrew_cellars_are_recognised() {
        let brew = |p: &str| homebrew_managed(Path::new(p), None);
        assert!(brew("/opt/homebrew/Cellar/senate/0.17.2/bin/senate"));
        assert!(brew("/usr/local/Cellar/senate/0.17.2/bin/senate"));
        assert!(brew(
            "/home/linuxbrew/.linuxbrew/Cellar/senate/0.17.2/bin/senate"
        ));
        assert!(!brew("/Users/me/.local/bin/senate"));
        assert!(!brew("/opt/homebrew-not/Cellar/senate"));
        assert!(!brew("/usr/local/bin/senate"));
        assert!(homebrew_managed(
            Path::new("/custom/brew/Cellar/senate/1/bin/senate"),
            Some(Path::new("/custom/brew/Cellar"))
        ));
    }

    #[test]
    fn app_managed_binaries_are_recognised_by_place_or_marker() {
        let at = |p: &str| app_managed(Path::new(p), None);
        for bundle in [
            "/Applications/Senate.app/Contents/Helpers/senate",
            "/Users/me/Applications/Senate.app/Contents/Helpers/senate",
        ] {
            assert_eq!(at(bundle), Some(AppManaged::Bundle), "{bundle}");
        }
        for copy in [
            "/Users/me/Library/Application Support/dev.senate.app/bin/senate",
            "/Users/me/Library/Application Support/ai.elata.senate.macos/bin/senate",
        ] {
            assert_eq!(at(copy), Some(AppManaged::Copy), "{copy}");
        }
        for by_hand in [
            "/Users/me/Library/Application Support/ai.elata.senate.macos.old/bin/senate",
            "/Users/me/Library/Application Support/dev.senate.app.old/bin/senate",
            "/Users/me/.local/bin/senate",
            "/opt/homebrew/Cellar/senate/0.25.0/bin/senate",
            "/Users/me/src/Contents/Helpers/senate",
        ] {
            assert_eq!(at(by_hand), None, "{by_hand}");
        }

        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let home = dir.path().join("home");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let exe = bin.join("senate");
        assert_eq!(app_managed(&exe, Some(&home)), None);
        std::fs::write(home.join(APP_MANAGED_MARKER), "Senate.app\n").unwrap();
        assert_eq!(app_managed(&exe, Some(&home)), Some(AppManaged::Home));
        assert_eq!(app_managed(&exe, None), None);
        std::fs::write(bin.join(APP_MANAGED_MARKER), "0.25.0\n").unwrap();
        assert_eq!(app_managed(&exe, Some(&home)), Some(AppManaged::Copy));
        assert_eq!(app_managed(&exe, None), Some(AppManaged::Copy));
    }

    #[test]
    fn checksum_lines_are_read_as_sha256sum_writes_them() {
        let a = "a".repeat(64);
        let b = "B".repeat(64);
        let sums = format!("{a}  senate-v1.0.0-x.tar.gz\n{b} *senate-v1.0.0-y.zip\nbogus line\n");
        assert_eq!(expected_sum(&sums, "senate-v1.0.0-x.tar.gz"), Some(a));
        assert_eq!(
            expected_sum(&sums, "senate-v1.0.0-y.zip"),
            Some(b.to_lowercase())
        );
        assert_eq!(expected_sum(&sums, "senate-v1.0.0"), None);
        assert_eq!(expected_sum("abc  name\n", "name"), None);
    }

    #[test]
    fn tags_come_out_of_the_latest_redirect() {
        assert_eq!(
            tag_from_location("https://github.com/oops-rs/senate/releases/tag/v0.18.0").as_deref(),
            Some("v0.18.0")
        );
        assert_eq!(
            tag_from_location("/o/r/releases/tag/v1.2.3?x=1").as_deref(),
            Some("v1.2.3")
        );
        assert_eq!(tag_from_location("https://github.com/o/r/releases"), None);
    }

    // Archives as the release workflow packs them.

    fn tar_gz(stem: &str, files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        for (name, data) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder
                .append_data(&mut header, format!("{stem}/{name}"), *data)
                .unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap()
    }

    fn zip(stem: &str, files: &[(&str, &[u8])], separator: char) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, data) in files {
            writer
                .start_file(format!("{stem}{separator}{name}"), options)
                .unwrap();
            writer.write_all(data).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    fn sums_for(name: &str, archive: &[u8]) -> String {
        format!("{}  {name}\n", hex::encode(Sha256::digest(archive)))
    }

    #[test]
    fn only_the_two_binaries_come_out_of_either_archive() {
        let names = vec!["senate.exe".to_owned(), "senated.exe".to_owned()];
        for separator in ['/', '\\'] {
            let dir = tempfile::tempdir().unwrap();
            let archive = zip(
                "senate-v1.0.0-x86_64-pc-windows-msvc",
                &[
                    ("senate.exe", b"new senate"),
                    ("senated.exe", b"new senated"),
                    ("README.md", b"readme"),
                ],
                separator,
            );
            let out = extract(
                ArchiveKind::Zip,
                &archive,
                "senate-v1.0.0-x86_64-pc-windows-msvc",
                &names,
                dir.path(),
            )
            .unwrap();
            assert_eq!(std::fs::read(&out[1]).unwrap(), b"new senated");
            assert!(!dir.path().join("README.md").exists());
        }
        let dir = tempfile::tempdir().unwrap();
        let archive = tar_gz("s", &[("senate", b"x"), ("nested/senated", b"y")]);
        let names = vec!["senate".to_owned(), "senated".to_owned()];
        let error = extract(ArchiveKind::TarGz, &archive, "s", &names, dir.path()).unwrap_err();
        assert!(error.to_string().contains("s/senated"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn binaries_are_replaced_by_a_new_file_never_rewritten_in_place() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let dir = tempfile::tempdir().unwrap();
        let new = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("senate"), b"old").unwrap();
        let before = std::fs::metadata(dir.path().join("senate")).unwrap().ino();
        // As a running binary holds it.
        let mut held = std::fs::File::open(dir.path().join("senate")).unwrap();
        std::fs::write(new.path().join("senate"), b"new").unwrap();
        std::fs::write(new.path().join("senated"), b"newd").unwrap();
        replace_binaries(
            dir.path(),
            &[
                (new.path().join("senate"), "senate".into()),
                (new.path().join("senated"), "senated".into()),
            ],
            false,
        )
        .unwrap();
        let meta = std::fs::metadata(dir.path().join("senate")).unwrap();
        assert_ne!(meta.ino(), before);
        assert_eq!(meta.permissions().mode() & 0o777, 0o755);
        assert_eq!(std::fs::read(dir.path().join("senate")).unwrap(), b"new");
        assert_eq!(std::fs::read(dir.path().join("senated")).unwrap(), b"newd");
        let mut old = String::new();
        held.read_to_string(&mut old).unwrap();
        assert_eq!(old, "old");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn a_running_exe_is_moved_aside_and_removed_on_a_later_run() {
        let dir = tempfile::tempdir().unwrap();
        let new = tempfile::tempdir().unwrap();
        for bin in ["senate.exe", "senated.exe"] {
            std::fs::write(dir.path().join(bin), b"old").unwrap();
            std::fs::write(new.path().join(bin), b"new").unwrap();
        }
        // An earlier update's leftover.
        std::fs::write(dir.path().join("senate.exe.old"), b"older").unwrap();
        let files: Vec<(PathBuf, String)> = ["senate.exe", "senated.exe"]
            .iter()
            .map(|bin| (new.path().join(bin), (*bin).to_owned()))
            .collect();
        replace_binaries(dir.path(), &files, true).unwrap();
        for bin in ["senate.exe", "senated.exe"] {
            assert_eq!(std::fs::read(dir.path().join(bin)).unwrap(), b"new");
            assert_eq!(
                std::fs::read(dir.path().join(format!("{bin}.old"))).unwrap(),
                b"old"
            );
        }
        std::fs::write(dir.path().join("senate.exe.old.123"), b"x").unwrap();
        std::fs::write(dir.path().join("senate.exe.older"), b"keep").unwrap();
        remove_aside(dir.path(), Target::WINDOWS_X64);
        let mut left: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, ["senate.exe", "senate.exe.older", "senated.exe"]);
    }

    #[test]
    fn a_failed_staging_leaves_the_old_binaries_and_no_temporaries() {
        let dir = tempfile::tempdir().unwrap();
        let new = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("senate"), b"old").unwrap();
        std::fs::write(new.path().join("senate"), b"new").unwrap();
        let error = replace_binaries(
            dir.path(),
            &[
                (new.path().join("senate"), "senate".into()),
                (new.path().join("missing"), "senated".into()),
            ],
            false,
        )
        .unwrap_err();
        let said = format!("{error:#}");
        assert!(
            said.contains("writing") && said.contains("-senated"),
            "{said}"
        );
        assert!(!error.is::<Partly>(), "{said}");
        assert_eq!(std::fs::read(dir.path().join("senate")).unwrap(), b"old");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_replacement_that_stops_halfway_is_told_apart() {
        let new = tempfile::tempdir().unwrap();
        let files: Vec<Program> = ["senate", "senated"]
            .map(|bin| (new.path().join(bin), bin.to_owned()))
            .into();
        for (path, name) in &files {
            std::fs::write(path, format!("new {name}")).unwrap();
        }
        // Nothing is renamed over a folder.
        for (stuck, partly) in [("senate", false), ("senated", true)] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join(stuck).join("full")).unwrap();
            let error = replace_binaries(dir.path(), &files, false).unwrap_err();
            let error = error.context("installing");
            assert_eq!(error.is::<Partly>(), partly, "{error:#}");
            assert!(format!("{error:#}").contains("replacing"), "{error:#}");
            let left = std::fs::read_dir(dir.path()).unwrap().count();
            assert_eq!(left, if partly { 2 } else { 1 }, "{stuck}");
        }
    }

    // A release server: GitHub's `/releases/latest` redirect (or its API),
    // and a release's assets.

    struct Server {
        url: String,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for Server {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    #[derive(Clone, Default)]
    struct Release {
        tag: &'static str,
        /// Answer `/releases/latest` with a redirect; else only the API.
        redirect: bool,
        assets: Vec<(String, Vec<u8>)>,
    }

    async fn serve(release: Release) -> Server {
        use axum::extract::{Path as UrlPath, State};
        use axum::http::{StatusCode, header};
        use axum::response::IntoResponse;
        use axum::routing::get;
        use std::sync::Arc;

        let release = Arc::new(release);
        let app = axum::Router::new()
            .route(
                "/{owner}/{repo}/releases/latest",
                get(
                    |State(r): State<Arc<Release>>, UrlPath((o, n)): UrlPath<(String, String)>| async move {
                        if r.redirect {
                            (
                                StatusCode::FOUND,
                                [(header::LOCATION, format!("/{o}/{n}/releases/tag/{}", r.tag))],
                            )
                                .into_response()
                        } else {
                            StatusCode::NOT_FOUND.into_response()
                        }
                    },
                ),
            )
            .route(
                "/repos/{owner}/{repo}/releases/latest",
                get(|State(r): State<Arc<Release>>| async move {
                    axum::Json(serde_json::json!({ "tag_name": r.tag }))
                }),
            )
            .route(
                "/{owner}/{repo}/releases/download/{tag}/{file}",
                get(
                    |State(r): State<Arc<Release>>,
                     UrlPath((_, _, tag, file)): UrlPath<(String, String, String, String)>| async move {
                        match r.assets.iter().find(|(name, _)| *name == file) {
                            Some((_, body)) if tag == r.tag => body.clone().into_response(),
                            _ => StatusCode::NOT_FOUND.into_response(),
                        }
                    },
                ),
            )
            .with_state(release);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Server { url, task }
    }

    fn source(server: &Server) -> Source {
        Source {
            repo: "oops-rs/senate".into(),
            github: server.url.clone(),
            api: server.url.clone(),
            download_base: None,
            crates_index: server.url.clone(),
        }
    }

    /// An install dir with an old `senate` and `senated`; the `senate` path.
    fn installed(dir: &Path) -> PathBuf {
        std::fs::write(dir.join("senate"), b"old senate").unwrap();
        std::fs::write(dir.join("senated"), b"old senated").unwrap();
        dir.join("senate")
    }

    fn v(text: &str) -> Version {
        Version::parse(text).unwrap()
    }

    #[tokio::test]
    async fn the_latest_release_is_read_from_the_redirect_or_the_api() {
        for redirect in [true, false] {
            let server = serve(Release {
                tag: "v0.18.0",
                redirect,
                ..Release::default()
            })
            .await;
            assert_eq!(latest_tag(&source(&server), EN).await.unwrap(), "v0.18.0");
        }
    }

    #[tokio::test]
    async fn check_says_whether_the_latest_is_newer() {
        let server = serve(Release {
            tag: "v0.18.0",
            redirect: true,
            ..Release::default()
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let exe = installed(dir.path());
        let want = Want::default();
        let plan = |current| {
            let source = source(&server);
            let exe = exe.clone();
            let want = want.clone();
            async move {
                plan(
                    &source,
                    Target::MACOS_ARM,
                    &want,
                    &v(current),
                    &exe,
                    None,
                    EN,
                )
                .await
                .unwrap()
            }
        };
        let older = plan("0.17.2").await;
        assert!(older.update_available && older.will_install);
        assert_eq!(older.tag, "v0.18.0");
        assert_eq!(older.target_version, "0.18.0");
        assert_eq!(older.install_dir, dir.path().canonicalize().unwrap());
        assert!(!older.homebrew);
        let same = plan("0.18.0").await;
        assert!(!same.update_available && !same.will_install);
        // A build newer than the latest release is not downgraded.
        let newer = plan("0.19.0").await;
        assert!(!newer.update_available && !newer.will_install);
    }

    #[tokio::test]
    async fn a_named_version_or_force_decides_what_is_installed() {
        let server = serve(Release::default()).await;
        let dir = tempfile::tempdir().unwrap();
        let exe = installed(dir.path());
        let mut src = source(&server);
        let run = |version: &str, force, current: &str, src: Source| {
            let exe = exe.clone();
            let want = Want {
                version: Some(version.into()),
                force,
            };
            let current = v(current);
            async move {
                plan(&src, Target::LINUX_X64, &want, &current, &exe, None, EN)
                    .await
                    .unwrap()
            }
        };
        assert!(
            !run("0.17.2", false, "0.17.2", src.clone())
                .await
                .will_install
        );
        assert!(
            run("v0.17.2", true, "0.17.2", src.clone())
                .await
                .will_install
        );
        let down = run("0.16.0", false, "0.17.2", src.clone()).await;
        assert!(down.will_install && !down.update_available);
        assert_eq!(
            down.archive_url,
            format!(
                "{}/oops-rs/senate/releases/download/v0.16.0/senate-v0.16.0-x86_64-unknown-linux-gnu.tar.gz",
                server.url
            )
        );
        src.download_base = Some("https://mirror.example/senate/".into());
        let mirrored = run("0.18.0", false, "0.17.2", src).await;
        assert_eq!(
            mirrored.archive_url,
            "https://mirror.example/senate/senate-v0.18.0-x86_64-unknown-linux-gnu.tar.gz"
        );
        assert_eq!(
            mirrored.checksums_url,
            "https://mirror.example/senate/SHA256SUMS.txt"
        );
        assert_eq!(
            mirrored.release_page,
            format!("{}/oops-rs/senate/releases/tag/v0.18.0", server.url)
        );
    }

    async fn release_with(
        tag: &'static str,
        archive: Vec<u8>,
        sums: String,
        target: Target,
    ) -> Server {
        let name = format!(
            "senate-{tag}-{}.{}",
            target.triple,
            target.archive.extension()
        );
        serve(Release {
            tag,
            redirect: true,
            assets: vec![(name, archive), (SUMS.into(), sums.into_bytes())],
        })
        .await
    }

    async fn plan_latest(server: &Server, exe: &Path, target: Target) -> Plan {
        plan(
            &source(server),
            target,
            &Want::default(),
            &v("0.17.2"),
            exe,
            None,
            EN,
        )
        .await
        .unwrap()
    }

    /// [`install`], whatever the programs are.
    async fn put(
        plan: &Plan,
        target: Target,
        progress: &mut dyn FnMut(Progress),
    ) -> anyhow::Result<Vec<PathBuf>> {
        install(plan, target, EN, &|_, _| Ok(()), progress).await
    }

    #[tokio::test]
    async fn an_update_downloads_verifies_and_replaces_both_binaries() {
        let target = Target::MACOS_ARM;
        let stem = format!("senate-v0.18.0-{}", target.triple);
        let archive = tar_gz(
            &stem,
            &[
                ("senate", b"new senate"),
                ("senated", b"new senated"),
                ("README.md", b"readme"),
            ],
        );
        let name = format!("{stem}.tar.gz");
        let other = "0".repeat(64);
        let sums = format!(
            "{other}  senate-v0.18.0-x86_64-unknown-linux-gnu.tar.gz\n{}",
            sums_for(&name, &archive)
        );
        let server = release_with("v0.18.0", archive, sums, target).await;
        let dir = tempfile::tempdir().unwrap();
        let exe = installed(dir.path());
        let plan = plan_latest(&server, &exe, target).await;
        let mut said = Vec::new();
        let written = put(&plan, target, &mut |event| {
            if let Progress::Message(line) = event {
                said.push(line);
            }
        })
        .await
        .unwrap();
        let canonical = dir.path().canonicalize().unwrap();
        assert_eq!(
            written,
            vec![canonical.join("senate"), canonical.join("senated")]
        );
        assert_eq!(std::fs::read(&exe).unwrap(), b"new senate");
        assert_eq!(
            std::fs::read(dir.path().join("senated")).unwrap(),
            b"new senated"
        );
        assert!(!dir.path().join("README.md").exists());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            for bin in ["senate", "senated"] {
                let mode = std::fs::metadata(dir.path().join(bin))
                    .unwrap()
                    .permissions()
                    .mode();
                assert_eq!(mode & 0o777, 0o755, "{bin}");
            }
        }
        assert!(
            said.iter().any(|line| line.starts_with("verified SHA-256")),
            "{said:?}"
        );
    }

    #[tokio::test]
    async fn an_install_reports_download_bytes_and_completion() {
        let target = Target::MACOS_ARM;
        let stem = format!("senate-v0.18.0-{}", target.triple);
        let archive = tar_gz(
            &stem,
            &[("senate", b"new senate"), ("senated", b"new senated")],
        );
        let expected_len = archive.len() as u64;
        let name = format!("{stem}.tar.gz");
        let sums = sums_for(&name, &archive);
        let server = release_with("v0.18.0", archive, sums, target).await;
        let dir = tempfile::tempdir().unwrap();
        let exe = installed(dir.path());
        let plan = plan_latest(&server, &exe, target).await;
        let mut events = Vec::new();
        put(&plan, target, &mut |event| events.push(event))
            .await
            .unwrap();
        assert!(events.iter().any(|e| matches!(
            e,
            Progress::Download(DownloadProgress { downloaded: 0, total: Some(t) }) if *t == expected_len
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            Progress::DownloadFinished(DownloadProgress { downloaded, total: Some(t) })
                if *downloaded == expected_len && *t == expected_len
        )));
    }

    #[tokio::test]
    async fn a_windows_zip_installs_with_the_old_exe_moved_aside() {
        let target = Target::WINDOWS_X64;
        let stem = format!("senate-v0.18.0-{}", target.triple);
        let archive = zip(
            &stem,
            &[("senate.exe", b"new"), ("senated.exe", b"newd")],
            '/',
        );
        let sums = sums_for(&format!("{stem}.zip"), &archive);
        let server = release_with("v0.18.0", archive, sums, target).await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("senate.exe"), b"old").unwrap();
        let exe = dir.path().join("senate.exe");
        let plan = plan_latest(&server, &exe, target).await;
        let installed = put(&plan, target, &mut |_| {}).await.unwrap();
        assert_eq!(installed.len(), 2);
        assert_eq!(std::fs::read(&exe).unwrap(), b"new");
        assert_eq!(
            std::fs::read(dir.path().join("senated.exe")).unwrap(),
            b"newd"
        );
        assert_eq!(
            std::fs::read(dir.path().join("senate.exe.old")).unwrap(),
            b"old"
        );
    }

    #[tokio::test]
    async fn a_windows_update_replaces_the_launcher_when_the_zip_includes_it() {
        let target = Target::WINDOWS_X64;
        let stem = format!("senate-v0.18.0-{}", target.triple);
        let archive = zip(
            &stem,
            &[
                ("senate.exe", b"new"),
                ("senated.exe", b"newd"),
                (WINDOWS_LAUNCHER, b"new launcher"),
            ],
            '/',
        );
        let sums = sums_for(&format!("{stem}.zip"), &archive);
        let server = release_with("v0.18.0", archive, sums, target).await;
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("senate.exe");
        std::fs::write(&exe, b"old senate").unwrap();
        let plan = plan_latest(&server, &exe, target).await;
        let launcher = plan.install_dir.join(WINDOWS_LAUNCHER);
        std::fs::write(&launcher, b"old launcher").unwrap();
        let installed = put(&plan, target, &mut |_| {}).await.unwrap();
        assert_eq!(installed.last(), Some(&launcher));
        assert_eq!(std::fs::read(&launcher).unwrap(), b"new launcher");
        let old = aside_name(&launcher);
        assert_eq!(std::fs::read(&old).unwrap(), b"old launcher");
        remove_aside(dir.path(), target);
        assert!(!old.exists());
    }

    #[tokio::test]
    async fn a_checksum_mismatch_changes_nothing() {
        let target = Target::MACOS_ARM;
        let stem = format!("senate-v0.18.0-{}", target.triple);
        let archive = tar_gz(&stem, &[("senate", b"evil"), ("senated", b"evil")]);
        let sums = format!("{}  {stem}.tar.gz\n", "ab".repeat(32));
        let server = release_with("v0.18.0", archive, sums, target).await;
        let dir = tempfile::tempdir().unwrap();
        let exe = installed(dir.path());
        let plan = plan_latest(&server, &exe, target).await;
        let error = put(&plan, target, &mut |_| {}).await.unwrap_err();
        assert!(error.to_string().contains("SHA-256 mismatch"), "{error:#}");
        assert_eq!(std::fs::read(&exe).unwrap(), b"old senate");
        assert_eq!(
            std::fs::read(dir.path().join("senated")).unwrap(),
            b"old senated"
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[tokio::test]
    async fn a_missing_checksum_or_binary_changes_nothing() {
        let target = Target::MACOS_ARM;
        let stem = format!("senate-v0.18.0-{}", target.triple);
        // No entry for this archive.
        let archive = tar_gz(&stem, &[("senate", b"new"), ("senated", b"new")]);
        let sums = sums_for("senate-v0.18.0-other.tar.gz", &archive);
        let server = release_with("v0.18.0", archive, sums, target).await;
        let dir = tempfile::tempdir().unwrap();
        let exe = installed(dir.path());
        let plan = plan_latest(&server, &exe, target).await;
        let error = put(&plan, target, &mut |_| {}).await.unwrap_err();
        assert!(
            error.to_string().contains("not found in SHA256SUMS.txt"),
            "{error:#}"
        );
        assert_eq!(std::fs::read(&exe).unwrap(), b"old senate");
        drop(server);

        // A checked archive without senated.
        let archive = tar_gz(&stem, &[("senate", b"new")]);
        let sums = sums_for(&format!("{stem}.tar.gz"), &archive);
        let server = release_with("v0.18.0", archive, sums, target).await;
        let plan = plan_latest(&server, &exe, target).await;
        let error = put(&plan, target, &mut |_| {}).await.unwrap_err();
        assert!(format!("{error:#}").contains("senated"), "{error:#}");
        assert_eq!(std::fs::read(&exe).unwrap(), b"old senate");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[tokio::test]
    async fn a_release_without_this_platform_says_so() {
        let server = serve(Release {
            tag: "v0.18.0",
            redirect: true,
            ..Release::default()
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let exe = installed(dir.path());
        let plan = plan_latest(&server, &exe, Target::LINUX_ARM).await;
        let error = put(&plan, Target::LINUX_ARM, &mut |_| {})
            .await
            .unwrap_err();
        let error = format!("{error:#}");
        assert!(
            error.contains("has prebuilt binaries for aarch64-unknown-linux-gnu"),
            "{error}"
        );
    }

    /// The programs are looked at where they are to run, not in a temporary
    /// folder; what is refused then replaces nothing.
    #[tokio::test]
    async fn a_program_refused_after_the_download_changes_nothing() {
        let target = Target::MACOS_ARM;
        let stem = format!("senate-v0.18.0-{}", target.triple);
        let archive = tar_gz(&stem, &[("senate", b"new"), ("senated", b"newd")]);
        let sums = sums_for(&format!("{stem}.tar.gz"), &archive);
        let server = release_with("v0.18.0", archive, sums, target).await;
        let dir = tempfile::tempdir().unwrap();
        let exe = installed(dir.path());
        let plan = plan_latest(&server, &exe, target).await;
        let seen = std::cell::RefCell::new(Vec::new());
        let error = install(
            &plan,
            target,
            EN,
            &|path, name| {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    let mode = std::fs::metadata(path)?.permissions().mode();
                    assert_eq!(mode & 0o777, 0o755, "{name}");
                }
                assert_eq!(path.parent(), Some(plan.install_dir.as_path()));
                let old = std::fs::read(plan.install_dir.join(name))?;
                assert_eq!(old, format!("old {name}").into_bytes());
                seen.borrow_mut()
                    .push((name.to_owned(), std::fs::read(path)?));
                anyhow::ensure!(name != "senated", "not this one");
                Ok(())
            },
            &mut |_| {},
        )
        .await
        .unwrap_err();
        assert_eq!(error.root_cause().to_string(), "not this one");
        assert_eq!(
            seen.into_inner(),
            [
                ("senate".to_owned(), b"new".to_vec()),
                ("senated".to_owned(), b"newd".to_vec())
            ]
        );
        assert_eq!(std::fs::read(&exe).unwrap(), b"old senate");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    // ---- Cargo installs, the crates index and mirrors: no GitHub ----

    /// A server answering `files` (path → body; a missing path is 404) and
    /// counting every request, and those to GitHub's paths.
    struct Mock {
        server: Server,
        hits: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl Mock {
        fn github_hits(&self) -> usize {
            self.hits
                .lock()
                .unwrap()
                .iter()
                .filter(|path| path.contains("/releases") || path.starts_with("/repos/"))
                .count()
        }
    }

    async fn mock(files: Vec<(&'static str, String)>) -> Mock {
        use axum::http::{StatusCode, Uri};
        use axum::response::IntoResponse;
        use std::sync::{Arc, Mutex};
        let hits: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = hits.clone();
        let app = axum::Router::new().fallback(move |uri: Uri| {
            let seen = seen.clone();
            let files = files.clone();
            async move {
                seen.lock().unwrap().push(uri.path().to_owned());
                match files.iter().find(|(path, _)| *path == uri.path()) {
                    Some((_, body)) => body.clone().into_response(),
                    None => StatusCode::NOT_FOUND.into_response(),
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Mock {
            server: Server { url, task },
            hits,
        }
    }

    fn mock_source(mock: &Mock, download_base: Option<String>) -> Source {
        Source {
            repo: "oops-rs/senate".into(),
            github: mock.server.url.clone(),
            api: mock.server.url.clone(),
            download_base,
            crates_index: mock.server.url.clone(),
        }
    }

    const INDEX: &str = concat!(
        r#"{"name":"senate","vers":"0.34.0","deps":[],"cksum":"a","features":{},"yanked":false}"#,
        "\n",
        r#"{"name":"senate","vers":"0.36.0","deps":[],"cksum":"b","features":{},"yanked":false}"#,
        "\n",
        r#"{"name":"senate","vers":"0.37.0","deps":[],"cksum":"c","features":{},"yanked":true}"#,
        "\n",
        r#"{"name":"senate","vers":"0.38.0-rc.1","deps":[],"cksum":"d","features":{},"yanked":false}"#,
        "\n",
        r#"{"name":"senate","vers":"0.35.1","deps":[],"cksum":"e","features":{},"yanked":false}"#,
        "\n",
    );

    #[cfg(unix)]
    #[test]
    fn cargo_installs_are_recognised_by_cargo_s_bin_directory() {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("cargo/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("senate"), b"senate").unwrap();
        let elsewhere = root.path().join("local/bin");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("senate"), b"senate").unwrap();
        assert!(cargo_managed(&bin.join("senate"), Some(&bin)));
        assert!(!cargo_managed(&elsewhere.join("senate"), Some(&bin)));
        assert!(!cargo_managed(&bin.join("senate"), None));
        assert!(
            !cargo_managed(&bin.join("senate"), Some(&root.path().join("missing"))),
            "a missing cargo bin holds nothing"
        );
        // A link to the cargo binary is the cargo binary.
        let link = elsewhere.join("linked");
        std::os::unix::fs::symlink(bin.join("senate"), &link).unwrap();
        assert!(cargo_managed(&link, Some(&bin)));
        // A subdirectory of cargo's bin is not cargo's.
        std::fs::create_dir_all(bin.join("nested")).unwrap();
        std::fs::write(bin.join("nested/senate"), b"senate").unwrap();
        assert!(!cargo_managed(&bin.join("nested/senate"), Some(&bin)));
    }

    #[test]
    fn the_sparse_index_path_follows_cargo_s_layout() {
        assert_eq!(
            sparse_index_url(CRATES_INDEX, "senate"),
            "https://index.crates.io/se/na/senate"
        );
        assert_eq!(
            sparse_index_url("sparse+https://r.internal/index/", "Senate"),
            "https://r.internal/index/se/na/senate"
        );
        assert_eq!(sparse_index_url("http://x", "a"), "http://x/1/a");
        assert_eq!(sparse_index_url("http://x", "ab"), "http://x/2/ab");
        assert_eq!(sparse_index_url("http://x", "abc"), "http://x/3/a/abc");
    }

    #[test]
    fn the_sparse_index_gives_the_newest_version_not_yanked() {
        assert_eq!(version_from_sparse_index(INDEX, None), Some(v("0.36.0")));
        assert_eq!(
            version_from_sparse_index(INDEX, Some(&v("0.34.0"))),
            Some(v("0.34.0"))
        );
        assert_eq!(
            version_from_sparse_index(INDEX, Some(&v("0.37.0"))),
            None,
            "a yanked version is not installable"
        );
        assert_eq!(version_from_sparse_index(INDEX, Some(&v("9.9.9"))), None);
        // One line, no trailing newline; blank and broken lines skipped.
        let one = r#"{"name":"senate","vers":"0.18.0","yanked":false}"#;
        assert_eq!(version_from_sparse_index(one, None), Some(v("0.18.0")));
        let messy = format!("\n{one}\nnot json\n\n");
        assert_eq!(version_from_sparse_index(&messy, None), Some(v("0.18.0")));
        // Only pre-releases: the newest of them.
        let pre = r#"{"name":"senate","vers":"1.0.0-rc.2"}"#;
        assert_eq!(version_from_sparse_index(pre, None), Some(v("1.0.0-rc.2")));
        assert_eq!(version_from_sparse_index("", None), None);
        let yanked = r#"{"name":"senate","vers":"0.1.0","yanked":true}"#;
        assert_eq!(version_from_sparse_index(yanked, None), None);
    }

    #[tokio::test]
    async fn a_cargo_update_reads_the_crates_index_and_plans_cargo_install() {
        let mock = mock(vec![("/se/na/senate", INDEX.to_owned())]).await;
        let source = mock_source(&mock, None);
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("cargo/bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = installed(&bin);

        let plan = plan_cargo(
            &source,
            &Want::default(),
            &v("0.35.1"),
            &exe,
            Some(&bin),
            EN,
        )
        .await
        .unwrap();
        assert!(plan.update_available && plan.will_install);
        assert_eq!(
            (plan.tag.as_str(), plan.target_version.as_str()),
            ("v0.36.0", "0.36.0")
        );
        let cargo = plan.cargo.as_ref().unwrap();
        assert_eq!(cargo.index_url, format!("{}/se/na/senate", mock.server.url));
        assert_eq!(
            cargo.command[1..],
            [
                "install",
                "--locked",
                "--version",
                "0.36.0",
                "senate",
                "senated"
            ],
            "into cargo's own bin: no --root"
        );
        assert_eq!(plan.install_dir, bin.canonicalize().unwrap());
        assert!(plan.archive_url.is_empty() && plan.release_page.is_empty());
        let json = serde_json::to_string(&plan).unwrap();
        assert!(
            !json.contains("github") && !json.contains("archive_url"),
            "{json}"
        );

        // Up to date: nothing to install, unless forced.
        let same = plan_cargo(
            &source,
            &Want::default(),
            &v("0.36.0"),
            &exe,
            Some(&bin),
            EN,
        )
        .await
        .unwrap();
        assert!(!same.update_available && !same.will_install);
        let forced = Want {
            version: None,
            force: true,
        };
        let forced = plan_cargo(&source, &forced, &v("0.36.0"), &exe, Some(&bin), EN)
            .await
            .unwrap();
        assert!(forced.will_install);
        assert!(
            forced
                .cargo
                .unwrap()
                .command
                .contains(&"--force".to_owned())
        );

        // A named version is checked against the index: an older one is
        // installed, a yanked one refused.
        let older = Want {
            version: Some("v0.34.0".into()),
            force: false,
        };
        let older = plan_cargo(&source, &older, &v("0.36.0"), &exe, Some(&bin), EN)
            .await
            .unwrap();
        assert!(older.will_install && !older.update_available);
        assert!(older.cargo.unwrap().command.contains(&"0.34.0".to_owned()));
        let yanked = Want {
            version: Some("0.37.0".into()),
            force: false,
        };
        let error = plan_cargo(&source, &yanked, &v("0.36.0"), &exe, Some(&bin), EN)
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("missing or yanked"),
            "{error:#}"
        );

        // `--cargo` for a senate outside cargo's bin installs beside it.
        let local = root.path().join("local/bin");
        std::fs::create_dir_all(&local).unwrap();
        let other = installed(&local);
        let plan = plan_cargo(
            &source,
            &Want::default(),
            &v("0.35.1"),
            &other,
            Some(&bin),
            EN,
        )
        .await
        .unwrap();
        let command = plan.cargo.unwrap().command;
        let root_at = command.iter().position(|arg| arg == "--root").unwrap();
        assert_eq!(
            Path::new(&command[root_at + 1]),
            local.canonicalize().unwrap().parent().unwrap()
        );
        assert_eq!(mock.github_hits(), 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_cargo_install_runs_cargo_and_returns_both_binaries() {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let fake = root.path().join("fake-cargo");
        let log = root.path().join("args");
        std::fs::write(
            &fake,
            format!(
                "#!/bin/sh\necho \"$@\" > '{}'\nprintf new > '{}/senate'\nprintf new > '{}/senated'\n",
                log.display(),
                bin.display(),
                bin.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let plan = Plan {
            cargo: Some(CargoPlan {
                index_url: "http://index".into(),
                command: vec![
                    fake.display().to_string(),
                    "install".into(),
                    "--locked".into(),
                    "--version".into(),
                    "0.36.0".into(),
                    "senate".into(),
                    "senated".into(),
                ],
            }),
            install_dir: bin.clone(),
            ..dry_plan()
        };
        let installed = install_cargo(&plan, Target::LINUX_X64, EN).unwrap();
        assert_eq!(installed, [bin.join("senate"), bin.join("senated")]);
        assert_eq!(
            std::fs::read_to_string(&log).unwrap().trim(),
            "install --locked --version 0.36.0 senate senated"
        );

        let failing = Plan {
            cargo: Some(CargoPlan {
                index_url: "http://index".into(),
                command: vec!["/usr/bin/false".into()],
            }),
            ..plan.clone()
        };
        assert!(install_cargo(&failing, Target::LINUX_X64, EN).is_err());

        // On Windows Cargo finds a copy it can replace, the running program
        // being aside, and a Cargo that fails leaves that copy.
        let exe = bin.join("senate.exe");
        std::fs::write(&exe, "running").unwrap();
        std::fs::write(bin.join("senated.exe"), "old").unwrap();
        assert!(install_cargo(&failing, Target::WINDOWS_X64, EN).is_err());
        assert_eq!(std::fs::read(&exe).unwrap(), b"running");
        std::fs::write(
            &fake,
            format!(
                "#!/bin/sh\nfor bin in senate senated; do\n  [ -e '{0}'/$bin.exe ] && [ -e '{0}'/$bin.exe.old ] || exit 1\n  printf new > '{0}'/$bin.exe\ndone\n",
                bin.display()
            ),
        )
        .unwrap();
        install_cargo(&plan, Target::WINDOWS_X64, EN).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"new");
        let old = std::fs::read(bin.join("senate.exe.old")).unwrap();
        assert_eq!(old, b"running");
    }

    /// A plan with nothing in it, for tests to fill in.
    #[cfg(unix)]
    fn dry_plan() -> Plan {
        Plan {
            repo: CRATE.into(),
            target: "cargo",
            archive_kind: ArchiveKind::TarGz,
            current_version: "0.35.1".into(),
            tag: "v0.36.0".into(),
            target_version: "0.36.0".into(),
            update_available: true,
            will_install: true,
            archive_url: String::new(),
            checksums_url: String::new(),
            install_dir: PathBuf::new(),
            homebrew: false,
            release_page: String::new(),
            cargo: None,
        }
    }

    #[tokio::test]
    async fn a_mirror_names_its_latest_version_without_github() {
        let mock = mock(vec![("/mirror/LATEST", "v0.36.0\n".to_owned())]).await;
        let base = format!("{}/mirror", mock.server.url);
        let source = mock_source(&mock, Some(base.clone()));
        let dir = tempfile::tempdir().unwrap();
        let exe = installed(dir.path());
        let plan = plan(
            &source,
            Target::MACOS_ARM,
            &Want::default(),
            &v("0.35.1"),
            &exe,
            None,
            EN,
        )
        .await
        .unwrap();
        assert_eq!(plan.tag, "v0.36.0");
        assert!(plan.update_available);
        assert_eq!(
            plan.archive_url,
            format!("{base}/senate-v0.36.0-aarch64-apple-darwin.tar.gz")
        );
        assert_eq!(plan.checksums_url, format!("{base}/SHA256SUMS.txt"));
        assert_eq!(*mock.hits.lock().unwrap(), ["/mirror/LATEST"]);
        assert_eq!(mock.github_hits(), 0);

        // A bare version is read the same.
        let bare = mock_with_latest("0.36.0").await;
        let source = mock_source(&bare, Some(format!("{}/mirror", bare.server.url)));
        assert_eq!(
            mirror_latest(&source, source.download_base.as_deref().unwrap(), EN)
                .await
                .unwrap(),
            "v0.36.0"
        );
        // Something that is not one version is refused, not guessed at.
        for junk in ["", "v0.36.0 v0.37.0", &"9".repeat(65), "<html>"] {
            let bad = mock_with_latest(junk).await;
            let source = mock_source(&bad, Some(format!("{}/mirror", bad.server.url)));
            assert!(
                mirror_latest(&source, source.download_base.as_deref().unwrap(), EN)
                    .await
                    .is_err(),
                "{junk:?}"
            );
            assert_eq!(bad.github_hits(), 0);
        }
    }

    async fn mock_with_latest(latest: &str) -> Mock {
        mock(vec![("/mirror/LATEST", latest.to_owned())]).await
    }

    #[tokio::test]
    async fn a_mirror_without_latest_asks_the_crates_index_before_github() {
        let mock = mock(vec![("/se/na/senate", INDEX.to_owned())]).await;
        let base = format!("{}/mirror", mock.server.url);
        let index = mock_source(&mock, Some(base));
        assert_eq!(
            mirror_latest(&index, index.download_base.as_deref().unwrap(), EN)
                .await
                .unwrap(),
            "v0.36.0"
        );
        assert_eq!(
            *mock.hits.lock().unwrap(),
            ["/mirror/LATEST", "/se/na/senate"]
        );
        assert_eq!(mock.github_hits(), 0);

        // Neither: GitHub's redirect is the last resort.
        let server = serve(Release {
            tag: "v0.18.0",
            redirect: true,
            ..Release::default()
        })
        .await;
        let mut github = source(&server);
        github.download_base = Some(format!("{}/mirror", server.url));
        assert_eq!(
            mirror_latest(&github, github.download_base.as_deref().unwrap(), EN)
                .await
                .unwrap(),
            "v0.18.0"
        );
    }
}
