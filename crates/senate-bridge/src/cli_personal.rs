use super::{BridgeConfig, cli_help, daemon_call, runtime};
use crate::Paths;
use crate::ipc::{PersonalRequest, Request};
use clap::Subcommand;
use senate_core::{
    EventId, Locale,
    personal::{GrantReceipt, LineState, Standing},
};

#[derive(Subcommand)]
pub(super) enum PersonalCmd {
    #[command(about=cli_help::locale().pick("一次确认多份授权。","Confirm several personal grants once."))]
    Issue {
        #[arg(long="line",required=true,value_parser=parse_line,help=cli_help::locale().pick(
            "可重复：委员会,秘书主名,RFC3339 到期时间,根额度[,每根子额度]。子额度默认 0。",
            "Repeat COMMITTEE,SECRETARY,RFC3339,ROOTS[,CHILDREN]. Use the secretary's primary name. Children per root default to zero."))]
        lines: Vec<crate::ipc::PersonalLine>,
        #[arg(long="outside",help=cli_help::locale().pick("允许此机器上本账户的程序交办目标并读取结果。可重复，默认关闭。","Allow programs under your account on MACHINE to hand over goals and read results. Repeatable, default off."))]
        sources: Vec<String>,
    },
    #[command(about=cli_help::locale().pick("用原授权 ID 恢复中断的批次。","Resume an interrupted batch with its original grant ids."))]
    Resume {
        #[arg(help=cli_help::locale().pick("原批次 ID。","The original batch id."))]
        batch: EventId,
    },
    #[command(about=cli_help::locale().pick("查看所有回执，包括未使用的授权。","List every receipt, including unused grants."))]
    View,
    #[command(about=cli_help::locale().pick("撤销一份授权。","End one grant."))]
    Revoke {
        #[arg(help=cli_help::locale().pick("授权 ID。","The grant id."))]
        grant: EventId,
    },
}

fn parse_line(value: &str) -> Result<crate::ipc::PersonalLine, String> {
    let fields: Vec<_> = value.split(',').collect();
    let [committee, secretary, expiry, roots, rest @ ..] = fields.as_slice() else {
        return Err("expected COMMITTEE,SECRETARY,RFC3339,ROOTS[,CHILDREN]".into());
    };
    let children = match rest {
        [] => 0,
        [n] => n.parse().map_err(|_| "invalid child quota")?,
        _ => return Err("unexpected grant fields".into()),
    };
    Ok(crate::ipc::PersonalLine {
        committee: committee.parse().map_err(|_| "invalid committee")?,
        secretary: secretary.parse().map_err(|_| "invalid secretary")?,
        expires_at: chrono::DateTime::parse_from_rfc3339(expiry)
            .map_err(|_| "expiry requires RFC3339 with a time zone")?
            .to_utc(),
        max_requests: roots.parse().map_err(|_| "invalid root quota")?,
        max_children: children,
    })
}

pub(super) fn run(cmd: PersonalCmd) -> anyhow::Result<()> {
    let paths = Paths::from_env()?;
    let locale = BridgeConfig::locale_at(&paths.config());
    let action = match cmd {
        PersonalCmd::Issue { lines, sources } => PersonalRequest::Issue { lines, sources },
        PersonalCmd::Resume { batch } => PersonalRequest::Resume { batch },
        PersonalCmd::View => PersonalRequest::View,
        PersonalCmd::Revoke { grant } => PersonalRequest::Revoke { grant },
    };
    if matches!(action, PersonalRequest::View) {
        let (lines, goals): (Vec<GrantReceipt>, Vec<senate_core::handover::Intake>) =
            runtime(false)?.block_on(daemon_call(&paths, &Request::Personal(action)))?;
        print!("{}", history(&lines, locale));
        for row in goals {
            let h = row.handover;
            println!(
                "{} · {} · {} {:?} · {} → {} · {:?} · {:?}",
                row.operation,
                locale.pick("交办", "Handover"),
                locale.pick("自称", "Claimed name"),
                h.source.name,
                h.source.machine,
                h.secretary,
                h.goal,
                row.refusal
                    .as_deref()
                    .unwrap_or(locale.pick("待处理", "Open"))
            );
        }
        return Ok(());
    }
    let issuing = matches!(
        action,
        PersonalRequest::Issue { .. } | PersonalRequest::Resume { .. }
    );
    let named = matches!(&action, PersonalRequest::Issue { sources, .. } if !sources.is_empty());
    let lines: Vec<GrantReceipt> = runtime(false)?
        .block_on(daemon_call(&paths, &Request::Personal(action)))
        .map_err(|e| {
            if named && e.to_string().contains("unknown field `sources`") {
                anyhow::anyhow!(senate_core::handover::describe_error(e))
            } else {
                e
            }
        })?;
    print!("{}", history(&lines, locale));
    if issuing && lines.iter().any(|r| r.line != LineState::Issued) {
        anyhow::bail!(
            "{}",
            locale.pick(
                "部分或全部未签发。结果未知时只能用原批次 ID 恢复。",
                "Issue incomplete. For unknown outcomes resume only by the original batch id."
            )
        );
    }
    Ok(())
}

fn history(lines: &[GrantReceipt], l: Locale) -> String {
    use std::fmt::Write;
    let mut out = format!(
        "{} {}. {}\n",
        l.pick("回执行数", "Receipt lines"),
        lines.len(),
        l.pick(
            "本机分配数并非内核用量。",
            "Host allocations are not kernel usage."
        )
    );
    for r in lines {
        for source in &r.sources {
            let _ = writeln!(
                out,
                "{} {}",
                l.pick("交办来源机器", "Outside machine"),
                source
            );
        }
        let g = &r.grant;
        let state = match &r.line {
            LineState::NotTried => l.pick("未尝试", "not tried"),
            LineState::Unknown => l.pick("结果未知", "unknown"),
            LineState::Issued => match r.standing {
                Standing::Unverified => {
                    l.pick("已签发，未证实仍有效", "issued, not proven to be in force")
                }
                Standing::Revoked => l.pick("已撤销", "revoked"),
                Standing::Expired => l.pick("已过期", "expired"),
                Standing::ChairChanged => l.pick("主席已变更", "chair changed"),
                Standing::NotIssued => l.pick("未证实签发", "issue unconfirmed"),
            },
            LineState::Refused { .. } => l.pick("被拒绝", "refused"),
            LineState::Revoking => l.pick("撤销中", "revoking"),
            LineState::Revoked { .. } => l.pick("已撤销", "revoked"),
        };
        let _ = write!(
            out,
            "{} {} / {} {} — {state}",
            l.pick("批次", "Batch"),
            r.batch,
            l.pick("授权", "grant"),
            g.id
        );
        if let LineState::Refused { reason } = &r.line {
            let _ = write!(out, " {reason:?}");
        }
        let _ = writeln!(
            out,
            "\n  {} {} → {} {} · {} {} · {} {} · {} {}\n  {} {} · {} {} · {} {} · {} {}",
            l.pick("本人", "person"),
            g.principal,
            l.pick("秘书", "secretary"),
            g.secretary,
            l.pick("委员会", "committee"),
            g.committee,
            l.pick("主席", "chair"),
            g.chair,
            l.pick("到期", "expires"),
            g.expires_at.to_rfc3339(),
            l.pick("根额度", "roots"),
            g.max_requests,
            l.pick("每根子额度", "children/root"),
            g.max_children,
            l.pick("本机分配", "host allocated"),
            r.bound,
            l.pick("已提交", "submitted"),
            r.submitted
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use senate_core::secretary_work::SecretaryGrant;
    #[test]
    fn personal_history_distinguishes_every_outcome_in_both_locales() {
        let batch = EventId::new();
        let lines = [
            LineState::Issued,
            LineState::Unknown,
            LineState::Refused {
                reason: "denied".into(),
            },
            LineState::NotTried,
        ]
        .map(|line| GrantReceipt {
            sources: vec![],
            batch: batch.clone(),
            line,
            standing: Standing::Unverified,
            bound: 3,
            submitted: 1,
            root_events: vec![],
            grant: SecretaryGrant {
                id: EventId::new(),
                principal: "alice".parse().unwrap(),
                secretary: "helper".parse().unwrap(),
                committee: "ops".parse().unwrap(),
                chair: "lead".parse().unwrap(),
                expires_at: chrono::Utc::now(),
                max_requests: 5,
                max_children: 2,
            },
        });
        for (locale, terms) in [
            (
                Locale::En,
                [
                    "issued, not proven to be in force",
                    "unknown",
                    "refused",
                    "not tried",
                    "host allocated 3",
                    "submitted 1",
                ],
            ),
            (
                Locale::Zh,
                [
                    "已签发，未证实仍有效",
                    "结果未知",
                    "被拒绝",
                    "未尝试",
                    "本机分配 3",
                    "已提交 1",
                ],
            ),
        ] {
            let output = history(&lines, locale);
            for term in terms {
                assert!(output.contains(term), "{output}");
            }
            for line in &lines {
                assert!(output.contains(&line.grant.id.to_string()));
            }
        }
    }
}

#[test]
fn personal_child_quota_is_explicit_per_line() {
    let text = "ops,codex-local,2030-01-01T08:00:00+08:00,3";
    assert_eq!(parse_line(text).unwrap().max_children, 0);
    assert_eq!(parse_line(&format!("{text},2")).unwrap().max_children, 2);
    assert!(parse_line("ops,codex-local,2030-01-01T08:00:00,3").is_err());
}
