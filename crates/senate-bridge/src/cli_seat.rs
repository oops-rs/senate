//! `senate seat grant` / `senate seat revoke` / `senate seat grants`: manage
//! seat owner collaborator grants ([`senate_core::SeatGrant`]) from the
//! person's own terminal. Granting requires the person's local confirmation
//! (Touch ID or the Senate app); revoking requires local operator proof. The
//! daemon refuses both from an agent's process tree (`NOT_A_PERSON`) and from
//! paired remote devices, and the server checks ownership, primary seat name,
//! grantee and bounds again before storing the note.

use chrono::{DateTime, Utc};
use clap::Subcommand;
use senate_core::alias::{AliasMatch, AliasName, KnownAliases};
use senate_core::{
    CommitteeId, DEFAULT_GRANT_DAYS, EventId, Locale, MAX_GRANT_DAYS, Name, SeatGrantRecord,
    SeatGrantStatus, SeatGrantsPage, SenatorName, max_grant_ttl,
};

use super::{BridgeConfig, Classified, Status, cli_help, daemon_call, print_json, runtime};
use crate::Paths;
use crate::ipc::{Posted, Request};

#[derive(Subcommand)]
pub(super) enum SeatCmd {
    #[command(
        about = cli_help::locale().pick(
            "授予协作者直接向你的某个 agent 席位发起 request 的权限（默认 30 天，上限 90 天；--expires never 永久授权）。",
            "Grant a collaborator permission to send requests directly to one of your agent seats (default 30d, max 90d; --expires never for permanent)."
        ),
        after_help = "Examples:\n  senate seat grant senate codex-01a2 --to bob\n  senate seat grant senate main --to bob --include-agents --expires 14d\n  senate seat grant senate main --to bob --include-agents --expires never\n  senate seat grant senate codex-01a2 --to bob --note 'release week'"
    )]
    Grant {
        #[arg(help = cli_help::locale().pick("委员会。", "The committee."))]
        committee: CommitteeId,
        #[arg(help = cli_help::locale().pick("目标席位主名（或该委员会上的别名，会自动解析为主名）。", "Target agent seat primary name (or its alias on this committee, resolved to primary)."))]
        target_seat: AliasName,
        #[arg(long = "to", value_name = "GRANTEE", help = cli_help::locale().pick("被授权协作者的 handle（必须是真人）。", "Collaborator handle receiving the grant (must be a person)."))]
        to: Name,
        #[arg(long = "include-agents", help = cli_help::locale().pick("同时允许被授权人名下的 agent 使用该授权。", "Also allow agents owned by the grantee to use this grant."))]
        include_agents: bool,
        #[arg(long = "expires", value_name = "DUR", help = cli_help::locale().pick("有效期（默认 30d，上限 90d；如 7d、24h、RFC 3339 时间，或 never/permanent 表示永久）。", "Lifetime (default 30d, max 90d; e.g. 7d, 24h, RFC 3339 timestamp, or never/permanent for no expiry)."))]
        expires: Option<String>,
        #[arg(long, help = cli_help::locale().pick("可选备注，记入日志。", "Optional note recorded in the committee log."))]
        note: Option<String>,
    },
    #[command(
        about = cli_help::locale().pick(
            "撤销席位授权（席位负责人或被授权人本人均可撤销）。",
            "Revoke a seat grant (seat owner or grantee)."
        ),
        after_help = "Examples:\n  senate seat revoke senate 01JZ0000000000000000000000\n  senate seat revoke senate 01JZ0000000000000000000000 --reason 'done'"
    )]
    Revoke {
        #[arg(help = cli_help::locale().pick("委员会。", "The committee."))]
        committee: CommitteeId,
        #[arg(help = cli_help::locale().pick("授权的 grant_id（授权 note 的事件 id）。", "Grant ID (the grant note's event ID)."))]
        grant_id: EventId,
        #[arg(long, help = cli_help::locale().pick("可选撤销原因。", "Optional revocation reason."))]
        reason: Option<String>,
    },
    #[command(
        about = cli_help::locale().pick(
            "列出委员会上的席位授权（有效、已过期、已撤销）。",
            "List seat grants on a committee (active, expired, revoked)."
        ),
        after_help = "Examples:\n  senate seat grants senate\n  senate seat grants senate --json"
    )]
    Grants {
        #[arg(help = cli_help::locale().pick("委员会。", "The committee."))]
        committee: CommitteeId,
        #[arg(long, help = cli_help::locale().pick("输出 JSON。", "Print JSON."))]
        json: bool,
    },
}

/// Resolve an optional expiry string (default `30d`, hard max `90d`, or
/// `never` / `permanent` for a non-expiring grant) relative to `now`.
pub(super) fn expires_at(
    text: Option<&str>,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<DateTime<Utc>>> {
    let at = match text.map(str::trim).filter(|s| !s.is_empty()) {
        None => now + chrono::Duration::days(DEFAULT_GRANT_DAYS),
        Some(raw) if raw.eq_ignore_ascii_case("never") || raw.eq_ignore_ascii_case("permanent") => {
            return Ok(None);
        }
        Some(raw) => match DateTime::parse_from_rfc3339(raw) {
            Ok(ts) => ts.with_timezone(&Utc),
            Err(_) => {
                let d = crate::cleanup::parse_duration(raw).map_err(anyhow::Error::msg)?;
                now + chrono::Duration::from_std(d)?
            }
        },
    };
    anyhow::ensure!(at > now, "the expiry must be in the future");
    anyhow::ensure!(
        at - now <= max_grant_ttl(),
        "the expiry exceeds the maximum lifetime of {MAX_GRANT_DAYS} days"
    );
    Ok(Some(at))
}

/// Resolve `written` on `committee` to a primary [`SenatorName`]. Returns the
/// primary name and the alias if it was resolved from one.
pub(super) fn resolve_target_seat(
    committee: &CommitteeId,
    written: &AliasName,
    known: &KnownAliases,
) -> anyhow::Result<(SenatorName, Option<SenatorName>)> {
    if let Some(prefix) = &written.committee
        && prefix != committee
    {
        return Err(Classified::error(
            Status::Usage,
            format!("seat `{written}` belongs to committee `{prefix}`, not `{committee}`"),
        ));
    }
    let scoped = AliasName {
        committee: Some(committee.clone()),
        alias: written.alias.clone(),
    };
    match known.resolve(&scoped, Some(committee)) {
        AliasMatch::One(primary) => {
            let alias = (primary != written.alias).then(|| written.alias.clone());
            Ok((primary, alias))
        }
        AliasMatch::Ambiguous {
            own: Some(primary), ..
        } => {
            let alias = (primary != written.alias).then(|| written.alias.clone());
            Ok((primary, alias))
        }
        AliasMatch::Ambiguous {
            own: None,
            candidates,
        } => {
            let list = candidates
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            Err(Classified::error(
                Status::NotFound,
                format!(
                    "`{}` is ambiguous; name the primary seat id ({list})",
                    written.alias
                ),
            ))
        }
        AliasMatch::NotAlias => Ok((written.alias.clone(), None)),
    }
}

/// Build the IPC request for `grant` / `revoke` given the resolved primary seat
/// name (for `grant`) and `now`.
pub(super) fn build_request(
    cmd: SeatCmd,
    resolved_target: Option<SenatorName>,
    now: DateTime<Utc>,
) -> anyhow::Result<Request> {
    Ok(match cmd {
        SeatCmd::Grant {
            committee,
            target_seat,
            to,
            include_agents,
            expires,
            note,
        } => {
            let target_seat = resolved_target.unwrap_or(target_seat.alias);
            let expires_at = expires_at(expires.as_deref(), now)?;
            Request::SeatGrant {
                committee,
                target_seat,
                grantee: to,
                include_their_agents: include_agents,
                expires_at,
                note,
                id: EventId::new(),
            }
        }
        SeatCmd::Revoke {
            committee,
            grant_id,
            reason,
        } => Request::SeatGrantRevoke {
            committee,
            grant_id,
            reason,
            id: EventId::new(),
        },
        SeatCmd::Grants { committee, .. } => Request::SeatGrants { committee },
    })
}

/// Format the confirmation message printed after `grant` or `revoke` lands.
pub(super) fn said(
    request: &Request,
    posted: &Posted,
    from_alias: Option<&SenatorName>,
    l: Locale,
) -> String {
    let again = if posted.duplicate {
        l.pick(
            "（已存在，未重复写入）",
            " (already there; not written again)",
        )
    } else {
        ""
    };
    match request {
        Request::SeatGrant {
            committee,
            target_seat,
            grantee,
            include_their_agents,
            expires_at,
            note,
            id,
        } => {
            let at = match expires_at {
                Some(ts) => ts.format("%Y-%m-%d %H:%M:%S UTC").to_string(),
                None => l.pick("永久（不过期）", "never (permanent)").to_owned(),
            };
            let seq = posted.seq;
            let alias_note = from_alias
                .map(|a| {
                    l.pick(
                        format!("（由别名 {a} 解析）"),
                        format!(" (resolved from alias {a})"),
                    )
                })
                .unwrap_or_default();
            let scope = if *include_their_agents {
                l.pick("本人及其名下 agent", "person and their agents")
            } else {
                l.pick("仅本人", "person only")
            };
            let note_line = note
                .as_deref()
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .map(|n| match l {
                    Locale::Zh => format!("\n  备注: {n}"),
                    Locale::En => format!("\n  note: {n}"),
                })
                .unwrap_or_default();
            match l {
                Locale::Zh => format!(
                    "已在 {committee} 授予席位协作者权限{again}\n  grant_id: {id}\n  seq: {seq}\n  席位主名: [senator::{target_seat}]{alias_note}\n  被授权人: [senator::{grantee}]（{scope}）\n  过期时间: {at}{note_line}\n撤销：senate seat revoke {committee} {id}"
                ),
                Locale::En => format!(
                    "Granted collaborator access on {committee}{again}\n  grant_id: {id}\n  seq: {seq}\n  target_seat (primary): [senator::{target_seat}]{alias_note}\n  grantee: [senator::{grantee}] ({scope})\n  expires: {at}{note_line}\nTo revoke: senate seat revoke {committee} {id}"
                ),
            }
        }
        Request::SeatGrantRevoke {
            committee,
            grant_id,
            ..
        } => {
            let seq = posted.seq;
            match l {
                Locale::Zh => format!(
                    "已撤销 {committee} 上的席位授权 {grant_id}{again}\n  seq: {seq}\n后续新请求将不再跳过审批。"
                ),
                Locale::En => format!(
                    "Revoked seat grant {grant_id} on {committee}{again}\n  seq: {seq}\nFuture requests will no longer bypass approval."
                ),
            }
        }
        _ => String::new(),
    }
}

/// Format `senate seat grants <committee>` cleanly, grouping active, expired,
/// and revoked grants.
pub(super) fn render_grants(
    page: &SeatGrantsPage,
    known: Option<&KnownAliases>,
    now: DateTime<Utc>,
    l: Locale,
) -> String {
    if page.grants.is_empty() {
        return match l {
            Locale::Zh => format!("{} 上没有席位授权。", page.committee),
            Locale::En => format!("No seat grants on {}.", page.committee),
        };
    }
    let mut active: Vec<&SeatGrantRecord> = Vec::new();
    let mut expired: Vec<&SeatGrantRecord> = Vec::new();
    let mut revoked: Vec<&SeatGrantRecord> = Vec::new();
    for record in &page.grants {
        match record.status(now) {
            SeatGrantStatus::Active => active.push(record),
            SeatGrantStatus::Expired => expired.push(record),
            SeatGrantStatus::Revoked => revoked.push(record),
        }
    }
    let mut lines = Vec::new();
    for (status, group) in [
        (SeatGrantStatus::Active, active),
        (SeatGrantStatus::Expired, expired),
        (SeatGrantStatus::Revoked, revoked),
    ] {
        if group.is_empty() {
            continue;
        }
        lines.push(format!("{} ({}):", status.label(l), group.len()));
        for r in group {
            let g = &r.grant;
            let alias = known
                .and_then(|k| k.alias_of(&page.committee, &g.target_seat))
                .map(|a| format!(" ({a})"))
                .unwrap_or_default();
            let agents = if g.include_their_agents {
                l.pick(" +agents", " +agents")
            } else {
                ""
            };
            let exp = match g.expires_at {
                Some(ts) => format!("exp {}", ts.format("%Y-%m-%d %H:%M UTC")),
                None => l.pick("永久", "exp never").to_owned(),
            };
            let mut line = format!(
                "  {}  [{}]  [senator::{}]{alias}  {} -> {}{agents}  {exp}",
                r.grant_id,
                status.wire(),
                g.target_seat,
                g.granted_by,
                g.grantee,
            );
            if let Some(note) = &g.note {
                line.push_str(&format!("  note: {note}"));
            }
            if let Some(rev) = &r.revoked {
                let at = rev.ts.format("%Y-%m-%d %H:%M UTC");
                match &rev.reason {
                    Some(reason) => {
                        line.push_str(&format!("  revoked by {} at {at} ({reason})", rev.by))
                    }
                    None => line.push_str(&format!("  revoked by {} at {at}", rev.by)),
                }
            }
            lines.push(line);
        }
    }
    lines.join("\n")
}

pub(super) fn run(cmd: SeatCmd) -> anyhow::Result<()> {
    let paths = Paths::from_env()?;
    let locale = BridgeConfig::locale_at(&paths.config());
    let rt = runtime(false)?;
    match cmd {
        SeatCmd::Grants { committee, json } => {
            let page: SeatGrantsPage =
                rt.block_on(daemon_call(&paths, &Request::SeatGrants { committee }))?;
            if json {
                return print_json(&page);
            }
            let known: Option<KnownAliases> =
                rt.block_on(daemon_call(&paths, &Request::Aliases)).ok();
            println!(
                "{}",
                render_grants(&page, known.as_ref(), Utc::now(), locale)
            );
            Ok(())
        }
        SeatCmd::Grant {
            committee,
            target_seat,
            to,
            include_agents,
            expires,
            note,
        } => {
            let known: KnownAliases = rt.block_on(daemon_call(&paths, &Request::Aliases))?;
            let (primary, alias) = resolve_target_seat(&committee, &target_seat, &known)?;
            let req = build_request(
                SeatCmd::Grant {
                    committee,
                    target_seat,
                    to,
                    include_agents,
                    expires,
                    note,
                },
                Some(primary),
                Utc::now(),
            )?;
            let posted: Posted = rt.block_on(daemon_call(&paths, &req))?;
            println!("{}", said(&req, &posted, alias.as_ref(), locale));
            Ok(())
        }
        SeatCmd::Revoke {
            committee,
            grant_id,
            reason,
        } => {
            let req = build_request(
                SeatCmd::Revoke {
                    committee,
                    grant_id,
                    reason,
                },
                None,
                Utc::now(),
            )?;
            let posted: Posted = rt.block_on(daemon_call(&paths, &req))?;
            println!("{}", said(&req, &posted, None, locale));
            Ok(())
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::super::{Cli, Cmd};
    use super::*;
    use clap::Parser;
    use senate_core::{SeatGrant, SeatGrantRevokedInfo, Seq};

    fn parse(args: &[&str], now: DateTime<Utc>) -> anyhow::Result<Request> {
        let cli = Cli::try_parse_from(args)?;
        let Some(Cmd::Seat { action }) = cli.command else {
            anyhow::bail!("not a seat command");
        };
        build_request(action, None, now)
    }

    #[test]
    fn grant_defaults_to_30d_and_enforces_90d_cap() {
        let now = Utc::now();
        let r = parse(
            &[
                "senate",
                "seat",
                "grant",
                "senate",
                "codex-01a2",
                "--to",
                "bob",
            ],
            now,
        )
        .unwrap();
        let Request::SeatGrant {
            committee,
            target_seat,
            grantee,
            include_their_agents,
            expires_at,
            note,
            ..
        } = r
        else {
            panic!("{r:?}");
        };
        assert_eq!(committee.as_str(), "senate");
        assert_eq!(target_seat.as_str(), "codex-01a2");
        assert_eq!(grantee.as_str(), "bob");
        assert!(!include_their_agents);
        assert_eq!(note, None);
        assert_eq!(expires_at, Some(now + chrono::Duration::days(30)));

        // Exactly 90d succeeds; 91d or past fails.
        assert!(
            parse(
                &[
                    "senate",
                    "seat",
                    "grant",
                    "senate",
                    "codex-01a2",
                    "--to",
                    "bob",
                    "--include-agents",
                    "--expires",
                    "90d",
                    "--note",
                    "sprint",
                ],
                now,
            )
            .is_ok()
        );
        assert!(
            parse(
                &[
                    "senate",
                    "seat",
                    "grant",
                    "senate",
                    "codex-01a2",
                    "--to",
                    "bob",
                    "--expires",
                    "91d",
                ],
                now,
            )
            .is_err()
        );
        assert!(
            parse(
                &[
                    "senate",
                    "seat",
                    "grant",
                    "senate",
                    "codex-01a2",
                    "--to",
                    "bob",
                    "--expires",
                    "2020-01-01T00:00:00Z",
                ],
                now,
            )
            .is_err()
        );
        // Explicit --expires never / permanent (case-insensitive) produces None.
        for kw in ["never", "NEVER", "permanent", "Permanent"] {
            let perm = parse(
                &[
                    "senate",
                    "seat",
                    "grant",
                    "senate",
                    "codex-01a2",
                    "--to",
                    "bob",
                    "--expires",
                    kw,
                ],
                now,
            )
            .unwrap();
            let Request::SeatGrant { expires_at, .. } = &perm else {
                panic!("{perm:?}");
            };
            assert_eq!(*expires_at, None, "keyword {kw}");
            let posted: Posted = serde_json::from_value(serde_json::json!({
                "committee": "senate", "seq": 12, "to": [], "thread": null, "duplicate": false
            }))
            .unwrap();
            assert!(said(&perm, &posted, None, Locale::Zh).contains("永久"));
            assert!(said(&perm, &posted, None, Locale::En).contains("never"));
        }
    }

    #[test]
    fn resolves_alias_to_primary_and_renders_active_expired_revoked_grants() {
        let committee: CommitteeId = "senate".parse().unwrap();
        let mut table = senate_core::alias::CommitteeAliases::new();
        table
            .set(
                &committee,
                "main".parse().unwrap(),
                "codex-01a2".parse().unwrap(),
            )
            .unwrap();
        let known = KnownAliases::Scoped(table);
        let (primary, alias) =
            resolve_target_seat(&committee, &"main".parse().unwrap(), &known).unwrap();
        assert_eq!(primary.as_str(), "codex-01a2");
        assert_eq!(alias.as_ref().map(SenatorName::as_str), Some("main"));

        // Mismatched committee prefix is rejected.
        assert!(resolve_target_seat(&committee, &"other::main".parse().unwrap(), &known).is_err());

        let now = Utc::now();
        let make = |seq: u64, expires_at: Option<DateTime<Utc>>, revoked| SeatGrantRecord {
            grant_id: EventId::new(),
            seq: Seq(seq),
            issued_at: now - chrono::Duration::days(1),
            grant: SeatGrant {
                committee: committee.clone(),
                target_seat: primary.clone(),
                granted_by: Name::new("alice").unwrap(),
                grantee: Name::new("bob").unwrap(),
                include_their_agents: seq == 1,
                expires_at,
                note: (seq == 1).then(|| "pair".into()),
            },
            revoked,
        };
        let page = SeatGrantsPage {
            committee: committee.clone(),
            head: Seq(10),
            grants: vec![
                make(1, Some(now + chrono::Duration::days(10)), None),
                make(4, None, None),
                make(2, Some(now - chrono::Duration::hours(1)), None),
                make(
                    3,
                    Some(now + chrono::Duration::days(10)),
                    Some(SeatGrantRevokedInfo {
                        by: Name::new("bob").unwrap(),
                        seq: Seq(9),
                        ts: now,
                        reason: Some("done".into()),
                    }),
                ),
            ],
        };
        for l in [Locale::En, Locale::Zh] {
            let rendered = render_grants(&page, Some(&known), now, l);
            assert!(rendered.contains("[active]"), "{rendered}");
            assert!(rendered.contains("[expired]"), "{rendered}");
            assert!(rendered.contains("[revoked]"), "{rendered}");
            assert!(rendered.contains("codex-01a2"), "{rendered}");
            assert!(rendered.contains("(main)"), "{rendered}");
            assert!(rendered.contains("revoked by bob"), "{rendered}");
            assert!(rendered.contains(l.pick("永久", "exp never")), "{rendered}");
        }
    }

    #[test]
    fn revoke_and_grants_parse_cleanly() {
        let now = Utc::now();
        let gid = EventId::new();
        let rev = parse(
            &[
                "senate",
                "seat",
                "revoke",
                "senate",
                &gid.to_string(),
                "--reason",
                "finished",
            ],
            now,
        )
        .unwrap();
        let posted: Posted = serde_json::from_value(serde_json::json!({
            "committee": "senate", "seq": 55, "to": [], "thread": null, "duplicate": false
        }))
        .unwrap();
        for l in [Locale::En, Locale::Zh] {
            let text = said(&rev, &posted, None, l);
            assert!(
                text.contains(&gid.to_string()) && text.contains("55"),
                "{text}"
            );
        }
        let list = parse(&["senate", "seat", "grants", "senate"], now).unwrap();
        assert!(
            matches!(list, Request::SeatGrants { committee } if committee.as_str() == "senate")
        );
    }
}
