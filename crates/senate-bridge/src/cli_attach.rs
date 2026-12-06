//! `senate attach`, `senate watch`, and interactive session pickers.

use super::*;

#[derive(clap::Args)]
pub(super) struct WatchArgs {
    #[arg(long, help = cli_help::locale().pick("显示已停止的会话。", "Include stopped sessions."))]
    all: bool,
    #[arg(long, add = ArgValueCandidates::new(completion::committees),
          help = cli_help::locale().pick("仅查看这些委员会（可重复）。", "Limit committees (repeatable)."))]
    committee: Vec<CommitteeId>,
    #[arg(long, add = ArgValueCandidates::new(remote_cli::complete_machines),
          help = cli_help::locale().pick("查看已配对机器上的会话。", "Watch sessions on a paired machine."))]
    machine: Option<Name>,
}

pub(super) fn watch_tiles(
    mut rows: Vec<ipc::SessionRow>,
    desk: &[SenatorName],
    approvals: Option<ipc::ApprovalsReply>,
    committees: &[CommitteeId],
    verbose: bool,
    locale: Locale,
) -> Vec<crate::host::view::Session> {
    use crate::daemon::default_secretary::{ALIAS, COMMITTEE};
    use crate::host::view::{Approval, Session, State};
    // Pin the designated office seat, or the first locally hosted desk worker.
    let pinned = rows
        .iter()
        .find(|row| {
            desk.contains(&row.primary)
                && row
                    .committee
                    .as_ref()
                    .is_some_and(|c| c.as_str() == COMMITTEE)
                && row.alias.as_ref().is_some_and(|a| a.as_str() == ALIAS)
        })
        .or_else(|| {
            desk.iter()
                .find_map(|name| rows.iter().find(|r| &r.primary == name))
        })
        .map(|row| row.session_id.clone());
    rows.retain(|row| {
        Some(&row.session_id) == pinned.as_ref()
            || committees.is_empty()
            || row
                .committee
                .as_ref()
                .is_some_and(|c| committees.contains(c))
    });
    rows.sort_by(|a, b| {
        a.committee
            .cmp(&b.committee)
            .then_with(|| b.chair.cmp(&a.chair))
    });
    rows.into_iter()
        .map(|row| {
            let state = if row.paused {
                State::Paused
            } else if !row.is_running() {
                State::Stopped
            } else if row.working || row.delivery.activity == Some(ipc::SessionActivity::Active) {
                State::Working
            } else if row.delivery.activity == Some(ipc::SessionActivity::Idle) {
                State::Idle
            } else {
                State::Running
            };
            let approval = approvals
                .as_ref()
                .and_then(|a| a.approvals.iter().find(|a| a.session_id == row.session_id))
                .map(|a| Approval::Request {
                    id: a.id.clone(),
                    summary: crate::host_approval::tool_label(&a.summary),
                })
                .or_else(|| {
                    row.prompt
                        .clone()
                        .filter(|p| !p.screen)
                        .map(Approval::Hosted)
                });
            let label = row.label();
            let name = if !verbose && row.alias.is_some() {
                label.clone()
            } else {
                row.display_name(verbose)
            };
            let chair = if row.chair {
                locale.pick("[主席] ", "[chair] ")
            } else {
                ""
            };
            Session {
                title: format!(
                    "{chair}{name} · {} · {} · {}",
                    row.runtime.as_str(),
                    row.model.label(),
                    state.label(locale)
                ),
                attention_tier: row.attention_tier,
                attention_since: row.attention_since,
                alias: label,
                pinned: pinned.as_ref() == Some(&row.session_id),
                attached: row.is_running() && row.attached,
                secretary: desk.contains(&row.primary),
                primary: row.primary.to_string(),
                committee: row.committee.map(|c| c.to_string()).unwrap_or_default(),
                runtime: row.runtime.as_str().into(),
                state,
                chair: row.chair,
                approval,
                key: row.session_id,
                tty: row.tty,
            }
        })
        .collect()
}

#[test]
fn watch_tiles_group_each_committee_with_its_chair_first() {
    let row = |committee: &str, alias: &str, chair: bool| {
        serde_json::from_value::<crate::ipc::SessionRow>(serde_json::json!({
            "host_id": senate_core::EventId::new(),
            "session_id": format!("session-{committee}-{alias}"),
            "primary": alias,
            "alias": alias,
            "committee": committee,
            "chair": chair,
            "runtime": "claude",
            "state": "running",
            "dir": "/fixture",
            "tty": "/fixture/tty"
        }))
        .expect("hosted session row")
    };
    let tiles = watch_tiles(
        vec![
            row("west", "builder", false),
            row("east", "builder", false),
            row("west", "lead", true),
            row("east", "lead", true),
        ],
        &[],
        None,
        &[],
        false,
        Locale::En,
    );
    let labels: Vec<_> = tiles.iter().map(|tile| tile.alias.as_str()).collect();
    assert_eq!(
        labels,
        ["east::lead", "east::builder", "west::lead", "west::builder"]
    );
    assert!(tiles[0].title.starts_with("[chair] "));
    assert!(tiles[2].title.starts_with("[chair] "));
    assert!(!tiles[1].title.starts_with("[chair] "));

    let mut secretary = row("office", "secretary", false);
    secretary.state = ipc::HostState::Stopped;
    let desk = [secretary.primary.clone()];
    let committee = [CommitteeId::new("west").unwrap()];
    let rows = vec![secretary, row("west", "lead", true)];
    let tiles = watch_tiles(rows.clone(), &desk, None, &committee, false, Locale::En);
    assert!(
        tiles
            .iter()
            .any(|s| s.secretary && s.pinned && s.state == crate::host::view::State::Stopped)
    );
    let no_appointment = watch_tiles(rows, &[], None, &committee, false, Locale::En);
    assert_eq!(no_appointment.len(), 1);
    assert!(!no_appointment[0].pinned);
    // `--committee west` leaves the other committees out.
    let west = [CommitteeId::new("west").expect("committee")];
    let only: Vec<_> = watch_tiles(
        vec![
            row("west", "builder", false),
            row("east", "builder", false),
            row("west", "lead", true),
        ],
        &[],
        None,
        &west,
        false,
        Locale::En,
    )
    .into_iter()
    .map(|tile| tile.alias)
    .collect();
    assert_eq!(only, ["west::lead", "west::builder"]);
}

#[test]
fn watch_inventory_preserves_paused_and_stopped_for_live_filtering() {
    let row = |alias: &str, state: &str, paused: bool| {
        serde_json::from_value::<crate::ipc::SessionRow>(serde_json::json!({
            "host_id": senate_core::EventId::new(),
            "session_id": format!("session-{alias}"),
            "primary": alias,
            "alias": alias,
            "committee": "west",
            "runtime": "claude",
            "state": state,
            "paused": paused,
            "dir": "/fixture",
            "tty": "/fixture/tty"
        }))
        .expect("hosted session row")
    };
    let rows = || {
        vec![
            row("running", "running", false),
            row("paused", "stopped", true),
            row("stopped", "stopped", false),
        ]
    };
    let tiles = watch_tiles(rows(), &[], None, &[], false, Locale::En);
    assert_eq!(
        tiles.iter().map(|s| s.state).collect::<Vec<_>>(),
        [
            crate::host::view::State::Running,
            crate::host::view::State::Paused,
            crate::host::view::State::Stopped
        ]
    );
}

/// Return the picker choice's native session, including paused and stopped rows.
pub(super) fn pick_attach_session() -> anyhow::Result<Option<ipc::AttachTarget>> {
    let paths = Paths::from_env()?;
    let rt = runtime(false)?;
    let reply = rt.block_on(attach_choices(&paths))?;
    anyhow::ensure!(
        !reply.rows.is_empty(),
        "{}",
        cli_locale().pick(
            "没有托管会话；用 `senate spawn` 启动一个。",
            "no hosted sessions; use senate spawn to start one",
        )
    );
    require_picker_terminal("senate attach", &reply.rows, false)?;
    let locale = BridgeConfig::locale_at(&paths.config());
    let chosen = rt.block_on(crate::host::pick_in(
        &session_choices(&reply.rows, locale),
        locale.pick("要连接到哪个会话？", "Attach to which session?"),
        locale,
    ))?;
    Ok(chosen
        .and_then(|primary| reply.rows.into_iter().find(|row| row.primary == primary))
        .map(|row| ipc::AttachTarget::Session {
            session_id: row.session_id,
        }))
}

pub(super) async fn attach_choices(paths: &Paths) -> anyhow::Result<ipc::SessionsReply> {
    Ok(ipc::request(
        &paths.socket(),
        &Request::AttachChoices,
        Duration::from_secs(1),
        Duration::from_secs(2),
    )
    .await?)
}

/// `senate attach` refused: another terminal holds the session. It names
/// that terminal (its device, and when someone last typed in it), says the
/// terminal now rings and flashes its title, and what to do.
fn attached_elsewhere(
    name: &str,
    tty: Option<&str>,
    typed_secs_ago: Option<u64>,
    locale: Locale,
) -> String {
    let device = tty.map(|t| t.trim_start_matches("/dev/").to_owned());
    let typed = typed_secs_ago.map(crate::sessions::short);
    let details = match (device, typed, locale) {
        (Some(d), Some(t), Locale::Zh) => format!("（{d}，{t}前有人输入）"),
        (Some(d), Some(t), Locale::En) => format!(" ({d}, last typed {t} ago)"),
        (Some(d), None, Locale::Zh) => format!("（{d}）"),
        (Some(d), None, Locale::En) => format!(" ({d})"),
        (None, Some(t), Locale::Zh) => format!("（{t}前有人输入）"),
        (None, Some(t), Locale::En) => format!(" (last typed {t} ago)"),
        (None, None, _) => String::new(),
    };
    match locale {
        Locale::Zh => format!(
            "{name} 已经在另一个终端里打开{details}；那个终端现在会响铃，标题闪烁「Senate: this terminal」。在那里按 Ctrl-] 断开，或用 `senate attach {name} --read-only` 在这里旁观。"
        ),
        Locale::En => format!(
            "{name} is already attached in another terminal{details}; that terminal now rings and shows \
             \"Senate: this terminal\" in its title. Detach it there with Ctrl-], or watch it here with \
             `senate attach {name} --read-only`."
        ),
    }
}

/// The picker's lines for `rows`, each named as `senate session list` names
/// it (its alias, or the short senator name), its committee leading the
/// rest of the line.
pub(super) fn session_choices(
    rows: &[ipc::SessionRow],
    locale: Locale,
) -> Vec<crate::host::Choice> {
    rows.iter()
        .map(|row| {
            let mut choice = crate::host::Choice::of_row_in(row, locale);
            choice.label = row.display_name(false);
            if let Some(committee) = &row.committee
                && !choice.label.contains("::")
            {
                choice.detail = format!("{committee} · {}", choice.detail);
            }
            choice
        })
        .collect()
}

/// `--attach` on spawn, restore or replace: refused before anything starts
/// when there is no terminal to attach, saying how to open it later.
pub(super) fn require_attach_terminal() -> anyhow::Result<()> {
    anyhow::ensure!(
        on_a_terminal(),
        "{}",
        cli_locale().pick(
            "--attach 需要 stdin 和 stdout 都是终端。去掉 --attach，之后在终端里用 `senate attach <名字>` 打开它。",
            "--attach needs a terminal on stdin and stdout. Leave it out, then open the session \
             from a terminal with `senate attach <name>`.",
        )
    );
    Ok(())
}

/// Before a list to choose from: without a terminal, say which sessions
/// `command` could take and how to name one.
pub(super) fn require_picker_terminal(
    command: &str,
    rows: &[ipc::SessionRow],
    all_flag: bool,
) -> anyhow::Result<()> {
    if on_a_terminal() {
        return Ok(());
    }
    anyhow::bail!("{}", picker_refusal(command, rows, all_flag, cli_locale()))
}

fn picker_refusal(
    command: &str,
    rows: &[ipc::SessionRow],
    all_flag: bool,
    locale: Locale,
) -> String {
    let names: Vec<String> = rows.iter().map(|row| row.display_name(false)).collect();
    let example = names.first().map_or("<name>", String::as_str);
    let all = if all_flag {
        locale.pick("（或 --all）", " (or --all)")
    } else {
        ""
    };
    let list = names.join(", ");
    match locale {
        Locale::Zh => format!(
            "不给名字时，`{command}` 在终端里列出会话供选择，而这里没有终端。请写出名字：`{command} {example}`{all}。可选：{list}。"
        ),
        Locale::En => format!(
            "Without a name, `{command}` lets you choose from a list, which needs a terminal. \
             Name one instead: `{command} {example}`{all}. To choose from: {list}."
        ),
    }
}

pub(super) async fn attach_launched(
    paths: &Paths,
    session_id: String,
    label: &str,
) -> anyhow::Result<()> {
    let info: ipc::AttachInfo = daemon_call(
        paths,
        &Request::AttachInfo {
            target: ipc::AttachTarget::Session { session_id },
        },
    )
    .await?;
    let tty = info
        .tty
        .context("the session launched but its terminal is no longer running")?;
    crate::host::attach(&tty, paths, label).await
}

pub(super) async fn attach_target(
    paths: &Paths,
    target: ipc::AttachTarget,
    label: Option<String>,
    read_only: bool,
) -> anyhow::Result<()> {
    use crate::host::diagnostics::{AttemptId, Trace};
    use std::io::Write as _;
    let trace = Trace::new(paths, AttemptId::new(), "client");
    let selector = match &target {
        ipc::AttachTarget::Senator { senator } => senator.to_string(),
        ipc::AttachTarget::Session { session_id } => session_id.clone(),
    };
    let info: ipc::AttachInfo = ipc::request(
        &paths.socket(),
        &Request::AttachInfo { target },
        Duration::from_secs(1),
        Duration::from_secs(6),
    )
    .await
    .inspect_err(|error| {
        if !read_only {
            let category = match error {
                ipc::ClientError::Connect { .. } => "daemon_unreachable",
                ipc::ClientError::Timeout => "target_lookup_timeout",
                _ => "target_lookup_failed",
            };
            trace.event(
                "failed",
                serde_json::json!({"category": category, "stage": "target_lookup"}),
            );
        }
    })
    .with_context(|| format!("look up terminal for {selector}"))?;
    let label = label.unwrap_or_else(|| info.primary.to_string());
    if let Some(tty) = info.tty {
        if read_only {
            return crate::host::view::watch_one(crate::host::view::Session {
                title: label.clone(),
                key: label.clone(),
                alias: label,
                attached: false,
                tty,
                ..Default::default()
            })
            .await;
        }
        return match crate::host::attach_local(&tty, &label, trace).await {
            Err(error) if error.downcast_ref::<crate::host::Busy>().is_some() => {
                let rows: ipc::SessionsReply = daemon_call(paths, &Request::Sessions).await?;
                let row = rows.rows.iter().find(|r| r.session_id == info.session_id);
                let name = row.map_or_else(|| label.clone(), ipc::SessionRow::label);
                Err(anyhow::anyhow!(
                    "{}",
                    attached_elsewhere(
                        &name,
                        row.and_then(|r| r.viewer_tty.as_deref()),
                        row.and_then(|r| r.typed_secs_ago),
                        BridgeConfig::locale_at(&paths.config()),
                    )
                ))
            }
            other => other,
        };
    }
    anyhow::ensure!(
        !read_only,
        "{label}'s terminal is not running; use senate attach {label} to bring it back"
    );
    require_terminal(
        "senate attach",
        cli_locale().pick(
            "在终端里运行它；`senate session list` 不需要终端也能显示它的状态。",
            "Run it in a terminal; `senate session list` shows its state without one.",
        ),
    )?;
    let senator = AliasName::bare(info.primary);
    let locale = BridgeConfig::locale_at(&paths.config());
    let action = if info.paused {
        locale.pick(
            format!("正在恢复暂停的 {label}…"),
            format!("Resuming {label}…"),
        )
    } else {
        locale.pick(
            format!("正在重新打开 {label}…"),
            format!("Restoring {label}…"),
        )
    };
    eprintln!("{action}");
    let native = if info.paused {
        let reply: ipc::ResumeReply = ipc::request(
            &paths.socket(),
            &Request::Resume { senator },
            Duration::from_secs(1),
            REPLACE_TIMEOUT,
        )
        .await?;
        reply
            .session_id
            .context("the daemon did not return the resumed session ID")?
    } else {
        let reply: SpawnReply = ipc::request(
            &paths.socket(),
            &Request::Restore {
                senator,
                session: SessionSelector::default(),
                model: ipc::HostedModel::default(),
            },
            Duration::from_secs(1),
            crate::host::REQUEST_TIMEOUT,
        )
        .await?;
        if let Some(warning) = &reply.model_warning {
            eprintln!("{warning}");
        }
        reply.session_id
    };
    std::io::stdout().flush()?;
    attach_launched(paths, native, &label).await
}

pub(super) fn run_watch(
    WatchArgs {
        all,
        machine,
        committee,
    }: WatchArgs,
    output: Output,
) -> anyhow::Result<()> {
    let paths = Paths::from_env()?;
    let locale = BridgeConfig::locale_at(&paths.config());
    let rt = runtime(false)?;
    let bound = rt
        .block_on(binding::committee_here(
            &paths,
            None,
            &Settings::load(&paths.config()),
        ))
        .ok();
    let bound = bound
        .filter(|bound| committee.is_empty() || committee.contains(bound))
        .or_else(|| committee.first().cloned());
    if let Some(machine) = machine {
        return rt.block_on(remote_cli::watch(
            &paths,
            machine,
            all,
            committee,
            bound,
            output.verbose,
        ));
    }
    rt.block_on(crate::host::view::watch_all(&paths, all, bound, || {
        let paths = paths.clone();
        let committee = committee.clone();
        Box::pin(async move { hosted_sessions(&paths, &committee, output.verbose, locale).await })
    }))
}

pub(super) fn run_attach(
    machine: Option<Name>,
    senator: Option<String>,
    session: Option<String>,
    read_only: bool,
) -> anyhow::Result<()> {
    let paths = Paths::from_env()?;
    if let Some(machine) = machine {
        use remote_cli::AttachSelector;
        let target = if let Some(written) = senator {
            session_role::resolve(&paths, &written, Some(&machine))?
                .map_or(AttachSelector::Name(written), |holder| {
                    AttachSelector::Role(holder.candidates)
                })
        } else {
            AttachSelector::Name(session.context("remote attach needs a session name")?)
        };
        return runtime(false)?.block_on(remote_cli::attach(&paths, &machine, target, read_only));
    }
    let (target, label) = match (session, senator) {
        (Some(session_id), _) => (ipc::AttachTarget::Session { session_id }, None),
        (None, Some(name)) => {
            let target = match session_role::resolve(&paths, &name, None)? {
                Some(holder) => ipc::AttachTarget::Session {
                    session_id: holder
                        .session_id
                        .context("the role has no local hosted session")?,
                },
                None => {
                    let senator = pick_alias(name.parse()?).map_err(|error| {
                        if matches!(
                            error.downcast_ref::<ipc::ClientError>(),
                            Some(ipc::ClientError::Timeout)
                        ) {
                            let hint = cli_locale().pick(
                                "请重试，或用 `senate attach --session <会话 ID>` 直接打开已知会话。",
                                "Retry, or use `senate attach --session <session-id>` if you know the session ID.",
                            );
                            anyhow::anyhow!("{}\n  {hint}", describe_error(&error))
                        } else {
                            error
                        }
                    })?;
                    ipc::AttachTarget::Senator { senator }
                }
            };
            (target, Some(name))
        }
        (None, None) => match pick_attach_session()? {
            Some(target) => (target, None),
            None => return Ok(()),
        },
    };
    runtime(false)?.block_on(attach_target(&paths, target, label, read_only))
}

#[cfg(test)]
#[test]
fn a_list_without_a_terminal_names_the_command_and_the_sessions() {
    use crate::ipc::HostState;
    use crate::sessions::tests::row;
    let rows = [
        row("claude-1", Some("reviewer"), HostState::Running),
        row("codex-2", Some("builder"), HostState::Running),
    ];
    let en = picker_refusal("senate session resume", &rows, true, Locale::En);
    assert!(
        en.contains("`senate session resume reviewer` (or --all)")
            && en.contains("To choose from: reviewer, builder.")
            && !en.contains("attach"),
        "{en}"
    );
    let attach = picker_refusal("senate attach", &rows, false, Locale::En);
    assert!(
        attach.contains("`senate attach reviewer`.") && !attach.contains("--all"),
        "{attach}"
    );
    let zh = picker_refusal("senate session pause", &rows, true, Locale::Zh);
    assert!(
        zh.contains("`senate session pause reviewer`（或 --all）"),
        "{zh}"
    );
}

#[cfg(test)]
#[test]
fn the_picker_names_sessions_as_the_list_does() {
    use crate::ipc::HostState;
    use crate::sessions::tests::row;
    let named = row("claude-1", Some("reviewer"), HostState::Running);
    let unnamed = row(
        "claude-5bde5f64-db8f-4881-bd49-7c2dd8107ed3",
        None,
        HostState::Stopped,
    );
    let choices = session_choices(&[named.clone(), unnamed.clone()], Locale::En);
    assert_eq!(choices[0].label, named.display_name(false));
    assert_eq!(choices[0].label, "reviewer");
    assert!(
        choices[0].detail.starts_with("refund-v2 · codex · running"),
        "{:?}",
        choices[0]
    );
    assert_eq!(choices[1].label, "claude-5bde5f64");
    assert!(choices[1].dim);
    assert_eq!(choices[1].primary, unnamed.primary);
}

#[cfg(test)]
#[test]
fn an_attach_held_elsewhere_says_where_and_what_to_do() {
    assert_eq!(
        attached_elsewhere("alpha::main", Some("/dev/ttys012"), Some(18), Locale::En),
        "alpha::main is already attached in another terminal (ttys012, last typed 18s ago); \
         that terminal now rings and shows \"Senate: this terminal\" in its title. Detach it there \
         with Ctrl-], or watch it here with `senate attach alpha::main --read-only`."
    );
    assert!(
        attached_elsewhere("alpha::main", None, None, Locale::En)
            .starts_with("alpha::main is already attached in another terminal; ")
    );
    assert!(
        attached_elsewhere("alpha::main", Some("/dev/ttys3"), None, Locale::Zh)
            .contains("alpha::main 已经在另一个终端里打开（ttys3）")
    );
}
