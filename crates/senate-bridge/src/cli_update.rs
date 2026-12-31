//! `senate update`: bring this machine's Senate to the latest release, or
//! to a named one, and leave nothing over to do by hand.
//!
//! 1. Find the release: GitHub's or a mirror's, or the version in the
//!    crates.io sparse index for a `senate` Cargo installed (or `--cargo`).
//! 2. Put its `senate` and `senated` where this `senate` is: from the
//!    release archive, with `cargo install`, or with `brew upgrade`.
//! 3. Start the new `senate` in this one's place ([`hand_over`]): the rest
//!    is done by the version it is for.
//! 4. Replace an official Senate.app that is not open.
//! 5. Install the service again, which gives it its own copies of the
//!    programs, and wait until its daemon answers.
//! 6. With `--machines` or `--machine NAME`, ask the compute nodes.
//!
//! A step with nothing to do is skipped. So another run finishes an update
//! that stopped half way, and brings back a daemon that is behind, does not
//! answer, or cannot tell who asks it.
//!
//! `--status` shows the `[update]` policy in force and where the daemon's
//! own update stands (`update_status`; read from the local files when no
//! daemon runs). `--confirm-policy` lets the person confirm a raised policy
//! (`update_policy_confirm`: Touch ID on macOS).

use std::io::{IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Context;
use clap::Args;
use semver::Version;
use senate_core::Locale;
use serde::Serialize;

use super::{Paths, Request, service};
use crate::ipc::{self, ClientError, MachineInfo, MachinesReply};
use crate::update::engine::{AppUpdate, SenateApp, UpdateLock};
use crate::update::{
    self, AppManaged, ClampReason, DownloadProgress, Plan, Progress, Source, Target,
    UpdateApplyReply, UpdateConfig, UpdatePhase, UpdatePolicyStatus, UpdateStateRecord,
    UpdateStatusReply, Want, newer_release,
};

/// How long the daemon that answers has to say it runs the new version. The
/// service manager has seen the old one off by then, so it says so at once,
/// or is not the service's.
const RESTART_WAIT: Duration = Duration::from_secs(5);
/// How long `--machines` waits for the nodes to be connected again after
/// the control plane restarted.
const RECONNECT_WAIT: Duration = Duration::from_secs(20);
/// How long `--machines` watches the nodes after asking them.
const FLEET_WAIT: Duration = Duration::from_secs(15);
/// The first release whose daemon takes an update from its control plane:
/// an older node needs one last update by hand.
const FIRST_REMOTE_UPDATE: &str = "0.38.0";

#[derive(Args)]
pub(super) struct Update {
    /// Only say whether there is something to update; change nothing.
    #[arg(long, conflicts_with = "dry_run")]
    check: bool,
    /// Install this release instead of the latest, e.g. 0.18.0 or v0.18.0
    /// (older ones too).
    #[arg(long, value_name = "VERSION")]
    version: Option<String>,
    /// Install and restart even when this version already runs.
    #[arg(long)]
    force: bool,
    /// Print the platform, versions, download URLs and install directory,
    /// and stop before downloading anything.
    #[arg(long)]
    dry_run: bool,
    /// Do not ask before --confirm-policy confirms. An update asks nothing.
    #[arg(long, short)]
    yes: bool,
    /// Print the result as JSON.
    #[arg(long)]
    json: bool,
    /// Update with `cargo install --locked senate senated`, the version read
    /// from the crates.io sparse index (`SENATE_CRATES_INDEX_URL` for
    /// another registry). The default for a `senate` Cargo installed,
    /// unless `SENATE_DOWNLOAD_BASE_URL` names a mirror.
    #[arg(long)]
    cargo: bool,
    /// Show the [update] policy in force, the running and latest versions,
    /// and where an update stands. Changes nothing.
    #[arg(
        long,
        conflicts_with_all = [
            "check", "dry_run", "version", "force", "cargo", "confirm_policy",
            "restart", "machines", "machine",
        ]
    )]
    status: bool,
    /// Confirm the [update] policy in senate.toml, so a raised mode or
    /// remote is in force (Touch ID on macOS).
    #[arg(
        long,
        conflicts_with_all = [
            "check", "dry_run", "version", "force", "cargo", "restart",
            "machines", "machine",
        ]
    )]
    confirm_policy: bool,
    /// Every update restarts the service now; kept for those who type it.
    #[arg(long, hide = true, conflicts_with_all = ["check", "dry_run"])]
    restart: bool,
    /// Then update every compute node that allows it.
    #[arg(long, conflicts_with_all = ["check", "dry_run", "machine"])]
    machines: bool,
    /// Then update this compute node (repeatable).
    #[arg(long, value_name = "NAME", conflicts_with_all = ["check", "dry_run"])]
    machine: Vec<String>,
    /// The version whose `senate update` installed this one and started it
    /// to do the rest ([`hand_over`]): every later version has to take it,
    /// with whatever else [`hand_over_args`] passes on.
    #[arg(
        long,
        hide = true,
        value_name = "VERSION",
        conflicts_with_all = [
            "check", "dry_run", "cargo", "status", "confirm_policy",
        ]
    )]
    after: Option<String>,
}

impl Update {
    /// `--machines` or `--machine`: compute nodes are asked too.
    fn fleet(&self) -> bool {
        self.machines || !self.machine.is_empty()
    }
}

/// What `--check --json` and `--dry-run --json` print.
#[derive(Serialize)]
struct Report<'a> {
    /// `update_available`, `up_to_date`, `dry_run`.
    status: &'static str,
    #[serde(flatten)]
    plan: &'a Plan,
    /// This home has a service, which an update restarts.
    service: bool,
    /// The version its daemon runs; absent when none answers.
    #[serde(skip_serializing_if = "Option::is_none")]
    running: Option<&'a str>,
}

/// What `--json` prints once an update is through.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct Outcome {
    /// `installed`: something was changed. `up_to_date`: nothing had to be.
    status: &'static str,
    /// The version of `senate` before, and now.
    current_version: String,
    target_version: String,
    /// The programs that were replaced.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    installed: Vec<PathBuf>,
    service: Service,
    #[serde(skip_serializing_if = "Option::is_none")]
    app: Option<AppUpdate>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    notes: Vec<String>,
}

/// What became of the service.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Service {
    /// This home has none.
    None,
    /// Its daemon ran the version already.
    UpToDate,
    /// It was installed again, and its daemon runs the version.
    Restarted,
    /// Its daemon is newer than this `senate`, and was left alone.
    Newer,
}

/// A `senate` and the `senated` that goes with it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Programs {
    senate: PathBuf,
    senated: PathBuf,
    version: String,
}

pub(super) fn run(args: Update, locale: Locale) -> anyhow::Result<()> {
    if args.status {
        return run_status(args.json, locale);
    }
    if args.confirm_policy {
        return run_confirm_policy(args.yes, args.json, locale);
    }
    let exe = std::env::current_exe().context("locating this binary")?;
    let exe = exe.canonicalize().unwrap_or(exe);
    let paths = Paths::from_env().ok();
    let home = paths.as_ref().map(Paths::home);
    let rt = super::runtime(false)?;
    let this = env!("CARGO_PKG_VERSION");
    let looking = args.check || args.dry_run;
    let refusal = update::app_managed(&exe, home).and_then(|how| app_managed(how, locale));
    if let Some(refusal) = refusal.as_ref().filter(|_| !looking) {
        anyhow::bail!("{refusal}");
    }
    if !looking {
        super::require_host_operator()?;
    }
    // An unknown name, or the wrong machine, is refused before anything is
    // changed. A daemon that cannot answer yet is asked again after.
    let nodes = match paths.as_ref().filter(|_| args.fleet()) {
        Some(paths) => match rt.block_on(machines(paths)) {
            Some(reply) => Some(Fleet::of(reply, &args, locale)?),
            None => None,
        },
        None => None,
    };
    let rest = |programs: Programs, from: Option<&str>, installed: Vec<PathBuf>| {
        finish(&Rest {
            args: &args,
            rt: &rt,
            paths: paths.as_ref(),
            programs,
            from,
            installed,
            nodes: nodes.as_ref(),
            locale,
        })
    };
    if let Some(from) = args.after.as_deref() {
        let programs = Programs::of(&exe, this, locale)?;
        let installed = vec![programs.senate.clone(), programs.senated.clone()];
        return rest(programs, Some(from), installed);
    }

    let named = args.version.is_some();
    // Where the latest release cannot be had, for want of a network say, the
    // service can still be put right with the programs that are here: with
    // both, as an installation that failed can have replaced one.
    let with_these = || {
        let asked_for_more = looking || named || args.force || args.fleet() || args.json;
        if !asked_for_more
            && is_version(&exe, this, locale).is_ok()
            && let Ok(programs) = Programs::of(&exe, this, locale)
        {
            rest(programs, None, Vec::new())
                .unwrap_or_else(|error| eprintln!("senate update: {error:#}"));
        }
    };
    let (plan, target) = find(&args, &exe, &rt, locale).inspect_err(|_| with_these())?;
    if looking {
        let service =
            super::service_spec().is_ok_and(|(spec, _)| service::installed_here(&spec).is_some());
        let running = paths.as_ref().and_then(|paths| rt.block_on(running(paths)));
        let report = |status| {
            super::print_json(&Report {
                status,
                plan: &plan,
                service,
                running: running.as_deref(),
            })
        };
        if args.dry_run {
            if args.json {
                return report("dry_run");
            }
            print!("{}", render_dry_run(&plan, service, locale));
        } else {
            if args.json {
                return report(if plan.update_available {
                    "update_available"
                } else {
                    "up_to_date"
                });
            }
            print!("{}", render_check(&plan, named, running.as_deref(), locale));
        }
        if let Some(refusal) = refusal {
            println!("{refusal}");
        }
        return Ok(());
    }

    // Both programs or neither: a `senated` that is missing, was left at
    // another version, or is not the official one beside an official
    // `senate`, is put right with the `senate` that is here.
    let half =
        !plan.homebrew && plan.target_version == this && Programs::of(&exe, this, locale).is_err();
    if !(plan.will_install || half) {
        if !args.json {
            println!("{}", up_to_date(&plan, named, locale));
        }
        return rest(Programs::of(&exe, this, locale)?, None, Vec::new());
    }
    let lock = lock(home)?;
    let new = install(&args, &plan, target, &rt, locale);
    drop(lock);
    let new = new.inspect_err(|_| with_these())?;
    if new.version == this && !(args.force || half) {
        // Homebrew's formula follows a release by a little.
        println_unless(
            args.json,
            &locale.pick(
                format!("Homebrew 还没有 {}，仍是 v{this}；请稍后再试。", plan.tag),
                format!(
                    "Homebrew does not have {} yet, only v{this}: try again later.",
                    plan.tag
                ),
            ),
        );
        return rest(new, None, Vec::new());
    }
    println_unless(args.json, &updated(this, &new, locale));
    #[cfg(unix)]
    if newer(&new.version, this) {
        let error = hand_over(&new.senate, &args, this);
        eprintln!(
            "senate update: {}",
            locale.pick(
                format!(
                    "无法启动 {}（{error}）；由旧版本继续。",
                    new.senate.display()
                ),
                format!(
                    "could not start {} ({error}); the old version goes on.",
                    new.senate.display()
                ),
            )
        );
    }
    let installed = vec![new.senate.clone(), new.senated.clone()];
    rest(new, Some(this), installed)
}

/// The daemon's own update and this one do not write at the same time.
/// Dropped before a daemon starts, which takes it to settle its record.
fn lock(home: Option<&Path>) -> anyhow::Result<Option<UpdateLock>> {
    let home = home.filter(|home| home.is_dir());
    home.map(UpdateLock::acquire).transpose()
}

fn println_unless(json: bool, line: &str) {
    if !json {
        println!("{line}");
    }
}

/// Why `senate update` does not touch a `senate` Senate.app manages; `None`
/// for the copy the app installed, which it may replace.
fn app_managed(how: AppManaged, locale: Locale) -> Option<String> {
    match how {
        AppManaged::Copy => None,
        AppManaged::Bundle => Some(
            locale
                .pick(
                    "这个 senate 在 Senate.app 里面：请在 Senate.app 的菜单中选择“检查更新…”。",
                    "This senate is inside Senate.app: use Check for Updates… in the menu of Senate.app.",
                )
                .to_owned(),
        ),
        AppManaged::Home => {
            let own = dirs::home_dir().map(|home| {
                home.join("Library/Application Support/ai.elata.senate.macos/bin/senate")
            });
            Some(set_up_by_app(own.filter(|own| own.is_file()).as_deref(), locale))
        }
    }
}

/// `own`: the `senate` Senate.app runs. While the app is there but has none
/// yet, only the app can put it there.
fn set_up_by_app(own: Option<&Path>, locale: Locale) -> String {
    let Some(own) = own else {
        return locale
            .pick(
                "这个 Senate 由 Senate.app 安装：请在 Senate.app 的菜单中选择“检查更新…”。",
                "Senate.app set up this Senate: use Check for Updates… in the menu of Senate.app.",
            )
            .to_owned();
    };
    let own = crate::install::shell_quote(&own.to_string_lossy());
    locale.pick(
        format!("这个 Senate 由 Senate.app 安装，用的是它自己的 senate。请运行 {own} update，或在 Senate.app 的菜单中选择“检查更新…”。"),
        format!("Senate.app set up this Senate and runs its own senate. Run {own} update, or use Check for Updates… in the menu of Senate.app."),
    )
}

/// Whether Cargo installed this `senate`, at `exe`, and so replaces it. An
/// official one in Cargo's folder was copied there.
fn from_cargo(exe: &Path) -> bool {
    #[cfg(target_os = "macos")]
    if crate::app_confirmation::macos::running_developer_id() {
        return false;
    }
    update::cargo_managed(exe, update::cargo_bin_dir().as_deref())
}

/// The release to install for the `senate` at `exe`, and how.
fn find(
    args: &Update,
    exe: &Path,
    rt: &tokio::runtime::Runtime,
    locale: Locale,
) -> anyhow::Result<(Plan, Target)> {
    let current = Version::parse(env!("CARGO_PKG_VERSION"))?;
    let want = Want {
        version: args.version.clone(),
        force: args.force,
    };
    let cellar = update::homebrew_cellar();
    let source = Source::from_env();
    let cargo_bin = update::cargo_bin_dir();
    let use_cargo = args.cargo || (source.download_base.is_none() && from_cargo(exe));
    if use_cargo {
        // Cargo builds for this machine, prebuilt release or not.
        let target = Target::current(locale).unwrap_or(Target::HOST);
        let plan = update::plan_cargo(&source, &want, &current, exe, cargo_bin.as_deref(), locale);
        return Ok((rt.block_on(plan)?, target));
    }
    let target = Target::current(locale)?;
    let plan = update::plan(
        &source,
        target,
        &want,
        &current,
        exe,
        cellar.as_deref(),
        locale,
    );
    Ok((rt.block_on(plan)?, target))
}

// ---------------------------------------------------------------------------
// The programs.

/// `a` is a newer version than `b`, prereleases included.
fn newer(a: &str, b: &str) -> bool {
    let parse = |v: &str| Version::parse(v.trim_start_matches('v')).ok();
    matches!((parse(a), parse(b)), (Some(a), Some(b)) if a > b)
}

/// What `program` says its version is.
fn version_of(program: &Path) -> Option<String> {
    service::program_version(program).map(|v| v.trim_start_matches('v').to_owned())
}

impl Programs {
    /// The `senate` at `exe`, which is `version`, with the `senated` beside
    /// it (or on `PATH`), which must be too.
    fn of(exe: &Path, version: &str, locale: Locale) -> anyhow::Result<Self> {
        let senated = service::locate_senated(exe, std::env::var_os("PATH").as_deref())
            .with_context(|| {
                locale.pick(
                    format!("{} 旁边没有 senated", exe.display()),
                    format!("there is no senated beside {}", exe.display()),
                )
            })?;
        let programs = Self {
            senate: exe.to_owned(),
            senated,
            version: version.to_owned(),
        };
        check_program(&programs.senated, "senated", version, locale)?;
        Ok(programs)
    }

    /// The programs an update just put in `dir`.
    fn installed_in(dir: &Path, target: Target, locale: Locale) -> anyhow::Result<Self> {
        let senate = dir.join(target.exe("senate"));
        let version = version_of(&senate).with_context(|| {
            locale.pick(
                format!("{} 无法运行", senate.display()),
                format!("{} does not run", senate.display()),
            )
        })?;
        let senated = dir.join(target.exe("senated"));
        is_version(&senated, &version, locale)?;
        Ok(Self {
            senate,
            senated,
            version,
        })
    }
}

/// `program` runs on this machine and is `version`.
fn is_version(program: &Path, version: &str, locale: Locale) -> anyhow::Result<()> {
    let found = version_of(program);
    anyhow::ensure!(
        found.as_deref() == Some(version),
        "{}",
        match found {
            Some(found) => locale.pick(
                format!("{} 是 v{found}，不是 v{version}", program.display()),
                format!("{} is v{found}, not v{version}", program.display()),
            ),
            None => locale.pick(
                format!("{} 无法在这台机器上运行", program.display()),
                format!("{} does not run on this machine", program.display()),
            ),
        }
    );
    Ok(())
}

/// Install the plan's programs where this `senate` is.
fn install(
    args: &Update,
    plan: &Plan,
    target: Target,
    rt: &tokio::runtime::Runtime,
    locale: Locale,
) -> anyhow::Result<Programs> {
    if plan.homebrew {
        return install_brew(args, plan, target, locale);
    }
    update::remove_aside(&plan.install_dir, target);
    if let Some(cargo) = &plan.cargo {
        eprintln!("senate update: {}", cargo.command.join(" "));
        update::install_cargo(plan, target, locale)?;
        let new = Programs::installed_in(&plan.install_dir, target, locale)?;
        is_version(&new.senate, &plan.target_version, locale)?;
        return Ok(new);
    }
    let mut reporter = DownloadReporter::new(!args.json);
    let check =
        |program: &Path, name: &str| check_program(program, name, &plan.target_version, locale);
    let result = rt.block_on(update::install(
        plan,
        target,
        locale,
        &check,
        &mut |event| reporter.handle(event),
    ));
    reporter.finish_line();
    result.map_err(|error| {
        let changed = if error.is::<update::Partly>() {
            locale.pick(
                "更新没有完成，请再运行一次同样的命令",
                "the update stopped halfway: run the same command again",
            )
        } else {
            locale.pick("没有改动任何程序", "nothing installed was changed")
        };
        error.context(changed)
    })?;
    Ok(Programs {
        senate: plan.install_dir.join(target.exe("senate")),
        senated: plan.install_dir.join(target.exe("senated")),
        version: plan.target_version.clone(),
    })
}

/// `program` is the release's `name`, and runs on this machine. An official
/// install on macOS takes only one with Senate's Developer ID, and does not
/// run another to ask it.
fn check_program(program: &Path, name: &str, version: &str, locale: Locale) -> anyhow::Result<()> {
    // The Windows launcher says nothing.
    let Some(_identifier) = update::engine::release_identifier(name) else {
        return Ok(());
    };
    #[cfg(target_os = "macos")]
    {
        use crate::app_confirmation::macos;
        if macos::running_developer_id() {
            macos::verify_developer_id(program, _identifier)?;
        }
    }
    is_version(program, version, locale)
}

/// Have Homebrew update its own `senate`. What it has then can be older
/// than the release: its formula follows a little later.
fn install_brew(
    args: &Update,
    plan: &Plan,
    target: Target,
    locale: Locale,
) -> anyhow::Result<Programs> {
    anyhow::ensure!(
        args.version.is_none(),
        "{}",
        locale.pick(
            "这个 senate 由 Homebrew 安装，它只提供当前版本，不能用 --version 指定。",
            "Homebrew installed this senate, and has only its current version: --version cannot choose another.",
        )
    );
    // <prefix>/Cellar/senate/<version>/bin
    let prefix = plan
        .install_dir
        .ancestors()
        .nth(4)
        .with_context(|| format!("{} is in no Cellar", plan.install_dir.display()))?;
    let brew = Some(prefix.join("bin/brew"))
        .filter(|brew| brew.is_file())
        .unwrap_or_else(|| "brew".into());
    let verb = if args.force { "reinstall" } else { "upgrade" };
    for step in [&["update"][..], &[verb, "senate"]] {
        let command = format!("brew {}", step.join(" "));
        eprintln!("senate update: {command}");
        let status = std::process::Command::new(&brew)
            .args(step)
            .stdin(std::process::Stdio::null())
            .stdout(std::io::stderr())
            .status()
            .with_context(|| format!("running {}", brew.display()))?;
        anyhow::ensure!(
            status.success(),
            "{}",
            locale.pick(
                format!("{command} 失败（{status}）"),
                format!("{command} failed ({status})"),
            )
        );
    }
    Programs::installed_in(&prefix.join("opt/senate/bin"), target, locale)
}

fn updated(from: &str, new: &Programs, locale: Locale) -> String {
    let dir = new.senate.parent().unwrap_or(&new.senate).display();
    if new.version == from {
        return locale.pick(
            format!("已重新安装 senate 和 senated v{from}（{dir}）。"),
            format!("Installed senate and senated v{from} again in {dir}."),
        );
    }
    locale.pick(
        format!(
            "已把 senate 和 senated 从 v{from} 更新到 v{}（{dir}）。",
            new.version
        ),
        format!(
            "Updated senate and senated from v{from} to v{} in {dir}.",
            new.version
        ),
    )
}

/// The command line that has the `senate` just installed do the rest.
#[cfg(any(unix, test))]
fn hand_over_args(args: &Update, from: &str) -> Vec<String> {
    let mut out = vec!["update".to_owned(), "--after".into(), from.to_owned()];
    if let Some(version) = &args.version {
        out.extend(["--version".into(), version.clone()]);
    }
    if args.force {
        out.push("--force".into());
    }
    if args.json {
        out.push("--json".into());
    }
    if args.machines {
        out.push("--machines".into());
    }
    for name in &args.machine {
        out.extend(["--machine".into(), name.clone()]);
    }
    out
}

/// Go on as the `senate` just installed, in this very process: the person
/// who typed the command stays its parent, as the checks of who asks
/// require. The new version writes its own service file and knows its own
/// daemon. Comes back only when it could not be started. (Windows has no
/// such call, so there this version does the rest.)
#[cfg(unix)]
fn hand_over(senate: &Path, args: &Update, from: &str) -> std::io::Error {
    use std::os::unix::process::CommandExt as _;
    let _ = std::io::stdout().flush();
    std::process::Command::new(senate)
        .args(hand_over_args(args, from))
        .exec()
}

// ---------------------------------------------------------------------------
// The rest: Senate.app, the service, the compute nodes.

struct Rest<'a> {
    args: &'a Update,
    rt: &'a tokio::runtime::Runtime,
    paths: Option<&'a Paths>,
    programs: Programs,
    /// The version before, when `programs` were just installed.
    from: Option<&'a str>,
    installed: Vec<PathBuf>,
    /// The compute nodes to ask, as they were before.
    nodes: Option<&'a Fleet>,
    locale: Locale,
}

fn finish(rest: &Rest) -> anyhow::Result<()> {
    let Rest {
        args,
        rt,
        paths,
        programs,
        locale,
        ..
    } = rest;
    let version = programs.version.as_str();
    let mut notes = Vec::new();
    let mut say = |line: String| {
        println_unless(args.json, &line);
        notes.push(line);
    };
    // At once, however the rest goes: Senate.app would bring back what a
    // person leaves.
    if let Some(from) = rest.from.filter(|from| newer(from, version))
        && let Err(error) = note_for_app(programs, from)
    {
        eprintln!("senate update: {error:#}");
    }
    let mut service = Service::None;
    // The compute nodes follow the daemon, which can be ahead.
    let mut runs = version.to_owned();
    let mut app = None;
    if let Some(paths) = paths {
        // Before the restart: the tunnels take a moment to come back.
        let before = (!args.fleet()).then(|| rt.block_on(machines(paths)));
        app = update_app(rest, paths, &mut say);
        (service, runs) = update_service(rest, paths, &mut say)?;
        if let Some(line) = before
            .flatten()
            .and_then(|before| nodes_behind(&before, &runs, *locale))
        {
            say(line);
        }
    }
    note_for_app(programs, version)?;
    let from = rest.from.unwrap_or(version);
    if args.fleet() {
        let paths = paths.context("no Senate home")?;
        return run_fleet(rest, paths, service, &runs, notes);
    }
    if args.json {
        let changed = !rest.installed.is_empty()
            || service == Service::Restarted
            || app == Some(AppUpdate::Updated);
        return super::print_json(&Outcome {
            status: if changed { "installed" } else { "up_to_date" },
            current_version: from.to_owned(),
            target_version: version.to_owned(),
            installed: rest.installed.clone(),
            service,
            app,
            notes,
        });
    }
    Ok(())
}

/// Senate.app replaces the programs it installed once it is newer than the
/// marker beside them says. The marker never goes down: after a step back it
/// still names the version that was left.
fn note_for_app(programs: &Programs, version: &str) -> anyhow::Result<()> {
    let marker = programs.senate.with_file_name(update::APP_MANAGED_MARKER);
    let at = std::fs::read_to_string(&marker);
    if marker.is_file() && !at.is_ok_and(|at| newer(at.trim(), version)) {
        std::fs::write(&marker, format!("{version}\n"))
            .with_context(|| format!("writing {}", marker.display()))?;
    }
    Ok(())
}

/// Bring an official Senate.app along with an official install. One that
/// cannot be replaced now does not hold up the rest.
fn update_app(rest: &Rest, paths: &Paths, say: &mut dyn FnMut(String)) -> Option<AppUpdate> {
    let Rest { rt, locale, .. } = rest;
    let version = rest.programs.version.as_str();
    #[cfg(target_os = "macos")]
    let installed = {
        use crate::app_confirmation::macos;
        macos::running_developer_id()
            .then(|| macos::installed_app(paths.home()))
            .flatten()
    };
    #[cfg(not(target_os = "macos"))]
    let installed: Option<PathBuf> = None;
    let app = SenateApp {
        home: paths.home(),
        path: installed.as_deref()?,
        locale: *locale,
    };
    let source = Source::from_env();
    let mut reporter = DownloadReporter::new(!rest.args.json);
    let result = (|| {
        let _lock = lock(Some(paths.home()))?;
        let version = Version::parse(version)?;
        rt.block_on(app.update(&version, &source, &mut |event| reporter.handle(event)))
    })();
    reporter.finish_line();
    match result {
        Ok(became) => {
            if let Some(line) = app_text(became, version, &source, *locale) {
                say(line);
            }
            Some(became)
        }
        Err(error) => {
            say(locale.pick(
                format!("Senate.app 没有更新（{error:#}）；请在它的菜单中选择“检查更新…”。"),
                format!(
                    "Senate.app was not updated ({error:#}): use Check for Updates… in its menu."
                ),
            ));
            None
        }
    }
}

fn app_text(became: AppUpdate, version: &str, source: &Source, locale: Locale) -> Option<String> {
    match became {
        AppUpdate::None | AppUpdate::Current => None,
        AppUpdate::Updated => Some(locale.pick(
            format!("Senate.app 也已更新到 v{version}。"),
            format!("Senate.app was updated to v{version} too."),
        )),
        AppUpdate::Open => Some(
            locale
                .pick(
                    "Senate.app 正在运行，没有更新它；请在它的菜单中选择“检查更新…”。",
                    "Senate.app is open and was not updated: use Check for Updates… in its menu.",
                )
                .to_owned(),
        ),
        AppUpdate::NotWritable => {
            let page = source.release_page(&format!("v{version}"));
            Some(locale.pick(
                format!("没有权限替换 Senate.app；新版本在 {page}。"),
                format!("You cannot replace Senate.app here; its new version is on {page}."),
            ))
        }
    }
}

/// What is to be done about the daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Daemon {
    /// Nothing: it runs the version, or none runs and there is no service.
    Fine,
    /// Install the service again: its daemon runs another version, or would
    /// after its next start, or none answers.
    Install,
    /// A person started it, and has to start the new one.
    ByHand,
    /// It is newer than this `senate`, whose person chose no version.
    Newer,
}

/// `running`: the version the daemon says. `chosen`: a person named
/// `version` or insists on it, so the daemon goes there from a newer one too.
/// `again`: install the service again even when it is there.
fn daemon_needs(
    service: bool,
    running: Option<&str>,
    version: &str,
    chosen: bool,
    again: bool,
) -> Daemon {
    match running {
        Some(at) if at == version && !(again && service) => Daemon::Fine,
        Some(at) if !chosen && newer(at, version) => Daemon::Newer,
        Some(_) if !service => Daemon::ByHand,
        None if !service => Daemon::Fine,
        _ => Daemon::Install,
    }
}

/// Whether the service has a `senate` or `senated` of another version than
/// `version`. Another build of the same one is no reason to restart it.
fn has_another(spec: &service::Spec, senated: &Path, version: &str) -> bool {
    let says_its_version = |program: &Path| {
        let name = program.file_name().and_then(|name| name.to_str());
        name.is_some_and(|name| update::engine::release_identifier(name).is_some())
    };
    service::program_copies(spec, senated)
        .iter()
        .filter(|copy| says_its_version(&copy.to))
        .any(|copy| version_of(&copy.to).as_deref() != Some(version))
}

/// Whether the service has an official release, which only macOS can tell.
fn official(spec: &service::Spec) -> bool {
    #[cfg(target_os = "macos")]
    {
        use crate::app_confirmation::{DAEMON_IDENTIFIER, macos};
        macos::is_developer_id(&spec.managed_senated(), DAEMON_IDENTIFIER)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = spec;
        false
    }
}

/// Bring this home's daemon to the version of the programs, or to that of
/// the service's own when they are newer: also says which one it runs.
fn update_service(
    rest: &Rest,
    paths: &Paths,
    say: &mut dyn FnMut(String),
) -> anyhow::Result<(Service, String)> {
    let Rest {
        rt,
        programs,
        locale,
        ..
    } = rest;
    let locale = *locale;
    // Where Senate knows no service manager there is no service either.
    let service = super::service_spec()
        .ok()
        .and_then(|(spec, _)| Some((service::installed_here(&spec)?, spec)));
    let before = rt.block_on(running(paths));
    let own = service
        .as_ref()
        .filter(|(contents, spec)| service::file_runs_managed_copy(spec, contents))
        .map(|(_, spec)| spec.managed_senated())
        .and_then(|senated| Some((version_of(&senated)?, senated)));
    let left = [
        rest.from,
        before.as_deref(),
        own.as_ref().map(|(own, _)| own.as_str()),
    ];
    let left = left.into_iter().flatten();
    let left = left.filter_map(|left| Version::parse(left).ok()).max();
    // The daemon's own update puts the service ahead of a `senate` it cannot
    // replace, Homebrew's for one. Unless a person names the older version,
    // the service keeps its own programs.
    let chosen = rest.args.force || rest.args.version.is_some();
    let own = own.filter(|(own, _)| !chosen && newer(own, &programs.version));
    let ahead = own.is_some();
    let (version, senated) =
        own.unwrap_or_else(|| (programs.version.clone(), programs.senated.clone()));
    let version = version.as_str();
    // An update that stopped halfway left the service other programs than
    // its daemon still runs.
    let stale = service
        .as_ref()
        .is_some_and(|(_, spec)| has_another(spec, &senated, version));
    let left_alone = |at: &str| {
        locale.pick(
            format!("senated 运行的是更新的 v{at}，没有改动它。"),
            format!("senated runs v{at}, which is newer, and was left alone."),
        )
    };
    let mut mute = false;
    match daemon_needs(
        service.is_some(),
        before.as_deref(),
        version,
        chosen,
        rest.args.force || stale,
    ) {
        Daemon::Install => {}
        Daemon::Fine if service.is_none() => return Ok((Service::None, version.to_owned())),
        Daemon::Fine => {
            mute = rt
                .block_on(super::cli_setup::proofs_stay_down(&paths.socket()))
                .is_some();
            if !mute && ahead {
                say(left_alone(version));
                return Ok((Service::Newer, version.to_owned()));
            }
            if !mute {
                return Ok((Service::UpToDate, version.to_owned()));
            }
        }
        Daemon::Newer => {
            let before = before.unwrap_or_default();
            say(left_alone(&before));
            return Ok((Service::Newer, before));
        }
        Daemon::ByHand => {
            let before = before.unwrap_or_default();
            say(locale.pick(
                format!("senated 是手动启动的，仍在运行 v{before}：请重新启动它；或运行 senate setup service install --yes，以后由服务运行它。"),
                format!("senated was started by hand and still runs v{before}: start it again, or have a service run it from now on with senate setup service install --yes."),
            ));
            return Ok((Service::None, before));
        }
    }
    let Some((contents, spec)) = service else {
        return Ok((Service::None, version.to_owned()));
    };
    // The PATH of the shell that installed it, not of this one (over SSH,
    // say): the daemon finds the coding agents and git with it.
    let spec = service::Spec {
        path: service::path_in_file(spec.platform, &contents).or(spec.path.clone()),
        ..spec
    };
    let noted = Version::parse(version)
        .map_err(anyhow::Error::from)
        .and_then(|version| update::engine::leave_newer(paths.home(), &version, left));
    if let Err(error) = noted {
        eprintln!("senate update: {error:#}");
    }
    eprintln!(
        "senate update: {}",
        locale.pick(
            "正在重启 senated；如果它要先暂停会话，最长约两分钟…",
            "restarting senated; this takes up to two minutes if it pauses its sessions first...",
        )
    );
    let was_official = official(&spec);
    let plan = service::plan_install(&spec, &senated);
    let restarted = super::install_service(
        &spec,
        &plan,
        &senated,
        None,
        locale.pick("服务已重新安装。", "The service was installed again."),
        locale,
    )
    .and_then(|()| {
        // A senated someone started by hand can still hold the home.
        let (there, now) = rt.block_on(wait_for_version(paths, version, RESTART_WAIT));
        anyhow::ensure!(
            there,
            "{}",
            match now {
                Some(now) => locale.pick(
                    format!("回应的仍是 v{now}：可能有一个手动启动的 senated 占着这个目录，请先停止它"),
                    format!("v{now} still answers: a senated started by hand may hold this home, so stop that one first"),
                ),
                None => locale.pick("senated 没有回应".to_owned(), "senated does not answer".to_owned()),
            }
        );
        Ok(())
    });
    restarted.with_context(|| {
        let again = match &rest.args.version {
            // That `senate` is the older one now, and its update may leave
            // the service as it is.
            _ if newer(env!("CARGO_PKG_VERSION"), &programs.version) => {
                "senate setup service install --yes".to_owned()
            }
            Some(version) => format!("senate update --version {version}"),
            None => "senate update".to_owned(),
        };
        // Where the service had the newer programs, this `senate` is the
        // older one, and is here. Homebrew has no other. The daemon knows
        // what it was when an earlier run installed the programs.
        let senate = programs.senate.canonicalize().unwrap_or_default();
        let brewed = update::homebrew_managed(&senate, update::homebrew_cellar().as_deref());
        let older = match ahead {
            true => Some(programs.version.as_str()),
            false => rest.from.or(before.as_deref()),
        };
        let older = older.filter(|older| *older != version);
        let back = (ahead || !brewed).then(|| {
            let from = older.unwrap_or(locale.pick("<旧版本号>", "<older version>"));
            locale.pick(
                format!("，或用 senate update --version {from} 回到旧版本"),
                format!(", or go back with senate update --version {from}"),
            )
        });
        let back = back.unwrap_or_default();
        locale.pick(
            format!("已安装 v{version}，但没能让服务运行它。请运行 {again} 重试{back}"),
            format!("v{version} is installed, but the service does not run it. Run {again} to retry{back}"),
        )
    })?;
    say(match before {
        Some(before) if before != version => locale.pick(
            format!("senated 已从 v{before} 重启到 v{version}。"),
            format!("senated restarted from v{before} to v{version}."),
        ),
        Some(_) if mute => locale.pick(
            format!("senated v{version} 无法确认请求来自谁，已重新启动。"),
            format!("senated v{version} could not tell who asks it, so it was started again."),
        ),
        Some(_) => locale.pick(
            format!("senated v{version} 已重新启动。"),
            format!("senated v{version} was started again."),
        ),
        None => locale.pick(
            format!("senated 没有运行，已启动 v{version}。"),
            format!("senated did not run; v{version} was started."),
        ),
    });
    if was_official && !official(&spec) {
        say(locale
            .pick(
                "服务运行的不再是官方版本，因此不会自动更新，也不接受远程更新。",
                "The service no longer has an official release, so it takes no automatic or remote updates.",
            )
            .to_owned());
    }
    for line in super::service_notes(&spec, &plan, true, locale)? {
        say(line);
    }
    Ok((Service::Restarted, version.to_owned()))
}

/// Ask `question` on the terminal: `true` for yes. `--yes` answers it;
/// without a terminal (or with `--json`) it is an error to need it.
fn ask(question: &str, yes: bool, json: bool, locale: Locale) -> anyhow::Result<bool> {
    if yes {
        return Ok(true);
    }
    anyhow::ensure!(
        !json && super::on_a_terminal(),
        "{}",
        locale.pick(
            "没有终端可以确认；加上 --yes 直接继续。",
            "There is no terminal to confirm on; add --yes to go ahead."
        )
    );
    print!("{question}");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes"))
}

// ---------------------------------------------------------------------------
// Talking to the daemon.

/// One request to the local daemon, its error kept typed. A request that
/// asks the person to authenticate waits as long as the prompt can.
async fn call<T: serde::de::DeserializeOwned>(
    paths: &Paths,
    request: &Request,
) -> Result<T, ClientError> {
    let timeout = if super::announce_authentication(request) {
        crate::app_confirmation::LIFETIME + Duration::from_secs(5)
    } else {
        Duration::from_secs(20)
    };
    ipc::request(&paths.socket(), request, Duration::from_secs(1), timeout).await
}

/// No daemon listens on the socket.
fn offline(error: &ClientError) -> bool {
    matches!(error, ClientError::Connect { .. })
}

/// The daemon answered, but does not serve `op` (`update_status`,
/// `update_apply`): an older `senated`, or one built without the updater.
fn unsupported(error: &ClientError, op: &str) -> bool {
    match error {
        ClientError::Remote(error) => {
            error.message.contains(&format!("unknown variant `{op}`"))
                || error.message.contains("cannot apply updates yet")
        }
        _ => false,
    }
}

/// `error` from a request only the daemon can serve, said plainly.
fn daemon_needed(error: ClientError, op: &str, locale: Locale) -> anyhow::Error {
    if offline(&error) {
        anyhow::anyhow!(
            "{}",
            locale.pick(
                "senated 没有运行，而这一步由它完成。如果它是服务，运行 senate update 会启动它；否则请自己启动它。",
                "senated is not running, and this goes through it. Where a service runs it, senate update starts it; otherwise start it yourself.",
            )
        )
    } else if unsupported(&error, op) {
        anyhow::anyhow!(
            "{}",
            locale.pick(
                "正在运行的 senated 比这个 senate 旧，不支持这一步。请先运行 senate update。",
                "The running senated is older than this senate and cannot do this. Run senate update first.",
            )
        )
    } else {
        error.into()
    }
}

/// `current` runs `version` (`0.38.0`, `v0.38.0`) or newer.
fn runs(current: &str, version: &str) -> bool {
    let version = version.trim_start_matches('v');
    current == version || newer_release(current, version)
}

/// What the daemon says it runs (`ping`, which every version serves);
/// `None` when none answers. One that is only slow is asked again, as it is
/// restarted otherwise.
async fn running(paths: &Paths) -> Option<String> {
    let (socket, connect) = (paths.socket(), Duration::from_secs(1));
    let patience = super::cli_setup::PONG_PATIENCE;
    for _ in 0..3 {
        match ipc::request::<ipc::Pong>(&socket, &Request::Ping, connect, patience).await {
            Ok(pong) => return Some(pong.version),
            Err(ClientError::Timeout) => {}
            Err(_) => return None,
        }
    }
    None
}

/// Poll the daemon until it runs `version`, no other, or `limit` passes:
/// whether it does, and what it last said it runs (`None`: it never
/// answered).
async fn wait_for_version(paths: &Paths, version: &str, limit: Duration) -> (bool, Option<String>) {
    let deadline = Instant::now() + limit;
    let connect = Duration::from_millis(800);
    let mut running = None;
    loop {
        // A slow reply counts. Near the limit, wait only as long as before.
        let reply = deadline
            .saturating_duration_since(Instant::now())
            .clamp(connect, super::cli_setup::PONG_PATIENCE);
        if let Ok(pong) =
            ipc::request::<ipc::Pong>(&paths.socket(), &Request::Ping, connect, reply).await
        {
            let done = pong.version == version;
            running = Some(pong.version);
            if done {
                return (true, running);
            }
        }
        if Instant::now() >= deadline {
            return (false, running);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

fn policy_text(policy: UpdateConfig) -> String {
    format!("mode = {}, remote = {}", policy.mode, policy.remote)
}

fn clamp_text(reason: ClampReason, locale: Locale) -> &'static str {
    match locale {
        Locale::En => reason.describe(),
        Locale::Zh => match reason {
            ClampReason::NotMacos => {
                "自动和远程更新需要以 Senate 的 Developer ID 签名的版本，只有 macOS 会检查；本机保持 notify"
            }
            ClampReason::SelfBuilt => "自行构建的 Senate 不会自动或远程更新；保持 notify",
            ClampReason::UnsafeMixedApp => {
                "设置了 [security] unsafe_allow_mixed_app，自动和远程更新关闭；保持 notify"
            }
            ClampReason::Homebrew => {
                "这个 Senate 由 Homebrew 管理，由 senate update 更新；保持 notify"
            }
            ClampReason::Cargo => "这个 Senate 由 Cargo 管理，由 senate update 更新；保持 notify",
            ClampReason::NotDeveloperId => {
                "这个 Senate 没有用 Senate 的 Developer ID（团队 C9389K29F8）签名；保持 notify"
            }
        },
    }
}

fn row(out: &mut String, label: &str, value: &str) {
    let label = format!("{label}:");
    let pad = 14usize.saturating_sub(crate::acp::tui::visible_width(&label));
    out.push_str(&format!("  {label}{} {value}\n", " ".repeat(pad)));
}

// ---------------------------------------------------------------------------
// `--status`.

/// What `--status --json` prints.
#[derive(Serialize)]
struct StatusReport<'a> {
    /// `daemon`: senated answered. `local`: senated is not running (or too
    /// old to say), so this was read from the files in the Senate home, and
    /// `current_version` is this `senate`'s.
    source: &'static str,
    #[serde(flatten)]
    status: &'a UpdateStatusReply,
    /// Seconds left before an unattended update may install
    /// `latest_version`.
    #[serde(skip_serializing_if = "Option::is_none")]
    soak_remaining_secs: Option<i64>,
}

fn run_status(json: bool, locale: Locale) -> anyhow::Result<()> {
    let paths = Paths::from_env()?;
    let rt = super::runtime(false)?;
    let (source, status) =
        match rt.block_on(call::<UpdateStatusReply>(&paths, &Request::UpdateStatus)) {
            Ok(status) => ("daemon", status),
            Err(error) if offline(&error) || unsupported(&error, "update_status") => {
                ("local", local_status(paths.home())?)
            }
            Err(error) => return Err(error.into()),
        };
    let now = chrono::Utc::now().timestamp();
    if json {
        return super::print_json(&StatusReport {
            source,
            status: &status,
            soak_remaining_secs: soak_remaining(&status, now),
        });
    }
    print!(
        "{}",
        render_status(&status, source == "daemon", paths.home(), now, locale)
    );
    Ok(())
}

/// [`UpdateStatusReply`] without the daemon, read from `home` and never
/// written: `state.db` is opened read-only, so nothing is recorded.
fn local_status(home: &std::path::Path) -> anyhow::Result<UpdateStatusReply> {
    use crate::update::policy;
    let facts = update::InstallFacts::current(home);
    let (configured, config_error) = match UpdateConfig::at(&Paths::new(home).config()) {
        Ok(configured) => (configured, None),
        Err(error) => (UpdateConfig::OFF, Some(error)),
    };
    let accepted = policy::accepted_update_policy(home);
    let mut policy = policy::effective_policy(configured, accepted, &facts);
    policy.config_error = config_error;
    let state = UpdateStateRecord::load(home)?;
    let current_version = env!("CARGO_PKG_VERSION").to_owned();
    let latest_version = state.first_seen.as_ref().map(|seen| seen.version.clone());
    let update_available = latest_version
        .as_deref()
        .is_some_and(|latest| newer_release(latest, &current_version));
    Ok(UpdateStatusReply {
        current_version,
        latest_version,
        update_available,
        policy,
        state,
    })
}

/// Seconds left of the soak window of the newer release, if one is known.
fn soak_remaining(status: &UpdateStatusReply, now: i64) -> Option<i64> {
    let seen = status.state.first_seen.as_ref()?;
    newer_release(&seen.version, &status.current_version)
        .then(|| (seen.seen_at.saturating_add(update::engine::SOAK_SECS) - now).max(0))
}

fn ago(at: i64, now: i64) -> String {
    crate::sessions::short((now - at).max(0).unsigned_abs())
}

fn phase_text(phase: &UpdatePhase, locale: Locale) -> String {
    match phase {
        UpdatePhase::Idle => locale.pick("空闲", "idle").to_owned(),
        UpdatePhase::Available { version } => locale.pick(
            format!("{version} 可用，尚未安装"),
            format!("{version} available, not installed"),
        ),
        UpdatePhase::Staged { version } => locale.pick(
            format!("{version} 已下载并验证，尚未安装"),
            format!("{version} downloaded and verified, not installed yet"),
        ),
        UpdatePhase::Swapped {
            version,
            staged_app_path,
            ..
        } => {
            let mut text = locale.pick(
                format!("{version} 已安装；senated 空闲时重启到它"),
                format!("{version} installed; senated restarts onto it once idle"),
            );
            if let Some(app) = staged_app_path {
                text += &locale.pick(
                    format!("（旧版本留下的 Senate.app 副本在 {}）", app.display()),
                    format!(
                        " (an older senated left a copy of Senate.app at {})",
                        app.display()
                    ),
                );
            }
            text
        }
        UpdatePhase::Failed { version, error } => locale.pick(
            format!("更新到 {version} 失败：{error}"),
            format!("updating to {version} failed: {error}"),
        ),
    }
}

/// `senate update --status`, as text. `daemon`: senated answered;
/// otherwise this was read from `home`.
fn render_status(
    status: &UpdateStatusReply,
    daemon: bool,
    home: &std::path::Path,
    now: i64,
    locale: Locale,
) -> String {
    let mut out = if daemon {
        locale
            .pick(
                "Senate 更新（来自 senated）：\n",
                "Senate update (from senated):\n",
            )
            .to_owned()
    } else {
        locale.pick(
            format!(
                "Senate 更新（senated 没有运行；读取自 {}）：\n",
                home.display()
            ),
            format!(
                "Senate update (senated is not running; read from {}):\n",
                home.display()
            ),
        )
    };
    let running = if daemon {
        locale.pick("运行中", "running")
    } else {
        locale.pick("此 senate", "this senate")
    };
    row(&mut out, running, &status.current_version);
    let latest = match &status.latest_version {
        Some(latest) if status.update_available => {
            locale.pick(format!("{latest}（较新）"), format!("{latest} (newer)"))
        }
        Some(latest) => locale.pick(
            format!("{latest}（已是最新）"),
            format!("{latest} (up to date)"),
        ),
        None => locale
            .pick(
                "未知：还没有检查过（senate update --check）",
                "unknown: not checked yet (senate update --check)",
            )
            .to_owned(),
    };
    row(&mut out, locale.pick("最新版本", "latest"), &latest);
    if let Some(at) = status.state.last_checked_at {
        let when = ago(at, now);
        row(
            &mut out,
            locale.pick("上次检查", "last check"),
            &locale.pick(format!("{when}前"), format!("{when} ago")),
        );
    }
    row(
        &mut out,
        locale.pick("更新", "update"),
        &phase_text(&status.state.phase, locale),
    );
    if let (Some(left), Some(seen)) = (soak_remaining(status, now), &status.state.first_seen) {
        let since = ago(seen.seen_at, now);
        let soak = if left == 0 {
            locale.pick(
                format!("{} 已作为最新版本超过 24 小时", seen.version),
                format!("{} has been the latest for over 24h", seen.version),
            )
        } else {
            let left = crate::sessions::short(left.unsigned_abs());
            locale.pick(
                format!(
                    "{} 在 {since}前成为最新；自动更新还需等待 {left}",
                    seen.version
                ),
                format!(
                    "{} became the latest {since} ago; an automatic update waits {left} more",
                    seen.version
                ),
            )
        };
        row(&mut out, locale.pick("观察期", "soak"), &soak);
    }
    let policy = &status.policy;
    out += locale.pick("[update] 策略：\n", "[update] policy:\n");
    row(&mut out, "senate.toml", &policy_text(policy.configured));
    row(
        &mut out,
        locale.pick("已确认", "confirmed"),
        &policy_text(policy.accepted),
    );
    row(
        &mut out,
        locale.pick("生效", "in force"),
        &policy_text(policy.effective),
    );
    if let Some(pending) = policy.pending_confirmation {
        row(
            &mut out,
            locale.pick("待确认", "waiting"),
            &locale.pick(
                format!(
                    "{}：运行 senate update --confirm-policy 确认",
                    policy_text(pending)
                ),
                format!(
                    "{}: confirm with senate update --confirm-policy",
                    policy_text(pending)
                ),
            ),
        );
    }
    if let Some(reason) = policy.clamp_reason {
        row(
            &mut out,
            locale.pick("受限", "held"),
            clamp_text(reason, locale),
        );
    }
    if let Some(error) = &policy.config_error {
        row(
            &mut out,
            locale.pick("配置错误", "config error"),
            &locale.pick(
                format!("{error}（按 off 处理）"),
                format!("{error} (in force as off)"),
            ),
        );
    }
    out
}

// ---------------------------------------------------------------------------
// `--confirm-policy`.

/// What `--confirm-policy --json` prints.
#[derive(Serialize)]
struct PolicyReport<'a> {
    /// `confirmed`, `nothing_to_confirm`, `declined`.
    status: &'static str,
    policy: &'a UpdatePolicyStatus,
}

fn run_confirm_policy(yes: bool, json: bool, locale: Locale) -> anyhow::Result<()> {
    let paths = Paths::from_env()?;
    let rt = super::runtime(false)?;
    let status: UpdateStatusReply = rt
        .block_on(call(&paths, &Request::UpdateStatus))
        .map_err(|error| daemon_needed(error, "update_status", locale))?;
    let policy = &status.policy;
    if let Some(error) = &policy.config_error {
        anyhow::bail!(
            "{}",
            locale.pick(
                format!("senate.toml 中的 [update] 无法解析，没有可确认的内容：{error}"),
                format!("[update] in senate.toml does not parse, so there is nothing to confirm: {error}"),
            )
        );
    }
    let Some(pending) = policy.pending_confirmation else {
        if json {
            return super::print_json(&PolicyReport {
                status: "nothing_to_confirm",
                policy,
            });
        }
        println!("{}", nothing_to_confirm(policy, locale));
        return Ok(());
    };
    if !json {
        print!("{}", render_policy_change(policy, pending, locale));
    }
    let question = locale.pick(
        "确认这个 [update] 策略？[y/N] ",
        "Confirm this [update] policy? [y/N] ",
    );
    if !ask(question, yes, json, locale)? {
        if json {
            return super::print_json(&PolicyReport {
                status: "declined",
                policy,
            });
        }
        println!(
            "{}",
            locale.pick("没有确认任何内容。", "Nothing confirmed.")
        );
        return Ok(());
    }
    super::require_host_operator()?;
    let confirmed: UpdatePolicyStatus = rt
        .block_on(call(
            &paths,
            &Request::UpdatePolicyConfirm {
                expected: Some(pending),
            },
        ))
        .map_err(|error| daemon_needed(error, "update_policy_confirm", locale))?;
    if json {
        return super::print_json(&PolicyReport {
            status: "confirmed",
            policy: &confirmed,
        });
    }
    print!("{}", render_confirmed(&confirmed, locale));
    Ok(())
}

fn nothing_to_confirm(policy: &UpdatePolicyStatus, locale: Locale) -> String {
    locale.pick(
        format!(
            "没有需要确认的内容：生效的 [update] 是 {}。",
            policy_text(policy.effective)
        ),
        format!(
            "Nothing to confirm: [update] in force is {}.",
            policy_text(policy.effective)
        ),
    )
}

fn mode_meaning(mode: update::UpdateMode, locale: Locale) -> &'static str {
    match mode {
        update::UpdateMode::Off => locale.pick("不联网，不设定时器", "no network, no timer"),
        update::UpdateMode::Notify => locale.pick(
            "每天检查一次新版本并提示；不下载",
            "look for a release once a day and say so; download nothing",
        ),
        update::UpdateMode::Auto => locale.pick(
            "新版本作为最新满 24 小时后，验证、安装，并在空闲时重启 senated",
            "once a release has been the latest for 24h: verify, install, restart senated when idle",
        ),
    }
}

/// What confirming `pending` changes, shown in full before the question.
fn render_policy_change(
    policy: &UpdatePolicyStatus,
    pending: UpdateConfig,
    locale: Locale,
) -> String {
    let mut out = locale
        .pick(
            "senate.toml 中的 [update] 要求的比你确认过的更多：\n",
            "[update] in senate.toml asks for more than you confirmed:\n",
        )
        .to_owned();
    row(
        &mut out,
        locale.pick("已确认", "confirmed"),
        &policy_text(policy.accepted),
    );
    row(&mut out, "senate.toml", &policy_text(pending));
    out += locale.pick("确认后生效：\n", "Confirming puts it in force:\n");
    row(
        &mut out,
        &format!("mode = {}", pending.mode),
        mode_meaning(pending.mode, locale),
    );
    let remote = if pending.remote {
        locale.pick(
            "本机的控制平面可以让它更新（senate update --machines）",
            "this machine's control plane may update it (senate update --machines)",
        )
    } else {
        locale.pick("控制平面不能让它更新", "its control plane cannot update it")
    };
    row(&mut out, &format!("remote = {}", pending.remote), remote);
    if !policy.capable && (pending.mode == update::UpdateMode::Auto || pending.remote) {
        out += locale.pick(
            "注意：这个安装不能无人值守或远程更新，会保持在 notify、remote = false。\n",
            "Note: this install cannot update unattended or remotely; it stays at notify, remote = false.\n",
        );
    }
    out
}

fn render_confirmed(policy: &UpdatePolicyStatus, locale: Locale) -> String {
    let mut out = locale.pick(
        format!(
            "已确认。生效的 [update]：{}。\n",
            policy_text(policy.effective)
        ),
        format!(
            "Confirmed. [update] in force: {}.\n",
            policy_text(policy.effective)
        ),
    );
    if let Some(reason) = policy.clamp_reason {
        out += &format!("{}\n", clamp_text(reason, locale));
    }
    out
}

// ---------------------------------------------------------------------------
// `--machines` / `--machine NAME`.

/// What became of one compute node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
enum NodeOutcome {
    /// It already ran the release (or newer).
    UpToDate,
    /// It runs the release now.
    Updated,
    /// Asked; not on the release yet: installing, or waiting to be idle
    /// to restart. `phase` is what it last reported.
    Updating {
        #[serde(skip_serializing_if = "Option::is_none")]
        phase: Option<String>,
    },
    /// Its update failed.
    Failed,
    /// Its tunnel is down: not asked.
    Offline,
    /// Its own `[update] remote = true` is not confirmed there: not asked.
    NotOptedIn,
    /// It runs a Senate from before remote update: update it once by hand.
    TooOld,
    /// Not asked, though it could have been (its control plane went away).
    NotAsked,
}

/// One row of the outcome table.
#[derive(Debug, Clone, Serialize)]
struct NodeRow {
    name: String,
    /// What it runs now (blank: unknown).
    version: String,
    #[serde(flatten)]
    outcome: NodeOutcome,
}

/// What `--machines --json` prints.
#[derive(Serialize)]
struct FleetReport<'a> {
    /// `done`, `nothing_to_do`.
    status: &'static str,
    version: &'a str,
    control_plane: ControlPlaneRow<'a>,
    machines: &'a [NodeRow],
    #[serde(skip_serializing_if = "Vec::is_empty")]
    notes: Vec<String>,
}

#[derive(Serialize)]
struct ControlPlaneRow<'a> {
    name: &'a str,
    /// What it ran before.
    from: &'a str,
    /// What it runs now, as far as is known.
    running: &'a str,
}

/// Whether `node` is asked to update to `version`: online, behind, and
/// it said it takes an update from its control plane.
fn eligible(node: &MachineInfo, version: &str) -> bool {
    node.online && !runs(&node.version, version) && node.update_capable
}

/// What became of `before` (the node as it was) once `after` is how it
/// is now; `asked`: it was sent the update.
fn classify(
    before: &MachineInfo,
    after: Option<&MachineInfo>,
    version: &str,
    asked: bool,
) -> NodeOutcome {
    if runs(&before.version, version) {
        return NodeOutcome::UpToDate;
    }
    let now = after.unwrap_or(before);
    if runs(&now.version, version) {
        return NodeOutcome::Updated;
    }
    if asked {
        return match now.update_phase.as_deref() {
            Some("failed") => NodeOutcome::Failed,
            phase => NodeOutcome::Updating {
                phase: phase.filter(|phase| *phase != "idle").map(str::to_owned),
            },
        };
    }
    if !now.online {
        NodeOutcome::Offline
    } else if newer_release(FIRST_REMOTE_UPDATE, &now.version) {
        NodeOutcome::TooOld
    } else if !now.update_capable {
        NodeOutcome::NotOptedIn
    } else {
        NodeOutcome::NotAsked
    }
}

fn outcome_text(row: &NodeRow, version: &str, locale: Locale) -> String {
    match &row.outcome {
        NodeOutcome::UpToDate => locale.pick("已是最新", "up to date").to_owned(),
        NodeOutcome::Updated => locale.pick(
            format!("已更新到 v{version}"),
            format!("updated to v{version}"),
        ),
        NodeOutcome::Updating { phase } => match phase.as_deref() {
            Some("swapped") => locale
                .pick("已安装；空闲后重启", "installed; restarts once idle")
                .to_owned(),
            Some(phase) => locale.pick(format!("更新中（{phase}）"), format!("updating ({phase})")),
            None => locale
                .pick("已请求；尚未回报", "asked; not reported back yet")
                .to_owned(),
        },
        NodeOutcome::Failed => locale
            .pick(
                "更新失败：在该机器上运行 senate update --status",
                "update failed: run senate update --status there",
            )
            .to_owned(),
        NodeOutcome::Offline => locale.pick("离线：未请求", "offline: not asked").to_owned(),
        NodeOutcome::NotOptedIn => locale
            .pick(
                "拒绝：该机器没有确认 [update] remote = true",
                "refused: [update] remote = true is not confirmed there",
            )
            .to_owned(),
        NodeOutcome::TooOld => locale
            .pick(
                "早于远程更新：请在该机器上手动更新一次",
                "predates remote update: update it by hand there once",
            )
            .to_owned(),
        NodeOutcome::NotAsked => locale.pick("未请求", "not asked").to_owned(),
    }
}

/// The outcome table: one aligned line a node.
fn render_fleet(rows: &[NodeRow], version: &str, locale: Locale) -> String {
    let width = crate::acp::tui::visible_width;
    let header = [
        locale.pick("名称", "NAME"),
        locale.pick("版本", "VERSION"),
        locale.pick("结果", "OUTCOME"),
    ];
    let lines: Vec<[String; 3]> = rows
        .iter()
        .map(|row| {
            let version_cell = if row.version.is_empty() {
                "-".to_owned()
            } else {
                row.version.clone()
            };
            [
                row.name.clone(),
                version_cell,
                outcome_text(row, version, locale),
            ]
        })
        .collect();
    let mut widths = [width(header[0]), width(header[1])];
    for line in &lines {
        widths[0] = widths[0].max(width(&line[0]));
        widths[1] = widths[1].max(width(&line[1]));
    }
    let mut out = String::new();
    let mut push = |cells: [&str; 3]| {
        let a = " ".repeat(widths[0].saturating_sub(width(cells[0])));
        let b = " ".repeat(widths[1].saturating_sub(width(cells[1])));
        out.push_str(&format!("{}{a}  {}{b}  {}\n", cells[0], cells[1], cells[2]));
    };
    push(header);
    for line in &lines {
        push(line.each_ref().map(String::as_str));
    }
    out
}

/// The machine that answered must be the control plane: a node lists its
/// control plane's machines, but cannot update them.
fn ensure_control_plane(reply: &MachinesReply, locale: Locale) -> anyhow::Result<()> {
    let here = reply.machines.iter().find(|m| m.name == reply.local);
    if here.is_some_and(|here| !here.is_local) {
        let plane = reply
            .machines
            .iter()
            .find(|m| m.is_local)
            .map_or("?", |m| m.name.as_str());
        anyhow::bail!(
            "{}",
            locale.pick(
                format!("这台机器（{}）是 {plane} 的计算节点：请在控制平面上运行 senate update --machines。", reply.local),
                format!(
                    "This machine ({}) is a compute node of {plane}: run senate update --machines on the control plane.",
                    reply.local
                ),
            )
        );
    }
    Ok(())
}

/// The compute nodes an update goes on to, as the control plane has them.
#[derive(Debug, Clone)]
struct Fleet {
    plane: String,
    /// What the control plane ran.
    from: String,
    nodes: Vec<MachineInfo>,
}

impl Fleet {
    fn of(reply: MachinesReply, args: &Update, locale: Locale) -> anyhow::Result<Self> {
        ensure_control_plane(&reply, locale)?;
        let nodes = pick_nodes(&reply, args.machines, &args.machine, locale)?;
        let from = reply.machines.iter().find(|m| m.is_local);
        let from = from.map(|m| m.version.clone()).unwrap_or_default();
        Ok(Self {
            plane: reply.local,
            from,
            nodes,
        })
    }
}

/// The compute nodes `--machines` (all) or `--machine NAME` names.
fn pick_nodes(
    reply: &MachinesReply,
    all: bool,
    named: &[String],
    locale: Locale,
) -> anyhow::Result<Vec<MachineInfo>> {
    if all {
        return Ok(reply
            .machines
            .iter()
            .filter(|m| !m.is_local)
            .cloned()
            .collect());
    }
    let mut picked: Vec<MachineInfo> = Vec::new();
    for name in named {
        let Some(machine) = reply.machines.iter().find(|m| &m.name == name) else {
            anyhow::bail!(
                "{}",
                locale.pick(
                    format!("没有名为 {name} 的机器；senate machines 列出它们。"),
                    format!("No machine is named {name}; senate machines lists them."),
                )
            );
        };
        anyhow::ensure!(
            !machine.is_local,
            "{}",
            locale.pick(
                format!("{name} 是控制平面本身：senate update 就会更新它。"),
                format!("{name} is the control plane itself: a plain senate update updates it."),
            )
        );
        if !picked.iter().any(|m| m.name == machine.name) {
            picked.push(machine.clone());
        }
    }
    Ok(picked)
}

/// After a plain update of a control plane: which of its nodes are behind
/// it now, and what updates them.
fn nodes_behind(reply: &MachinesReply, version: &str, locale: Locale) -> Option<String> {
    let here = reply.machines.iter().find(|m| m.name == reply.local)?;
    let behind = || {
        reply
            .machines
            .iter()
            .filter(|m| !m.is_local && m.online && newer(version, &m.version))
    };
    if !here.is_local || behind().next().is_none() {
        return None;
    }
    let names = |allows: bool| {
        behind()
            .filter(|m| m.update_capable == allows)
            .map(|m| m.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let list = behind()
        .map(|m| format!("{} (v{})", m.name, m.version))
        .collect::<Vec<_>>()
        .join(", ");
    let mut out = locale.pick(
        format!("这些计算节点还是旧版本：{list}。"),
        format!("These compute nodes are older: {list}."),
    );
    let (allowed, by_hand) = (names(true), names(false));
    if !allowed.is_empty() {
        out += &locale.pick(
            format!("senate update --machines 会更新 {allowed}。"),
            format!(" senate update --machines updates {allowed}."),
        );
    }
    if !by_hand.is_empty() {
        out += &locale.pick(
            format!("请在 {by_hand} 上运行 senate update。"),
            format!(" Run senate update on {by_hand}."),
        );
    }
    Some(out)
}

/// Ask the compute nodes to update to this version, once this control plane
/// runs it. `notes`: what the update of this machine said.
fn run_fleet(
    rest: &Rest,
    paths: &Paths,
    service: Service,
    version: &str,
    mut notes: Vec<String>,
) -> anyhow::Result<()> {
    let Rest {
        args, rt, locale, ..
    } = rest;
    let locale = *locale;
    let fleet = match rest.nodes {
        Some(fleet) => fleet.clone(),
        None => {
            let reply = rt.block_on(call(paths, &Request::Machines));
            let reply = reply.map_err(|error| daemon_needed(error, "machines", locale))?;
            Fleet::of(reply, args, locale)?
        }
    };
    let asked: Vec<String> = fleet
        .nodes
        .iter()
        .filter(|node| eligible(node, version))
        .map(|node| node.name.clone())
        .collect();
    let mut after = None;
    let mut said = Vec::new();
    if !asked.is_empty() {
        if service == Service::Restarted {
            let online = |node: &MachineInfo| node.online;
            rt.block_on(watch_nodes(paths, &asked, RECONNECT_WAIT, &online));
        }
        let request = Request::UpdateApply {
            version: Some(version.to_owned()),
            restart: true,
            machines: asked.clone(),
        };
        let reply: UpdateApplyReply = rt
            .block_on(call(paths, &request))
            .map_err(|error| daemon_needed(error, "update_apply", locale))?;
        said = reply.notes;
        if !args.json {
            let names = asked.join(", ");
            eprintln!(
                "senate update: {}",
                locale.pick(
                    format!("已请求 {names}；观察结果……"),
                    format!("asked {names}; watching for the outcome…"),
                )
            );
        }
        let there = |node: &MachineInfo| runs(&node.version, version);
        after = Some(rt.block_on(watch_nodes(paths, &asked, FLEET_WAIT, &there)));
    }
    let rows: Vec<NodeRow> = fleet
        .nodes
        .iter()
        .map(|node| {
            let now = after.as_ref().and_then(|after: &MachinesReply| {
                after.machines.iter().find(|m| m.name == node.name)
            });
            NodeRow {
                name: node.name.clone(),
                version: now.unwrap_or(node).version.clone(),
                outcome: classify(node, now, version, asked.contains(&node.name)),
            }
        })
        .collect();
    if args.json {
        let idle = asked.is_empty() && rest.installed.is_empty() && service != Service::Restarted;
        notes.extend(said);
        return super::print_json(&FleetReport {
            status: if idle { "nothing_to_do" } else { "done" },
            version,
            control_plane: ControlPlaneRow {
                name: &fleet.plane,
                from: &fleet.from,
                running: version,
            },
            machines: &rows,
            notes,
        });
    }
    if rows.is_empty() {
        println!(
            "{}",
            locale.pick("没有计算节点。", "There are no compute nodes.")
        );
        return Ok(());
    }
    print!("{}", render_fleet(&rows, version, locale));
    for note in &said {
        println!("  - {note}");
    }
    Ok(())
}

/// Watch the machine list until each node in `names` is `done`, or `limit`
/// passes: the last list seen.
async fn watch_nodes(
    paths: &Paths,
    names: &[String],
    limit: Duration,
    done: &dyn Fn(&MachineInfo) -> bool,
) -> MachinesReply {
    let deadline = Instant::now() + limit;
    let mut last = MachinesReply::default();
    loop {
        if let Some(reply) = machines(paths).await {
            let all = names
                .iter()
                .all(|name| reply.machines.iter().any(|m| &m.name == name && done(m)));
            last = reply;
            if all {
                return last;
            }
        }
        if Instant::now() >= deadline {
            return last;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// The machine list, when a daemon that keeps one answers.
async fn machines(paths: &Paths) -> Option<MachinesReply> {
    ipc::request(
        &paths.socket(),
        &Request::Machines,
        Duration::from_secs(1),
        Duration::from_secs(5),
    )
    .await
    .ok()
}

// ---------------------------------------------------------------------------
// `--check` and `--dry-run`.

fn up_to_date(plan: &Plan, named: bool, locale: Locale) -> String {
    if named {
        locale.pick(
            format!("已经是 {}；加上 --force 重新安装。", plan.tag),
            format!("Already on {}; pass --force to reinstall.", plan.tag),
        )
    } else {
        locale.pick(
            format!(
                "senate {} 已是最新（最新版本：{}）。",
                plan.current_version, plan.tag
            ),
            format!(
                "senate {} is up to date (latest release: {}).",
                plan.current_version, plan.tag
            ),
        )
    }
}

/// `running`: what the daemon runs.
fn render_check(plan: &Plan, named: bool, running: Option<&str>, locale: Locale) -> String {
    let mut out = source_line(plan, locale);
    out += &locale.pick(
        format!(
            "当前版本：{}\n目标版本：{}（{}）\n",
            plan.current_version, plan.target_version, plan.tag
        ),
        format!(
            "Current version: {}\nRelease:         {} ({})\n",
            plan.current_version, plan.target_version, plan.tag
        ),
    );
    let this = plan.current_version.as_str();
    let line = if let Some(running) = running.filter(|running| newer(this, running))
        && !plan.update_available
    {
        locale.pick(
            format!("已是最新，但 senated 仍在运行 {running}：运行 senate update 更新它。"),
            format!(
                "Up to date, but senated still runs {running}: run senate update to bring it along."
            ),
        )
    } else if !plan.update_available {
        locale.pick("已是最新。".to_owned(), "Up to date.".to_owned())
    } else {
        // Homebrew has only its current version, whichever was named.
        let command = match (named && !plan.homebrew, plan.cargo.is_some()) {
            (true, false) => format!("senate update --version {}", plan.tag),
            (false, false) => "senate update".to_owned(),
            (true, true) => format!("senate update --cargo --version {}", plan.tag),
            (false, true) => "senate update --cargo".to_owned(),
        };
        locale.pick(
            format!("有新版本：运行 {command} 安装。"),
            format!("An update is available: run {command} to install it."),
        )
    };
    out.push_str(&line);
    out.push('\n');
    out
}

/// Where the version came from, for `--check`.
fn source_line(plan: &Plan, locale: Locale) -> String {
    match &plan.cargo {
        Some(cargo) => locale.pick(
            format!("来源：cargo（{}）\n", cargo.index_url),
            format!("Source:          cargo ({})\n", cargo.index_url),
        ),
        None => String::new(),
    }
}

/// `service`: this home has one, which an update restarts.
fn render_dry_run(plan: &Plan, service: bool, locale: Locale) -> String {
    let row = |zh: &'static str, en: &'static str, value: String| (locale.pick(zh, en), value);
    let mut rows = match &plan.cargo {
        Some(cargo) => vec![
            row("来源", "source", "cargo".to_owned()),
            row("索引", "index", cargo.index_url.clone()),
        ],
        None => vec![row("仓库", "repo", plan.repo.clone())],
    };
    rows.extend([
        row("当前版本", "current", plan.current_version.clone()),
        row("目标版本", "version", plan.target_version.clone()),
    ]);
    match &plan.cargo {
        Some(cargo) => rows.push(row("命令", "command", cargo.command.join(" "))),
        None if plan.homebrew => {
            rows.push(row("命令", "command", "brew upgrade senate".to_owned()));
        }
        None => rows.extend([
            row("平台", "target", plan.target.to_owned()),
            row("压缩包", "archive", plan.archive_url.clone()),
            row("校验和", "checksums", plan.checksums_url.clone()),
        ]),
    }
    rows.push(row(
        "安装目录",
        "install dir",
        plan.install_dir.display().to_string(),
    ));
    if service {
        rows.push(row(
            "服务",
            "service",
            locale
                .pick("随后重启到这个版本", "then restarted on this version")
                .to_owned(),
        ));
    }
    let would = if plan.will_install {
        locale.pick("是", "yes")
    } else {
        locale.pick(
            "否：已是这个版本（--force 重新安装）",
            "no: already on this version (--force reinstalls)",
        )
    };
    rows.push(row("将安装", "would install", would.to_owned()));
    let mut out = locale
        .pick("senate update（演习）：\n", "senate update (dry run):\n")
        .to_owned();
    for (label, value) in rows {
        out.push_str(&format!("  {:<14} {value}\n", format!("{label}:")));
    }
    out
}

/// Renders live download progress on a TTY `stderr` (throttled single-line
/// bar with percentage, bytes, and speed), and falls back to plain status
/// lines when `stderr` is redirected or `--json` is requested.
struct DownloadReporter {
    interactive: bool,
    started_at: Option<Instant>,
    last_draw: Option<Instant>,
    line_open: bool,
}

impl DownloadReporter {
    const REDRAW_INTERVAL: Duration = Duration::from_millis(80);

    fn new(wanted: bool) -> Self {
        Self {
            interactive: wanted && std::io::stderr().is_terminal(),
            started_at: None,
            last_draw: None,
            line_open: false,
        }
    }

    fn handle(&mut self, event: Progress) {
        match event {
            Progress::Message(line) => {
                self.finish_line();
                eprintln!("senate update: {line}");
            }
            Progress::Download(progress) => {
                if !self.interactive {
                    return;
                }
                let now = Instant::now();
                let started = *self.started_at.get_or_insert(now);
                if let Some(last) = self.last_draw
                    && now.saturating_duration_since(last) < Self::REDRAW_INTERVAL
                {
                    return;
                }
                self.last_draw = Some(now);
                let line = format_progress(progress, now.saturating_duration_since(started));
                let mut err = std::io::stderr().lock();
                let _ = write!(err, "\r\x1b[2Ksenate update: {line}");
                let _ = err.flush();
                self.line_open = true;
            }
            Progress::DownloadFinished(progress) => {
                if !self.interactive {
                    return;
                }
                let elapsed = self
                    .started_at
                    .map(|s| s.elapsed())
                    .unwrap_or(Duration::ZERO);
                let line = format_progress(progress, elapsed);
                let mut err = std::io::stderr().lock();
                let _ = writeln!(err, "\r\x1b[2Ksenate update: {line}");
                let _ = err.flush();
                self.line_open = false;
                self.started_at = None;
                self.last_draw = None;
            }
        }
    }

    fn finish_line(&mut self) {
        if self.line_open {
            let mut err = std::io::stderr().lock();
            let _ = writeln!(err);
            let _ = err.flush();
            self.line_open = false;
        }
    }
}

fn format_progress(progress: DownloadProgress, elapsed: Duration) -> String {
    let speed = format_speed(progress.downloaded, elapsed);
    match progress.total {
        Some(total) if total > 0 => {
            let ratio = (progress.downloaded as f64 / total as f64).clamp(0.0, 1.0);
            let percent = (ratio * 100.0).round() as u8;
            let bar = progress_bar(ratio, 24);
            let done = format_bytes(progress.downloaded);
            let all = format_bytes(total);
            if speed.is_empty() {
                format!("[{bar}] {percent:3}%  {done} / {all}")
            } else {
                format!("[{bar}] {percent:3}%  {done} / {all}  {speed}")
            }
        }
        _ => {
            let done = format_bytes(progress.downloaded);
            if speed.is_empty() {
                done
            } else {
                format!("{done}  {speed}")
            }
        }
    }
}

fn progress_bar(ratio: f64, width: usize) -> String {
    let filled = ((ratio * width as f64).round() as usize).min(width);
    let mut bar = String::with_capacity(width * 3);
    for _ in 0..filled {
        bar.push('█');
    }
    for _ in filled..width {
        bar.push('░');
    }
    bar
}

fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn format_speed(downloaded: u64, elapsed: Duration) -> String {
    let secs = elapsed.as_secs_f64();
    if downloaded == 0 || secs < 0.05 {
        return String::new();
    }
    format!("{}/s", format_bytes((downloaded as f64 / secs) as u64))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn plan(current: &str, target: &str, homebrew: bool) -> Plan {
        Plan {
            repo: "oops-rs/senate".into(),
            target: Target::MACOS_ARM.triple,
            archive_kind: update::ArchiveKind::TarGz,
            current_version: current.into(),
            tag: format!("v{target}"),
            target_version: target.into(),
            update_available: semver::Version::parse(target).unwrap()
                > semver::Version::parse(current).unwrap(),
            will_install: current != target,
            archive_url: "https://x/a.tar.gz".into(),
            checksums_url: "https://x/SHA256SUMS.txt".into(),
            install_dir: PathBuf::from("/home/me/.local/bin"),
            homebrew,
            release_page: "https://x".into(),
            cargo: None,
        }
    }

    fn cargo_plan(current: &str, target: &str) -> Plan {
        Plan {
            repo: update::CRATE.into(),
            target: "cargo",
            archive_url: String::new(),
            checksums_url: String::new(),
            release_page: String::new(),
            install_dir: PathBuf::from("/home/me/.cargo/bin"),
            cargo: Some(update::CargoPlan {
                index_url: "https://index.crates.io/se/na/senate".into(),
                command: [
                    "cargo",
                    "install",
                    "--locked",
                    "--version",
                    target,
                    "senate",
                    "senated",
                ]
                .map(str::to_owned)
                .into(),
            }),
            ..plan(current, target, false)
        }
    }

    #[test]
    fn a_cargo_check_and_dry_run_name_the_index_and_command_not_github() {
        let en = Locale::En;
        let plan = cargo_plan("0.35.1", "0.36.0");
        let check = render_check(&plan, false, None, en);
        assert!(
            check.contains("cargo (https://index.crates.io/se/na/senate)"),
            "{check}"
        );
        assert!(check.contains("run senate update --cargo to"), "{check}");
        let dry = render_dry_run(&plan, true, en);
        for want in [
            "source:",
            "cargo",
            "index:",
            "https://index.crates.io/se/na/senate",
            "current:       0.35.1",
            "version:       0.36.0",
            "cargo install --locked --version 0.36.0 senate senated",
            "/home/me/.cargo/bin",
            "service:       then restarted on this version",
            "would install: yes",
        ] {
            assert!(dry.contains(want), "{want}: {dry}");
        }
        let json = serde_json::to_value(Report {
            status: "dry_run",
            plan: &plan,
            service: true,
            running: Some("0.35.1"),
        })
        .unwrap();
        assert_eq!(json["cargo"]["command"][1], "install");
        assert_eq!(json["service"], true);
        assert_eq!(json["running"], "0.35.1");
        assert!(json.get("archive_url").is_none());
        for text in [check, dry, json.to_string()] {
            assert!(!text.contains("github"), "{text}");
        }
        let same = render_dry_run(&cargo_plan("0.36.0", "0.36.0"), false, Locale::Zh);
        assert!(same.contains("--force"), "{same}");
    }

    #[test]
    fn check_and_dry_run_say_what_would_happen() {
        let en = Locale::En;
        let newer = render_check(&plan("0.17.2", "0.18.0", false), false, None, en);
        assert!(newer.contains("An update is available"), "{newer}");
        assert!(newer.contains("run senate update to"), "{newer}");
        let named = render_check(&plan("0.17.2", "0.18.0", false), true, None, en);
        assert!(named.contains("senate update --version v0.18.0"), "{named}");
        let current = plan("0.18.0", "0.18.0", false);
        for running in [None, Some("0.18.0"), Some("0.19.0")] {
            let same = render_check(&current, false, running, en);
            assert!(same.ends_with("Up to date.\n"), "{same}");
        }
        // A daemon left behind is an update to do as well.
        let behind = render_check(&current, false, Some("0.17.2"), en);
        assert!(
            behind.contains("senated still runs 0.17.2: run senate update"),
            "{behind}"
        );
        // Homebrew's is updated with the same command.
        let brewed = render_check(&plan("0.17.2", "0.18.0", true), false, None, en);
        assert!(brewed.contains("run senate update to"), "{brewed}");
        let named_there = render_check(&plan("0.17.2", "0.18.0", true), true, None, en);
        assert_eq!(named_there, brewed);
        let zh = render_check(&plan("0.17.2", "0.18.0", false), false, None, Locale::Zh);
        assert!(zh.contains("有新版本"), "{zh}");

        let dry = render_dry_run(&plan("0.17.2", "0.18.0", false), false, en);
        for needle in [
            "aarch64-apple-darwin",
            "https://x/a.tar.gz",
            "https://x/SHA256SUMS.txt",
            "/home/me/.local/bin",
            "would install: yes",
        ] {
            assert!(dry.contains(needle), "{needle:?} in\n{dry}");
        }
        assert!(!dry.contains("service:"), "{dry}");
        let brewed = render_dry_run(&plan("0.17.2", "0.18.0", true), true, en);
        for needle in ["brew upgrade senate", "service:", "would install: yes"] {
            assert!(brewed.contains(needle), "{needle:?} in\n{brewed}");
        }
        assert!(!brewed.contains("archive"), "{brewed}");
        let json = serde_json::to_value(Report {
            status: "dry_run",
            plan: &plan("0.17.2", "0.18.0", false),
            service: false,
            running: None,
        })
        .unwrap();
        assert_eq!(json["status"], "dry_run");
        assert_eq!(json["tag"], "v0.18.0");
        assert_eq!(json["update_available"], true);
        assert!(json.get("running").is_none());
    }

    // -- Flags ---------------------------------------------------------------

    fn parse(args: &[&str]) -> Result<Update, clap::error::ErrorKind> {
        use clap::Parser as _;
        let mut argv = vec!["senate", "update"];
        argv.extend_from_slice(args);
        match super::super::Cli::try_parse_from(argv) {
            Ok(cli) => match cli.command {
                Some(super::super::Cmd::Update(update)) => Ok(update),
                _ => panic!("not `senate update`"),
            },
            Err(error) => Err(error.kind()),
        }
    }

    #[test]
    fn the_old_flags_still_parse_and_the_new_ones_conflict_where_they_must() {
        use clap::error::ErrorKind::ArgumentConflict;
        for old in [
            &[][..],
            &["--check"],
            &["--check", "--json"],
            &["--version", "v0.18.0", "--force", "--yes"],
            &["--dry-run", "--json"],
            &["--cargo", "--yes", "--json"],
            &["-y"],
        ] {
            let update = parse(old).unwrap_or_else(|e| panic!("{old:?}: {e:?}"));
            assert!(!update.status && !update.confirm_policy && !update.fleet());
        }
        // Still typed, and what every update does now.
        for restart in [&["--restart"][..], &["--restart", "--cargo", "--yes"]] {
            assert!(parse(restart).unwrap().restart, "{restart:?}");
        }
        assert!(parse(&["--machines"]).unwrap().fleet());
        let named = parse(&["--machine", "mini", "--machine", "laptop", "--yes"]).unwrap();
        assert_eq!(named.machine, ["mini", "laptop"]);
        assert!(named.fleet() && !named.machines);
        for fleet in [
            &["--machines", "--version", "0.38.0", "--restart"][..],
            &["--machines", "--cargo"],
            &["--machine", "mini", "--force"],
        ] {
            assert!(parse(fleet).unwrap().fleet(), "{fleet:?}");
        }
        assert!(parse(&["--status", "--json"]).unwrap().status);
        assert!(
            parse(&["--confirm-policy", "--yes", "--json"])
                .unwrap()
                .confirm_policy
        );
        for bad in [
            &["--status", "--restart"][..],
            &["--status", "--check"],
            &["--status", "--confirm-policy"],
            &["--confirm-policy", "--machines"],
            &["--restart", "--check"],
            &["--restart", "--dry-run"],
            &["--machines", "--machine", "mini"],
            &["--machines", "--check"],
            &["--after", "0.49.1", "--check"],
        ] {
            assert_eq!(parse(bad).err(), Some(ArgumentConflict), "{bad:?}");
        }
    }

    // -- Status and policy ---------------------------------------------------

    use crate::update::{FirstSeen, InstallFacts, UpdateMode, policy::effective_policy};

    const OFF: UpdateConfig = UpdateConfig::OFF;
    const NOTIFY: UpdateConfig = UpdateConfig {
        mode: UpdateMode::Notify,
        remote: false,
    };
    const AUTO_REMOTE: UpdateConfig = UpdateConfig {
        mode: UpdateMode::Auto,
        remote: true,
    };
    const NOW: i64 = 1_800_000_000;

    fn status_reply(
        configured: UpdateConfig,
        accepted: UpdateConfig,
        facts: InstallFacts,
    ) -> UpdateStatusReply {
        UpdateStatusReply {
            current_version: "0.37.2".into(),
            latest_version: Some("0.38.0".into()),
            update_available: true,
            policy: effective_policy(configured, accepted, &facts),
            state: UpdateStateRecord {
                first_seen: Some(FirstSeen {
                    version: "0.38.0".into(),
                    seen_at: NOW - 3 * 3600,
                }),
                last_checked_at: Some(NOW - 600),
                ..UpdateStateRecord::default()
            },
        }
    }

    #[test]
    fn the_status_shows_the_policy_three_ways_and_what_waits() {
        let home = std::path::Path::new("/home/me/.senate");
        let reply = status_reply(AUTO_REMOTE, NOTIFY, InstallFacts::OFFICIAL_MACOS);
        let text = render_status(&reply, true, home, NOW, Locale::En);
        for want in [
            "Senate update (from senated):",
            "running:       0.37.2",
            "latest:        0.38.0 (newer)",
            "last check:    10m ago",
            "update:        idle",
            "soak:          0.38.0 became the latest 3h ago; an automatic update waits 21h more",
            "[update] policy:",
            "senate.toml:   mode = auto, remote = true",
            "confirmed:     mode = notify, remote = false",
            "in force:      mode = notify, remote = false",
            "waiting:       mode = auto, remote = true: confirm with senate update --confirm-policy",
        ] {
            assert!(text.contains(want), "{want:?} in\n{text}");
        }
        assert!(!text.contains("held:"), "{text}");
        assert_eq!(soak_remaining(&reply, NOW), Some(21 * 3600));
        assert_eq!(soak_remaining(&reply, NOW + 86_400), Some(0));

        let zh = render_status(&reply, true, home, NOW, Locale::Zh);
        for want in [
            "来自 senated",
            "较新",
            "待确认",
            "--confirm-policy",
            "观察期",
        ] {
            assert!(zh.contains(want), "{want:?} in\n{zh}");
        }

        // Read from the files: this senate, not a daemon; clamped; swapped.
        let mut local = status_reply(AUTO_REMOTE, AUTO_REMOTE, InstallFacts::default());
        local.state.phase = UpdatePhase::Swapped {
            version: "0.38.0".into(),
            prior_daemon_cdhash: None,
            staged_app_path: Some("/Applications/.Senate-0.38.0-x.app".into()),
        };
        local.state.first_seen.as_mut().unwrap().seen_at = NOW - 2 * 86_400;
        local.policy.config_error = Some("unknown field `url`".into());
        let text = render_status(&local, false, home, NOW, Locale::En);
        for want in [
            "senated is not running; read from /home/me/.senate",
            "this senate:   0.37.2",
            "0.38.0 installed; senated restarts onto it once idle",
            "/Applications/.Senate-0.38.0-x.app",
            "0.38.0 has been the latest for over 24h",
            "in force:      mode = notify, remote = false",
            "held:          automatic and remote updates need a release signed",
            "config error:  unknown field `url` (in force as off)",
        ] {
            assert!(text.contains(want), "{want:?} in\n{text}");
        }
        assert!(!text.contains("waiting:"), "{text}");
        let zh = render_status(&local, false, home, NOW, Locale::Zh);
        assert!(zh.contains("保持 notify"), "{zh}");

        let json = serde_json::to_value(StatusReport {
            source: "local",
            status: &local,
            soak_remaining_secs: soak_remaining(&local, NOW),
        })
        .unwrap();
        assert_eq!(json["source"], "local");
        assert_eq!(json["current_version"], "0.37.2");
        assert_eq!(json["policy"]["effective"]["mode"], "notify");
        assert_eq!(json["policy"]["clamp_reason"], "not_macos");
        assert_eq!(json["state"]["phase"]["phase"], "swapped");
        assert_eq!(json["soak_remaining_secs"], 0);

        // Nothing known yet.
        let mut fresh = status_reply(OFF, OFF, InstallFacts::OFFICIAL_MACOS);
        fresh.latest_version = None;
        fresh.update_available = false;
        fresh.state = UpdateStateRecord::default();
        let text = render_status(&fresh, true, home, NOW, Locale::En);
        assert!(text.contains("unknown: not checked yet"), "{text}");
        assert!(
            !text.contains("soak:") && !text.contains("last check:"),
            "{text}"
        );
    }

    #[test]
    fn every_clamp_reason_reads_in_both_languages() {
        for reason in [
            ClampReason::NotMacos,
            ClampReason::SelfBuilt,
            ClampReason::UnsafeMixedApp,
            ClampReason::Homebrew,
            ClampReason::Cargo,
            ClampReason::NotDeveloperId,
        ] {
            assert_eq!(clamp_text(reason, Locale::En), reason.describe());
            assert!(clamp_text(reason, Locale::Zh).contains("notify"));
        }
    }

    #[test]
    fn a_status_without_the_daemon_reads_and_never_writes() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join("senate.toml"),
            "[update]\nmode = \"auto\"\nremote = true\n",
        )
        .unwrap();
        let status = local_status(home.path()).unwrap();
        assert_eq!(status.current_version, env!("CARGO_PKG_VERSION"));
        assert_eq!(status.policy.configured, AUTO_REMOTE);
        assert_eq!(status.policy.accepted, OFF);
        assert_eq!(status.policy.effective, OFF);
        assert_eq!(status.policy.pending_confirmation, Some(AUTO_REMOTE));
        assert_eq!(status.latest_version, None);
        assert!(!status.update_available);
        let left: Vec<_> = std::fs::read_dir(home.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, ["senate.toml"], "nothing written");

        std::fs::write(home.path().join("senate.toml"), "[update]\nurl = \"x\"\n").unwrap();
        let broken = local_status(home.path()).unwrap();
        assert!(broken.policy.config_error.is_some());
        assert_eq!(broken.policy.effective, OFF);
    }

    #[test]
    fn confirming_shows_the_change_in_full_and_the_result() {
        let official = effective_policy(AUTO_REMOTE, NOTIFY, &InstallFacts::OFFICIAL_MACOS);
        let text = render_policy_change(&official, AUTO_REMOTE, Locale::En);
        for want in [
            "[update] in senate.toml asks for more than you confirmed:",
            "confirmed:     mode = notify, remote = false",
            "senate.toml:   mode = auto, remote = true",
            "Confirming puts it in force:",
            "mode = auto:   once a release has been the latest for 24h",
            "remote = true: this machine's control plane may update it",
        ] {
            assert!(text.contains(want), "{want:?} in\n{text}");
        }
        assert!(!text.contains("Note:"), "{text}");
        let clamped = effective_policy(AUTO_REMOTE, OFF, &InstallFacts::default());
        let text = render_policy_change(&clamped, AUTO_REMOTE, Locale::En);
        assert!(
            text.contains("it stays at notify, remote = false"),
            "{text}"
        );
        let zh = render_policy_change(&clamped, AUTO_REMOTE, Locale::Zh);
        assert!(zh.contains("确认后生效") && zh.contains("notify"), "{zh}");

        let done = effective_policy(AUTO_REMOTE, AUTO_REMOTE, &InstallFacts::OFFICIAL_MACOS);
        assert_eq!(
            render_confirmed(&done, Locale::En),
            "Confirmed. [update] in force: mode = auto, remote = true.\n"
        );
        let held = effective_policy(AUTO_REMOTE, AUTO_REMOTE, &InstallFacts::default());
        assert!(render_confirmed(&held, Locale::En).contains("held to notify"));
        assert_eq!(
            nothing_to_confirm(&done, Locale::En),
            "Nothing to confirm: [update] in force is mode = auto, remote = true."
        );
        let json = serde_json::to_value(PolicyReport {
            status: "confirmed",
            policy: &done,
        })
        .unwrap();
        assert_eq!(json["status"], "confirmed");
        assert_eq!(json["policy"]["effective"]["remote"], true);
    }

    // -- An update ---------------------------------------------------------------

    #[test]
    fn runs_means_that_version_or_newer() {
        assert!(runs("0.38.0", "0.38.0"));
        assert!(runs("0.38.0", "v0.38.0"));
        assert!(runs("0.39.0", "0.38.0"));
        assert!(!runs("0.37.2", "0.38.0"));
        assert!(!runs("", "0.38.0"));
        assert!(runs("0.38.0-rc.1", "0.38.0-rc.1"));
    }

    /// The version installed before this one starts it with these words, so
    /// they have to parse for good.
    #[test]
    fn the_new_version_takes_over_with_what_was_asked() {
        let words = |args: &[&str]| hand_over_args(&parse(args).unwrap(), "0.49.1");
        assert_eq!(words(&[]), ["update", "--after", "0.49.1"]);
        assert_eq!(
            words(&["--version", "0.50.0", "--force", "--yes", "--json"]),
            [
                "update",
                "--after",
                "0.49.1",
                "--version",
                "0.50.0",
                "--force",
                "--json"
            ]
        );
        assert_eq!(
            words(&["--machine", "mini", "--machine", "laptop"])[3..],
            ["--machine", "mini", "--machine", "laptop"]
        );
        for asked in [
            &["--machines", "--json"][..],
            &["--machine", "mini", "--version", "0.50.0", "--force"],
            &[],
        ] {
            let words = words(asked);
            let words: Vec<&str> = words[1..].iter().map(String::as_str).collect();
            let taken = parse(&words).unwrap();
            assert_eq!(taken.after.as_deref(), Some("0.49.1"));
            assert_eq!(taken.fleet(), !asked.is_empty());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_daemon_that_is_only_slow_is_asked_again() {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
        let home = crate::testenv::short_tempdir().unwrap();
        let paths = Paths::new(home.path());
        let listener = crate::local::Listener::bind(paths.socket()).unwrap();
        let daemon = async {
            let _no_answer = listener.accept().await.unwrap();
            let (stream, _) = listener.accept().await.unwrap();
            tokio::time::resume();
            let mut stream = BufReader::new(stream);
            stream.read_line(&mut String::new()).await.unwrap();
            let pong = ipc::Reply::ok(&serde_json::json!({
                "protocol": 1, "pid": 1, "person": "alice", "locale": "en", "version": "9.9.9",
            }));
            let pong = format!("{}\n", serde_json::to_string(&pong).unwrap());
            stream.get_mut().write_all(pong.as_bytes()).await.unwrap();
            std::future::pending::<()>().await;
        };
        tokio::select! {
            version = running(&paths) => assert_eq!(version.as_deref(), Some("9.9.9")),
            () = daemon => unreachable!(),
        }
    }

    #[test]
    fn the_service_is_installed_again_only_when_its_daemon_is_not_there_yet() {
        let needs = |service, running, chosen, again| {
            daemon_needs(service, running, "0.50.0", chosen, again)
        };
        for (service, running, chosen, again, want) in [
            // The daemon is behind, or does not answer.
            (true, Some("0.49.0"), true, false, Daemon::Install),
            (true, Some("0.49.0"), false, false, Daemon::Install),
            (true, None, false, false, Daemon::Install),
            // It is there already, installed by this run or not. The next
            // start would bring another one, or a person insists.
            (true, Some("0.50.0"), false, false, Daemon::Fine),
            (true, Some("0.50.0"), true, false, Daemon::Fine),
            (true, Some("0.50.0"), false, true, Daemon::Install),
            (true, Some("0.50.0"), true, true, Daemon::Install),
            // Newer: back only for a person who chose the older version.
            (true, Some("0.51.0"), false, false, Daemon::Newer),
            (true, Some("0.51.0"), true, false, Daemon::Install),
            (true, Some("0.50.0-rc.1"), false, false, Daemon::Install),
            // No service: nothing here starts or stops a daemon.
            (false, None, true, false, Daemon::Fine),
            (false, Some("0.50.0"), true, true, Daemon::Fine),
            (false, Some("0.49.0"), true, false, Daemon::ByHand),
            (false, Some("0.51.0"), false, false, Daemon::Newer),
        ] {
            assert_eq!(
                needs(service, running, chosen, again),
                want,
                "service {service}, running {running:?}, chosen {chosen}, again {again}"
            );
        }
    }

    /// A directory with a `senate` and `senated` that say their version.
    #[cfg(unix)]
    fn programs(dir: &Path, senate: &str, senated: &str) {
        std::fs::create_dir_all(dir).unwrap();
        for (name, version) in [("senate", senate), ("senated", senated)] {
            script(&dir.join(name), &format!("echo {name} {version}"));
        }
    }

    #[cfg(unix)]
    fn script(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_senate_is_used_with_the_senated_of_its_version_only() {
        let dir = tempfile::tempdir().unwrap();
        let en = Locale::En;
        programs(dir.path(), "0.50.0", "0.50.0");
        let exe = dir.path().join("senate");
        let pair = Programs::of(&exe, "0.50.0", en).unwrap();
        assert_eq!(pair.senated, dir.path().join("senated"));
        assert_eq!(
            Programs::installed_in(dir.path(), Target::HOST, en).unwrap(),
            pair
        );
        programs(dir.path(), "0.50.0", "0.49.0");
        let error = Programs::of(&exe, "0.50.0", en).unwrap_err().to_string();
        assert!(
            error.ends_with("senated is v0.49.0, not v0.50.0"),
            "{error}"
        );
        Programs::installed_in(dir.path(), Target::HOST, en).unwrap_err();

        // The downloaded programs are held to the release's version too.
        let check = |name: &str| check_program(&dir.path().join(name), name, "0.50.0", en);
        check("senate").unwrap();
        check("senated").unwrap_err();
        script(&dir.path().join("senated"), "exit 1");
        let error = check("senated").unwrap_err().to_string();
        assert!(error.ends_with("does not run on this machine"), "{error}");
        // The Windows launcher is no console program.
        check(update::WINDOWS_LAUNCHER).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn homebrew_updates_its_own_senate_and_may_not_have_the_release_yet() {
        let root = tempfile::tempdir().unwrap();
        let prefix = root.path();
        let cellar = prefix.join("Cellar/senate");
        let old = cellar.join("0.49.0/bin");
        programs(&old, "0.49.0", "0.49.0");
        programs(&cellar.join("0.50.0/bin"), "0.50.0", "0.50.0");
        std::fs::create_dir_all(prefix.join("bin")).unwrap();
        std::fs::create_dir_all(prefix.join("opt")).unwrap();
        let link = prefix.join("opt/senate");
        std::os::unix::fs::symlink(cellar.join("0.49.0"), &link).unwrap();
        let log = prefix.join("log");
        let brew = |upgrade: &str| {
            script(
                &prefix.join("bin/brew"),
                &format!(
                    "echo \"$*\" >> '{}'\nif [ \"$1\" = upgrade ]; then {upgrade}; fi",
                    log.display()
                ),
            );
        };
        let mut plan = plan("0.49.0", "0.50.0", true);
        plan.install_dir = old;
        let run =
            |args: &[&str]| install_brew(&parse(args).unwrap(), &plan, Target::HOST, Locale::En);
        brew(":");
        assert_eq!(run(&[]).unwrap().version, "0.49.0", "not there yet");
        brew(&format!(
            "ln -sfn '{}' '{}'",
            cellar.join("0.50.0").display(),
            link.display()
        ));
        let new = run(&[]).unwrap();
        assert_eq!(new.version, "0.50.0");
        assert_eq!(new.senate, link.join("bin/senate"));
        run(&["--force"]).unwrap();
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "update\nupgrade senate\nupdate\nupgrade senate\nupdate\nreinstall senate\n"
        );
        brew("exit 3");
        let error = run(&[]).unwrap_err().to_string();
        assert!(error.starts_with("brew upgrade senate failed"), "{error}");
        let error = run(&["--version", "0.48.0"]).unwrap_err().to_string();
        assert!(error.contains("--version cannot choose"), "{error}");
    }

    #[test]
    fn an_outcome_says_what_became_of_each_part() {
        let mut outcome = Outcome {
            status: "installed",
            current_version: "0.49.0".into(),
            target_version: "0.50.0".into(),
            installed: vec!["/b/senate".into()],
            service: Service::Restarted,
            app: Some(AppUpdate::NotWritable),
            notes: vec!["senated restarted from v0.49.0 to v0.50.0.".into()],
        };
        let json = serde_json::to_value(&outcome).unwrap();
        assert_eq!(json["current_version"], "0.49.0");
        assert_eq!(json["installed"][0], "/b/senate");
        assert_eq!(json["service"], "restarted");
        assert_eq!(json["app"], "not_writable");
        assert_eq!(json["notes"].as_array().unwrap().len(), 1);
        outcome.installed.clear();
        outcome.notes.clear();
        outcome.app = None;
        outcome.service = Service::UpToDate;
        let json = serde_json::to_value(&outcome).unwrap();
        assert_eq!(json["service"], "up_to_date");
        for absent in ["installed", "app", "notes"] {
            assert!(json.get(absent).is_none(), "{absent}");
        }
    }

    #[test]
    fn senate_app_is_named_only_when_something_is_to_be_said() {
        let source = Source::official();
        let text = |became, locale| app_text(became, "0.50.0", &source, locale);
        for locale in [Locale::En, Locale::Zh] {
            assert_eq!(text(AppUpdate::None, locale), None);
            assert_eq!(text(AppUpdate::Current, locale), None);
            assert!(
                text(AppUpdate::Updated, locale)
                    .unwrap()
                    .contains("v0.50.0")
            );
            let page = text(AppUpdate::NotWritable, locale).unwrap();
            assert!(page.contains("/releases/tag/v0.50.0"), "{page}");
        }
        let open = text(AppUpdate::Open, Locale::En).unwrap();
        assert!(open.contains("Check for Updates… in its menu"), "{open}");
        // The menu's own words (apps/macos/Senate/Localizable.xcstrings).
        let open = text(AppUpdate::Open, Locale::Zh).unwrap();
        assert!(open.contains("“检查更新…”"), "{open}");
    }

    #[test]
    fn the_copy_senate_app_installed_is_updated_and_the_app_itself_is_not() {
        for locale in [Locale::En, Locale::Zh] {
            assert_eq!(app_managed(AppManaged::Copy, locale), None);
            for how in [AppManaged::Bundle, AppManaged::Home] {
                let refusal = app_managed(how, locale).unwrap();
                assert!(refusal.contains("Senate.app"), "{refusal}");
            }
        }
        // It names the one to run, never the `senate` that was just refused.
        let own = Path::new("/Users/me/Library/Application Support/x/bin/senate");
        let there = set_up_by_app(Some(own), Locale::En);
        assert!(
            there.contains("Run '/Users/me/Library/Application Support/x/bin/senate' update"),
            "{there}"
        );
        let gone = set_up_by_app(None, Locale::En);
        assert!(!gone.contains("senate update"), "{gone}");
    }

    #[test]
    fn an_older_or_unready_daemon_is_told_apart_from_a_refusal() {
        let remote =
            |message: &str| ClientError::Remote(ipc::IpcError::new("bad_request", message));
        let old = remote("unknown variant `update_apply`, expected one of `ping`");
        assert!(unsupported(&old, "update_apply"));
        assert!(!unsupported(&old, "update_status"));
        let wave1 = remote(
            "this senated cannot apply updates yet; run `senate update` from your own terminal",
        );
        assert!(unsupported(&wave1, "update_apply"));
        assert!(!unsupported(
            &remote("Touch ID was cancelled"),
            "update_apply"
        ));
        let gone = ClientError::Connect {
            path: "/tmp/s.sock".into(),
            source: std::io::Error::from(std::io::ErrorKind::NotFound),
        };
        assert!(offline(&gone) && !unsupported(&gone, "update_apply"));
        assert!(!offline(&ClientError::Timeout));
        let said = daemon_needed(gone, "update_status", Locale::En).to_string();
        assert!(said.contains("senated is not running"), "{said}");
        let said = daemon_needed(old, "update_apply", Locale::En).to_string();
        assert!(said.contains("older than this senate"), "{said}");
    }

    // -- Fleet ---------------------------------------------------------------

    fn node(name: &str, version: &str, online: bool, capable: bool) -> MachineInfo {
        MachineInfo {
            name: name.to_owned(),
            is_local: false,
            online,
            os: "macos".to_owned(),
            arch: "aarch64".to_owned(),
            version: version.to_owned(),
            connected_at: None,
            last_seen: None,
            profiles: Vec::new(),
            trusted_repos: Vec::new(),
            session_count: 0,
            hardware: None,
            update_capable: capable,
            update_available: None,
            update_phase: None,
        }
    }

    fn fleet() -> MachinesReply {
        let mut studio = node("studio", "0.37.2", true, true);
        studio.is_local = true;
        MachinesReply {
            local: "studio".into(),
            machines: vec![
                studio,
                node("mini", "0.38.0", true, true),
                node("laptop", "0.38.1", true, false),
                node("old-mac", "0.36.0", true, false),
                node("away", "0.37.0", false, true),
            ],
        }
    }

    #[test]
    fn each_node_gets_an_outcome_from_before_and_after() {
        let v = "0.38.1";
        let mini = node("mini", "0.38.0", true, true);
        // Behind, capable, online: asked.
        assert!(eligible(&mini, v));
        let mut swapped = mini.clone();
        swapped.update_phase = Some("swapped".into());
        assert_eq!(
            classify(&mini, Some(&swapped), v, true),
            NodeOutcome::Updating {
                phase: Some("swapped".into())
            }
        );
        let mut done = mini.clone();
        done.version = v.into();
        assert_eq!(classify(&mini, Some(&done), v, true), NodeOutcome::Updated);
        let mut failed = mini.clone();
        failed.update_phase = Some("failed".into());
        assert_eq!(classify(&mini, Some(&failed), v, true), NodeOutcome::Failed);
        // Asked, then its tunnel dropped while it restarts.
        let mut restarting = mini.clone();
        restarting.online = false;
        assert_eq!(
            classify(&mini, Some(&restarting), v, true),
            NodeOutcome::Updating { phase: None }
        );
        assert_eq!(classify(&mini, None, v, false), NodeOutcome::NotAsked);
        // Not asked, and why.
        let laptop = node("laptop", v, true, false);
        assert!(!eligible(&laptop, v));
        assert_eq!(classify(&laptop, None, v, false), NodeOutcome::UpToDate);
        let refusing = node("laptop", "0.38.0", true, false);
        assert_eq!(classify(&refusing, None, v, false), NodeOutcome::NotOptedIn);
        let old = node("old-mac", "0.36.0", true, false);
        assert_eq!(classify(&old, None, v, false), NodeOutcome::TooOld);
        let away = node("away", "0.37.0", false, true);
        assert!(!eligible(&away, v));
        assert_eq!(classify(&away, None, v, false), NodeOutcome::Offline);
    }

    #[test]
    fn the_fleet_table_says_what_became_of_each_machine() {
        let v = "0.38.1";
        let reply = fleet();
        let nodes = pick_nodes(&reply, true, &[], Locale::En).unwrap();
        assert_eq!(
            nodes.iter().map(|n| n.name.as_str()).collect::<Vec<_>>(),
            ["mini", "laptop", "old-mac", "away"]
        );
        let mut refusing = node("laptop", "0.38.0", true, false);
        refusing.update_available = Some(v.into());
        let rows = vec![
            NodeRow {
                name: "mini".into(),
                version: v.into(),
                outcome: NodeOutcome::Updated,
            },
            NodeRow {
                name: "laptop".into(),
                version: "0.38.0".into(),
                outcome: classify(&refusing, None, v, false),
            },
            NodeRow {
                name: "old-mac".into(),
                version: "0.36.0".into(),
                outcome: NodeOutcome::TooOld,
            },
            NodeRow {
                name: "busy".into(),
                version: "0.38.0".into(),
                outcome: NodeOutcome::Updating {
                    phase: Some("swapped".into()),
                },
            },
            NodeRow {
                name: "away".into(),
                version: String::new(),
                outcome: NodeOutcome::Offline,
            },
        ];
        let table = render_fleet(&rows, v, Locale::En);
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(
            lines[0].split_whitespace().collect::<Vec<_>>(),
            ["NAME", "VERSION", "OUTCOME"]
        );
        let outcome = |line: &str| line[lines[0].find("OUTCOME").unwrap()..].to_owned();
        assert_eq!(outcome(lines[1]), "updated to v0.38.1");
        assert_eq!(
            outcome(lines[2]),
            "refused: [update] remote = true is not confirmed there"
        );
        assert_eq!(
            outcome(lines[3]),
            "predates remote update: update it by hand there once"
        );
        assert_eq!(outcome(lines[4]), "installed; restarts once idle");
        assert_eq!(outcome(lines[5]), "offline: not asked");
        assert!(lines[5].starts_with("away     -"), "{table}");
        assert!(
            table.lines().all(|line| line.chars().count() <= 80),
            "{table}"
        );
        let zh = render_fleet(&rows, v, Locale::Zh);
        assert!(
            zh.contains("已更新到 v0.38.1") && zh.contains("remote = true"),
            "{zh}"
        );

        let json = serde_json::to_value(FleetReport {
            status: "done",
            version: v,
            control_plane: ControlPlaneRow {
                name: "studio",
                from: "0.37.2",
                running: v,
            },
            machines: &rows,
            notes: Vec::new(),
        })
        .unwrap();
        assert_eq!(json["machines"][0]["outcome"], "updated");
        assert_eq!(json["machines"][1]["outcome"], "not_opted_in");
        assert_eq!(json["machines"][2]["outcome"], "too_old");
        assert_eq!(json["machines"][3]["phase"], "swapped");
        assert_eq!(json["control_plane"]["from"], "0.37.2");
        assert!(json.get("notes").is_none());
    }

    #[test]
    fn a_plain_update_names_the_nodes_left_behind_and_what_updates_them() {
        let en = Locale::En;
        let mut reply = fleet();
        reply.machines[0].version = "0.38.1".into();
        let line = nodes_behind(&reply, "0.38.1", en).unwrap();
        assert_eq!(
            line,
            "These compute nodes are older: mini (v0.38.0), old-mac (v0.36.0). senate update --machines updates mini. Run senate update on old-mac."
        );
        reply.machines.retain(|m| m.name != "mini");
        let line = nodes_behind(&reply, "0.38.1", en).unwrap();
        assert!(
            line.ends_with("(v0.36.0). Run senate update on old-mac."),
            "{line}"
        );
        let zh = nodes_behind(&reply, "0.38.1", Locale::Zh).unwrap();
        assert!(zh.ends_with("请在 old-mac 上运行 senate update。"), "{zh}");
        // A node that is not connected, or on this version, needs no word.
        reply.machines.retain(|m| m.name != "old-mac");
        assert_eq!(nodes_behind(&reply, "0.38.1", en), None);
        // On a compute node: its control plane's machines are not its own.
        let mut on_a_node = fleet();
        on_a_node.local = "laptop".into();
        assert_eq!(nodes_behind(&on_a_node, "0.39.0", en), None);
    }

    #[test]
    fn only_the_control_plane_updates_its_nodes_by_name() {
        let reply = fleet();
        ensure_control_plane(&reply, Locale::En).unwrap();
        let named = pick_nodes(
            &reply,
            false,
            &["mini".into(), "away".into(), "mini".into()],
            Locale::En,
        )
        .unwrap();
        assert_eq!(
            named.iter().map(|n| n.name.as_str()).collect::<Vec<_>>(),
            ["mini", "away"]
        );
        let unknown = pick_nodes(&reply, false, &["nope".into()], Locale::En).unwrap_err();
        assert!(
            unknown.to_string().contains("No machine is named nope"),
            "{unknown}"
        );
        let itself = pick_nodes(&reply, false, &["studio".into()], Locale::En).unwrap_err();
        assert!(
            itself.to_string().contains("control plane itself"),
            "{itself}"
        );

        let mut on_a_node = fleet();
        on_a_node.local = "mini".into();
        let refused = ensure_control_plane(&on_a_node, Locale::En).unwrap_err();
        assert!(
            refused
                .to_string()
                .contains("This machine (mini) is a compute node of studio"),
            "{refused}"
        );
    }

    #[test]
    fn format_progress_renders_bar_percent_sizes_and_speed() {
        let half = format_progress(
            DownloadProgress {
                downloaded: 10 * 1024 * 1024,
                total: Some(20 * 1024 * 1024),
            },
            Duration::from_secs(2),
        );
        assert!(half.contains(" 50%"), "{half}");
        assert!(half.contains("10.0 MB / 20.0 MB"), "{half}");
        assert!(half.contains("5.0 MB/s"), "{half}");
        assert!(half.contains('█') && half.contains('░'), "{half}");

        let done = format_progress(
            DownloadProgress {
                downloaded: 20 * 1024 * 1024,
                total: Some(20 * 1024 * 1024),
            },
            Duration::from_secs(2),
        );
        assert!(done.contains("100%"), "{done}");
        assert!(!done.contains('░'), "{done}");

        let unknown = format_progress(
            DownloadProgress {
                downloaded: 512 * 1024,
                total: None,
            },
            Duration::from_secs(1),
        );
        assert_eq!(unknown, "512.0 KB  512.0 KB/s");
    }
}
