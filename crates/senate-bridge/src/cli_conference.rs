//! `senate thread conference`: convene, inspect, RSVP, start, post to, and adjourn
//! cross-committee multi-party conferences.

use super::{cli_help, completion};
use clap::{Args, Subcommand};
use clap_complete::engine::ArgValueCandidates;
use senate_core::conference::{ConferenceReview, DecisionOptions};
use senate_core::{
    Address, CommitteeId, ConferenceActionItem, ConferenceId, ConferenceList, ConferenceRsvpAction,
    ConferenceSeatInput, ConferenceState, ConferenceSummary, LinkedThread, Locale, Locator,
    SeatStatus, Seq,
};

use crate::ipc::{ConferenceCatchUp, ConferencePosted, Request};
use crate::{BridgeConfig, Paths};

use super::{daemon_call, print_json, runtime};

#[derive(Args)]
pub(super) struct Conference {
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Convene a conference inviting one or more committee chairs or seats.
    Convene {
        #[arg(long, help = cli_help::locale().pick("使用含随机部分的幂等键。省略时先打印新键，重试必须复用原键。", "Use a key with a random component. Omit to print a new key before sending. Reuse the original on retry."))]
        idempotency_key: Option<String>,
        /// Short conference topic.
        topic: String,
        /// Named launch profile for conference delegates.
        #[arg(long)]
        profile: Option<String>,
        /// Invited seats, e.g. `senate::chair`, `commons::chair`, `senator::bob`.
        #[arg(long = "seat", required = true, add = ArgValueCandidates::new(completion::recipients))]
        seats: Vec<String>,
        /// Optional linked threads (`<committee>:<seq>`).
        #[arg(long = "thread")]
        threads: Vec<String>,
        #[arg(long, conflicts_with = "deadline", help = cli_help::locale().pick("签署时限（秒）", "Sign-off SLA in seconds"))]
        sla: Option<u64>,
        #[arg(long, help = cli_help::locale().pick("签署截止时间（RFC 3339）", "Sign-off deadline (RFC 3339)"))]
        deadline: Option<chrono::DateTime<chrono::Utc>>,
        #[arg(long, add = ArgValueCandidates::new(completion::committees), help = cli_help::locale().pick("召集委员会（默认使用会话所属委员会）", "Convening committee (defaults to the session committee)"))]
        origin: Option<CommitteeId>,
        /// Print JSON instead of a summary line.
        #[arg(long)]
        json: bool,
    },
    /// List conferences visible to you.
    List {
        /// Print JSON instead of a summary list.
        #[arg(long)]
        json: bool,
    },
    #[command(about=cli_help::locale().pick("按当前会话权限查看发言、会议信息或公开决策。","Show posts, room metadata or a published decision according to session access."))]
    Show {
        /// Conference identifier (`conf-<ulid>`).
        #[arg(add = ArgValueCandidates::new(completion::conferences))]
        id: ConferenceId,
        #[arg(long, help = cli_help::locale().pick("提醒逾期席位", "Notify overdue seat holders"))]
        escalate_overdue: bool,
        #[arg(long, value_name = "SEQ", help = cli_help::locale().pick("只显示该 seq 之后的会议记录", "Show only the transcript after this seq"))]
        after: Option<u64>,
        /// Print JSON instead of formatted text.
        #[arg(long)]
        json: bool,
    },
    #[command(about = cli_help::locale().pick("记录或更新席位的签署意见。", "Record or update a seat’s sign-off."))]
    Signoff {
        #[arg(help = cli_help::locale().pick("会议标识", "Conference identifier"), add = ArgValueCandidates::new(completion::open_conferences))]
        id: ConferenceId,
        #[arg(long, value_parser = ["approve", "concern", "abstain"], help = cli_help::locale().pick("席位立场", "Seat position"))]
        stance: String,
        #[arg(long, help = cli_help::locale().pick("说明（有异议时必填）", "Explanation (required for a concern)"))]
        note: Option<String>,
        #[arg(long, add = ArgValueCandidates::new(completion::recipients), help = cli_help::locale().pick("有多个席位时指定目标", "Select the target when holding multiple seats"))]
        target: Option<String>,
        #[arg(long, help = cli_help::locale().pick("输出 JSON", "Print JSON"))]
        json: bool,
    },
    /// Attend a seat personally or delegate a senator.
    Rsvp {
        /// Conference identifier (`conf-<ulid>`).
        #[arg(add = ArgValueCandidates::new(completion::conferences))]
        id: ConferenceId,
        /// Optional invited target (`senate::chair`, `commons::chair`, etc.).
        #[arg(long, add = ArgValueCandidates::new(completion::recipients))]
        target: Option<String>,
        /// Delegate to another senator instead of attending directly.
        #[arg(long, add = ArgValueCandidates::new(completion::senators))]
        delegate: Option<String>,
        /// Scoped delegation brief (when `--delegate` is used).
        #[arg(long)]
        brief: Option<String>,
        /// Mark the delegated senator as ephemeral for this conference only.
        #[arg(long)]
        ephemeral: bool,
        /// Print JSON instead of a summary line.
        #[arg(long)]
        json: bool,
    },
    /// Start a convening conference early, bypassing any Absent seats.
    Start {
        /// Conference identifier (`conf-<ulid>`).
        #[arg(add = ArgValueCandidates::new(completion::conferences))]
        id: ConferenceId,
        /// Print JSON instead of a summary line.
        #[arg(long)]
        json: bool,
    },
    /// Post a message inside an active conference room.
    Post {
        /// Conference identifier (`conf-<ulid>`).
        #[arg(add = ArgValueCandidates::new(completion::conferences))]
        id: ConferenceId,
        /// Message body to post inside the conference room.
        #[arg(required = true)]
        text: Vec<String>,
        /// Explicit recipient mentions (`[senator::<name>]` or `<name>`).
        #[arg(long, add = ArgValueCandidates::new(completion::senators))]
        to: Vec<String>,
        /// Print JSON instead of a summary line.
        #[arg(long)]
        json: bool,
    },
    /// Adjourn a conference, lock it read-only, and publish a report.
    Adjourn {
        /// Conference identifier (`conf-<ulid>`).
        #[arg(add = ArgValueCandidates::new(completion::conferences))]
        id: ConferenceId,
        /// Summary of the conference outcome and conclusion.
        summary: String,
        /// Decision recorded in the conference report.
        #[arg(long = "decision")]
        decisions: Vec<String>,
        /// Follow-up action item recorded in the conference report.
        #[arg(long = "action-item")]
        action_items: Vec<String>,
        #[arg(long, help = cli_help::locale().pick("将决策记录写入召集委员会的记忆", "Publish a decision record to the convening committee’s Memory"))]
        record_decision: bool,
        #[arg(long, requires = "record_decision", help = cli_help::locale().pick("决策摘要（默认使用休会摘要）", "Decision text (defaults to the adjournment summary)"))]
        decision_summary: Option<String>,
        /// Print JSON instead of a summary line.
        #[arg(long)]
        json: bool,
    },
}

fn parse_linked_thread(raw: &str) -> anyhow::Result<LinkedThread> {
    let (committee, seq) = raw
        .split_once(':')
        .ok_or_else(|| anyhow::anyhow!("linked thread must be <committee>:<seq>, got {raw:?}"))?;
    let committee = CommitteeId::new(committee)?;
    let root: u64 = seq.parse()?;
    Ok(LinkedThread {
        committee,
        root: Seq(root),
    })
}

fn parse_address(raw: &str) -> anyhow::Result<Address> {
    if raw.contains("::") {
        Ok(raw.parse()?)
    } else {
        Ok(Address::Senator(raw.parse()?))
    }
}

fn conference_state_label(state: ConferenceState, locale: Locale) -> &'static str {
    match state {
        ConferenceState::Convening => locale.pick("召集中", "Convening"),
        ConferenceState::InSession => locale.pick("开会中", "In Session"),
        ConferenceState::Adjourned => locale.pick("已休会", "Adjourned"),
    }
}

pub(super) fn run(args: Conference) -> anyhow::Result<()> {
    let paths = Paths::from_env()?;
    let locale = BridgeConfig::locale_at(&paths.config());
    runtime(false)?.block_on(async move {
        let session = crate::ipc::caller_selector(&paths.socket()).await?;
        match args.action {
            Action::Convene {
                idempotency_key,
                topic,
                profile,
                seats,
                threads,
                sla,
                deadline,
                origin,
                json,
            } => {
                let origin =
                    if origin.is_none() && session == crate::ipc::SessionSelector::default() {
                        let (_, settings) = super::settings_here();
                        crate::binding::directory_committee(
                            &paths,
                            &std::env::current_dir()?,
                            &settings,
                        )
                        .await
                    } else {
                        origin
                    };
                let parsed_seats = seats
                    .into_iter()
                    .map(|s| {
                        Ok(ConferenceSeatInput {
                            target: Locator::parse_short(&s)?,
                        })
                    })
                    .collect::<anyhow::Result<Vec<_>>>()?;
                let linked_threads = threads
                    .into_iter()
                    .map(|t| parse_linked_thread(&t))
                    .collect::<anyhow::Result<Vec<_>>>()?;
                use crate::ipc::{self, ClientError};
                let key = ipc::conference_key(
                    idempotency_key.unwrap_or_else(ipc::new_conference_key),
                    locale,
                ).map_err(anyhow::Error::msg)?;
                eprintln!(
                    "{} --idempotency-key {}",
                    locale.pick(
                        "如需重试，请使用原会话、原委员会、相同参数和",
                        "To retry, use the same session, origin and parameters with",
                    ),
                    key.as_str(),
                );
                let reply: senate_core::conference::KeyedConference = daemon_call(
                    &paths,
                    &Request::Conference(ipc::ConferenceRequest::ConveneByKey {
                        session,
                        idempotency_key: key.clone(),
                        body: senate_core::CreateConferenceRequest {
                            profile,
                            review: ConferenceReview {
                                origin,
                                sla_secs: sla,
                                deadline,
                            },
                            from: None,
                            topic,
                            seats: parsed_seats,
                            linked_threads,
                        },
                    }),
                )
                .await
                .map_err(|error| match error.downcast_ref::<ClientError>() {
                    Some(ClientError::Timeout | ClientError::Io(_) | ClientError::Protocol(_)) =>
                        anyhow::anyhow!(ipc::conference_unknown(&key, locale)),
                    _ => error,
                })?;
                let receipt = ipc::ConferenceReceipt::new(&reply, &key, locale);
                let summary = receipt.summary;
                if json {
                    return print_json(&receipt);
                }
                println!(
                    "{} ({}) — {}",
                    summary.id,
                    conference_state_label(summary.state, locale),
                    summary.topic
                );
                println!("{}", receipt.outcome_label);
                for invitation in receipt.delivery {
                    println!("  {} — {}", invitation.seat.target, invitation.invite_label);
                }
                Ok(())
            }
            Action::List { json } => {
                let list: ConferenceList = daemon_call(
                    &paths,
                    &Request::Conference(crate::ipc::ConferenceRequest::List { session }),
                )
                .await?;
                if json {
                    return print_json(&list);
                }
                if list.conferences.is_empty() {
                    println!("{}", locale.pick("暂无会议。", "No conferences."));
                } else {
                    for c in &list.conferences {
                        println!(
                            "{} [{}] {}",
                            c.id,
                            conference_state_label(c.state, locale),
                            c.topic
                        );
                        let overdue = c
                            .signoffs
                            .iter()
                            .filter(|s| s.overdue)
                            .map(|s| s.target.to_string())
                            .collect::<Vec<_>>();
                        if !overdue.is_empty() {
                            println!(
                                "  {}  {}",
                                locale.pick("逾期", "Overdue"),
                                overdue.join(", ")
                            );
                        }
                    }
                }
                Ok(())
            }
            Action::Signoff {
                id,
                stance,
                note,
                target,
                json,
            } => {
                let stance = stance.parse().map_err(anyhow::Error::msg)?;
                let target = target.as_deref().map(Locator::parse_short).transpose()?;
                let summary: ConferenceSummary = daemon_call(
                    &paths,
                    &Request::Conference(crate::ipc::ConferenceRequest::Signoff {
                        session,
                        id,
                        stance,
                        target,
                        note,
                    }),
                )
                .await?;
                if json {
                    return print_json(&summary);
                }
                print_ledger(&summary, locale);
                Ok(())
            }
            Action::Show {
                id,
                json,
                escalate_overdue,
                after,
            } => {
                if escalate_overdue {
                    let _: ConferenceSummary = daemon_call(
                        &paths,
                        &Request::Conference(crate::ipc::ConferenceRequest::Escalate {
                            session: session.clone(),
                            id: id.clone(),
                        }),
                    )
                    .await?;
                }
                let detail: crate::ipc::ConferenceView<ConferenceCatchUp> = daemon_call(
                    &paths,
                    &Request::Conference(crate::ipc::ConferenceRequest::Read {
                        session,
                        id,
                        after: Seq(after.unwrap_or(0)),
                    }),
                )
                .await?;
                if json {
                    return print_json(&detail);
                }
                let detail=match detail {
                    crate::ipc::ConferenceView::Room(detail)=>detail,
                    crate::ipc::ConferenceView::Published(decision)=>{
                        println!("{} [{}] {}\n{}",decision.id,conference_state_label(decision.state,locale),decision.topic,decision.summary);
                        for item in decision.decisions {println!("- {item}");}
                        return Ok(());
                    }
                };
                let s = &detail.summary;
                println!(
                    "{} [{}] {}",
                    s.id,
                    conference_state_label(s.state, locale),
                    s.topic
                );
                if let Some(profile) = &s.profile {
                    println!(
                        "{}  {profile}",
                        locale.pick("代表启动配置", "Delegate profile")
                    );
                }
                for seat in &s.seats {
                    let st = match &seat.status {
                        SeatStatus::Pending => locale.pick("待确认", "Pending").to_owned(),
                        SeatStatus::Absent => locale.pick("缺席", "Absent").to_owned(),
                        SeatStatus::Seated {
                            participant,
                            delegated_by,
                            ephemeral,
                        } => match (delegated_by, ephemeral) {
                            (Some(d), true) => locale.pick(
                                format!("临时代表 {participant}（由 {d} 委派）"),
                                format!("Delegate {participant} (by {d}, ephemeral)"),
                            ),
                            (Some(d), false) => locale.pick(
                                format!("代表 {participant}（由 {d} 委派）"),
                                format!("Delegate {participant} (by {d})"),
                            ),
                            (None, _) => locale.pick(
                                format!("已入席 {participant}"),
                                format!("Seated {participant}"),
                            ),
                        },
                    };
                    println!(
                        "  {}",
                        locale.pick(
                            format!("席位 {}：{st}", seat.target),
                            format!("seat {}: {st}", seat.target),
                        )
                    );
                }
                print_ledger(s, locale);
                print_decision_reference(s, locale);
                for ev in &detail.events {
                    println!("[#{} {}] {}", ev.seq, ev.from, ev.body);
                }
                if detail.has_more {
                    println!(
                        "{}",
                        locale.pick(
                            format!("…还有更多，用 --after {} 继续", detail.next_after),
                            format!("… more follow: continue with --after {}", detail.next_after),
                        )
                    );
                }
                Ok(())
            }
            Action::Rsvp {
                id,
                target,
                delegate,
                brief,
                ephemeral,
                json,
            } => {
                let target = target.as_deref().map(Locator::parse_short).transpose()?;
                let action = match delegate {
                    Some(del) => ConferenceRsvpAction::Delegate {
                        target,
                        senator: parse_address(&del)?,
                        delegated_by: None,
                        brief,
                        ephemeral,
                    },
                    None => ConferenceRsvpAction::Attend {
                        target,
                        participant: None,
                    },
                };
                let summary: ConferenceSummary = daemon_call(
                    &paths,
                    &Request::Conference(crate::ipc::ConferenceRequest::Rsvp {
                        session,
                        id,
                        action,
                    }),
                )
                .await?;
                if json {
                    return print_json(&summary);
                }
                println!(
                    "{} [{}]",
                    summary.id,
                    conference_state_label(summary.state, locale)
                );
                Ok(())
            }
            Action::Start { id, json } => {
                let summary: ConferenceSummary = daemon_call(
                    &paths,
                    &Request::Conference(crate::ipc::ConferenceRequest::Start { session, id }),
                )
                .await?;
                if json {
                    return print_json(&summary);
                }
                println!(
                    "{} [{}]",
                    summary.id,
                    conference_state_label(summary.state, locale)
                );
                Ok(())
            }
            Action::Post { id, text, to, json } => {
                let to = to
                    .into_iter()
                    .map(|raw| parse_address(&raw))
                    .collect::<anyhow::Result<Vec<_>>>()?;
                let posted: ConferencePosted = daemon_call(
                    &paths,
                    &Request::Conference(crate::ipc::ConferenceRequest::Post {
                        session,
                        id,
                        body: text.join(" "),
                        to,
                    }),
                )
                .await?;
                if json {
                    return print_json(&posted);
                }
                let resp = &posted.response;
                println!(
                    "{}",
                    locale.pick(
                        format!(
                            "已发送 #{}（第 {} 轮，剩余 agent 跳数 {}）",
                            resp.event.seq, resp.floor.round, resp.floor.agent_hops_remaining
                        ),
                        format!(
                            "Posted #{} (round {}, hops remaining {})",
                            resp.event.seq, resp.floor.round, resp.floor.agent_hops_remaining
                        ),
                    )
                );
                let names = |list: &[Address]| {
                    list.iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                if !posted.addressed.is_empty() {
                    println!(
                        "{}",
                        locale.pick(
                            format!("  已通知：{}", names(&posted.addressed)),
                            format!("  notified: {}", names(&posted.addressed)),
                        )
                    );
                }
                if !posted.held.is_empty() {
                    println!(
                        "{}",
                        locale.pick(
                            format!("  本轮通知已用完，留在会议室：{}", names(&posted.held)),
                            format!(
                                "  not notified (this round's notifications are spent; it stays in the room): {}",
                                names(&posted.held)
                            ),
                        )
                    );
                }
                Ok(())
            }
            Action::Adjourn {
                id,
                summary,
                decisions,
                action_items,
                record_decision,
                decision_summary,
                json,
            } => {
                let items = action_items
                    .into_iter()
                    .map(|description| ConferenceActionItem {
                        description,
                        owner: None,
                        committee: None,
                    })
                    .collect();
                let res: ConferenceSummary = daemon_call(
                    &paths,
                    &Request::Conference(crate::ipc::ConferenceRequest::Adjourn {
                        decision: DecisionOptions {
                            record_decision,
                            decision_summary,
                        },
                        session,
                        id,
                        summary,
                        decisions,
                        action_items: items,
                    }),
                )
                .await?;
                if json {
                    return print_json(&res);
                }
                let state = conference_state_label(res.state, locale);
                println!(
                    "{}",
                    locale.pick(
                        format!("已休会 {} [{state}]", res.id),
                        format!("Adjourned {} [{state}]", res.id),
                    )
                );
                print_decision_reference(&res, locale);
                Ok(())
            }
        }
    })
}

fn print_ledger(summary: &ConferenceSummary, locale: Locale) {
    if summary.needs_attention {
        println!("{}", locale.pick("需要人工审核", "Needs human review"));
    }
    if let Some(deadline) = summary.deadline {
        println!("{}  {deadline}", locale.pick("截止时间", "Deadline"));
    }
    if summary.signoffs.is_empty() {
        return;
    }
    println!(
        "{:<24} {:<12} {:<24} {}",
        locale.pick("席位", "Seat"),
        locale.pick("签署意见", "Sign-off"),
        locale.pick("签署人", "By"),
        locale.pick("说明", "Note")
    );
    for row in &summary.signoffs {
        let label = match &row.current {
            Some(entry) => entry.stance.label(locale),
            None if row.overdue => locale.pick("逾期", "Overdue"),
            None if summary.state == ConferenceState::Adjourned => {
                locale.pick("未回复", "No response")
            }
            None => locale.pick("待签署", "Pending"),
        };
        let by = row
            .current
            .as_ref()
            .map(|s| s.by.to_string())
            .unwrap_or_default();
        let note = row
            .current
            .as_ref()
            .and_then(|s| s.note.as_deref())
            .unwrap_or("");
        println!("{:<24} {label:<12} {by:<24} {note}", row.target.to_string());
    }
}

fn print_decision_reference(summary: &ConferenceSummary, locale: Locale) {
    if let Some(entry) = &summary.decision_record {
        println!(
            "{}  {} #{}  ({} #{})",
            locale.pick("决策记录", "Decision record"),
            entry.committee,
            entry.record_seq,
            locale.pick("记忆", "Memory"),
            entry.memory_seq
        );
    }
}
