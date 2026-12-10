//! `senate batch grant` / `senate batch revoke`: a person's batch plan
//! ([`senate_core::BatchPlan`]) from their own terminal. Granting is
//! Speaker-level (the daemon asks for the person's own confirmation, Touch
//! ID or the Senate app); revoking only takes authority away. The daemon
//! refuses both from an agent's process tree, and the server checks the
//! plan again before storing it.

use chrono::{DateTime, Utc};
use clap::Subcommand;
use senate_core::{BatchAction, CommitteeId, EventId, Locale, SenatorName, Seq};

use super::{BridgeConfig, cli_help, daemon_call, runtime};
use crate::Paths;
use crate::ipc::{Posted, Request};

#[derive(Subcommand)]
pub(super) enum BatchCmd {
    #[command(about = cli_help::locale().pick(
        "授予批次计划：一个委员会、一个仓库的一个完整提交、一个发起席位、一个执行席位、一组批次和动作，到期失效。",
        "Grant a batch plan: one committee, one repo at one full commit, one calling seat, one execution seat, a list of batches and actions, with a hard expiry."
    ))]
    Grant {
        #[arg(long, help = cli_help::locale().pick("委员会。", "The committee."))]
        committee: CommitteeId,
        #[arg(long, help = cli_help::locale().pick("计划所属 thread 的根（评估的 thread）。", "The root of the plan's thread (the evaluation's)."))]
        thread: u64,
        #[arg(long, help = cli_help::locale().pick("仓库，与批次请求里写的一致。", "The repository, exactly as dispatches name it."))]
        repo: String,
        #[arg(long = "base-sha", help = cli_help::locale().pick("完整的基准提交 id（40 或 64 位十六进制）。", "The full base commit id (40 or 64 hex digits)."))]
        base_sha: String,
        #[arg(long, help = cli_help::locale().pick("唯一可发起批次请求的席位（主名）。", "The one seat that may dispatch (primary name)."))]
        caller: SenatorName,
        #[arg(long, help = cli_help::locale().pick("唯一的执行席位（主名）。", "The one execution seat (primary name)."))]
        seat: SenatorName,
        #[arg(long, required = true, value_delimiter = ',', help = cli_help::locale().pick("逗号分隔的批次 id。", "Comma-separated batch ids."))]
        batches: Vec<String>,
        #[arg(long, required = true, value_delimiter = ',', value_parser = ["test", "diagnose", "verify"], help = cli_help::locale().pick("逗号分隔的动作：test、diagnose、verify。", "Comma-separated actions: test, diagnose, verify."))]
        actions: Vec<String>,
        #[arg(long = "expires-in", help = cli_help::locale().pick("有效期（如 2h、1d），或 RFC 3339 时间。", "How long it holds (2h, 1d), or an RFC 3339 time."))]
        expires_in: String,
        #[arg(long, help = cli_help::locale().pick("评估的 id。", "The evaluation's id."))]
        evaluation: Option<String>,
        #[arg(long, help = cli_help::locale().pick("计划说明，记入日志。", "A note for the plan, written to the log."))]
        note: Option<String>,
    },
    #[command(about = cli_help::locale().pick("撤销批次计划：尚未送达的批次请求不再送达。", "Revoke a batch plan: its dispatches not yet handed over never are."))]
    Revoke {
        #[arg(long, help = cli_help::locale().pick("委员会。", "The committee."))]
        committee: CommitteeId,
        #[arg(long, help = cli_help::locale().pick("计划所属 thread 的根。", "The root of the plan's thread."))]
        thread: u64,
        #[arg(long, help = cli_help::locale().pick("计划的 id。", "The plan's id."))]
        plan: EventId,
        #[arg(long, help = cli_help::locale().pick("撤销原因。", "Why it is revoked."))]
        reason: Option<String>,
    },
}

fn action(wire: &str) -> anyhow::Result<BatchAction> {
    Ok(match wire {
        "test" => BatchAction::Test,
        "diagnose" => BatchAction::Diagnose,
        "verify" => BatchAction::Verify,
        other => anyhow::bail!("unknown action {other}: test, diagnose or verify"),
    })
}

/// A duration from now (`2h`, `1d`), or an RFC 3339 time.
pub(super) fn expires_at(text: &str, now: DateTime<Utc>) -> anyhow::Result<DateTime<Utc>> {
    let at = match DateTime::parse_from_rfc3339(text.trim()) {
        Ok(at) => at.with_timezone(&Utc),
        Err(_) => {
            let d = crate::cleanup::parse_duration(text).map_err(anyhow::Error::msg)?;
            now + chrono::Duration::from_std(d)?
        }
    };
    anyhow::ensure!(at > now, "the expiry must be in the future");
    Ok(at)
}

/// The request `cmd` makes at `now`; a grant's id is its plan's id.
pub(super) fn request(cmd: BatchCmd, now: DateTime<Utc>) -> anyhow::Result<Request> {
    Ok(match cmd {
        BatchCmd::Grant {
            committee,
            thread,
            repo,
            base_sha,
            caller,
            seat,
            batches,
            actions,
            expires_in,
            evaluation,
            note,
        } => {
            senate_core::batch_plan::check_sha(&base_sha).map_err(anyhow::Error::msg)?;
            let mut typed = actions
                .iter()
                .map(|a| action(a))
                .collect::<anyhow::Result<Vec<_>>>()?;
            typed.sort();
            typed.dedup();
            Request::BatchGrant {
                committee,
                thread: Seq(thread),
                repo,
                base_sha,
                caller,
                seat,
                batches,
                actions: typed,
                expires_at: expires_at(&expires_in, now)?,
                evaluation,
                note,
                id: EventId::new(),
            }
        }
        BatchCmd::Revoke {
            committee,
            thread,
            plan,
            reason,
        } => Request::BatchRevoke {
            committee,
            thread: Seq(thread),
            plan,
            reason,
            id: EventId::new(),
        },
    })
}

/// What the person is told once it is in the log.
pub(super) fn said(request: &Request, posted: &Posted, l: Locale) -> String {
    let again = if posted.duplicate {
        l.pick(
            "（已存在，未重复写入）",
            " (already there; not written again)",
        )
    } else {
        ""
    };
    match request {
        Request::BatchGrant {
            committee,
            thread,
            repo,
            base_sha,
            caller,
            seat,
            batches,
            actions,
            expires_at,
            id,
            ..
        } => {
            let sha = &base_sha[..base_sha.len().min(12)];
            let actions = actions
                .iter()
                .map(|a| a.wire())
                .collect::<Vec<_>>()
                .join(",");
            let n = batches.len();
            let at = expires_at.format("%Y-%m-%d %H:%M:%S UTC");
            let seq = posted.seq;
            match l {
                Locale::Zh => format!(
                    "已在 {committee} 的 thread {thread} 授予批次计划{again}\n  plan_id: {id}\n  seq: {seq}\n  范围: {repo}@{sha}，{n} 个批次，动作 {actions}\n  发起: [senator::{caller}] → 执行: [senator::{seat}]\n  过期: {at}\n撤销：senate batch revoke --committee {committee} --thread {thread} --plan {id}"
                ),
                Locale::En => format!(
                    "Granted a batch plan in thread {thread} on {committee}{again}\n  plan_id: {id}\n  seq: {seq}\n  scope: {repo}@{sha}, {n} batch(es), actions {actions}\n  dispatched by [senator::{caller}] to [senator::{seat}]\n  expires: {at}\nTo revoke: senate batch revoke --committee {committee} --thread {thread} --plan {id}"
                ),
            }
        }
        Request::BatchRevoke {
            committee,
            thread,
            plan,
            ..
        } => {
            let seq = posted.seq;
            match l {
                Locale::Zh => format!(
                    "已撤销 {committee} 的 thread {thread} 里的批次计划 {plan}{again}\n  seq: {seq}\n尚未送达的批次请求不再送达。"
                ),
                Locale::En => format!(
                    "Revoked batch plan {plan} in thread {thread} on {committee}{again}\n  seq: {seq}\nIts dispatches not yet handed over never are."
                ),
            }
        }
        _ => String::new(),
    }
}

pub(super) fn run(cmd: BatchCmd) -> anyhow::Result<()> {
    let paths = Paths::from_env()?;
    let locale = BridgeConfig::locale_at(&paths.config());
    let request = request(cmd, Utc::now())?;
    let posted: Posted = runtime(false)?.block_on(daemon_call(&paths, &request))?;
    println!("{}", said(&request, &posted, locale));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::{Cli, Cmd};
    use super::*;
    use clap::Parser;

    const SHA: &str = "0a6e8a10c0ffee0a6e8a10c0ffee0a6e8a10c0ff";

    fn parse(args: &[&str]) -> anyhow::Result<Request> {
        let cli = Cli::try_parse_from(args)?;
        let Some(Cmd::Batch { action }) = cli.command else {
            anyhow::bail!("not a batch command");
        };
        request(action, Utc::now())
    }

    #[test]
    fn grant_parses_its_scope_and_resolves_the_expiry() {
        let before = Utc::now();
        let r = parse(&[
            "senate",
            "batch",
            "grant",
            "--committee",
            "senate",
            "--thread",
            "12",
            "--repo",
            "oops-rs/office",
            "--base-sha",
            SHA,
            "--caller",
            "claude-1",
            "--seat",
            "codex-2",
            "--batches",
            "case-1,case-2",
            "--actions",
            "verify,test,test",
            "--expires-in",
            "2h",
        ])
        .unwrap();
        let Request::BatchGrant {
            thread,
            batches,
            actions,
            expires_at,
            ..
        } = r
        else {
            panic!("{r:?}")
        };
        assert_eq!(thread, Seq(12));
        assert_eq!(batches, ["case-1", "case-2"]);
        assert_eq!(actions, [BatchAction::Test, BatchAction::Verify]);
        assert!(expires_at > before + chrono::Duration::minutes(119));
    }

    #[test]
    fn grant_refuses_a_short_sha_a_free_text_action_and_a_past_expiry() {
        let base = |sha: &str, actions: &str, expires: &str| {
            parse(&[
                "senate",
                "batch",
                "grant",
                "--committee",
                "senate",
                "--thread",
                "12",
                "--repo",
                "r",
                "--base-sha",
                sha,
                "--caller",
                "a",
                "--seat",
                "b",
                "--batches",
                "x",
                "--actions",
                actions,
                "--expires-in",
                expires,
            ])
        };
        assert!(base(SHA, "test", "1h").is_ok());
        assert!(base("0a6e8a1", "test", "1h").is_err());
        assert!(base(&SHA[..39], "test", "1h").is_err());
        assert!(base(SHA, "deploy", "1h").is_err());
        assert!(base(SHA, "test", "2020-01-01T00:00:00Z").is_err());
        assert!(base(SHA, "test", "0s").is_err());
        assert!(base(SHA, "test", "2999-01-01T00:00:00+08:00").is_ok());
    }

    #[test]
    fn revoke_names_its_plan_and_both_say_what_they_did() {
        let plan = EventId::new();
        let r = parse(&[
            "senate",
            "batch",
            "revoke",
            "--committee",
            "senate",
            "--thread",
            "12",
            "--plan",
            &plan.to_string(),
            "--reason",
            "done",
        ])
        .unwrap();
        let posted: Posted = serde_json::from_value(serde_json::json!({
            "committee": "senate", "seq": 40, "to": [], "thread": 12, "duplicate": false
        }))
        .unwrap();
        for l in [Locale::En, Locale::Zh] {
            let text = said(&r, &posted, l);
            assert!(
                text.contains(&plan.to_string()) && text.contains("40"),
                "{text}"
            );
        }
    }
}
