//! Inbox and legacy messaging commands.

use super::*;

/// Close or archive a thread from the inbox.
#[derive(Subcommand)]
pub(super) enum InboxCmd {
    /// Archive/close a settled thread in your name.
    #[command(visible_alias = "archive")]
    Close {
        /// The thread's root seq.
        #[arg(add = ArgValueCandidates::new(completion::threads))]
        thread: u64,
        /// The committee (default: the one `senate committee where` shows for this directory).
        #[arg(long, add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
        /// Optional reason recorded when archiving the thread.
        #[arg(long)]
        reason: Option<String>,
    },
}

/// How the person's inbox is printed: in full or not, and in colour when
/// stdout is a terminal that takes it.
pub(super) struct InboxLook {
    pub verbose: bool,
    pub terminal: Option<crate::terminal::Terminal>,
}

pub(super) async fn inbox(
    paths: &Paths,
    committee: Option<CommitteeId>,
    filter: person::InboxViewFilter,
    all: bool,
    mark_read: bool,
    locale: Locale,
    look: InboxLook,
) -> anyhow::Result<String> {
    let InboxLook { verbose, terminal } = look;
    if let Some(caller) = ipc::caller_session(&paths.socket()).await? {
        anyhow::ensure!(
            !mark_read
                && matches!(
                    filter,
                    person::InboxViewFilter::All | person::InboxViewFilter::Threads
                ),
            "{}",
            locale.pick(
                "会话收件箱只显示自己的 thread。",
                "The session inbox shows your own threads."
            )
        );
        let threads: InboxReply = daemon_call(
            paths,
            &Request::Inbox {
                session: caller.selector(),
                committee,
                agent: None,
                all,
            },
        )
        .await?;
        return Ok(person::render_inbox(
            &threads,
            locale,
            crate::mcp::ShowAll::Flag,
        ));
    }
    let committee = committee_here(committee).await?;
    // The daemon's language, as every command that speaks as the person.
    let locale = match daemon_call::<ipc::Pong>(paths, &Request::Ping).await {
        Ok(pong) => pong.locale,
        Err(_) => locale,
    };
    let threads: InboxReply = daemon_call(
        paths,
        &Request::Inbox {
            session: SessionSelector::default(),
            committee: Some(committee.clone()),
            agent: None,
            all,
        },
    )
    .await?;
    let aliases = if verbose {
        None
    } else {
        daemon_call::<KnownAliases>(paths, &Request::Aliases)
            .await
            .ok()
    };
    let approvals_reply: ipc::ApprovalsReply = daemon_call(paths, &Request::Approvals)
        .await
        .unwrap_or(ipc::ApprovalsReply {
            approvals: Vec::new(),
        });
    let sessions_reply: ipc::SessionsReply = daemon_call(paths, &Request::Sessions)
        .await
        .unwrap_or_default();
    let mut docket: DocketReply = daemon_call(
        paths,
        &Request::Docket {
            session: SessionSelector::default(),
            committee: Some(committee.clone()),
        },
    )
    .await?;
    // While the command chain is on, an agent that is Speaker works through its
    // desk itself and puts to the person what only they decide.
    if threads.pending.is_some() && docket.agent_presides() {
        docket.senates.clear();
    }
    let proposals = match &threads.pending {
        Some(rows) if !rows.is_empty() => {
            let open = Request::Proposals {
                session: SessionSelector::default(),
                committee: Some(committee.clone()),
                state: senate_core::api::ProposalStateFilter::Open,
            };
            let page = daemon_call::<senate_core::api::ProposalsPage>(paths, &open).await;
            page.map(|page| page.proposals).unwrap_or_default()
        }
        _ => Vec::new(),
    };
    let awaiting: usize = docket
        .senates
        .iter()
        .flat_map(|senate| &senate.pages)
        .map(|page| page.items.len())
        .sum();
    let idle = if all || docket.senates.is_empty() {
        0
    } else {
        drop_idle_seats(&mut docket)
    };
    let appointments = if matches!(
        filter,
        person::InboxViewFilter::All | person::InboxViewFilter::Approvals
    ) {
        match daemon_call::<Vec<ipc::AppointmentCard>>(
            paths,
            &Request::AppointmentDesk {
                decision: ipc::AppointmentDecision::List,
            },
        )
        .await
        {
            Ok(cards) => Some(cards),
            Err(e) if appointments_unavailable(&e) => Some(Vec::new()),
            Err(_) => None,
        }
    } else {
        Some(Vec::new())
    };
    let mut out = person::render_unified_inbox_with_appointments(
        person::UnifiedInbox {
            reply: &threads,
            approvals: &approvals_reply.approvals,
            prompts: &sessions_reply.rows,
            docket: Some(&docket),
            docket_has_items: awaiting > 0,
            proposals: &proposals,
        },
        person::InboxView {
            filter,
            all,
            locale,
            aliases: aliases.as_ref(),
            verbose,
            terminal,
        },
        appointments.as_deref(),
    );
    if matches!(
        filter,
        person::InboxViewFilter::All | person::InboxViewFilter::Approvals
    ) && idle > 0
        && awaiting > 0
    {
        out.push('\n');
        out.push_str(&locale.pick(
            format!("另有 {idle} 个不活跃席位；--all 会列出。"),
            format!("{idle} inactive seat(s) hidden. Use --all to list them."),
        ));
    }
    if mark_read {
        let marks = person::unread_marks(&threads);
        if !marks.is_empty() {
            let _: serde_json::Value = daemon_call(
                paths,
                &Request::Seen {
                    committee: threads.committee.clone(),
                    marks: marks.clone(),
                },
            )
            .await?;
        }
        out.push('\n');
        out.push_str(&person::render_marked(marks.len(), locale));
    }
    if !verbose {
        out = crate::format::display_bylines(&out, aliases.as_ref(), Some(&committee));
    }
    Ok(out)
}

async fn inbox_close(
    paths: &Paths,
    thread: u64,
    committee: Option<CommitteeId>,
    reason: Option<String>,
    locale: Locale,
) -> anyhow::Result<String> {
    let committee = committee_here(committee).await?;
    let locale = match daemon_call::<ipc::Pong>(paths, &Request::Ping).await {
        Ok(pong) => pong.locale,
        Err(_) => locale,
    };
    let mut status = senate_core::StatusPayload::new(senate_core::StatusState::Archived);
    status.reason = reason;
    let posted: Posted = daemon_call(
        paths,
        &Request::Task {
            session: SessionSelector::default(),
            thread: Seq(thread),
            status,
            id: Some(EventId::new()),
            committee: Some(committee),
            agent: None,
            as_person: true,
        },
    )
    .await?;
    Ok(render_close(&posted, thread, locale))
}

pub(super) fn render_close(posted: &Posted, thread: u64, locale: Locale) -> String {
    match locale {
        Locale::Zh => format!(
            "已关闭 {} 上的 thread {}（seq {}）。",
            posted.committee, thread, posted.seq
        ),
        Locale::En => format!(
            "Closed thread {} on {} (seq {}).",
            thread, posted.committee, posted.seq
        ),
    }
}

/// Hide inactive seats while retaining the docket's open tasks.
fn drop_idle_seats(docket: &mut DocketReply) -> usize {
    let mut idle = 0;
    for page in docket.senates.iter_mut().flat_map(|s| s.pages.iter_mut()) {
        let before = page.seats.len();
        page.seats.retain(|seat| {
            senate_core::continuity::roster_active(
                if seat.connected {
                    Some(senate_core::PresenceState::Online)
                } else {
                    seat.presence
                },
                false,
                seat.paused,
            )
        });
        idle += before - page.seats.len();
    }
    idle
}

/// `senate inbox --follow`: what is addressed to the person, as it arrives.
pub(super) async fn watch(
    paths: &Paths,
    committee: Option<CommitteeId>,
    json: bool,
    output: Output,
) -> anyhow::Result<()> {
    let pong: ipc::Pong = daemon_call(paths, &Request::Ping).await?;
    let mut stream = ipc::IpcClient::connect(&paths.socket(), Duration::from_secs(1))
        .await?
        .watch(false, Duration::from_secs(5))
        .await?;
    // The daemon subscribes this connection before it answers, so from here
    // on nothing addressed to the person is missed. Said on stderr, in
    // `--json` too (stdout stays one object per line): a script that must
    // not miss anything waits for it.
    eprintln!(
        "{}",
        person::render_watching(
            committee.as_ref(),
            pong.locale,
            crate::format::Clock::for_stdout()
        )
    );
    loop {
        let Some(event) = stream.next().await? else {
            anyhow::bail!("{}", person::render_watch_closed(pong.locale));
        };
        let ipc::WatchEvent::ForPerson {
            news,
            escalated,
            text,
            ..
        } = &event
        else {
            continue;
        };
        if committee.as_ref().is_some_and(|c| c != &news.committee) {
            continue;
        }
        let line = if json {
            serde_json::to_string(&event)?
        } else {
            let markdown = crate::format::terminal_markdown();
            let text = person::render_news_with(
                news,
                *escalated,
                text,
                pong.locale,
                markdown.as_ref().map(|m| m as &dyn Fn(&str) -> String),
                crate::format::Clock::for_stdout(),
            );
            let text = if output.verbose {
                text
            } else {
                let aliases: Option<KnownAliases> =
                    daemon_call(paths, &Request::Aliases).await.ok();
                crate::format::display_bylines(&text, aliases.as_ref(), Some(&news.committee))
            };
            format!("{}\n", output.text(&text))
        };
        let mut out = std::io::stdout().lock();
        writeln!(out, "{line}")?;
        out.flush()?;
    }
}

/// `ask`, `tell` and `request`: speak as the person, and with `wait` stay
/// for the answer.
#[allow(clippy::too_many_arguments)]
pub(super) fn speak_new(
    kind: SayKind,
    to: String,
    text: Vec<String>,
    committee: Option<CommitteeId>,
    wait: Option<u64>,
    json: bool,
    output: Output,
    key: Option<String>,
) -> anyhow::Result<()> {
    let paths = Paths::from_env()?;
    let text = message_text(text)?;
    runtime(false)?.block_on(async {
        let caller = ipc::caller_session(&paths.socket()).await?;
        let committee = committee.or_else(|| caller.as_ref()?.committee.clone());
        let (committee, elsewhere) = committee_for(&paths, committee, &to, cli_locale()).await?;
        let socket = paths.socket();
        let keyed = key.is_some();
        let mut sent =
            match speak::send_as(&socket, caller.as_ref(), committee, kind, &to, text, key).await {
                Ok(sent) => sent,
                Err(e)
                    if matches!(
                        e.downcast_ref::<ipc::ClientError>(),
                        Some(ipc::ClientError::Remote(r)) if r.code == ipc::codes::WORK_UNKNOWN
                    ) =>
                {
                    let message = ipc::work_unknown(cli_locale());
                    if json {
                        print_json(&serde_json::json!({"state":"unknown","message":message}))?;
                    } else {
                        output.print(message);
                    }
                    return Err(ProgramExit(Status::Unknown as u8).into());
                }
                Err(e) => return Err(e),
            };
        if keyed {
            if json {
                let mut receipt = serde_json::to_value(&sent.posted)?;
                receipt["state"] = "created".into();
                for status in ["delivered", "taken_up", "accepted_by_requester"] {
                    receipt[status] = "unknown".into();
                }
                if let Some(info) = &sent.posted.handoff {
                    receipt["delivered"] = info.delivered.into();
                    receipt["taken_up"] = info.accepted.is_some().into();
                }
                if wait.is_none() {
                    return print_json(&receipt);
                }
                eprintln!("{receipt}");
            } else {
                output.print(&ipc::work_created(&sent.posted, kind, sent.locale));
                std::io::stdout().flush()?;
                if wait.is_none() {
                    return Ok(());
                }
            }
        }
        sent.elsewhere = elsewhere;
        let aliases = if !json && !output.verbose {
            daemon_call::<KnownAliases>(&paths, &Request::Aliases)
                .await
                .ok()
        } else {
            None
        };
        let display = |line: &str| {
            if output.verbose {
                line.to_owned()
            } else {
                senate_core::alias::display_mentions(
                    line,
                    aliases.as_ref(),
                    Some(&sent.posted.committee),
                )
            }
        };
        let Some(secs) = wait else {
            if json {
                return print_json(&sent.posted);
            }
            output.print(&display(&sent.render(false)));
            return Ok(());
        };
        if !json && !keyed {
            output.print(&display(&sent.render(true)));
            std::io::stdout().flush()?;
        }
        match speak::wait_answer(&socket, &sent, Duration::from_secs(secs)).await? {
            Some(answer) if json => {
                print_json(&serde_json::json!({ "posted": sent.posted, "answer": answer }))
            }
            Some(answer) => {
                let text = speak::render_arrival(&answer, sent.locale);
                if let Some((heading, body)) = text.split_once('\n') {
                    println!("{}\n{body}", display(heading));
                } else {
                    println!("{}", display(&text));
                }
                Ok(())
            }
            None => anyhow::bail!(speak::render_timeout(sent.posted.seq, secs, sent.locale)),
        }
    })
}

pub(super) fn close_thread(
    thread: u64,
    committee: Option<CommitteeId>,
    reason: Option<String>,
    output: Output,
) -> anyhow::Result<()> {
    let paths = Paths::from_env()?;
    let locale = BridgeConfig::locale_at(&paths.config());
    let text = runtime(false)?.block_on(inbox_close(&paths, thread, committee, reason, locale))?;
    output.print(&text);
    Ok(())
}

/// The parsed `senate inbox` command line.
pub(super) struct InboxArgs {
    pub(super) action: Option<InboxCmd>,
    pub(super) committee: Option<CommitteeId>,
    pub(super) approvals: bool,
    pub(super) threads: bool,
    pub(super) commissions: bool,
    pub(super) all: bool,
    pub(super) mark_read: bool,
    pub(super) follow: bool,
    pub(super) global: bool,
    pub(super) json: bool,
}

pub(super) fn run_inbox(args: InboxArgs, output: Output) -> anyhow::Result<()> {
    let InboxArgs {
        action,
        committee,
        approvals,
        threads,
        commissions,
        all,
        mark_read,
        follow,
        global,
        json,
    } = args;
    let verbose = output.verbose;
    if let Some(InboxCmd::Close {
        thread,
        committee,
        reason,
    }) = action
    {
        return close_thread(thread, committee, reason, output);
    }
    if follow {
        let paths = Paths::from_env()?;
        runtime(false)?.block_on(async {
            let committee = DisplayScope { global, committee }.resolve(&paths).await?;
            watch(&paths, committee, json, output).await
        })
    } else {
        let filter = if approvals {
            person::InboxViewFilter::Approvals
        } else if threads {
            person::InboxViewFilter::Threads
        } else if commissions {
            person::InboxViewFilter::Commissions
        } else {
            person::InboxViewFilter::All
        };
        let paths = Paths::from_env()?;
        let locale = BridgeConfig::locale_at(&paths.config());
        let text = runtime(false)?.block_on(inbox(
            &paths,
            committee,
            filter,
            all,
            mark_read,
            locale,
            InboxLook {
                verbose,
                terminal: output.terminal,
            },
        ))?;
        output.print(&text);
        Ok(())
    }
}

pub(super) fn run_reply(
    thread: u64,
    text: Vec<String>,
    committee: Option<CommitteeId>,
    json: bool,
    output: Output,
) -> anyhow::Result<()> {
    let verbose = output.verbose;
    let paths = Paths::from_env()?;
    let text = message_text(text)?;
    runtime(false)?.block_on(async {
        let caller = ipc::caller_session(&paths.socket()).await?;
        let committee =
            committee_here(committee.or_else(|| caller.as_ref()?.committee.clone())).await?;
        let (posted, locale) = speak::reply_as(
            &paths.socket(),
            caller.as_ref(),
            committee,
            Seq(thread),
            text,
        )
        .await?;
        if json {
            print_json(&posted)
        } else {
            let mut text = speak::render_replied(Seq(thread), &posted, locale);
            if !verbose {
                let aliases: Option<KnownAliases> =
                    daemon_call(&paths, &Request::Aliases).await.ok();
                text = senate_core::alias::display_mentions(
                    &text,
                    aliases.as_ref(),
                    Some(&posted.committee),
                );
            }
            output.print(&text);
            Ok(())
        }
    })
}

#[derive(Subcommand)]
pub(super) enum ChairAction {
    /// Refuse a waiting request and tell the sender why.
    Refuse {
        /// The receiving committee's request number.
        seq: u64,
        /// Why you cannot accept.
        reason: String,
    },
    /// Accept a delivered request by its local thread number.
    Accept {
        /// The receiving committee's request number.
        seq: u64,
    },
}

pub(super) fn run_chair_handoff(action: ChairAction, output: Output) -> anyhow::Result<()> {
    let (seq, refusal) = match action {
        ChairAction::Accept { seq } => (Seq(seq), None),
        ChairAction::Refuse { seq, reason } => (Seq(seq), Some(reason)),
    };
    let refused = refusal.is_some();
    let paths = Paths::from_env()?;
    let locale = cli_locale();
    runtime(false)?.block_on(async {
        let caller = ipc::caller_session(&paths.socket()).await?.ok_or_else(|| {
            anyhow::anyhow!(locale.pick("请使用主席会话。", "Use the chair session."))
        })?;
        let posted: Posted = daemon_call(
            &paths,
            &Request::ChairHandoff {
                refusal,
                session: caller.selector(),
                seq,
            },
        )
        .await?;
        output.print(&ipc::decided(&posted, seq, refused, locale));
        Ok(())
    })
}

#[cfg(test)]
#[test]
fn inbox_supports_unified_filters_and_close_subcommand() {
    let parsed = Cli::try_parse_from(["senate", "inbox"]).unwrap();
    assert!(matches!(
        parsed.command,
        Some(Cmd::Inbox {
            action: None,
            approvals: false,
            threads: false,
            commissions: false,
            all: false,
            ..
        })
    ));

    let approvals = Cli::try_parse_from(["senate", "inbox", "--approvals"]).unwrap();
    assert!(matches!(
        approvals.command,
        Some(Cmd::Inbox {
            approvals: true,
            threads: false,
            commissions: false,
            ..
        })
    ));

    let threads = Cli::try_parse_from(["senate", "inbox", "--threads"]).unwrap();
    assert!(matches!(
        threads.command,
        Some(Cmd::Inbox {
            approvals: false,
            threads: true,
            commissions: false,
            ..
        })
    ));

    let commissions = Cli::try_parse_from(["senate", "inbox", "--commissions"]).unwrap();
    assert!(matches!(
        commissions.command,
        Some(Cmd::Inbox {
            approvals: false,
            threads: false,
            commissions: true,
            ..
        })
    ));

    // Filter flags are mutually exclusive and conflict with --follow.
    assert!(Cli::try_parse_from(["senate", "inbox", "--approvals", "--threads"]).is_err());
    assert!(Cli::try_parse_from(["senate", "inbox", "--commissions", "--follow"]).is_err());

    let close =
        Cli::try_parse_from(["senate", "inbox", "close", "42", "--committee", "payments"]).unwrap();
    assert!(matches!(
        close.command,
        Some(Cmd::Inbox {
            action: Some(InboxCmd::Close {
                thread: 42,
                committee: Some(_),
                ..
            }),
            ..
        })
    ));

    let archive_alias = Cli::try_parse_from(["senate", "inbox", "archive", "99"]).unwrap();
    assert!(matches!(
        archive_alias.command,
        Some(Cmd::Inbox {
            action: Some(InboxCmd::Close { thread: 99, .. }),
            ..
        })
    ));
}

fn appointments_unavailable(error: &anyhow::Error) -> bool {
    matches!(error.downcast_ref::<ipc::ClientError>(), Some(ipc::ClientError::Remote(err))
        if err.code == ipc::APPOINTMENTS_OFF
            || (err.code == ipc::codes::BAD_REQUEST
                && err.message.starts_with("unreadable request: unknown variant `appointment_desk`")))
}

#[test]
fn appointment_inbox_omits_only_disabled_or_unknown_operations() {
    let remote = |msg: &str| {
        anyhow::Error::new(ipc::ClientError::Remote(ipc::IpcError::bad_request(
            msg.to_owned(),
        )))
    };
    let op = Request::AppointmentDesk {
        decision: ipc::AppointmentDecision::List,
    }
    .op();
    assert!(appointments_unavailable(&remote(&format!(
        "unreadable request: unknown variant `{op}`, expected one of `ping`"
    ))));
    assert!(!appointments_unavailable(&remote(
        "unreadable request: unknown variant `list`"
    )));
    assert!(!appointments_unavailable(&anyhow::Error::new(
        ipc::ClientError::Timeout
    )));
}
