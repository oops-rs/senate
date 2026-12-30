//! `senate desk`: the Speaker's desk from the terminal, as the app shows
//! it. List what awaits the Speaker, read one item, and decide it: answer
//! it as the Speaker, close it, forward it to its intended seat, or refuse
//! it. Deciding is the Speaker's in person (or the owner of the agent
//! serving as Speaker), from a person's terminal; the daemon refuses an
//! agent session.

use std::fmt::Write as _;

use clap::{Args, Subcommand};
use clap_complete::engine::{ArgValueCandidates, CompletionCandidate};
use senate_core::{Address, CommitteeId, EventId, Locale, Seq};
use senate_machine::preside::{asked_inside, desk_seq};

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
    #[command(about = super::cli_help::locale().pick("查看各委员会的主席权限。", "Review chair authority on each committee."))]
    Chairs {
        #[arg(long, help = super::cli_help::locale().pick("确认列出的显式指定主席并启用任命权限。","Confirm explicitly chosen chairs and enable appointments."))]
        enable: bool,
    },
    #[command(about = super::cli_help::locale().pick("查看或开关命令链：agent 问主席，主席问议长。", "Show or switch the command chain: agents ask their chair, chairs ask the Speaker."))]
    Chain {
        #[arg(long, conflicts_with = "disable", help = super::cli_help::locale().pick("打开命令链。请先升级所有机器和客户端。", "Switch the command chain on. Upgrade every machine and client first."))]
        enable: bool,
        #[arg(long, help = super::cli_help::locale().pick("关闭命令链。", "Switch the command chain off."))]
        disable: bool,
    },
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
        /// Approve it and let both committees work together directly until this
        /// task ends: when its thread is closed, or after 7 quiet days.
        /// Merging, releasing and deploying still ask you.
        #[arg(long, conflicts_with = "authorize")]
        for_task: bool,
        /// Attach direct execution authorization (`meta::EXECUTION_AUTH`) via Touch ID.
        #[arg(long)]
        authorize: bool,
        /// Optional scope/reason note attached with `--authorize`.
        #[arg(long, requires = "authorize")]
        note: Option<String>,
    },
    /// Forward and authorize several exact requests for other committees on
    /// one confirmation (Touch ID). Each keeps its own seal, destination
    /// check and audit record; each result is reported on its own.
    #[command(after_help = "Examples:
  senate desk approve billing#12 ledger#7
  senate desk approve billing#12,ledger#7 --note 'v2 migration only'")]
    Approve {
        /// `committee#seq` items, space- or comma-separated.
        #[arg(required = true, value_delimiter = ',', add = ArgValueCandidates::new(items))]
        items: Vec<String>,
        /// Optional scope note kept with each authorization.
        #[arg(long)]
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

/// Show the person what they are about to confirm, and have them type `yes`.
fn type_yes(question: &str, locale: Locale) -> anyhow::Result<()> {
    println!("{question}");
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    anyhow::ensure!(
        answer.trim() == "yes",
        "{}",
        locale.pick("已取消", "Cancelled")
    );
    Ok(())
}

fn chain_state(on: bool, locale: Locale) -> &'static str {
    match on {
        true => locale.pick("命令链已打开", "The command chain is on"),
        false => locale.pick("命令链未打开", "The command chain is off"),
    }
}

/// Who decides on each committee while the command chain is on: its appointed
/// chair, or the Speaker where it has none.
fn render_chain(reviewed: &crate::ipc::ChairReview, locale: Locale) -> String {
    let mut out = String::new();
    if let Some(office) = &reviewed.office {
        let speaker = office.speaker.name();
        out += &locale.pick(
            format!("议长：{speaker}\n"),
            format!("Speaker: {speaker}\n"),
        );
    }
    let (chaired, rest): (Vec<_>, Vec<_>) = reviewed
        .chairs
        .iter()
        .partition(|info| info.appointment().is_some());
    let names = |chairs: &[&senate_core::api::ChairInfo]| {
        let names: Vec<_> = chairs.iter().map(|c| c.committee.to_string()).collect();
        names.join(locale.pick("、", ", "))
    };
    if !chaired.is_empty() {
        let (count, names) = (chaired.len(), names(&chaired));
        out += &locale.pick(
            format!("由获任命的主席决定（{count}）：{names}\n"),
            format!("Its appointed chair decides ({count}): {names}\n"),
        );
    }
    if !rest.is_empty() {
        let (count, names) = (rest.len(), names(&rest));
        out += &locale.pick(
            format!("没有获任命的主席，由议长决定（{count}）：{names}\n"),
            format!("No appointed chair, so the Speaker decides ({count}): {names}\n"),
        );
    }
    out
}

/// What the person confirms when they switch the command chain on.
fn chain_question(reviewed: &crate::ipc::ChairReview, locale: Locale) -> String {
    let way = match reviewed.agent_speaker() {
        Some(speaker) => locale.pick(
            format!("agent 有事先问主席，主席问 {speaker}，只有 {speaker} 会来问你"),
            format!("Agents then ask their chair, chairs ask {speaker}, and only {speaker} brings a question to you"),
        ),
        None => locale.pick(
            "agent 有事先问主席，主席再来问你".into(),
            "Agents then ask their chair, and chairs ask you".into(),
        ),
    };
    locale.pick(
        format!("输入 yes 打开命令链。之后{way}。批准议案、授权请求、设定议程和恢复常设令只能由你本人决定。旧版客户端从此会被拒绝，关闭命令链后也一样。"),
        format!("Type yes to switch it on. {way}. You alone approve proposals, authorize requests, set agendas and resume standing orders. Older clients are refused from then on, also after you switch it off."),
    )
}

pub(super) fn run(args: Desk) -> anyhow::Result<()> {
    let paths = Paths::from_env()?;
    let locale = BridgeConfig::locale_at(&paths.config());
    let rt = runtime(false)?;
    let action = args.action.unwrap_or(Action::List { json: false });
    let (item, decision, wanted) = match action {
        Action::Chairs { enable } => {
            use crate::ipc::PersonalRequest;
            let reviewed: crate::ipc::ChairReview = rt.block_on(daemon_call(
                &paths,
                &Request::Personal(PersonalRequest::Chairs),
            ))?;
            println!(
                "{}",
                if reviewed.enabled {
                    locale.pick("主席权限已启用", "Chair authority is enabled")
                } else {
                    locale.pick("主席权限未启用", "Chair authority is off")
                }
            );
            for info in &reviewed.chairs {
                println!("{}  {}", info.committee, reviewed.chair_line(info, locale));
                println!("  {}", crate::ipc::chair_authority(info, locale));
                for term in info.secretaries.iter().filter(|t| t.ended.is_none()) {
                    println!(
                        "  {} {} · {} #{}",
                        locale.pick("秘书", "Secretary"),
                        term.secretary,
                        term.by,
                        term.since
                    );
                }
            }
            if !reviewed.joints.is_empty() {
                println!("{}",locale.pick("有效的 Joint 协议如下。启用后协议本身不授权执行，请求由接收方获任命主席接受。","Active Joint agreements follow. Once enabled, a Joint request needs acceptance by the receiving appointed chair. The agreement alone grants no permission."));
                for j in &reviewed.joints {
                    let m = &j.joint.mandate;
                    println!(
                        "  {}  {}",
                        m.name,
                        m.committees
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                }
            }
            if reviewed.pending {
                println!(
                    "{}",
                    locale.pick(
                        "已确认的清单尚未完成。用 --enable 继续。",
                        "Confirmed list unfinished. Use --enable to resume."
                    )
                );
            }
            if enable && (!reviewed.enabled || reviewed.pending) {
                if !reviewed.pending {
                    let ask = match reviewed.agent_speaker() {
                        Some(speaker) => locale.pick(
                            format!("输入 yes 启用主席权限。这一步不任命任何人：议长是 {speaker}，由它在自己的会话里任命主席。"),
                            format!("Type yes to enable chair authority. This appoints nobody: {speaker} is Speaker and appoints the chairs in its own session."),
                        ),
                        None => locale.pick(
                            "输入 yes 启用主席权限并确认清单中所有待任命主席。",
                            "Type yes to enable chair authority and confirm every chair marked will appoint.",
                        ).into(),
                    };
                    type_yes(&ask, locale)?;
                }
                let skipped: Vec<CommitteeId> = rt.block_on(daemon_call(
                    &paths,
                    &Request::Personal(PersonalRequest::EnableChairs { reviewed }),
                ))?;
                for committee in skipped {
                    eprintln!(
                        "{committee} {}",
                        locale.pick(
                            "未确认任命，请核对",
                            "appointment unconfirmed, review before retrying"
                        )
                    );
                }
                println!(
                    "{}",
                    locale.pick("已启用主席权限", "Chair authority enabled")
                );
            }
            return Ok(());
        }
        Action::Chain { enable, disable } => {
            use crate::ipc::PersonalRequest;
            let ask = |request| rt.block_on(daemon_call(&paths, &Request::Personal(request)));
            let status: crate::ipc::StatusReply =
                rt.block_on(daemon_call(&paths, &Request::Status))?;
            println!("{}", chain_state(status.command_chain, locale));
            if disable {
                if status.command_chain {
                    type_yes(
                        locale.pick(
                            "输入 yes 关闭命令链。已在等待的事项仍由原来的人处理。要退回旧版本，请先等它们处理完。",
                            "Type yes to switch it off. What already waits stays with whoever has it. Let that finish before you go back to an older version.",
                        ),
                        locale,
                    )?;
                    let () = ask(PersonalRequest::DisableChain)?;
                    println!("{}", chain_state(false, locale));
                }
                return Ok(());
            }
            let reviewed: crate::ipc::ChairReview = rt.block_on(daemon_call(
                &paths,
                &Request::Personal(PersonalRequest::Chairs),
            ))?;
            print!("{}", render_chain(&reviewed, locale));
            if enable
                && !reviewed.chain
                && let Some(office) = &reviewed.office
            {
                anyhow::ensure!(
                    reviewed.enabled && !reviewed.pending,
                    crate::ipc::CHAIN_NEEDS_CHAIRS
                );
                type_yes(&chain_question(&reviewed, locale), locale)?;
                let speaker = office.speaker.clone();
                let () = ask(PersonalRequest::EnableChain { speaker })?;
                println!("{}", chain_state(true, locale));
            }
            return Ok(());
        }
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
            for_task,
            authorize,
            note,
        } => {
            if for_task {
                (item, DeskDecision::ForwardForTask, DeskAction::Forward)
            } else if authorize {
                (
                    item,
                    DeskDecision::ForwardAndAuthorize { note },
                    DeskAction::ForwardAndAuthorize,
                )
            } else {
                (item, DeskDecision::Forward, DeskAction::Forward)
            }
        }
        Action::Approve { items, note } => {
            return rt.block_on(approve(&paths, items, note, locale));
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
        let for_task = matches!(decision, DeskDecision::ForwardForTask);
        let possible = if for_task {
            detail.for_task
        } else {
            detail.actions.contains(&wanted)
        };
        if !possible {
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
        let mut authorized = wanted == DeskAction::ForwardAndAuthorize || for_task;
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
                    authorized |= forwarded.execution_authorized == Some(true);
                    DeskOutcome::Delivered {
                        destination: forwarded.to.to_string(),
                        chair: forwarded.posted.waits_for_chair().cloned(),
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
        if local_request
            && let DeskOutcome::Delivered {
                committee,
                seq,
                chair,
                ..
            } = &outcome
        {
            receipt.push(' ');
            receipt.push_str(&senate_machine::format::forwarded_request_status(
                committee,
                *seq,
                authorized,
                chair.as_ref(),
                locale,
            ));
        }
        println!("{receipt}");
        Ok(())
    })
}

/// One batched confirmation over exact desk requests: check each, show the
/// person what they confirm, send the ones that can be approved, and report
/// every item's own result.
async fn approve(
    paths: &Paths,
    items: Vec<String>,
    note: Option<String>,
    locale: Locale,
) -> anyhow::Result<()> {
    let session = crate::ipc::caller_selector(&paths.socket()).await?;
    if session != SessionSelector::default() {
        anyhow::bail!(
            "{}",
            locale.pick(
                "批量授权只能由本人在自己的终端中进行。",
                "A batched approval is the person's own: run it from your own terminal.",
            )
        );
    }
    let mut lines: Vec<BatchLine> = Vec::new();
    let mut batch = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for raw in items.iter().map(|i| i.trim()).filter(|i| !i.is_empty()) {
        let checked = async {
            let (committee, seq) = resolve(paths, &session, raw).await?;
            let detail = detail(paths, &session, &committee, seq).await?;
            anyhow::Ok((committee, seq, detail))
        }
        .await;
        match checked {
            Err(error) => lines.push(BatchLine::skipped(raw, error.to_string())),
            Ok((committee, seq, _)) if !seen.insert((committee.clone(), seq)) => {}
            Ok((committee, seq, detail)) => {
                let name = format!("{committee}#{}", seq.0);
                if detail.actions.contains(&DeskAction::ForwardAndAuthorize) {
                    batch.push((
                        crate::ipc::DeskBatchItem {
                            committee,
                            seq,
                            item_id: detail.item.id.clone(),
                            id: EventId::new(),
                        },
                        detail,
                    ));
                } else {
                    let why = detail.waits_on.clone().unwrap_or_else(|| {
                        locale
                            .pick(
                                "它不能转发并授权执行。",
                                "It cannot be forwarded with execution authorization.",
                            )
                            .to_owned()
                    });
                    lines.push(BatchLine::skipped(&name, why));
                }
            }
        }
    }
    if batch.is_empty() {
        print!("{}", render_batch(&lines, locale));
        anyhow::bail!(
            "{}",
            locale.pick("没有可以授权的事项。", "Nothing to approve.")
        );
    }
    println!(
        "{}",
        locale.pick(
            format!("一次确认，转发并授权以下 {} 项：", batch.len()),
            format!(
                "On one confirmation, forward and authorize these {}:",
                batch.len()
            ),
        )
    );
    for (item, detail) in &batch {
        println!(
            "  {}#{} -> {}  {}",
            item.committee,
            item.seq.0,
            detail.destination.as_deref().unwrap_or("?"),
            first_line(&detail.item.body, 60)
        );
    }
    let reply: crate::ipc::DeskBatchReply = daemon_call(
        paths,
        &Request::DeskApproveBatch {
            items: batch.into_iter().map(|(item, _)| item).collect(),
            note,
        },
    )
    .await?;
    for result in reply.results {
        lines.push(BatchLine {
            item: format!("{}#{}", result.committee, result.seq.0),
            committee: Some((result.committee, result.seq)),
            result: result
                .outcome
                .ok_or_else(|| result.error.unwrap_or_else(|| "no result".to_owned())),
        });
    }
    print!("{}", render_batch(&lines, locale));
    let failed = lines.iter().filter(|l| l.result.is_err()).count();
    if failed > 0 {
        anyhow::bail!(
            "{}",
            locale.pick(
                format!("{} 项中有 {failed} 项未授权。", lines.len()),
                format!("{failed} of {} not approved.", lines.len()),
            )
        );
    }
    Ok(())
}

/// One item of a batched approval, as reported to the person.
struct BatchLine {
    item: String,
    committee: Option<(CommitteeId, Seq)>,
    result: Result<DeskOutcome, String>,
}

impl BatchLine {
    fn skipped(item: &str, why: String) -> Self {
        Self {
            item: item.to_owned(),
            committee: None,
            result: Err(why),
        }
    }
}

fn render_batch(lines: &[BatchLine], locale: Locale) -> String {
    let mut out = String::new();
    for line in lines {
        let text = match (&line.result, &line.committee) {
            (Ok(outcome), Some((committee, seq))) => {
                render_outcome(committee, *seq, outcome, locale)
            }
            (Ok(_), None) => line.item.clone(),
            (Err(why), _) => locale.pick(
                format!("{} 未授权：{why}", line.item),
                format!("{} not approved: {why}", line.item),
            ),
        };
        let _ = writeln!(out, "{text}");
    }
    let approved = lines.iter().filter(|l| l.result.is_ok()).count();
    let _ = writeln!(
        out,
        "{}",
        locale.pick(
            format!("已授权 {approved}/{} 项。", lines.len()),
            format!("{approved} of {} approved.", lines.len()),
        )
    );
    out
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

/// Every item on the desk, with the committee it is on.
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
        .filter(|(_, i)| [i.event.seq, desk_seq(i)].contains(&Seq(seq)))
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
            CompletionCandidate::new(format!("{committee}#{}", desk_seq(item).0))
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
    if let Some(asked) = asked_inside(item, &Address::Speaker) {
        let question = asked.reason.as_deref().unwrap_or("");
        return format!("{}: {}", asked.by, first_line(question, most));
    }
    format!(
        "{}: {}",
        item.event.on_behalf_of.as_ref().unwrap_or(&item.event.from),
        first_line(&item.event.body, most)
    )
}

fn why(item: &senate_core::DocketItem, locale: Locale) -> String {
    use senate_core::Awaiting;
    if asked_inside(item, &Address::Speaker).is_some() {
        let task = item.event.seq.0;
        return locale.pick(
            format!("在 thread {task} 里问 Speaker"),
            format!("asks the Speaker in thread {task}"),
        );
    }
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
        .map(|(c, i)| format!("{c}#{}", desk_seq(i).0).chars().count())
        .max()
        .unwrap_or(0);
    for (committee, item) in &items {
        let name = format!("{committee}#{}", desk_seq(item).0);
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
            "`senate desk show <事项>` 查看；answer、close、forward、refuse 处理；approve 一次确认授权多项。",
            "`senate desk show <item>` reads one; answer, close, forward or refuse decides it; approve authorizes several at once.",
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
        for line in senate_machine::format::words(event).lines() {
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
        if detail.for_task {
            let _ = writeln!(
                out,
                "senate desk forward {committee}#{} --for-task",
                item.seq.0
            );
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Probe {
        #[command(subcommand)]
        action: Action,
    }

    #[test]
    fn approve_takes_several_items_spaced_or_comma_separated() {
        let probe = Probe::try_parse_from([
            "desk",
            "approve",
            "billing#12,ledger#7",
            "web#3",
            "--note",
            "v2 only",
        ])
        .expect("approve");
        let Action::Approve { items, note } = probe.action else {
            panic!("expected approve")
        };
        assert_eq!(items, ["billing#12", "ledger#7", "web#3"]);
        assert_eq!(note.as_deref(), Some("v2 only"));
        assert!(Probe::try_parse_from(["desk", "approve"]).is_err());
    }

    /// The person reads who will decide where, and what they confirm.
    #[test]
    fn the_command_chain_is_shown_before_it_is_switched() {
        let on = Probe::try_parse_from(["desk", "chain", "--enable"]).expect("chain");
        assert!(matches!(
            on.action,
            Action::Chain {
                enable: true,
                disable: false
            }
        ));
        assert!(Probe::try_parse_from(["desk", "chain", "--enable", "--disable"]).is_err());

        let reviewed = |kind: &str, speaker: &str| -> crate::ipc::ChairReview {
            serde_json::from_value(serde_json::json!({
                "enabled": true, "joints": [],
                "office": {"kind": kind, "speaker": speaker},
                "chairs": [
                    {"committee": "studio", "chair": "copilot", "source": "set", "appointments": [
                        {"id": "01JZ0000000000000000000000", "chair": "copilot", "by": "claude",
                         "since": 7, "basis": {"kind": "speaker", "speaker": speaker}},
                    ]},
                    {"committee": "infra", "chair": "codex", "source": "first_agent"},
                    {"committee": "web"},
                ],
            }))
            .expect("a review")
        };
        let agent = reviewed("agent", "senator::claude");
        assert_eq!(
            render_chain(&agent, Locale::En),
            "Speaker: claude\n\
             Its appointed chair decides (1): studio\n\
             No appointed chair, so the Speaker decides (2): infra, web\n"
        );
        let question = chain_question(&agent, Locale::En);
        assert!(question.contains("only claude brings a question to you"));
        assert!(question.contains("Older clients are refused"));
        let person = reviewed("person", "senator::alice");
        assert!(chain_question(&person, Locale::En).contains("chairs ask you."));
        assert!(chain_question(&person, Locale::Zh).contains("主席再来问你。"));
    }

    #[test]
    fn batch_report_names_each_item_and_the_partial_tally() {
        let billing = CommitteeId::new("billing").expect("id");
        let lines = [
            BatchLine {
                item: "billing#12".into(),
                committee: Some((billing.clone(), Seq(12))),
                result: Ok(DeskOutcome::Delivered {
                    destination: "ledger::senator::alice".into(),
                    committee: CommitteeId::new("ledger").expect("id"),
                    seq: Seq(40),
                    chair: None,
                }),
            },
            BatchLine {
                item: "billing#13".into(),
                committee: Some((billing, Seq(13))),
                result: Err("This desk request has changed. Reopen it before deciding.".into()),
            },
            BatchLine::skipped("web#3", "no item #3 on the desk".into()),
        ];
        let text = render_batch(&lines, Locale::En);
        assert_eq!(
            text,
            "billing#12 forwarded to ledger::senator::alice (#40).\n\
             billing#13 not approved: This desk request has changed. Reopen it before deciding.\n\
             web#3 not approved: no item #3 on the desk\n\
             1 of 3 approved.\n"
        );
    }
}
