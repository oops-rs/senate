//! Releases (the `updater` feature): find the release to install, download its archive for
//! this platform, check it against the release's `SHA256SUMS.txt`, and put
//! the new `senate` and `senated` where the running `senate` lives.
//!
//! It reads releases exactly as `install.sh` and `install.ps1` do: the
//! latest tag from the `/releases/latest` redirect (the GitHub API as a
//! fallback), the archive `senate-<tag>-<target>.<tar.gz|zip>` with a
//! folder of the same name inside, and `SHA256SUMS.txt` beside it.
//! `SENATE_REPO` and `SENATE_DOWNLOAD_BASE_URL` mean what they mean there.
//!
//! Nothing installed is touched until the archive's checksum matches and
//! both binaries are out of it. A binary is never rewritten in place
//! (macOS kills a signed binary whose pages change under it): the new one
//! is copied beside the old under a temporary name and renamed over it, so
//! a running `senate` or `senated` keeps the file it started from. On
//! Windows, where a running `.exe` cannot be replaced, the old one is first
//! renamed aside to `<name>.old` and removed on a later run.
//!
//! The installed service runs its own copies in `<home>/bin`, which
//! installing the service again replaces: that is the caller's next step.
//!
//! Neither path needs GitHub. A `senate` that Cargo installed (in
//! `$CARGO_HOME/bin`), or `senate update --cargo`, is updated by
//! `cargo install`, the version read from the crates.io sparse index
//! (`SENATE_CRATES_INDEX_URL` for another registry). With
//! `SENATE_DOWNLOAD_BASE_URL` (a mirror) the latest version is the
//! mirror's `LATEST` file, crates.io and GitHub asked only when it has none.

use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail};
use semver::Version;
use senate_core::Locale;
use serde::Serialize;
use sha2::{Digest, Sha256};

pub use super::policy::{cargo_bin_dir, cargo_managed, homebrew_cellar, homebrew_managed};
#[doc(hidden)]
pub use crate::program::aside_name;

pub const DEFAULT_REPO: &str = "oops-rs/senate";
/// The crates.io sparse index (`SENATE_CRATES_INDEX_URL` replaces it).
pub const CRATES_INDEX: &str = "https://index.crates.io";
/// The crate `cargo install` updates (with `senated`).
pub const CRATE: &str = "senate";
const GITHUB: &str = "https://github.com";
const GITHUB_API: &str = "https://api.github.com";
#[doc(hidden)]
pub const SUMS: &str = "SHA256SUMS.txt";
/// The binaries every release archive carries, without `.exe`.
pub const BINARIES: [&str; 2] = ["senate", "senated"];
#[doc(hidden)]
pub const WINDOWS_LAUNCHER: &str = "senatedw.exe";

/// The most bytes a release archive may have: a larger one (by its
/// `Content-Length` or by what arrives) is refused before more is read.
pub const MAX_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;
/// The most bytes `Senate-<v>.dmg` may have.
pub const MAX_DMG_BYTES: u64 = 512 * 1024 * 1024;
/// The most bytes `SHA256SUMS.txt` may have.
pub const MAX_SUMS_BYTES: u64 = 1024 * 1024;

/// How a release archive is packed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ArchiveKind {
    TarGz,
    Zip,
}

impl ArchiveKind {
    /// `tar.gz` or `zip`.
    pub fn extension(self) -> &'static str {
        match self {
            Self::TarGz => "tar.gz",
            Self::Zip => "zip",
        }
    }
}

/// A platform releases are built for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Target {
    pub triple: &'static str,
    pub archive: ArchiveKind,
    /// `.exe` on Windows.
    pub exe_suffix: &'static str,
}

impl Target {
    pub const MACOS_ARM: Self = Self {
        triple: "aarch64-apple-darwin",
        archive: ArchiveKind::TarGz,
        exe_suffix: "",
    };
    pub const LINUX_X64: Self = Self {
        triple: "x86_64-unknown-linux-gnu",
        archive: ArchiveKind::TarGz,
        exe_suffix: "",
    };
    pub const LINUX_ARM: Self = Self {
        triple: "aarch64-unknown-linux-gnu",
        archive: ArchiveKind::TarGz,
        exe_suffix: "",
    };
    /// This machine, for `cargo install`, which builds for it whether or
    /// not releases are published for it.
    pub const HOST: Self = Self {
        triple: "host",
        archive: ArchiveKind::TarGz,
        exe_suffix: if cfg!(windows) { ".exe" } else { "" },
    };
    pub const WINDOWS_X64: Self = Self {
        triple: "x86_64-pc-windows-msvc",
        archive: ArchiveKind::Zip,
        exe_suffix: ".exe",
    };

    /// The platform this `senate` was built for.
    pub fn current(locale: Locale) -> anyhow::Result<Self> {
        let env = if cfg!(target_env = "gnu") {
            "gnu"
        } else if cfg!(target_env = "musl") {
            "musl"
        } else if cfg!(target_env = "msvc") {
            "msvc"
        } else {
            ""
        };
        Self::for_platform(std::env::consts::OS, std::env::consts::ARCH, env, locale)
    }

    /// The release target for `os`/`arch`/`env` as `std::env::consts` and
    /// `target_env` name them; a platform with no prebuilt binaries is
    /// refused with how to build them instead.
    pub fn for_platform(os: &str, arch: &str, env: &str, locale: Locale) -> anyhow::Result<Self> {
        match (os, arch, env) {
            ("macos", "aarch64", _) => Ok(Self::MACOS_ARM),
            ("macos", "x86_64", _) => bail!(
                "{}",
                locale.pick(
                    "Intel macOS（x86_64）没有预编译的版本；请用 Cargo 安装：cargo install senate senated",
                    "Intel macOS (x86_64) prebuilt binaries are not published; install via Cargo: cargo install senate senated",
                )
            ),
            ("linux", "x86_64", "gnu") => Ok(Self::LINUX_X64),
            ("linux", "aarch64", "gnu") => Ok(Self::LINUX_ARM),
            ("windows", "x86_64", _) => Ok(Self::WINDOWS_X64),
            _ => {
                let platform = if env.is_empty() {
                    format!("{os}/{arch}")
                } else {
                    format!("{os}/{arch}/{env}")
                };
                bail!(
                    "{}",
                    locale.pick(
                        format!("{platform} 没有预编译的版本；请用 Cargo 安装：cargo install senate senated"),
                        format!("no prebuilt binaries are published for {platform}; install via Cargo: cargo install senate senated"),
                    )
                )
            }
        }
    }

    /// `senate` or `senate.exe`.
    pub fn exe(&self, name: &str) -> String {
        format!("{name}{}", self.exe_suffix)
    }
}

/// Where releases come from.
#[derive(Debug, Clone)]
pub struct Source {
    /// `owner/name` on GitHub (`SENATE_REPO`).
    pub repo: String,
    /// `https://github.com`, or a test server.
    pub github: String,
    /// `https://api.github.com`, or a test server.
    pub api: String,
    /// The folder a version's assets are in, in place of
    /// `<github>/<repo>/releases/download/<tag>` (`SENATE_DOWNLOAD_BASE_URL`).
    pub download_base: Option<String>,
    /// The sparse registry index versions are read from
    /// (`SENATE_CRATES_INDEX_URL`, else crates.io).
    pub crates_index: String,
}

impl Source {
    /// Senate's own releases, whatever the environment says: what an
    /// unattended (`[update] mode = "auto"`) or control-plane-triggered
    /// (`[update] remote = true`) update reads. `SENATE_REPO`,
    /// `SENATE_DOWNLOAD_BASE_URL` and `SENATE_CRATES_INDEX_URL` are only for
    /// a person at their own terminal (`senate update`).
    pub fn official() -> Self {
        Self {
            repo: DEFAULT_REPO.to_owned(),
            github: GITHUB.to_owned(),
            api: GITHUB_API.to_owned(),
            download_base: None,
            crates_index: CRATES_INDEX.to_owned(),
        }
    }

    /// Whether this is [`Source::official`].
    pub fn is_official(&self) -> bool {
        self.repo == DEFAULT_REPO
            && self.github == GITHUB
            && self.api == GITHUB_API
            && self.download_base.is_none()
            && self.crates_index == CRATES_INDEX
    }

    pub fn from_env() -> Self {
        let var = |key| {
            std::env::var(key)
                .ok()
                .filter(|v: &String| !v.trim().is_empty())
        };
        Self {
            repo: var("SENATE_REPO").unwrap_or_else(|| DEFAULT_REPO.to_owned()),
            github: GITHUB.to_owned(),
            api: GITHUB_API.to_owned(),
            download_base: var("SENATE_DOWNLOAD_BASE_URL"),
            crates_index: var("SENATE_CRATES_INDEX_URL").unwrap_or_else(|| CRATES_INDEX.to_owned()),
        }
    }

    /// The index file of [`CRATE`] in `crates_index`.
    pub fn crate_index_url(&self) -> String {
        sparse_index_url(&self.crates_index, CRATE)
    }

    pub(crate) fn base(&self, tag: &str) -> String {
        match &self.download_base {
            Some(base) => base.trim_end_matches('/').to_owned(),
            None => format!("{}/{}/releases/download/{tag}", self.github, self.repo),
        }
    }

    /// The release's page, where the Senate app's `.dmg` is too.
    pub fn release_page(&self, tag: &str) -> String {
        format!("{}/{}/releases/tag/{tag}", self.github, self.repo)
    }
}

/// `0.18.0` or `v0.18.0` as the release tag (`v0.18.0`) and its version.
pub fn normalize_tag(text: &str, locale: Locale) -> anyhow::Result<(String, Version)> {
    let text = text.trim();
    let bare = text.strip_prefix('v').unwrap_or(text);
    let version = Version::parse(bare).map_err(|_| {
        anyhow::anyhow!(
            "{}",
            locale.pick(
                format!("不是有效的版本号：{text:?}（应形如 0.18.0 或 v0.18.0）"),
                format!("not a release version: {text:?} (expected e.g. 0.18.0 or v0.18.0)"),
            )
        )
    })?;
    Ok((format!("v{bare}"), version))
}

/// The marker Senate.app writes beside the `senate` and `senated` it
/// installs, and in the Senate home it set up
/// (apps/macos/Senate/ManagedDaemon.swift).
pub const APP_MANAGED_MARKER: &str = ".managed-by-app";

/// How Senate.app has a hand in the `senate` at `exe`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppManaged {
    /// It is inside the app bundle: replacing it would break the app's
    /// signature.
    Bundle,
    /// It is the copy the app installed for the service. The app puts a
    /// newer one there; so may `senate update`, which keeps the marker.
    Copy,
    /// It is somewhere else, but the app set up the Senate home and runs
    /// its own copy there.
    Home,
}

/// How Senate.app manages the `senate` at `exe` (canonical) for the Senate
/// home `home`; `None` for a binary someone installed by hand for a home
/// they set up.
pub fn app_managed(exe: &Path, home: Option<&Path>) -> Option<AppManaged> {
    let in_bundle = exe.parent().is_some_and(|helpers| {
        helpers.ends_with("Contents/Helpers")
            && helpers
                .parent()
                .and_then(Path::parent)
                .and_then(Path::extension)
                .is_some_and(|ext| ext == "app")
    });
    let in_support = exe.ancestors().any(|dir| {
        dir.ends_with("Library/Application Support/ai.elata.senate.macos")
            || dir.ends_with("Library/Application Support/dev.senate.app")
    });
    let marked = |dir: Option<&Path>| dir.is_some_and(|d| d.join(APP_MANAGED_MARKER).exists());
    if in_bundle {
        Some(AppManaged::Bundle)
    } else if in_support || marked(exe.parent()) {
        Some(AppManaged::Copy)
    } else {
        marked(home).then_some(AppManaged::Home)
    }
}

/// What `senate update` would do, before it downloads anything.
#[derive(Debug, Clone, Serialize)]
pub struct Plan {
    pub repo: String,
    pub target: &'static str,
    pub archive_kind: ArchiveKind,
    pub current_version: String,
    pub tag: String,
    pub target_version: String,
    /// The release is newer than this `senate`.
    pub update_available: bool,
    /// What this run installs: newer for the latest release; any other
    /// version when one was named; anything with `--force`.
    pub will_install: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub archive_url: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub checksums_url: String,
    pub install_dir: PathBuf,
    /// The running `senate` is Homebrew's: `brew upgrade senate` updates it.
    pub homebrew: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub release_page: String,
    /// Installed by `cargo install` instead of a release archive.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cargo: Option<CargoPlan>,
}

/// How a Cargo install is updated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CargoPlan {
    /// The sparse index file the version came from.
    pub index_url: String,
    /// `cargo install …`, as run.
    pub command: Vec<String>,
}

impl Plan {
    pub fn archive_name(&self) -> String {
        format!(
            "senate-{}-{}.{}",
            self.tag,
            self.target,
            self.archive_kind.extension()
        )
    }

    pub(crate) fn stem(&self) -> String {
        format!("senate-{}-{}", self.tag, self.target)
    }
}

/// What was asked of `senate update`.
#[derive(Debug, Clone, Default)]
pub struct Want {
    /// A release named with `--version`; the latest when none.
    pub version: Option<String>,
    pub force: bool,
}

/// The HTTP client releases are read with.
pub(crate) fn client(redirects: bool) -> anyhow::Result<reqwest::Client> {
    let policy = if redirects {
        reqwest::redirect::Policy::limited(10)
    } else {
        reqwest::redirect::Policy::none()
    };
    Ok(reqwest::Client::builder()
        .user_agent(concat!("senate/", env!("CARGO_PKG_VERSION")))
        .redirect(policy)
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(60))
        .build()?)
}

/// The latest release's tag: where `/releases/latest` redirects, else what
/// the GitHub API says.
pub async fn latest_tag(source: &Source, locale: Locale) -> anyhow::Result<String> {
    let url = format!("{}/{}/releases/latest", source.github, source.repo);
    if let Ok(response) = client(false)?.get(&url).send().await
        && response.status().is_redirection()
        && let Some(tag) = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .and_then(tag_from_location)
    {
        return Ok(tag);
    }
    #[derive(serde::Deserialize)]
    struct Latest {
        tag_name: String,
    }
    let api = format!("{}/repos/{}/releases/latest", source.api, source.repo);
    let latest: Option<Latest> = async {
        client(true)
            .ok()?
            .get(&api)
            .header(reqwest::header::ACCEPT, "application/vnd.github+json")
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?
            .json()
            .await
            .ok()
    }
    .await;
    match latest {
        Some(latest) if !latest.tag_name.trim().is_empty() => Ok(latest.tag_name.trim().to_owned()),
        _ => bail!(
            "{}",
            locale.pick(
                format!(
                    "无法从 {}/{}/releases 获取最新版本（用 --version vX.Y.Z 指定版本）",
                    source.github, source.repo
                ),
                format!(
                    "could not resolve the latest release tag from {}/{}/releases (pass --version vX.Y.Z explicitly)",
                    source.github, source.repo
                ),
            )
        ),
    }
}

/// `v0.18.0` out of `…/releases/tag/v0.18.0` (with any query dropped).
#[doc(hidden)]
pub fn tag_from_location(location: &str) -> Option<String> {
    let (_, tag) = location.split_once("/releases/tag/")?;
    let tag = tag.split(['?', '#', '/']).next()?.trim();
    (!tag.is_empty()).then(|| tag.to_owned())
}

/// Resolve what to install, for the `senate` at `exe` at `current`.
pub async fn plan(
    source: &Source,
    target: Target,
    want: &Want,
    current: &Version,
    exe: &Path,
    cellar: Option<&Path>,
    locale: Locale,
) -> anyhow::Result<Plan> {
    let exe = exe
        .canonicalize()
        .with_context(|| format!("resolving {}", exe.display()))?;
    let install_dir = exe
        .parent()
        .context("the running senate has no parent directory")?
        .to_path_buf();
    let tag = match &want.version {
        Some(version) => version.clone(),
        None => match &source.download_base {
            Some(base) => mirror_latest(source, base, locale).await?,
            None => latest_tag(source, locale).await?,
        },
    };
    let (tag, version) = normalize_tag(&tag, locale)?;
    let update_available = version > *current;
    let will_install = want.force
        || if want.version.is_some() {
            version != *current
        } else {
            update_available
        };
    let base = source.base(&tag);
    let mut plan = Plan {
        repo: source.repo.clone(),
        target: target.triple,
        archive_kind: target.archive,
        current_version: current.to_string(),
        target_version: version.to_string(),
        update_available,
        will_install,
        archive_url: String::new(),
        checksums_url: format!("{base}/{SUMS}"),
        install_dir,
        homebrew: homebrew_managed(&exe, cellar),
        release_page: source.release_page(&tag),
        cargo: None,
        tag,
    };
    plan.archive_url = format!("{base}/{}", plan.archive_name());
    Ok(plan)
}

/// The checksum `SHA256SUMS.txt` lists for `name` (`<hex>  <name>` or
/// `<hex> *<name>`), lowercased.
pub fn expected_sum(sums: &str, name: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        let hash = fields.next()?;
        let file = fields.next()?;
        let file = file.strip_prefix('*').unwrap_or(file);
        (file == name && hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| hash.to_ascii_lowercase())
    })
}

/// Check `archive` against the release's checksums.
pub fn verify(archive: &[u8], sums: &str, name: &str, locale: Locale) -> anyhow::Result<String> {
    let expected = expected_sum(sums, name).ok_or_else(|| {
        anyhow::anyhow!(
            "{}",
            locale.pick(
                format!("{SUMS} 中没有 {name} 的校验和"),
                format!("checksum entry for {name} not found in {SUMS}"),
            )
        )
    })?;
    let actual = hex::encode(Sha256::digest(archive));
    if actual != expected {
        bail!(
            "{}",
            locale.pick(
                format!("{name} 的 SHA-256 不符：应为 {expected}，实为 {actual}；没有改动任何已安装的文件"),
                format!("SHA-256 mismatch for {name}: expected {expected}, got {actual}; nothing installed was changed"),
            )
        );
    }
    Ok(actual)
}

/// Take `names` out of the archive's `stem/` folder into `dir`, and nothing
/// else. Older Windows archives can omit the service launcher.
pub fn extract(
    kind: ArchiveKind,
    archive: &[u8],
    stem: &str,
    names: &[String],
    dir: &Path,
) -> anyhow::Result<Vec<PathBuf>> {
    let wanted = |path: &str| -> Option<usize> {
        let path = path.replace('\\', "/");
        let path = path.strip_prefix("./").unwrap_or(&path);
        let (folder, file) = path.split_once('/')?;
        (folder == stem)
            .then(|| names.iter().position(|name| name == file))
            .flatten()
    };
    let mut found: Vec<Option<PathBuf>> = vec![None; names.len()];
    let mut write = |index: usize, reader: &mut dyn Read| -> anyhow::Result<()> {
        let path = dir.join(&names[index]);
        let mut file = std::fs::File::create(&path)?;
        std::io::copy(reader, &mut file)?;
        found[index] = Some(path);
        Ok(())
    };
    match kind {
        ArchiveKind::TarGz => {
            let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(Cursor::new(archive)));
            for entry in tar.entries()? {
                let mut entry = entry?;
                if !entry.header().entry_type().is_file() {
                    continue;
                }
                let path = entry.path()?.to_string_lossy().into_owned();
                if let Some(index) = wanted(&path) {
                    write(index, &mut entry)?;
                }
            }
        }
        ArchiveKind::Zip => {
            let mut zip = zip::ZipArchive::new(Cursor::new(archive))?;
            for i in 0..zip.len() {
                let mut entry = zip.by_index(i)?;
                if !entry.is_file() {
                    continue;
                }
                let path = entry.name()?.into_owned();
                if let Some(index) = wanted(&path) {
                    write(index, &mut entry)?;
                }
            }
        }
    }
    names
        .iter()
        .zip(found)
        .filter_map(|(name, path)| {
            if path.is_none() && kind == ArchiveKind::Zip && name == WINDOWS_LAUNCHER {
                return None;
            }
            Some(path.with_context(|| format!("the archive has no {stem}/{name}")))
        })
        .collect()
}

/// Put each `(new, name)` in `dir` as `name`. All are copied in beside
/// their destinations first; only when every copy is there is any renamed
/// over the old, so a failure before that leaves the old ones untouched.
/// `aside`: rename the old one to `<name>.old` first (Windows).
pub fn replace_binaries(dir: &Path, files: &[Program], aside: bool) -> anyhow::Result<()> {
    replace_binaries_with(dir, files, aside, &mut |_, _| Ok(false)).map(drop)
}

/// What [`replace_binaries_with`] fails with once some programs are the new
/// ones already: the next could not be replaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("only some of the programs were replaced")]
pub struct Partly;

/// [`replace_binaries`], with `prepare(staged, dest)` run on each staged
/// copy before any is renamed into place (where the service's `senated` is
/// signed). Returns, for each file, what `prepare` said.
pub fn replace_binaries_with(
    dir: &Path,
    files: &[Program],
    aside: bool,
    prepare: &mut dyn FnMut(&Path, &Path) -> anyhow::Result<bool>,
) -> anyhow::Result<Vec<bool>> {
    let pid = std::process::id();
    let mut prepared = Vec::with_capacity(files.len());
    let mut staged: Vec<(PathBuf, PathBuf)> = Vec::new();
    let unstage = |staged: &[(PathBuf, PathBuf)]| {
        for (tmp, _) in staged {
            let _ = std::fs::remove_file(tmp);
        }
    };
    for (new, name) in files {
        // The name stays at the end: Windows runs a copy that is an `.exe`.
        let tmp = dir.join(format!(".new-{pid}-{name}"));
        let dest = dir.join(name);
        let written = stage(new, &tmp).with_context(|| format!("writing {}", tmp.display()));
        match written.and_then(|()| prepare(&tmp, &dest)) {
            Ok(done) => prepared.push(done),
            Err(error) => {
                let _ = std::fs::remove_file(&tmp);
                unstage(&staged);
                return Err(error);
            }
        }
        staged.push((tmp, dest));
    }
    // `senate` comes first in a release and last here. As long as it is what
    // it was, the same command does all of this again.
    for (at, (tmp, dest)) in staged.iter().enumerate().rev() {
        if let Err(error) = crate::program::put(tmp, dest, aside) {
            unstage(&staged[..=at]);
            let error = anyhow::Error::from(error).context(format!("replacing {}", dest.display()));
            return Err(if at + 1 < staged.len() {
                error.context(Partly)
            } else {
                error
            });
        }
    }
    Ok(prepared)
}

fn stage(new: &Path, tmp: &Path) -> anyhow::Result<()> {
    std::fs::copy(new, tmp)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(tmp, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

/// Remove what an earlier update renamed aside in `dir` (`senate.exe.old`
/// and the like), where nothing runs it any more.
pub fn remove_aside(dir: &Path, target: Target) {
    for name in release_names(target) {
        crate::program::remove_aside(&dir.join(name));
    }
}

/// A new program: where it is, and the name it is installed by.
pub type Program = (PathBuf, String);

/// The programs in a release for `target`; the Windows launcher, which a
/// release may lack, last.
pub(crate) fn release_names(target: Target) -> Vec<String> {
    let launcher = (target.exe_suffix == ".exe").then(|| WINDOWS_LAUNCHER.to_owned());
    BINARIES
        .iter()
        .map(|bin| target.exe(bin))
        .chain(launcher)
        .collect()
}

/// On Windows, as `senate` starts: remove the binaries the last update
/// renamed aside next to it. Two removals that fail while those still run.
pub fn remove_aside_beside_self() {
    if !cfg!(windows) {
        return;
    }
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
    {
        remove_aside(&dir, Target::WINDOWS_X64);
    }
}

/// Byte-level progress while downloading the release archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DownloadProgress {
    pub downloaded: u64,
    pub total: Option<u64>,
}

/// Status and byte-progress updates emitted by [`install`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Progress {
    Message(String),
    Download(DownloadProgress),
    DownloadFinished(DownloadProgress),
}

/// Download the plan's archive and its checksums, check one against the
/// other, and unpack the programs into `into`: each with its name, ready to
/// run. Also the checksums, for what else of the release is to be checked.
pub(crate) async fn fetch(
    client: &reqwest::Client,
    plan: &Plan,
    target: Target,
    locale: Locale,
    into: &Path,
    progress: &mut dyn FnMut(Progress),
) -> anyhow::Result<(Vec<Program>, String)> {
    let name = plan.archive_name();
    progress(Progress::Message(locale.pick(
        format!("正在下载 {name}（{}）…", plan.tag),
        format!("downloading {name} ({})...", plan.tag),
    )));
    let archive = download_capped(client, &plan.archive_url, MAX_ARCHIVE_BYTES, progress)
        .await
        .map_err(|error| {
            error.context(locale.pick(
                format!("版本 {} 可能没有 {} 的预编译文件", plan.tag, plan.target),
                format!(
                    "check that release {} has prebuilt binaries for {}",
                    plan.tag, plan.target
                ),
            ))
        })?;
    let sums = download_capped(client, &plan.checksums_url, MAX_SUMS_BYTES, &mut |_| {}).await?;
    let sums = String::from_utf8_lossy(&sums).into_owned();
    let digest = verify(&archive, &sums, &name, locale)?;
    progress(Progress::Message(locale.pick(
        format!("SHA-256 校验通过（{digest}）"),
        format!("verified SHA-256 ({digest})"),
    )));
    let names = release_names(target);
    let extracted = extract(plan.archive_kind, &archive, &plan.stem(), &names, into)?;
    #[cfg(unix)]
    for path in &extracted {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
    }
    // The optional launcher is last, so every returned path matches its name.
    Ok((extracted.into_iter().zip(names).collect(), sums))
}

/// Download, check and install the plan's release, streaming byte-level
/// download progress to `progress`. `check` sees each new program and its
/// name before any installed one is replaced: an error from it changes
/// nothing. The program is in the folder it is for by then, and can be run
/// there; a temporary folder may be mounted `noexec`.
/// Returns the paths written.
pub async fn install(
    plan: &Plan,
    target: Target,
    locale: Locale,
    check: &dyn Fn(&Path, &str) -> anyhow::Result<()>,
    progress: &mut dyn FnMut(Progress),
) -> anyhow::Result<Vec<PathBuf>> {
    let unpacked = tempfile::tempdir().context("creating a temporary directory")?;
    let (files, _) = fetch(
        &client(true)?,
        plan,
        target,
        locale,
        unpacked.path(),
        progress,
    )
    .await?;
    let aside = target.exe_suffix == ".exe";
    replace_binaries_with(&plan.install_dir, &files, aside, &mut |staged, dest| {
        let name = dest.file_name().unwrap_or_default().to_string_lossy();
        check(staged, &name).map(|()| false)
    })
    .map_err(|error| {
        error.context(locale.pick(
            format!("无法写入 {}", plan.install_dir.display()),
            format!("could not install into {}", plan.install_dir.display()),
        ))
    })?;
    Ok(files
        .into_iter()
        .map(|(_, name)| plan.install_dir.join(name))
        .collect())
}

/// Download `url` whole, refusing it once it would pass `cap` bytes: by
/// its `Content-Length` before any of the body is read, and by what has
/// arrived before each chunk is kept. Progress goes to `progress`.
pub async fn download_capped(
    client: &reqwest::Client,
    url: &str,
    cap: u64,
    progress: &mut dyn FnMut(Progress),
) -> anyhow::Result<Vec<u8>> {
    let mut response = client
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .with_context(|| format!("downloading {url}"))?;
    let total = response.content_length();
    if let Some(total) = total
        && total > cap
    {
        bail!("{url} is {total} bytes, over the {cap}-byte limit; nothing was downloaded");
    }
    let capacity = total.and_then(|n| usize::try_from(n).ok()).unwrap_or(0);
    let mut bytes = Vec::with_capacity(capacity);
    let mut downloaded: u64 = 0;
    progress(Progress::Download(DownloadProgress { downloaded, total }));
    while let Some(chunk) = response
        .chunk()
        .await
        .with_context(|| format!("downloading {url}"))?
    {
        downloaded = downloaded.saturating_add(chunk.len() as u64);
        if downloaded > cap {
            bail!("{url} passed the {cap}-byte limit; the download was stopped");
        }
        bytes.extend_from_slice(&chunk);
        progress(Progress::Download(DownloadProgress { downloaded, total }));
    }
    progress(Progress::DownloadFinished(DownloadProgress {
        downloaded,
        total,
    }));
    Ok(bytes)
}

/// The latest version a mirror (`SENATE_DOWNLOAD_BASE_URL`) offers: its
/// `LATEST` file (`v0.36.0` or `0.36.0`). Only when it has none (404) is
/// the version read from the crates index, then GitHub.
pub async fn mirror_latest(source: &Source, base: &str, locale: Locale) -> anyhow::Result<String> {
    let url = format!("{}/LATEST", base.trim_end_matches('/'));
    let response = client(true)?
        .get(&url)
        .send()
        .await
        .with_context(|| format!("reading {url}"))?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return match crates_latest(source, None, locale).await {
            Ok(version) => Ok(format!("v{version}")),
            Err(_) => latest_tag(source, locale).await,
        };
    }
    let body = response
        .error_for_status()
        .with_context(|| format!("reading {url}"))?
        .bytes()
        .await
        .with_context(|| format!("reading {url}"))?;
    let text = std::str::from_utf8(&body).unwrap_or_default().trim();
    if text.is_empty() || text.len() > 64 || text.contains(char::is_whitespace) {
        bail!(
            "{}",
            locale.pick(
                format!("{url} 不是一个版本号（应为一行，形如 v0.36.0）"),
                format!("{url} does not name a version (expected one line such as v0.36.0)"),
            )
        );
    }
    normalize_tag(text, locale).map(|(tag, _)| tag)
}

/// The index file of crate `name` in the sparse registry at `index`
/// (`sparse+` and a trailing `/` allowed): `se/na/senate` for `senate`.
pub fn sparse_index_url(index: &str, name: &str) -> String {
    let index = index.strip_prefix("sparse+").unwrap_or(index);
    let index = index.trim_end_matches('/');
    let lower = name.to_ascii_lowercase();
    let path = match lower.len() {
        1 => format!("1/{lower}"),
        2 => format!("2/{lower}"),
        3 => format!("3/{}/{lower}", &lower[..1]),
        _ => format!("{}/{}/{lower}", &lower[..2], &lower[2..4]),
    };
    format!("{index}/{path}")
}

/// The version to install out of a sparse index file (one JSON object a
/// line): `want` when it is there and not yanked, else the highest
/// version not yanked (pre-releases only when nothing else is).
pub fn version_from_sparse_index(body: &str, want: Option<&Version>) -> Option<Version> {
    #[derive(serde::Deserialize)]
    struct Entry {
        vers: String,
        #[serde(default)]
        yanked: bool,
    }
    let versions: Vec<Version> = body
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str::<Entry>(line).ok())
        .filter(|entry| !entry.yanked)
        .filter_map(|entry| Version::parse(entry.vers.trim()).ok())
        .collect();
    if let Some(want) = want {
        return versions.into_iter().find(|version| version == want);
    }
    let stable = versions
        .iter()
        .filter(|version| version.pre.is_empty())
        .max();
    stable.or_else(|| versions.iter().max()).cloned()
}

/// The newest `senate` in the crates index, or `want` if it is there.
pub async fn crates_latest(
    source: &Source,
    want: Option<&Version>,
    locale: Locale,
) -> anyhow::Result<Version> {
    let url = source.crate_index_url();
    let body = client(true)?
        .get(&url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .with_context(|| format!("reading {url}"))?
        .text()
        .await
        .with_context(|| format!("reading {url}"))?;
    version_from_sparse_index(&body, want).ok_or_else(|| {
        anyhow::anyhow!(
            "{}",
            match want {
                Some(want) => locale.pick(
                    format!("{url} 中没有可安装的 {CRATE} {want}（不存在或已撤回）"),
                    format!("{url} has no installable {CRATE} {want} (missing or yanked)"),
                ),
                None => locale.pick(
                    format!("{url} 中没有可安装的 {CRATE} 版本"),
                    format!("{url} lists no installable {CRATE} version"),
                ),
            }
        )
    })
}

/// The `cargo` to run: `$CARGO`, else `cargo` on `PATH`.
pub fn cargo_program() -> std::ffi::OsString {
    std::env::var_os("CARGO")
        .filter(|cargo| !cargo.is_empty())
        .unwrap_or_else(|| "cargo".into())
}

/// Resolve a `cargo install` of `senate` and `senated` for the `senate` at
/// `exe` at `current`. Into Cargo's own bin directory when `exe` is
/// there; else (`--cargo`) into `exe`'s, through `--root`.
pub async fn plan_cargo(
    source: &Source,
    want: &Want,
    current: &Version,
    exe: &Path,
    cargo_bin: Option<&Path>,
    locale: Locale,
) -> anyhow::Result<Plan> {
    let exe = exe
        .canonicalize()
        .with_context(|| format!("resolving {}", exe.display()))?;
    let dir = exe
        .parent()
        .context("the running senate has no parent directory")?
        .to_path_buf();
    let named = want
        .version
        .as_deref()
        .map(|text| normalize_tag(text, locale))
        .transpose()?;
    let version = match &named {
        // A named version is checked against the index when it can be
        // read; cargo itself refuses one that is not there.
        Some((_, version)) => match crates_latest(source, Some(version), locale).await {
            Ok(version) => version,
            Err(error) if error.chain().any(|cause| cause.is::<reqwest::Error>()) => {
                version.clone()
            }
            Err(error) => return Err(error),
        },
        None => crates_latest(source, None, locale).await?,
    };
    let root = if cargo_managed(&exe, cargo_bin) {
        None
    } else {
        anyhow::ensure!(
            dir.file_name().is_some_and(|name| name == "bin"),
            "{}",
            locale.pick(
                format!(
                    "{} 不是 bin 目录，cargo install 无法安装到这里；请运行 cargo install --locked senate senated",
                    dir.display()
                ),
                format!(
                    "{} is not a bin directory cargo install can install into; run cargo install --locked senate senated",
                    dir.display()
                ),
            )
        );
        dir.parent().map(Path::to_path_buf)
    };
    let update_available = version > *current;
    let will_install = want.force
        || if named.is_some() {
            version != *current
        } else {
            update_available
        };
    let mut command: Vec<String> = [
        cargo_program().to_string_lossy().into_owned(),
        "install".into(),
        "--locked".into(),
        "--version".into(),
        version.to_string(),
    ]
    .into();
    if want.force {
        command.push("--force".into());
    }
    if let Some(root) = &root {
        command.push("--root".into());
        command.push(root.display().to_string());
    }
    command.extend(BINARIES.map(str::to_owned));
    Ok(Plan {
        repo: CRATE.to_owned(),
        target: "cargo",
        archive_kind: ArchiveKind::TarGz,
        current_version: current.to_string(),
        tag: format!("v{version}"),
        target_version: version.to_string(),
        update_available,
        will_install,
        archive_url: String::new(),
        checksums_url: String::new(),
        install_dir: dir,
        homebrew: false,
        release_page: String::new(),
        cargo: Some(CargoPlan {
            index_url: source.crate_index_url(),
            command,
        }),
    })
}

/// Move the program at `dest`, which may be running, aside, and leave a copy
/// that Cargo can replace. When this or Cargo fails, a program is there.
fn make_way(dest: &Path) -> std::io::Result<()> {
    if !dest.exists() {
        return Ok(());
    }
    let mut copy = dest.as_os_str().to_owned();
    copy.push(format!(".copy.{}", std::process::id()));
    let copy = PathBuf::from(copy);
    std::fs::copy(dest, &copy)
        .and_then(|_| crate::program::put(&copy, dest, true))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&copy);
        })
}

/// Run the plan's `cargo install`, its output passed through to stderr.
/// Returns the `senate` and `senated` it put in `install_dir`. Cargo renames
/// each new program over the old one, which Windows refuses while that
/// runs, as the `senate` that asks for this does.
pub fn install_cargo(plan: &Plan, target: Target, locale: Locale) -> anyhow::Result<Vec<PathBuf>> {
    let cargo = plan
        .cargo
        .as_ref()
        .context("this update is not a cargo install")?;
    let (program, args) = cargo
        .command
        .split_first()
        .context("an empty cargo command")?;
    let installed: Vec<PathBuf> = BINARIES
        .iter()
        .map(|bin| plan.install_dir.join(target.exe(bin)))
        .collect();
    if target.exe_suffix == ".exe" {
        for path in &installed {
            make_way(path).with_context(|| format!("moving {} aside", path.display()))?;
        }
    }
    let status = std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::io::stderr())
        .status()
        .with_context(|| {
            locale.pick(
                format!("无法运行 {program}（设置 CARGO 指向 cargo）"),
                format!("could not run {program} (set CARGO to cargo's path)"),
            )
        })?;
    anyhow::ensure!(
        status.success(),
        "{}",
        locale.pick(
            format!("{} 失败（{status}）；服务没有改动", cargo.command.join(" ")),
            format!(
                "{} failed ({status}); the service was not changed",
                cargo.command.join(" ")
            ),
        )
    );
    for path in &installed {
        anyhow::ensure!(
            path.is_file(),
            "cargo install did not leave {}",
            path.display()
        );
    }
    Ok(installed)
}
