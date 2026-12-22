use super::completion;
use crate::{
    Paths,
    ipc::{
        DefaultSecretary, DeskReply, EnsureAction, Posted, Request, SayKind, SecretariesReply,
        SecretaryOp, SessionSelector, ThreadReply,
    },
};
use clap::{Args, Subcommand};
use clap_complete::engine::{ArgValueCandidates, CompletionCandidate};
use senate_core::api::Secretaries;
use senate_core::secretary_work::{
    SecretaryWorkOp, SecretaryWorkReply, SecretaryWorkUpdate, WorkThread,
};
use senate_core::{
    Address, CommitteeId, Event, EventId, Kind, Locale, SenatorName, Seq, StatusPayload,
    is_provisional,
};

use super::{Output, daemon_call, parse_seat_name, print_json, runtime};

#[derive(Args)]
#[command(after_help = "Manage the secretary team with `senate desk secretary`.")]
pub(super) struct PromptArgs {
    /// Continue an existing discussion in the office committee.
    #[arg(long)]
    thread: Option<Seq>,
    /// Prompt for the default secretary. A lone `-` reads stdin.
    #[arg(value_name = "PROMPT")]
    text: Vec<String>,
}

#[derive(Debug, Default)]
pub(super) struct SecretaryContext {
    pub cwd: Option<String>,
    pub committee: Option<String>,
    pub session: Option<String>,
    pub thread: Option<Seq>,
}

impl SecretaryContext {
    pub(super) fn format_prompt(&self, prompt: &str) -> String {
        let mut fields = Vec::new();
        for (name, value) in [
            ("cwd", &self.cwd),
            ("committee", &self.committee),
            ("session", &self.session),
        ] {
            if let Some(value) = value.as_deref().filter(|value| !value.trim().is_empty()) {
                fields.push(format!("{name}={value:?}"));
            }
        }
        if let Some(thread) = self.thread {
            fields.push(format!("thread={thread}"));
        }
        if fields.is_empty() {
            prompt.to_owned()
        } else {
            format!("Context: {}\n\n{prompt}", fields.join(" "))
        }
    }
}

#[derive(Args)]
pub(super) struct Secretary {
    /// Your Senate handle. Defaults to the signed-in person.
    #[arg(long = "for", global = true, value_parser = parse_seat_name)]
    principal: Option<SenatorName>,
    #[command(subcommand)]
    action: Action,
}

#[derive(Args)]
struct Membership {
    /// Full ID of a registered native coding session.
    #[arg(long, add = ArgValueCandidates::new(completion::session_ids))]
    session: String,
}

#[derive(Args)]
struct Dismissal {
    /// Full ID of a session registered on this machine.
    #[arg(long, required_unless_present = "senator", conflicts_with = "senator", add = ArgValueCandidates::new(completion::session_ids))]
    session: Option<String>,
    /// A stable senator ID from the team's membership list.
    #[arg(long, value_parser = parse_seat_name, add = ArgValueCandidates::new(team_members))]
    senator: Option<SenatorName>,
}

#[derive(Subcommand)]
enum Action {
    /// Ask this machine's default secretary to do something, starting it
    /// first if it is not running.
    ///
    /// The default secretary is a coding agent on the Speaker's desk,
    /// `office::secretary`, working in a directory Senate owns. Asked to
    /// carry work across projects, it opens a committee per project, starts
    /// each chair, and reports back. The first ask starts it (with
    /// `[local] secretary_profile`, or the first runtime configured); a
    /// paused or ended one is brought back; one stopped on purpose is not.
    #[command(after_help = "Examples:
  senate desk secretary ask 'Open a committee for the bug in ~/dev/shop'
  senate desk secretary ask - < plan.md       The request, read from stdin
  senate thread 12 --committee office    Read its answer")]
    Ask {
        /// What to ask; `-` reads it from stdin.
        #[arg(required = true)]
        text: Vec<String>,
    },
    /// List the secretary team's appointed sessions by their stable senator
    /// IDs.
    List,
    /// Appoint a specific session to the secretary team.
    Appoint(Membership),
    /// Dismiss a specific session from the secretary team.
    Dismiss(Dismissal),
    /// Show or set the Speaker's desk workers: its secretaries, in order.
    ///
    /// The desk is everything addressed to the Speaker. Its workers are the
    /// Speaker itself when it is an agent, then the Speaker's secretaries in
    /// this order; the first one present acts. This is not the secretary
    /// team that `list`, `appoint` and `dismiss` manage: the team shares
    /// your work items, while the desk workers answer for the Speaker.
    #[command(after_help = "Examples:
  senate desk secretary desk                     Show the Speaker's desk workers
  senate desk secretary desk set claude-1 codex  claude-1 first, then codex
  senate desk secretary desk set        The desk waits for the Speaker")]
    Desk {
        #[command(subcommand)]
        command: Option<DeskCmd>,
    },
    /// List, read, record and assign the team's shared work items.
    Work {
        #[command(subcommand)]
        command: Work,
    },
}

#[derive(Subcommand)]
enum DeskCmd {
    /// Replace the desk workers with these senators, in this order. Name
    /// none to clear them.
    Set {
        /// Senators (agents of this Senate), first acting first.
        #[arg(value_parser = parse_seat_name, add = ArgValueCandidates::new(completion::senators))]
        senators: Vec<SenatorName>,
    },
    /// Grant an appointed desk secretary authority to attach `SecretaryProxy`
    /// execution authorization, optionally with a TTL or expiry timestamp.
    GrantProxy {
        /// Secretary senator name.
        #[arg(value_parser = parse_seat_name, add = ArgValueCandidates::new(desk_workers))]
        secretary: SenatorName,
        /// Optional relative TTL such as `30m`, `2h`, `7d`, or `60s`.
        #[arg(long, conflicts_with = "expires_at")]
        ttl: Option<String>,
        /// Optional RFC 3339 UTC/offset expiry timestamp.
        #[arg(long, conflicts_with = "ttl")]
        expires_at: Option<String>,
    },
    /// Revoke execution proxy authority from a desk secretary.
    RevokeProxy {
        /// Secretary senator name.
        #[arg(value_parser = parse_seat_name, add = ArgValueCandidates::new(desk_workers))]
        secretary: SenatorName,
    },
}

#[derive(Subcommand)]
enum Work {
    /// List the team's work items.
    List {
        /// Continue the listing after this item ID.
        #[arg(long, add = ArgValueCandidates::new(work_items))]
        after: Option<EventId>,
    },
    /// Show an item and its history.
    Show {
        /// The item's ID, as `work list` prints it.
        #[arg(add = ArgValueCandidates::new(work_items))]
        item: EventId,
        /// Skip this many history entries.
        #[arg(long, default_value_t)]
        offset: usize,
    },
    /// Record a new work item and optionally link a committee thread.
    Create {
        /// What the item is about.
        title: String,
        /// The committee of the thread to link (with --thread).
        #[arg(long, requires = "thread", add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
        /// The root seq of the thread to link (with --committee).
        #[arg(long, requires = "committee", add = ArgValueCandidates::new(completion::threads))]
        thread: Option<Seq>,
        /// Reuse the ID to retry the same creation.
        #[arg(long)]
        id: Option<EventId>,
    },
    /// Assign an item and notify its new owner.
    Assign {
        /// The item's ID, as `work list` prints it.
        #[arg(add = ArgValueCandidates::new(work_items))]
        item: EventId,
        /// The new owner: a senator ID from `senate desk secretary list`.
        #[arg(long, value_parser = parse_seat_name, add = ArgValueCandidates::new(team_members))]
        to: SenatorName,
        /// Reuse the ID to retry the same assignment.
        #[arg(long)]
        id: Option<EventId>,
    },
}

fn work(operation: SecretaryWorkOp) -> Option<SecretaryWorkReply> {
    completion::request(&Request::SecretaryWork {
        session: SessionSelector::default(),
        principal: completion::prefix_option("principal"),
        operation,
    })
}

fn team_members() -> Vec<CompletionCandidate> {
    let Some(SecretaryWorkReply::Members { members, .. }) = work(SecretaryWorkOp::Members) else {
        return Vec::new();
    };
    members
        .into_iter()
        .map(|m| CompletionCandidate::new(m.to_string()))
        .collect()
}

fn work_items() -> Vec<CompletionCandidate> {
    let Some(SecretaryWorkReply::List { items, .. }) = work(SecretaryWorkOp::List { after: None })
    else {
        return Vec::new();
    };
    items
        .into_iter()
        .map(|i| CompletionCandidate::new(i.id.to_string()).help(Some(i.title.into())))
        .collect()
}

fn desk_workers() -> Vec<CompletionCandidate> {
    let Some(reply) = completion::request::<DeskReply>(&Request::Desk { set: None }) else {
        return Vec::new();
    };
    reply
        .secretaries
        .into_iter()
        .map(|m| CompletionCandidate::new(m.to_string()))
        .collect()
}

pub(super) fn run(args: Secretary) -> anyhow::Result<()> {
    let paths = Paths::from_env()?;
    let principal = args.principal;
    let operation = match args.action {
        Action::Ask { text } => {
            if principal.is_some() {
                anyhow::bail!("--for does not apply to `secretary ask`: it is your secretary");
            }
            return ask(&paths, super::message_text(text)?);
        }
        Action::Desk { command } => {
            if principal.is_some() {
                anyhow::bail!(
                    "--for does not apply to `secretary desk`: the desk is the Speaker's"
                );
            }
            match command {
                None => {
                    let reply: DeskReply = rt_call(&paths, &Request::Desk { set: None })?;
                    return print_json(&reply);
                }
                Some(DeskCmd::Set { senators }) => {
                    let reply: DeskReply = rt_call(
                        &paths,
                        &Request::Desk {
                            set: Some(senators),
                        },
                    )?;
                    return print_json(&reply);
                }
                Some(DeskCmd::GrantProxy {
                    secretary,
                    ttl,
                    expires_at,
                }) => {
                    let expires_at = parse_proxy_expiry(ttl.as_deref(), expires_at.as_deref())?;
                    let reply: SecretariesReply = rt_call(
                        &paths,
                        &Request::Secretaries {
                            session: SessionSelector::default(),
                            action: SecretaryOp::GrantProxy,
                            for_: None,
                            secretary: Some(secretary),
                            expires_at,
                        },
                    )?;
                    return print_json(&reply);
                }
                Some(DeskCmd::RevokeProxy { secretary }) => {
                    let reply: SecretariesReply = rt_call(
                        &paths,
                        &Request::Secretaries {
                            session: SessionSelector::default(),
                            action: SecretaryOp::RevokeProxy,
                            for_: None,
                            secretary: Some(secretary),
                            expires_at: None,
                        },
                    )?;
                    return print_json(&reply);
                }
            }
        }
        Action::Appoint(member) => {
            return change_member(
                &paths,
                Request::SetSecretarySession {
                    target_session: Some(member.session),
                    senator: None,
                    principal,
                    appointed: true,
                },
            );
        }
        Action::Dismiss(member) => {
            return change_member(
                &paths,
                Request::SetSecretarySession {
                    target_session: member.session,
                    senator: member.senator,
                    principal,
                    appointed: false,
                },
            );
        }
        Action::List => SecretaryWorkOp::Members,
        Action::Work {
            command: Work::List { after },
        } => SecretaryWorkOp::List { after },
        Action::Work {
            command: Work::Show { item, offset },
        } => SecretaryWorkOp::Read { item, offset },
        Action::Work {
            command:
                Work::Create {
                    title,
                    committee,
                    thread,
                    id,
                },
        } => SecretaryWorkOp::Create {
            id: id.unwrap_or_default(),
            title,
            thread: committee
                .zip(thread)
                .map(|(committee, root)| WorkThread { committee, root }),
        },
        Action::Work {
            command: Work::Assign { item, to, id },
        } => SecretaryWorkOp::Change {
            item,
            id: id.unwrap_or_default(),
            update: SecretaryWorkUpdate::Assign { to },
        },
    };
    let reply: SecretaryWorkReply = runtime(false)?.block_on(daemon_call(
        &paths,
        &Request::SecretaryWork {
            session: runtime(false)?.block_on(crate::ipc::caller_selector(&paths.socket()))?,
            principal,
            operation,
        },
    ))?;
    print_json(&reply)
}

/// `senate desk secretary ask`: make the default secretary run, saying on
/// stderr what that took, then send it the request from the person.
fn ask(paths: &Paths, text: String) -> anyhow::Result<()> {
    let locale = crate::config::BridgeConfig::locale_at(&paths.config());
    runtime(false)?.block_on(async {
        let secretary = ensure_secretary(paths, locale).await?;
        // By the senator the ensure names: no alias to resolve.
        let to = secretary
            .senator
            .as_ref()
            .map_or_else(|| secretary.alias.to_string(), ToString::to_string);
        let sent = crate::speak::send(
            &paths.socket(),
            secretary.committee.clone(),
            crate::ipc::SayKind::Request,
            &to,
            text,
        )
        .await?;
        let mut sent = sent;
        // `office` is rarely this directory's committee: the commands
        // suggested name it.
        sent.elsewhere = true;
        println!("{}", sent.render(false));
        Ok(())
    })
}

async fn ensure_secretary(paths: &Paths, locale: Locale) -> anyhow::Result<DefaultSecretary> {
    let request = Request::EnsureSecretary;
    let timeout = if super::announce_authentication(&request) {
        crate::host::REQUEST_TIMEOUT + crate::app_confirmation::LIFETIME
    } else {
        crate::host::REQUEST_TIMEOUT
    };
    let secretary: DefaultSecretary = crate::ipc::request(
        &paths.socket(),
        &request,
        std::time::Duration::from_secs(1),
        timeout,
    )
    .await?;
    let who = secretary.senator.as_ref().unwrap_or(&secretary.alias);
    let said = match (secretary.action, locale) {
        (Some(EnsureAction::Started), Locale::Zh) => {
            Some(format!("已启动默认 secretary（{who}）。"))
        }
        (Some(EnsureAction::Started), Locale::En) => {
            Some(format!("Started the default secretary ({who})."))
        }
        (Some(EnsureAction::Resumed), Locale::Zh) => {
            Some(format!("已恢复暂停的默认 secretary（{who}）。"))
        }
        (Some(EnsureAction::Resumed), Locale::En) => {
            Some(format!("Resumed the default secretary ({who})."))
        }
        (Some(EnsureAction::Restored), Locale::Zh) => {
            Some(format!("已重新打开默认 secretary（{who}）。"))
        }
        (Some(EnsureAction::Restored), Locale::En) => {
            Some(format!("Restored the default secretary ({who})."))
        }
        _ => None,
    };
    if let Some(said) = said {
        eprintln!("{said}");
    }
    Ok(secretary)
}

pub(super) fn run_prompt(args: PromptArgs, output: Output) -> anyhow::Result<()> {
    let locale = super::cli_locale();
    if args.text.is_empty() {
        println!(
            "{}",
            locale.pick(
                "用法：senate secretary [--thread <编号>] \"<提示词>\"\n管理秘书团队：senate desk secretary",
                "Usage: senate secretary [--thread <seq>] \"<PROMPT>\"\nManage the team with `senate desk secretary`."
            )
        );
        return Ok(());
    }
    let text = super::message_text(args.text)?;
    let paths = Paths::from_env()?;
    let context = SecretaryContext {
        cwd: std::env::current_dir()
            .ok()
            .map(|cwd| cwd.display().to_string()),
        thread: args.thread,
        ..SecretaryContext::default()
    };
    runtime(false)?.block_on(async {
        let secretary = ensure_secretary(&paths, locale).await?;
        let to = Address::senator(secretary.senator.as_ref().unwrap_or(&secretary.alias));
        let posted: Posted = daemon_call(
            &paths,
            &Request::Say {
                session: SessionSelector::default(),
                committee: Some(secretary.committee),
                kind: SayKind::Request,
                to: vec![to.clone()],
                at: None,
                body: context.format_prompt(&text),
                thread: context.thread,
                id: Some(EventId::new().into()),
            },
        )
        .await?;
        let root = posted.thread.unwrap_or(posted.seq);
        eprintln!("{}#{root}", posted.committee);
        let answer = wait_for_answer(&paths, &posted, &to, output, locale).await?;
        println!("{}", answer.body);
        Ok(())
    })
}

async fn wait_for_answer(
    paths: &Paths,
    posted: &Posted,
    secretary: &Address,
    output: Output,
    locale: Locale,
) -> anyhow::Result<Event> {
    let request = Request::Thread {
        session: SessionSelector::default(),
        committee: Some(posted.committee.clone()),
        thread: posted.seq,
        mark_seen: false,
    };
    let mut after = posted.seq;
    loop {
        let reply: ThreadReply = daemon_call(paths, &request).await?;
        for event in reply.events {
            if event.seq <= after {
                continue;
            }
            after = event.seq;
            if &event.from != secretary && event.on_behalf_of.as_ref() != Some(secretary) {
                continue;
            }
            if event.kind == Kind::Answer && !is_provisional(&event) {
                return Ok(event);
            }
            if event.kind == Kind::Answer {
                eprintln!("{}", output.text(&event.body));
            }
            if let Some(status) = StatusPayload::of(&event) {
                let mut line = status.state.to_string();
                for detail in [status.title, status.phase, status.reason]
                    .into_iter()
                    .flatten()
                {
                    line.push_str(" · ");
                    line.push_str(&crate::format::one_line(&detail));
                }
                eprintln!("{}", output.text(&line));
                if status.escalated_to.is_some() {
                    anyhow::bail!(
                        "{}",
                        locale.pick(
                            format!(
                                "秘书请求你在讨论串 {}#{} 中回复。",
                                reply.committee, reply.root
                            ),
                            format!(
                                "The secretary asked for a reply in {}#{}.",
                                reply.committee, reply.root
                            )
                        )
                    );
                }
            }
        }
        tokio::time::sleep(crate::speak::POLL).await;
    }
}

fn change_member(paths: &Paths, request: Request) -> anyhow::Result<()> {
    let reply: Secretaries = runtime(false)?.block_on(daemon_call(paths, &request))?;
    print_json(&reply)
}

fn rt_call<T: serde::de::DeserializeOwned>(paths: &Paths, request: &Request) -> anyhow::Result<T> {
    runtime(false)?.block_on(daemon_call(paths, request))
}

fn parse_proxy_expiry(
    ttl: Option<&str>,
    expires_at: Option<&str>,
) -> anyhow::Result<Option<chrono::DateTime<chrono::Utc>>> {
    if let Some(raw) = expires_at {
        let dt = chrono::DateTime::parse_from_rfc3339(raw)
            .map_err(|e| anyhow::anyhow!("invalid --expires-at RFC 3339 timestamp: {e}"))?;
        return Ok(Some(dt.with_timezone(&chrono::Utc)));
    }
    let Some(raw) = ttl else {
        return Ok(None);
    };
    let s = raw.trim();
    if s.len() < 2 {
        anyhow::bail!("invalid --ttl {raw:?}; use e.g. 30m, 2h, 7d, or 60s");
    }
    let (num, unit) = s.split_at(s.len() - 1);
    let value: i64 = num
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid --ttl duration number in {raw:?}"))?;
    if value <= 0 {
        anyhow::bail!("--ttl must be positive");
    }
    let delta = match unit {
        "s" | "S" => chrono::Duration::seconds(value),
        "m" | "M" => chrono::Duration::minutes(value),
        "h" | "H" => chrono::Duration::hours(value),
        "d" | "D" => chrono::Duration::days(value),
        _ => anyhow::bail!("unknown --ttl unit {unit:?}; use s, m, h, or d"),
    };
    Ok(Some(chrono::Utc::now() + delta))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;

    #[test]
    fn prompt_continues_a_thread_and_accepts_stdin() {
        let cli = super::super::Cli::try_parse_from(["senate", "secretary", "--thread", "7", "-"])
            .unwrap();
        let Some(super::super::Cmd::Secretary(args)) = cli.command else {
            panic!("expected the headless secretary command");
        };
        assert_eq!(args.thread, Some(Seq(7)));
        assert_eq!(args.text, ["-"]);
    }

    #[test]
    fn context_is_one_line_and_omits_empty_fields() {
        assert_eq!(SecretaryContext::default().format_prompt("Ask"), "Ask");
        let context = SecretaryContext {
            cwd: Some("/my work\nfolder".into()),
            committee: Some("  ".into()),
            session: Some("abc".into()),
            thread: Some(Seq(7)),
        };
        assert_eq!(
            context.format_prompt("Ask\nagain"),
            "Context: cwd=\"/my work\\nfolder\" session=\"abc\" thread=7\n\nAsk\nagain"
        );
    }
}
