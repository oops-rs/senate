//! The mailbox thread command surface.

use super::*;
use senate_core::api::ThreadOperation;
use senate_core::{Address, Locator};

#[derive(clap::Args)]
pub(super) struct ThreadScope {
    /// The source committee. Defaults to the caller's current committee.
    #[arg(long, add = ArgValueCandidates::new(completion::committees))]
    committee: Option<CommitteeId>,
}

#[derive(clap::Args)]
pub(super) struct ThreadAt {
    /// A seq in the thread.
    #[arg(add = ArgValueCandidates::new(completion::threads))]
    seq: u64,
    #[command(flatten)]
    scope: ThreadScope,
}

#[derive(clap::Args)]
pub(super) struct ShowThread {
    /// A seq in the thread.
    #[arg(add = ArgValueCandidates::new(completion::threads))]
    seq: u64,
    /// The committee (default: the one `senate committee where` shows for this directory).
    #[arg(long, add = ArgValueCandidates::new(completion::committees))]
    committee: Option<CommitteeId>,
    /// Print the daemon's result as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Subcommand)]
pub(super) enum ThreadCmd {
    /// Print a thread: each event with who wrote it, when, and what.
    #[command(after_help = "Examples:
  senate thread 12
  senate thread 12 --committee refund-v2 --json")]
    Show(ShowThread),
    /// Open a thread or reply in one.
    #[command(after_help = r#"Examples:
  senate thread send ledger::codex "How is the audit going?"
  senate thread send --to ledger::codex --request "Review the audit"
  senate thread send --thread 12 "Thanks for checking""#)]
    Send {
        /// A thread to reply in.
        #[arg(long, conflicts_with = "request", add = ArgValueCandidates::new(completion::threads))]
        thread: Option<u64>,
        /// Recipient. A new thread also accepts the recipient as its first positional argument.
        #[arg(long, add = ArgValueCandidates::new(completion::recipients))]
        to: Option<String>,
        /// Open a work request.
        #[arg(long)]
        request: bool,
        #[command(flatten)]
        scope: ThreadScope,
        /// Message text. Use `-` to read stdin.
        #[arg(required = true, num_args = 1..)]
        text: Vec<String>,
    },
    /// Forward a thread to a seat, optionally with execution authorization.
    Forward {
        #[command(flatten)]
        at: ThreadAt,
        /// Destination, for example `ledger::chair` or `ledger::codex`.
        #[arg(long, add = ArgValueCandidates::new(completion::forward_targets))]
        to: String,
        /// Authorize the recipient to execute the forwarded request.
        #[arg(long)]
        authorize: bool,
        /// Add context for the recipient.
        #[arg(long)]
        note: Option<String>,
    },
    /// Assign the thread to a senator. With no recipient, assign it to yourself.
    Assign {
        #[command(flatten)]
        at: ThreadAt,
        /// The senator to assign in this committee.
        #[arg(long, add = ArgValueCandidates::new(completion::recipients))]
        to: Option<String>,
    },
    /// Approve or refuse execution of this task only.
    Authorize {
        #[command(flatten)]
        at: ThreadAt,
        /// Record a refusal.
        #[arg(long)]
        refuse: bool,
        /// Withdraw this parent's authorization for pending delegated work.
        #[arg(long, conflicts_with = "refuse")]
        revoke_delegation: bool,
    },
    /// Close a thread, optionally holding it open or recording a decision.
    Close {
        #[command(flatten)]
        at: ThreadAt,
        /// Suspend the thread so it remains available for follow-up.
        #[arg(long)]
        hold: bool,
        /// Record a decision in committee memory.
        #[arg(long)]
        decision: Option<String>,
        /// Reason for closing or holding the thread.
        #[arg(long)]
        reason: Option<String>,
    },
    /// Take a thread over: nothing more of it goes to agents.
    Take {
        /// The thread's root seq.
        #[arg(add = ArgValueCandidates::new(completion::threads))]
        thread: u64,
        /// The committee (default: the one `senate committee where` shows for this directory).
        #[arg(long, add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
    },
    /// Convene and run cross-committee multi-party conferences.
    Conference(cli_conference::Conference),
    /// Simulate chat in a bound group and read the replies
    #[command(after_help = "Examples:
  senate thread chat send --committee refund-v2 \"ask bob about refunds\"
  senate thread chat thread sim:01j… --wait")]
    Chat(cli_chat::Chat),
}

pub(super) fn run_thread(command: ThreadCmd, output: Output) -> anyhow::Result<()> {
    let verbose = output.verbose;
    match command {
        ThreadCmd::Show(ShowThread {
            seq,
            committee,
            json,
        }) => {
            let paths = Paths::from_env()?;
            runtime(false)?.block_on(async {
                let caller = ipc::caller_session(&paths.socket()).await?;
                let committee =
                    committee_here(committee.or_else(|| caller.as_ref()?.committee.clone()))
                        .await?;
                let (reply, locale) =
                    speak::thread_as(&paths.socket(), caller.as_ref(), committee, Seq(seq)).await?;
                if json {
                    print_json(&reply)
                } else {
                    let mut text = match crate::format::terminal_markdown() {
                        Some(markdown) => speak::render_thread_with(
                            &reply,
                            locale,
                            &markdown,
                            crate::format::Clock::for_stdout(),
                        ),
                        None => speak::render_thread(&reply, locale),
                    };
                    if !verbose {
                        let aliases: Option<KnownAliases> =
                            daemon_call(&paths, &Request::Aliases).await.ok();
                        text = crate::format::display_bylines(
                            &text,
                            aliases.as_ref(),
                            Some(&reply.committee),
                        );
                    }
                    output.print(&text);
                    Ok(())
                }
            })
        }
        ThreadCmd::Send {
            thread,
            to,
            request,
            scope,
            text,
        } => match (thread, to) {
            (None, to) => {
                let mut text = text.into_iter();
                let to = to.or_else(|| text.next()).context("Supply a recipient")?;
                let text: Vec<_> = text.collect();
                anyhow::ensure!(!text.is_empty(), "Supply message text");
                let kind = if request {
                    SayKind::Request
                } else {
                    SayKind::Question
                };
                speak_new(kind, to, text, scope.committee, None, false, output, None)
            }
            (Some(seq), None) => run_reply(seq, text, scope.committee, false, output),
            (Some(seq), Some(to)) => {
                let at = ThreadAt { seq, scope };
                let operation = ThreadOperation::ReplyTo {
                    to: Locator::parse_short(&to)?,
                    body: message_text(text)?,
                };
                mutate(at, operation, output)
            }
        },
        ThreadCmd::Forward {
            at,
            to,
            authorize,
            note,
        } => mutate(
            at,
            ThreadOperation::Forward {
                to: Locator::parse_short(&to)?,
                authorize,
                note,
            },
            output,
        ),
        ThreadCmd::Assign { at, to } => match to {
            Some(to) => mutate(
                at,
                ThreadOperation::Assign {
                    to: Locator::parse_short(&to)?,
                },
                output,
            ),
            None => assign_self(at, output),
        },
        ThreadCmd::Authorize {
            at,
            refuse,
            revoke_delegation,
        } => {
            let operation = if revoke_delegation {
                ThreadOperation::RevokeDelegation
            } else {
                ThreadOperation::Authorize { refuse }
            };
            mutate(at, operation, output)
        }
        ThreadCmd::Close {
            at,
            hold,
            decision,
            reason,
        } => mutate(
            at,
            ThreadOperation::Close {
                hold,
                decision,
                reason,
            },
            output,
        ),
        ThreadCmd::Take { thread, committee } => {
            let paths = Paths::from_env()?;
            let locale = BridgeConfig::locale_at(&paths.config());
            let posted: Posted = runtime(false)?.block_on(async {
                let committee = committee_here(committee).await?;
                daemon_call(
                    &paths,
                    &Request::Take {
                        session: SessionSelector::default(),
                        thread: Seq(thread),
                        id: Some(EventId::new()),
                        committee: Some(committee),
                    },
                )
                .await
            })?;
            output.print(&match locale {
                Locale::Zh => format!(
                    "你接管了 {} 上的 thread {thread}（seq {}）。",
                    posted.committee, posted.seq
                ),
                Locale::En => format!(
                    "You took thread {thread} on {} over (seq {}).",
                    posted.committee, posted.seq
                ),
            });
            Ok(())
        }
        ThreadCmd::Conference(args) => cli_conference::run(args),
        ThreadCmd::Chat(args) => cli_chat::run(args),
    }
}

fn assign_self(at: ThreadAt, output: Output) -> anyhow::Result<()> {
    let paths = Paths::from_env()?;
    let caller = runtime(false)?.block_on(ipc::caller_session(&paths.socket()))?;
    match caller {
        Some(caller) => mutate(
            at,
            ThreadOperation::Assign {
                to: Locator::here(Address::senator(&caller.senator)),
            },
            output,
        ),
        None => run_thread(
            ThreadCmd::Take {
                thread: at.seq,
                committee: at.scope.committee,
            },
            output,
        ),
    }
}

fn mutate(at: ThreadAt, operation: ThreadOperation, output: Output) -> anyhow::Result<()> {
    let paths = Paths::from_env()?;
    let locale = BridgeConfig::locale_at(&paths.config());
    let closes = matches!(operation, ThreadOperation::Close { hold: false, .. });
    let verb = match &operation {
        ThreadOperation::Forward { .. } => locale.pick("已转发至", "Forwarded to"),
        ThreadOperation::Delegate { .. } => {
            anyhow::bail!("Delegation budgets have been retired / 已取消委派额度")
        }
        ThreadOperation::RevokeDelegation => locale.pick("已撤销委派", "Revoked delegation for"),
        ThreadOperation::Assign { .. } => locale.pick("已分派", "Assigned"),
        ThreadOperation::Authorize { refuse: true } => {
            locale.pick("已拒绝授权", "Refused execution of")
        }
        ThreadOperation::Authorize { refuse: false } => {
            locale.pick("已授权", "Authorized execution of")
        }
        ThreadOperation::Close { hold: true, .. } => locale.pick("已暂挂", "Held"),
        ThreadOperation::Close { hold: false, .. } => locale.pick("已关闭", "Closed"),
        ThreadOperation::ReplyTo { .. } => locale.pick("已回复", "Replied in"),
    };
    let posted: Posted = runtime(false)?.block_on(async {
        let caller = ipc::caller_session(&paths.socket()).await?;
        let committee = committee_here(
            at.scope
                .committee
                .or_else(|| caller.as_ref()?.committee.clone()),
        )
        .await?;
        let session = caller.map(|caller| caller.selector()).unwrap_or_default();
        let reviewed = if matches!(operation, ThreadOperation::Authorize { refuse: false }) {
            let reply: ipc::ThreadReply = daemon_call(
                &paths,
                &Request::Thread {
                    session: session.clone(),
                    committee: Some(committee.clone()),
                    thread: Seq(at.seq),
                    mark_seen: false,
                },
            )
            .await?;
            let root = reply
                .events
                .iter()
                .find(|e| e.seq == Seq(at.seq) && e.thread.is_none())
                .ok_or_else(|| anyhow::anyhow!("Review the thread root / 请核对原始请求"))?;
            eprintln!(
                "{committee} #{} {}",
                root.seq,
                ipc::review_summary(root, locale)
            );
            Some(ipc::ReviewedTask::of(root))
        } else {
            None
        };
        daemon_call(
            &paths,
            &Request::ThreadMutate {
                reviewed,
                session,
                committee,
                thread: Seq(at.seq),
                id: EventId::new(),
                operation,
            },
        )
        .await
    })?;
    if closes {
        output.print(&render_close(&posted, at.seq, locale));
        return Ok(());
    }
    let root = posted.thread.unwrap_or(posted.seq);
    output.print(&format!(
        "{verb} {} #{root} (seq {}).",
        posted.committee, posted.seq
    ));
    Ok(())
}
