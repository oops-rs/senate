//! `senate desk`: the Speaker's desk from the terminal, as the app shows
//! it. List what awaits the Speaker, read one item, and decide it: answer
//! it as the Speaker, close it, forward it to its intended seat, or refuse
//! it. Deciding is the Speaker's in person (or the owner of the agent
//! serving as Speaker), from a person's terminal; the daemon refuses an
//! agent session.

use std::fmt::Write as _;

use clap::{Args, Subcommand};
use clap_complete::engine::{ArgValueCandidates, CompletionCandidate};
use senate_core::{CommitteeId, EventId, Locale, Seq};

use super::{BridgeConfig, daemon_call, message_text, print_json, runtime};
use crate::Paths;
use crate::ipc::{
    Authorized, DeskAction, DeskDecision, DeskItemDetail, DeskOutcome, DocketReply, Request,
    SessionSelector, StatusReply, UnsafeModeReply,
};

#[derive(Args)]
pub(super) struct Desk {
    #[command(subcommand)]
    action: Option<Action>,
}

#[derive(Subcommand)]
enum Action {
    /// Issue or revoke scoped desk-worker credentials on this machine.
    Worker {
        #[command(subcommand)]
        command: super::DeskWorkerCmd,
    },
    /// Appoint session secretaries and manage their shared work.
    Secretary(super::cli_secretary::Secretary),

    /// What awaits the Speaker, on every committee: one line an item.
    #[command(after_help = "Examples:
  senate desk                     The same as `senate desk list`
  senate desk list --json")]
    List {
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// One item: its thread, and what you may do with it.
    Show {
        /// `committee#seq`, or the seq alone when only one item has it.
        #[arg(add = ArgValueCandidates::new(items))]
        item: String,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Answer an item as the Speaker, in its thread; the asker gets it.
    #[command(after_help = "Examples:
  senate desk answer refund-v2#12 'From Q3.'
  senate desk answer 12 - < answer.md     The answer, read from stdin")]
    Answer {
        /// `committee#seq`, or the seq alone when only one item has it.
        #[arg(add = ArgValueCandidates::new(items))]
        item: String,
        /// The answer; `-` reads it from stdin.
        #[arg(required = true)]
        text: Vec<String>,
    },
    /// Close an item without answering it.
    Close {
        /// `committee#seq`, or the seq alone when only one item has it.
        #[arg(add = ArgValueCandidates::new(items))]
        item: String,
        /// Why, kept with it.
        #[arg(long)]
        reason: Option<String>,
    },
    /// Forward a request for another committee to its intended seat.
    Forward {
        /// `committee#seq`, or the seq alone when only one item has it.
        #[arg(add = ArgValueCandidates::new(items))]
        item: String,
        /// Attach direct execution authorization (`meta::EXECUTION_AUTH`) via Touch ID.
        #[arg(long)]
        authorize: bool,
        /// Optional scope/reason note attached with `--authorize`.
        #[arg(long, requires = "authorize")]
        note: Option<String>,
    },
    /// Authorize execution of a request already forwarded to another
    /// committee without authorization, in its existing thread there
    /// (Touch ID). Sends the assignee a grant notice in the original thread.
    #[command(after_help = "Examples:
  senate desk authorize senate#267       The forwarded request
  senate desk authorize office#228       The asker's item it came from
  senate desk authorize senate#267 --note 'logs only'")]
    Authorize {
        /// `committee#seq`: the forwarded request, or the asker's item it was forwarded from.
        item: String,
        /// Optional scope note kept with the authorization.
        #[arg(long)]
        note: Option<String>,
    },
    /// Inspect or toggle local `[desk].unsafe_ignore_execution_auth`.
    Unsafe {
        /// Enable local receiver-side bypass for unverified cross-committee requests.
        #[arg(long, conflicts_with = "disable")]
        enable: bool,
        /// Disable local unsafe bypass (default).
        #[arg(long, conflicts_with = "enable")]
        disable: bool,
    },
    /// Refuse a request for another committee, telling the asker why.
    Refuse {
        /// `committee#seq`, or the seq alone when only one item has it.
        #[arg(add = ArgValueCandidates::new(items))]
        item: String,
        /// Why; `-` reads it from stdin.
        #[arg(required = true)]
        reason: Vec<String>,
    },
}

pub(super) fn run(args: Desk) -> anyhow::Result<()> {
    let paths = Paths::from_env()?;
    let locale = BridgeConfig::locale_at(&paths.config());
    let rt = runtime(false)?;
    let action = args.action.unwrap_or(Action::List { json: false });
    let (item, decision, wanted) = match action {
        Action::Worker { command } => return super::run_desk_worker(command),
        Action::Secretary(args) => return super::cli_secretary::run(args),
        Action::List { json } => {
            let session = rt.block_on(crate::ipc::caller_selector(&paths.socket()))?;
            let docket = rt.block_on(docket(&paths, &session))?;
            if json {
                return print_json(&docket);
            }
            print!("{}", render_list(&docket, locale));
            return Ok(());
        }
        Action::Show { item, json } => {
            let session = rt.block_on(crate::ipc::caller_selector(&paths.socket()))?;
            let (committee, seq) = rt.block_on(resolve(&paths, &session, &item))?;
            let detail = rt.block_on(detail(&paths, &session, &committee, seq))?;
            if json {
                return print_json(&detail);
            }
            print!("{}", render_item(&committee, &detail, locale));
            return Ok(());
        }
        Action::Answer { item, text } => (
            item,
            DeskDecision::Answer {
                body: message_text(text)?,
            },
            DeskAction::Answer,
        ),
        Action::Close { item, reason } => (item, DeskDecision::Close { reason }, DeskAction::Close),
        Action::Forward {
            item,
            authorize,
            note,
        } => {
            if authorize {
                (
                    item,
                    DeskDecision::ForwardAndAuthorize { note },
                    DeskAction::ForwardAndAuthorize,
                )
            } else {
                (item, DeskDecision::Forward, DeskAction::Forward)
            }
        }
        Action::Authorize { item, note } => {
            let (committee, seq) = item
                .trim()
                .split_once('#')
                .and_then(|(c, seq)| Some((CommitteeId::new(c).ok()?, Seq(seq.parse().ok()?))))
                .ok_or_else(|| anyhow::anyhow!("name the request as `committee#seq`: {item:?}"))?;
            let session = rt.block_on(crate::ipc::caller_selector(&paths.socket()))?;
            let reply: Authorized = rt.block_on(daemon_call(
                &paths,
                &Request::Authorize {
                    session,
                    committee,
                    seq,
                    note,
                },
            ))?;
            let (c, root, at) = (&reply.posted.committee, reply.root, reply.posted.seq);
            let again = if reply.posted.duplicate {
                locale.pick("（之前已经授权）", " (it was already authorized)")
            } else {
                ""
            };
            println!(
                "{}",
                locale.pick(
                    format!("已授权执行 {c} #{root}（授权记录 #{at}）{again}。授权通知已发往原 thread 的执行者。"),
                    format!("Authorized execution of {c} #{root} (grant #{at}){again}. The grant was posted to the assignees in the original thread."),
                )
            );
            return Ok(());
        }
        Action::Unsafe { enable, disable } => {
            if enable || disable {
                let reply: UnsafeModeReply = rt.block_on(daemon_call(
                    &paths,
                    &Request::SetUnsafeMode { enabled: enable },
                ))?;
                println!(
                    "{}",
                    locale.pick(
                        format!(
                            "unsafe_ignore_execution_auth = {}（本地接收端设置；不影响服务端来源记录）",
                            reply.enabled
                        ),
                        format!(
                            "unsafe_ignore_execution_auth = {} (local receiver setting; server provenance untouched)",
                            reply.enabled
                        ),
                    )
                );
            } else {
                let status: StatusReply = rt.block_on(daemon_call(&paths, &Request::Status))?;
                println!(
                    "unsafe_ignore_execution_auth = {}",
                    status.unsafe_ignore_execution_auth
                );
            }
            return Ok(());
        }
        Action::Refuse { item, reason } => (
            item,
            DeskDecision::Refuse {
                reason: message_text(reason)?,
            },
            DeskAction::Refuse,
        ),
    };
    rt.block_on(async {
        let session = crate::ipc::caller_selector(&paths.socket()).await?;
        let (committee, seq) = resolve(&paths, &session, &item).await?;
        let detail = detail(&paths, &session, &committee, seq).await?;
        if !detail.actions.contains(&wanted) {
            anyhow::bail!(
                "{}",
                detail.waits_on.clone().unwrap_or_else(|| locale
                    .pick(
                        "这件事不能这样处理。",
                        "This item cannot be decided that way."
                    )
                    .to_owned())
            );
        }
        let local_request =
            detail.item.kind == senate_core::Kind::Request && detail.destination.is_some();
        let id = EventId::new();
        let outcome = if session != SessionSelector::default() {
            match decision {
                DeskDecision::Forward | DeskDecision::ForwardAndAuthorize { .. } => {
                    let authorize = matches!(decision, DeskDecision::ForwardAndAuthorize { .. });
                    let note = if let DeskDecision::ForwardAndAuthorize { note } = decision {
                        note
                    } else {
                        None
                    };
                    let forwarded: crate::ipc::Forwarded = daemon_call(
                        &paths,
                        &Request::Forward {
                            session,
                            committee: committee.clone(),
                            seq,
                            authorize,
                            note,
                            id: Some(id),
                        },
                    )
                    .await?;
                    DeskOutcome::Delivered {
                        destination: forwarded.to.to_string(),
                        committee: forwarded.posted.committee,
                        seq: forwarded.posted.seq,
                    }
                }
                DeskDecision::Refuse { reason } => {
                    let posted: crate::ipc::Posted = daemon_call(
                        &paths,
                        &Request::Refuse {
                            session,
                            committee: committee.clone(),
                            seq,
                            reason,
                            id: Some(id),
                        },
                    )
                    .await?;
                    DeskOutcome::Refused {
                        destination: detail.destination.unwrap_or_default(),
                        committee: posted.committee,
                        seq: posted.seq,
                    }
                }
                decision => {
                    let response = match decision {
                        DeskDecision::Answer { body } => crate::ipc::DeskResponse::Answer { body },
                        DeskDecision::Close { reason } => {
                            crate::ipc::DeskResponse::Close { reason }
                        }
                        _ => unreachable!(),
                    };
                    daemon_call(
                        &paths,
                        &Request::DeskRespond {
                            session,
                            committee: committee.clone(),
                            seq,
                            item_id: detail.item.id,
                            id,
                            response,
                        },
                    )
                    .await?
                }
            }
        } else {
            daemon_call(
                &paths,
                &Request::DeskDecide {
                    committee: committee.clone(),
                    seq,
                    item_id: detail.item.id,
                    id,
                    decision,
                },
            )
            .await?
        };
        let mut receipt = render_outcome(&committee, seq, &outcome, locale);
        if local_request && let DeskOutcome::Delivered { committee, seq, .. } = &outcome {
            receipt.push(' ');
            receipt.push_str(&senate_machine::format::forwarded_request_status(
                committee,
                *seq,
                wanted == DeskAction::ForwardAndAuthorize,
                locale,
            ));
        }
        println!("{receipt}");
        Ok(())
    })
}

async fn docket(paths: &Paths, session: &SessionSelector) -> anyhow::Result<DocketReply> {
    daemon_call(
        paths,
        &Request::Docket {
            session: session.clone(),
            committee: None,
        },
    )
    .await
}

async fn detail(
    paths: &Paths,
    session: &SessionSelector,
    committee: &CommitteeId,
    seq: Seq,
) -> anyhow::Result<DeskItemDetail> {
    let committee = committee.clone();
    let request = if session == &SessionSelector::default() {
        Request::DeskItem { committee, seq }
    } else {
        Request::DeskSessionItem {
            session: session.clone(),
            committee,
            seq,
        }
    };
    daemon_call(paths, &request).await
}

/// Every item on the desk: committee, seq, and a short line about it.
fn open_items(docket: &DocketReply) -> Vec<(CommitteeId, &senate_core::DocketItem)> {
    docket
        .senates
        .iter()
        .flat_map(|senate| &senate.pages)
        .flat_map(|page| page.items.iter().map(|item| (page.committee.clone(), item)))
        .collect()
}

/// `committee#seq`, or a seq alone that names one item on the desk.
async fn resolve(
    paths: &Paths,
    session: &SessionSelector,
    item: &str,
) -> anyhow::Result<(CommitteeId, Seq)> {
    let item = item.trim().trim_start_matches('#');
    if let Some((committee, seq)) = item.split_once('#') {
        return Ok((
            CommitteeId::new(committee)?,
            Seq(seq
                .parse()
                .map_err(|_| anyhow::anyhow!("not a seq: {seq:?}"))?),
        ));
    }
    let seq: u64 = item.parse().map_err(|_| {
        anyhow::anyhow!("name an item as `committee#seq` (`senate desk` lists them): {item:?}")
    })?;
    let docket = docket(paths, session).await?;
    let matching: Vec<CommitteeId> = open_items(&docket)
        .into_iter()
        .filter(|(_, i)| i.event.seq == Seq(seq))
        .map(|(c, _)| c)
        .collect();
    match matching.as_slice() {
        [committee] => Ok((committee.clone(), Seq(seq))),
        [] => anyhow::bail!("no item #{seq} on the desk (`senate desk` lists them)"),
        several => anyhow::bail!(
            "#{seq} is on several committees: {}; name one as `committee#{seq}`",
            several
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// Completion: each open item as `committee#seq`, with who asked and what.
pub(super) fn items() -> Vec<CompletionCandidate> {
    let Some(docket) = super::completion::request::<DocketReply>(&Request::Docket {
        session: SessionSelector::default(),
        committee: None,
    }) else {
        return Vec::new();
    };
    open_items(&docket)
        .into_iter()
        .map(|(committee, item)| {
            CompletionCandidate::new(format!("{committee}#{}", item.event.seq.0))
                .help(Some(summary(item, 60).into()))
        })
        .collect()
}

fn first_line(text: &str, most: usize) -> String {
    let line = text
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    if line.chars().count() > most {
        let cut: String = line.chars().take(most.saturating_sub(1)).collect();
        format!("{cut}…")
    } else {
        line.to_owned()
    }
}

fn summary(item: &senate_core::DocketItem, most: usize) -> String {
    format!(
        "{}: {}",
        item.event.on_behalf_of.as_ref().unwrap_or(&item.event.from),
        first_line(&item.event.body, most)
    )
}

fn why(item: &senate_core::DocketItem, locale: Locale) -> String {
    use senate_core::Awaiting;
    match &item.awaiting {
        Awaiting::Addressed => match &item.intended {
            Some(to) => locale.pick(format!("给 {to}"), format!("for {to}")),
            None => locale.pick("问 Speaker", "to the Speaker").to_owned(),
        },
        Awaiting::Pick { candidates, .. } => locale.pick(
            format!("在 {} 个中选一个", candidates.len()),
            format!("pick one of {}", candidates.len()),
        ),
        Awaiting::Away { agents } => {
            let agents: Vec<String> = agents.iter().map(ToString::to_string).collect();
            locale.pick(
                format!("{} 不在", agents.join(", ")),
                format!("{} away", agents.join(", ")),
            )
        }
        Awaiting::ChildOffline { child } => locale.pick(
            format!("子 Senate {child} 离线"),
            format!("child Senate {child} offline"),
        ),
    }
}

fn render_list(docket: &DocketReply, locale: Locale) -> String {
    let items = open_items(docket);
    if items.is_empty() {
        return format!(
            "{}\n",
            locale.pick("没有等待 Speaker 的事项。", "Nothing awaits the Speaker.")
        );
    }
    let mut out = String::new();
    let width = items
        .iter()
        .map(|(c, i)| format!("{c}#{}", i.event.seq.0).chars().count())
        .max()
        .unwrap_or(0);
    for (committee, item) in &items {
        let name = format!("{committee}#{}", item.event.seq.0);
        let _ = writeln!(
            out,
            "{name:<width$}  {}  ({})",
            summary(item, 72),
            why(item, locale)
        );
    }
    let _ = writeln!(
        out,
        "\n{}",
        locale.pick(
            "`senate desk show <事项>` 查看；answer、close、forward、refuse 处理。",
            "`senate desk show <item>` reads one; answer, close, forward or refuse decides it.",
        )
    );
    out
}

fn action_word(action: DeskAction) -> &'static str {
    match action {
        DeskAction::Forward => "forward",
        DeskAction::ForwardAndAuthorize => "forward",
        DeskAction::Refuse => "refuse",
        DeskAction::Answer => "answer",
        DeskAction::Close => "close",
    }
}

fn render_item(committee: &CommitteeId, detail: &DeskItemDetail, locale: Locale) -> String {
    let mut out = String::new();
    let item = &detail.item;
    let _ = writeln!(
        out,
        "{committee}#{} · {} · {}",
        item.seq.0,
        item.kind.as_str(),
        item.on_behalf_of.as_ref().unwrap_or(&item.from)
    );
    if let Some(destination) = &detail.destination {
        let _ = writeln!(out, "{} {destination}", locale.pick("目标", "for"));
    }
    if let Some(origin) = &detail.origin {
        let _ = writeln!(out, "{} {origin}", locale.pick("来自", "from"));
    }
    for event in &detail.events {
        let _ = writeln!(
            out,
            "\n#{} {} · {}",
            event.seq.0,
            event.from,
            event.kind.as_str()
        );
        for line in event.body.lines() {
            let _ = writeln!(out, "  {line}");
        }
    }
    out.push('\n');
    if detail.actions.is_empty() {
        let _ = writeln!(
            out,
            "{}",
            detail.waits_on.as_deref().unwrap_or_else(
                || locale.pick("现在无法处理。", "Nothing can be done with it now.")
            )
        );
    } else {
        let actions: Vec<String> = detail
            .actions
            .iter()
            .map(|a| match a {
                DeskAction::ForwardAndAuthorize => {
                    format!("senate desk forward {committee}#{} --authorize", item.seq.0)
                }
                _ => format!("senate desk {} {committee}#{}", action_word(*a), item.seq.0),
            })
            .collect();
        let _ = writeln!(out, "{}", actions.join("\n"));
    }
    out
}

fn render_outcome(
    committee: &CommitteeId,
    seq: Seq,
    outcome: &DeskOutcome,
    locale: Locale,
) -> String {
    let item = format!("{committee}#{}", seq.0);
    match outcome {
        DeskOutcome::Delivered {
            destination, seq, ..
        } => locale.pick(
            format!("{item} 已转给 {destination}（#{}）。", seq.0),
            format!("{item} forwarded to {destination} (#{}).", seq.0),
        ),
        DeskOutcome::Refused { seq, .. } => locale.pick(
            format!("{item} 已拒绝（#{}）。", seq.0),
            format!("{item} refused (#{}).", seq.0),
        ),
        DeskOutcome::Answered { seq, .. } => locale.pick(
            format!("{item} 已作为 Speaker 回答（#{}）。", seq.0),
            format!("{item} answered as the Speaker (#{}).", seq.0),
        ),
        DeskOutcome::Closed { seq, .. } => locale.pick(
            format!("{item} 已关闭（#{}）。", seq.0),
            format!("{item} closed (#{}).", seq.0),
        ),
    }
}
