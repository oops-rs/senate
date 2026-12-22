use super::{BridgeConfig, daemon_call, runtime};
use crate::Paths;
use crate::ipc::{PersonalRequest, Request};
use clap::Subcommand;
use senate_core::{
    EventId, Locale,
    personal::{GrantReceipt, LineState, Standing},
};

#[derive(Subcommand)]
pub(super) enum PersonalCmd {
    /// List every line of each confirmation, including unused grants.
    View,
    /// End one grant by its grant id.
    Revoke { grant: EventId },
}

pub(super) fn run(cmd: PersonalCmd) -> anyhow::Result<()> {
    let paths = Paths::from_env()?;
    let locale = BridgeConfig::locale_at(&paths.config());
    let action = match cmd {
        PersonalCmd::View => PersonalRequest::View,
        PersonalCmd::Revoke { grant } => PersonalRequest::Revoke { grant },
    };
    let lines: Vec<GrantReceipt> =
        runtime(false)?.block_on(daemon_call(&paths, &Request::Personal(action)))?;
    print!("{}", history(&lines, locale));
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
