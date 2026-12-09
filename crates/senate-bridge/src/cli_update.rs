//! `senate update`: check for a newer Senate release and install it where
//! this `senate` is. The work is [`crate::update`]'s; this is the command:
//! its flags, what it prints, and the one question it asks.

use std::io::Write as _;
use std::path::PathBuf;

use anyhow::Context;
use clap::Args;
use senate_core::Locale;
use serde::Serialize;

use crate::update::{self, Plan, Source, Target, Want};

#[derive(Args)]
pub(super) struct Update {
    /// Only say whether a newer release exists; download and change nothing.
    #[arg(long, conflicts_with = "dry_run")]
    check: bool,
    /// Install this release instead of the latest, e.g. 0.18.0 or v0.18.0
    /// (older ones too).
    #[arg(long, value_name = "VERSION")]
    version: Option<String>,
    /// Install even when this version is already the one installed.
    #[arg(long)]
    force: bool,
    /// Print the platform, versions, download URLs and install directory,
    /// and stop before downloading anything.
    #[arg(long)]
    dry_run: bool,
    /// Do not ask before installing.
    #[arg(long, short)]
    yes: bool,
    /// Print the result as JSON (installing with --json needs --yes).
    #[arg(long)]
    json: bool,
}

/// What `--json` prints: the plan, and what became of it.
#[derive(Serialize)]
struct Report<'a> {
    /// `update_available`, `up_to_date`, `dry_run`, `installed`.
    status: &'static str,
    #[serde(flatten)]
    plan: &'a Plan,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    installed: Vec<PathBuf>,
}

pub(super) fn run(args: Update, locale: Locale) -> anyhow::Result<()> {
    let target = Target::current(locale)?;
    let exe = std::env::current_exe().context("locating this binary")?;
    // Senate.app's own binaries (a link to them included) are updated by
    // updating the app.
    let home = super::Paths::from_env()
        .ok()
        .map(|paths| paths.home().to_path_buf());
    if update::app_managed(&exe.canonicalize().unwrap_or(exe.clone()), home.as_deref()) {
        anyhow::bail!("{}", update::app_managed_message(locale));
    }
    let current = semver::Version::parse(env!("CARGO_PKG_VERSION"))?;
    let want = Want {
        version: args.version.clone(),
        force: args.force,
    };
    let cellar = std::env::var_os("HOMEBREW_CELLAR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let source = Source::from_env();
    let rt = super::runtime(false)?;
    let plan = rt.block_on(update::plan(
        &source,
        target,
        &want,
        &current,
        &exe,
        cellar.as_deref(),
        locale,
    ))?;

    let report = |status, installed| {
        super::print_json(&Report {
            status,
            plan: &plan,
            installed,
        })
    };

    if args.check {
        let status = if plan.update_available {
            "update_available"
        } else {
            "up_to_date"
        };
        if args.json {
            return report(status, Vec::new());
        }
        print!("{}", render_check(&plan, args.version.is_some(), locale));
        return Ok(());
    }
    if args.dry_run {
        if args.json {
            return report("dry_run", Vec::new());
        }
        print!("{}", render_dry_run(&plan, locale));
        return Ok(());
    }
    if !plan.will_install {
        if args.json {
            return report("up_to_date", Vec::new());
        }
        println!("{}", up_to_date(&plan, args.version.is_some(), locale));
        return Ok(());
    }
    if plan.homebrew {
        anyhow::bail!("{}", brew(&plan, locale));
    }
    if !args.yes {
        anyhow::ensure!(
            !args.json && super::on_a_terminal(),
            "{}",
            locale.pick(
                "没有终端可以确认；加上 --yes 直接安装。",
                "There is no terminal to confirm on; add --yes to install."
            )
        );
        print!(
            "{}",
            locale.pick(
                format!(
                    "把 senate 和 senated 从 v{} 更新到 {}，安装到 {}？[y/N] ",
                    plan.current_version,
                    plan.tag,
                    plan.install_dir.display()
                ),
                format!(
                    "Update senate and senated from v{} to {} in {}? [y/N] ",
                    plan.current_version,
                    plan.tag,
                    plan.install_dir.display()
                ),
            )
        );
        std::io::stdout().flush()?;
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if !matches!(answer.trim(), "y" | "Y" | "yes") {
            println!("{}", locale.pick("没有更新。", "Nothing updated."));
            return Ok(());
        }
    }

    super::require_host_operator()?;
    if let Some(dir) = exe.parent() {
        update::remove_aside(dir, target);
    }
    let installed = rt.block_on(update::install(&plan, target, locale, &mut |line| {
        eprintln!("senate update: {line}");
    }))?;
    if args.json {
        return report("installed", installed);
    }
    println!(
        "{}",
        locale.pick(
            format!(
                "已把 senate 和 senated 从 v{} 更新到 {}（{}）。",
                plan.current_version,
                plan.tag,
                plan.install_dir.display()
            ),
            format!(
                "Updated senate and senated from v{} to {} in {}.",
                plan.current_version,
                plan.tag,
                plan.install_dir.display()
            ),
        )
    );
    let service_installed = super::service_spec()
        .map(|(spec, _)| spec.file().exists())
        .unwrap_or(false);
    let app_installed =
        cfg!(target_os = "macos") && std::path::Path::new("/Applications/Senate.app").is_dir();
    print!(
        "{}",
        update::next_steps(&plan, service_installed, app_installed, locale)
    );
    Ok(())
}

fn brew(plan: &Plan, locale: Locale) -> String {
    locale.pick(
        format!(
            "这个 senate 由 Homebrew 管理（{}）；请运行：brew upgrade senate",
            plan.install_dir.display()
        ),
        format!(
            "This senate is managed by Homebrew ({}); update it with: brew upgrade senate",
            plan.install_dir.display()
        ),
    )
}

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

fn render_check(plan: &Plan, named: bool, locale: Locale) -> String {
    let mut out = locale.pick(
        format!(
            "当前版本：{}\n目标版本：{}（{}）\n",
            plan.current_version, plan.target_version, plan.tag
        ),
        format!(
            "Current version: {}\nRelease:         {} ({})\n",
            plan.current_version, plan.target_version, plan.tag
        ),
    );
    let line = if !plan.update_available {
        locale.pick("已是最新。".to_owned(), "Up to date.".to_owned())
    } else if plan.homebrew {
        locale.pick(
            "有新版本。这个 senate 由 Homebrew 管理：运行 brew upgrade senate。".to_owned(),
            "An update is available. This senate is managed by Homebrew: run brew upgrade senate."
                .to_owned(),
        )
    } else {
        let command = if named {
            format!("senate update --version {}", plan.tag)
        } else {
            "senate update".to_owned()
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

fn render_dry_run(plan: &Plan, locale: Locale) -> String {
    let would = match (plan.will_install, plan.homebrew) {
        (_, true) => locale.pick(
            "否：由 Homebrew 管理，请运行 brew upgrade senate",
            "no: managed by Homebrew, run brew upgrade senate",
        ),
        (true, false) => locale.pick("是", "yes"),
        (false, false) => locale.pick(
            "否：已是这个版本（--force 重新安装）",
            "no: already on this version (--force reinstalls)",
        ),
    };
    let rows = [
        (locale.pick("仓库", "repo"), plan.repo.clone()),
        (
            locale.pick("当前版本", "current"),
            plan.current_version.clone(),
        ),
        (locale.pick("目标版本", "version"), plan.tag.clone()),
        (locale.pick("平台", "target"), plan.target.to_owned()),
        (locale.pick("压缩包", "archive"), plan.archive_url.clone()),
        (
            locale.pick("校验和", "checksums"),
            plan.checksums_url.clone(),
        ),
        (
            locale.pick("安装目录", "install dir"),
            plan.install_dir.display().to_string(),
        ),
        (locale.pick("将安装", "would install"), would.to_owned()),
    ];
    let mut out = locale
        .pick("senate update（演习）：\n", "senate update (dry run):\n")
        .to_owned();
    for (label, value) in rows {
        out.push_str(&format!("  {:<14} {value}\n", format!("{label}:")));
    }
    out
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
        }
    }

    #[test]
    fn check_and_dry_run_say_what_would_happen() {
        let en = Locale::En;
        let newer = render_check(&plan("0.17.2", "0.18.0", false), false, en);
        assert!(newer.contains("An update is available"), "{newer}");
        assert!(newer.contains("run senate update to"), "{newer}");
        let named = render_check(&plan("0.17.2", "0.18.0", false), true, en);
        assert!(named.contains("senate update --version v0.18.0"), "{named}");
        let same = render_check(&plan("0.18.0", "0.18.0", false), false, en);
        assert!(same.contains("Up to date."), "{same}");
        let brewed = render_check(&plan("0.17.2", "0.18.0", true), false, en);
        assert!(brewed.contains("brew upgrade senate"), "{brewed}");
        let zh = render_check(&plan("0.17.2", "0.18.0", false), false, Locale::Zh);
        assert!(zh.contains("有新版本"), "{zh}");

        let dry = render_dry_run(&plan("0.17.2", "0.18.0", false), en);
        for needle in [
            "aarch64-apple-darwin",
            "https://x/a.tar.gz",
            "https://x/SHA256SUMS.txt",
            "/home/me/.local/bin",
            "would install: yes",
        ] {
            assert!(dry.contains(needle), "{needle:?} in\n{dry}");
        }
        let json = serde_json::to_value(Report {
            status: "dry_run",
            plan: &plan("0.17.2", "0.18.0", false),
            installed: Vec::new(),
        })
        .unwrap();
        assert_eq!(json["status"], "dry_run");
        assert_eq!(json["tag"], "v0.18.0");
        assert_eq!(json["update_available"], true);
        assert!(json.get("installed").is_none());
    }
}
