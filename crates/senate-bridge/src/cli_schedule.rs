//! Inspect the running daemon or preview a local template without credentials.
use super::{cli_help, cli_locale, completion, daemon_call, runtime};
use crate::{Paths, ipc::Request};
use clap::{Args, Subcommand};
use clap_complete::engine::ArgValueCandidates;
use senate_core::{
    Locale,
    trigger::{self, Admin, Row},
};
use std::{io::Read, path::PathBuf};

#[derive(Args)]
pub(super) struct ScheduleArgs {
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    #[command(about=cli_help::locale().pick("列出触发器、目标及最近一次运行结果。","List triggers, destinations and run status."))]
    List,
    #[command(about=cli_help::locale().pick("以本机操作员身份触发一次计划。","Fire a schedule once as the machine operator."))]
    Run {
        #[arg(help=cli_help::locale().pick("计划名称。","Configured schedule name."), add=ArgValueCandidates::new(completion::schedules))]
        name: String,
    },
    #[command(about=cli_help::locale().pick("用 JSON 在本机预览 webhook 消息。","Preview a webhook message locally using JSON."))]
    TestWebhook {
        #[arg(help=cli_help::locale().pick("Webhook 名称。","Configured webhook name."), add=ArgValueCandidates::new(completion::webhooks))]
        name: String,
        #[arg(long,help=cli_help::locale().pick("JSON 文件（- 表示标准输入）。","JSON file (- reads stdin)."))]
        payload: PathBuf,
        #[arg(long,help=cli_help::locale().pick("通过本机守护进程发送。","Send through the local daemon."))]
        send: bool,
    },
}
fn outcome(value: &str, l: Locale) -> &str {
    match value {
        "posted" => l.pick("已发送", "posted"),
        "failed" => l.pick("失败", "failed"),
        "cooldown" => l.pick("冷却中", "cooldown"),
        "filtered" => l.pick("已过滤", "filtered"),
        "duplicate" => l.pick("重复", "duplicate"),
        _ => value,
    }
}

pub(super) fn run(args: ScheduleArgs) -> anyhow::Result<()> {
    let l = cli_locale();
    let paths = Paths::from_env()?;
    let call = |command| {
        runtime(false)?.block_on(daemon_call::<serde_json::Value>(
            &paths,
            &Request::Schedule { command },
        ))
    };
    let cmd = match args.command {
        Action::List => {
            let rows: Vec<Row> = serde_json::from_value(call(Admin::List)?)?;
            if rows.is_empty() {
                println!("{}", l.pick("未配置触发器。", "No configured triggers."));
                return Ok(());
            }
            println!(
                "{}",
                l.pick(
                    "名称\t状态\t计划或端点\t目标\t上次运行\t结果\t下次运行",
                    "NAME\tSTATE\tCRON OR ENDPOINT\tTARGET\tLAST RUN\tRESULT\tNEXT RUN"
                )
            );
            for r in rows {
                let state = if r.enabled {
                    l.pick("启用", "enabled")
                } else {
                    l.pick("禁用", "disabled")
                };
                println!(
                    "{}\t{}\t{}\t{} / {}\t{}\t{}\t{}",
                    r.name,
                    state,
                    r.definition,
                    r.target,
                    r.to,
                    r.last.map(|d| d.to_rfc3339()).as_deref().unwrap_or("—"),
                    outcome(r.outcome.as_deref().unwrap_or("—"), l),
                    r.next.map(|d| d.to_rfc3339()).as_deref().unwrap_or("—")
                );
            }
            return Ok(());
        }
        Action::Run { name } => Admin::Run { name },
        Action::TestWebhook {
            name,
            payload,
            send,
        } => {
            let input: Box<dyn Read> = if payload == std::path::Path::new("-") {
                Box::new(std::io::stdin().lock())
            } else {
                Box::new(std::fs::File::open(payload)?)
            };
            let mut bytes = Vec::new();
            input
                .take(trigger::BODY_LIMIT as u64 + 1)
                .read_to_end(&mut bytes)?;
            anyhow::ensure!(
                bytes.len() <= trigger::BODY_LIMIT,
                "{}",
                l.pick("载荷超过 256 KiB", "payload exceeds 256 KiB")
            );
            let payload: serde_json::Value = serde_json::from_slice(&bytes)?;
            if !send {
                let config: trigger::Config =
                    toml::from_str(&std::fs::read_to_string(paths.config())?)?;
                config.validate(l).map_err(anyhow::Error::msg)?;
                let hook = config
                    .webhooks
                    .iter()
                    .find(|h| h.target.name == name)
                    .ok_or_else(|| {
                        anyhow::anyhow!("{}", l.pick("未知的 webhook", "unknown webhook"))
                    })?;
                let event = trigger::event_name(None, &payload);
                println!(
                    "{}",
                    trigger::render(&hook.template, event, &payload).ok_or_else(
                        || anyhow::anyhow!("{}", l.pick("无效的模板", "invalid template"))
                    )?
                );
                return Ok(());
            }
            Admin::Send { name, payload }
        }
    };
    let result = call(cmd)?;
    println!("{}", outcome(result.as_str().unwrap_or("—"), l));
    Ok(())
}
