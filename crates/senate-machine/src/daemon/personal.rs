//! The local person's desk. Never served by generic dispatch or node links.
use super::*;
use crate::ipc::PersonalRequest;
use senate_core::personal::{GrantBatch, GrantReceipt, PersonalError};
use senate_core::secretary_work::{SecretaryGrant, SecretaryWorkOp, SecretaryWorkReply};
#[cfg(target_os = "macos")]
use {crate::ipc::PersonalLine, chrono::Utc, senate_core::personal::MAX_LINES};

fn invalid(message: impl Into<String>) -> IpcError {
    IpcError::bad_request(message.into())
}

impl Front {
    fn personal_desk(&self) -> Result<&dyn PersonalDesk, IpcError> {
        let shared = self.primary();
        shared
            .personal
            .as_deref()
            .filter(|_| self.hub.is_none())
            .ok_or_else(|| {
                invalid(shared.locale.pick(
                    "此机器没有个人授权台。请在控制面本机操作。",
                    "No personal desk on this machine. Use the control plane's own terminal.",
                ))
            })
    }

    pub(super) async fn personal(
        &self,
        action: PersonalRequest,
    ) -> Result<Vec<GrantReceipt>, IpcError> {
        let desk = self.personal_desk()?;
        match action {
            PersonalRequest::View => desk.receipts().await,
            PersonalRequest::Revoke { grant } => desk.revoke(&grant).await.map(|receipt| {
                // Publish even on replay. A previous caller may have lost its reply.
                self.primary()
                    .revoke_personal_roots(&receipt.grant.committee, &receipt.root_events);
                vec![receipt]
            }),
            PersonalRequest::Issue { .. } => {
                return Err(invalid("Personal grants require local confirmation"));
            }
            PersonalRequest::Resume { batch } => {
                let saved = desk
                    .confirmed(&batch)
                    .await
                    .map_err(|e| invalid(e.to_string()))?
                    .ok_or_else(|| invalid("No such recorded confirmation"))?;
                self.check_personal(&saved).await?;
                return submit(desk, saved, true, self.primary().locale).await;
            }
        }
        .map_err(|e| invalid(e.to_string()))
    }

    // Only one published, living native session may speak for this primary,
    // and only from a host running here. Dispatch accepts no other session,
    // so a grant confirmed for one could never be used.
    pub(super) fn personal_owner(
        &self,
        secretary: &SenatorName,
        selected: Option<&str>,
    ) -> Result<kernel_process::BoundProcess, IpcError> {
        let shared = self.primary();
        let sessions = shared.store.live_sessions().map_err(internal)?;
        let mut matches = sessions.iter().filter(|s| &s.agent == secretary);
        let missing = || {
            invalid(format!(
                "{secretary} needs one verified local native session"
            ))
        };
        let session = matches.next().ok_or_else(missing)?;
        if matches.next().is_some()
            || selected.is_some_and(|id| id != session.session_id)
            || session.agent_source != AgentSource::Session
            || Shared::is_companion(session)
            || session.runtime == Runtime::Acp
            || Shared::is_managed_acp(session)
            || shared.hosts.unpublished(&session.session_id)
            || !secretary.is_session_name()
            || agent::session_name(session.runtime, &session.session_id) != *secretary
            || (session.runtime == Runtime::Claude
                && shared
                    .store
                    .hosted_native_retired(&session.session_id)
                    .map_err(internal)?
                    == Some(true))
        {
            return Err(missing());
        }
        self.hosted_actor(&session.session_id, session.runtime)?
            .filter(|p| p.live())
            .ok_or_else(|| {
                invalid(shared.locale.pick(
                    format!("秘书 {secretary} 不在本机托管会话中运行。请用 senate spawn 在控制面启动或恢复后再授权。"),
                    format!("Secretary {secretary} is not running in a session hosted on this machine. Start or restore it on the control plane with senate spawn first."),
                ))
            })
    }

    async fn check_personal(
        &self,
        batch: &GrantBatch,
    ) -> Result<Vec<kernel_process::BoundProcess>, IpcError> {
        let shared = self.primary();
        #[cfg(all(test, target_os = "macos", debug_assertions))]
        super::machines::tests::acceptance::CHECKS
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if !shared.config.personal_dispatch.enabled {
            return Err(invalid(PersonalError::Disabled.to_string()));
        }
        shared.personal_readers_ready()?;
        let me = shared.api.me().await.map_err(server_error)?;
        if !me.person_kind.is_person() || me.person != shared.config.person {
            return Err(invalid(
                "Personal grants require this machine's human owner",
            ));
        }
        let SecretaryWorkReply::Members { principal, members } = shared
            .on_secretary_work(&SessionSelector::default(), None, SecretaryWorkOp::Members)
            .await?
        else {
            return Err(invalid("Cannot verify personal appointments"));
        };
        if principal.name() != &me.person {
            return Err(invalid("Wrong secretary team"));
        }
        let mut owners = Vec::new();
        for grant in &batch.lines {
            let current = shared
                .api
                .chair(&grant.committee)
                .await
                .map_err(server_error)?;
            check_roles(
                grant,
                &me.person,
                &me.agents,
                &members,
                current.chair.as_ref(),
            )?;
            owners.push(self.personal_owner(&grant.secretary, None)?);
            shared.personal_chair_is_local(&grant.committee, &grant.chair)?;
        }
        Ok(owners)
    }
}

fn check_roles(
    grant: &SecretaryGrant,
    person: &Name,
    agents: &[SenatorName],
    members: &[SenatorName],
    chair: Option<&SenatorName>,
) -> Result<(), IpcError> {
    if grant.principal != *person
        || !members.contains(&grant.secretary)
        || !agents.contains(&grant.secretary)
    {
        return Err(invalid(format!(
            "{} must be your own appointed secretary",
            grant.secretary
        )));
    }
    if chair != Some(&grant.chair)
        || !agents.contains(&grant.chair)
        || grant.secretary == grant.chair
    {
        return Err(invalid(format!(
            "{} needs the same current chair owned by you, distinct from the secretary",
            grant.committee
        )));
    }
    Ok(())
}

async fn submit(
    desk: &dyn PersonalDesk,
    batch: GrantBatch,
    resuming: bool,
    l: Locale,
) -> Result<Vec<GrantReceipt>, IpcError> {
    let id = batch.id.clone();
    let ids: Vec<_> = batch.lines.iter().map(|g| g.id.clone()).collect();
    match desk.issue(batch).await {
        Ok(receipt) => Ok(receipt.lines),
        Err(PersonalError::Invalid(reason)) if resuming => Err(invalid(format!(
            "{id} — {}: {reason}",
            l.pick(
                "需要重新确认，原回执未变",
                "needs a new confirmation, original receipt unchanged"
            )
        ))),
        Err(PersonalError::Unknown(reason)) => {
            // A failed write or read can lose the batch reply even after a
            // prefix took effect. Read history once, never issue again here.
            if let Ok(history) = desk.receipts().await {
                let lines: Vec<_> = history.into_iter().filter(|r| r.batch == id).collect();
                if lines.iter().map(|r| &r.grant.id).eq(&ids) {
                    return Ok(lines);
                }
            }
            let unknown = l.pick("结果未知", "outcome unknown");
            let rows = ids
                .iter()
                .map(|grant| format!("{grant} — {unknown}"))
                .collect::<Vec<_>>()
                .join("\n");
            Err(invalid(format!(
                "{id} — {reason}. {}\n{rows}",
                l.pick(
                    "请查看回执，仅用原批次 ID 恢复。",
                    "Check receipts and resume only with this batch id."
                )
            )))
        }
        Err(error) => Err(invalid(error.to_string())),
    }
}

#[cfg(target_os = "macos")]
pub(super) struct Plan {
    batch: GrantBatch,
    owners: Vec<kernel_process::BoundProcess>,
}

#[cfg(target_os = "macos")]
impl Front {
    pub(super) async fn plan_personal(
        &self,
        lines: &[PersonalLine],
        sources: &[senate_core::handover::HandoverSource],
        requester: &str,
    ) -> Result<(Plan, String), IpcError> {
        self.personal_desk()?;
        let shared = self.primary();
        let policy = shared.config.personal_dispatch;
        if !policy.enabled {
            return Err(invalid(PersonalError::Disabled.to_string()));
        }
        let now = Utc::now();
        let mut batch = GrantBatch {
            sources: sources.to_vec(),
            id: EventId::new(),
            confirmed_at: now,
            lines: vec![],
            seen: BTreeMap::new(),
        };
        let mut scopes = BTreeSet::new();
        if lines.is_empty() {
            return Err(invalid("Name at least one grant"));
        }
        for line in lines.iter().take(MAX_LINES) {
            if line.expires_at <= now
                || line.expires_at > now + chrono::TimeDelta::days(policy.max_days.into())
                || line.max_requests == 0
                || line.max_requests > policy.max_requests
                || line.max_children > policy.max_children
                || !scopes.insert((&line.committee, &line.secretary))
            {
                return Err(invalid(
                    "Check grant expiry, quotas and duplicate secretary/committee pairs",
                ));
            }
            if !batch.seen.contains_key(&line.committee) {
                let at = self.personal_desk()?.position(&line.committee).await;
                let at = at.map_err(|e| invalid(e.to_string()))?;
                batch.seen.insert(line.committee.clone(), at);
            }
            let chair = shared
                .api
                .chair(&line.committee)
                .await
                .map_err(server_error)?
                .chair
                .ok_or_else(|| invalid("No current chair"))?;
            batch.lines.push(SecretaryGrant {
                id: EventId::new(),
                principal: shared.config.person.clone(),
                secretary: line.secretary.clone(),
                chair,
                committee: line.committee.clone(),
                expires_at: line.expires_at,
                max_requests: line.max_requests,
                max_children: line.max_children,
            });
        }
        let machine = crate::remote::local_machine_name(&Paths::new(&shared.home));
        let mut context = requester.to_string();
        if !sources.is_empty() {
            let mut sessions = shared.session_rows(false, None).await?;
            self.merge_node_sessions(&mut sessions, false);
            for (index, source) in sources.iter().enumerate() {
                if !source.session.is_session_name()
                    || sources[..index].contains(source)
                    || sessions
                        .rows
                        .iter()
                        .any(|row| row.primary == source.session)
                    || batch.lines.iter().any(|g| g.secretary == source.session)
                {
                    return Err(invalid(
                        "Expected a unique outside session / 请指定唯一的外部会话",
                    ));
                }
                let mut matches = sessions
                    .local_rows
                    .iter()
                    .filter(|r| r.primary == source.session);
                let row = matches
                    .next()
                    .filter(|r| {
                        matches.next().is_none()
                            && r.machine.as_deref().unwrap_or(self.machines.local())
                                == source.machine
                            && agent::session_name(r.runtime, &r.session_id) == source.session
                    })
                    .ok_or_else(|| {
                        invalid("Unknown or ambiguous outside session / 未知或不唯一的外部会话")
                    })?;
                context.push_str(&format!(
                    "\n{} {:?} / {} / {:?}",
                    shared.locale.pick("交办来源", "Handover source"),
                    source.machine,
                    source.session,
                    row.dir
                ));
            }
        }
        let table = confirmation(&batch, lines.len(), &machine, &context, shared.locale)?;
        let owners = self.check_personal(&batch).await?;
        Ok((Plan { batch, owners }, table))
    }
    pub(super) async fn issue_personal(
        &self,
        mut plan: Plan,
    ) -> Result<Vec<GrantReceipt>, IpcError> {
        plan.batch.confirmed_at = Utc::now();
        let desk = self.personal_desk()?;
        if self.check_personal(&plan.batch).await? != plan.owners
            || plan.batch.lines.iter().any(|g| g.expires_at <= Utc::now())
        {
            return Err(invalid(
                "Personal grant expired or session changed during confirmation",
            ));
        }
        submit(desk, plan.batch, false, self.primary().locale).await
    }
}

#[cfg(target_os = "macos")]
fn confirmation(
    batch: &GrantBatch,
    total: usize,
    machine: &str,
    requester: &str,
    l: Locale,
) -> Result<String, IpcError> {
    use std::fmt::Write;
    let mut rows = String::new();
    let mut shown = 0;
    let (mut roots, mut children) = (0u64, 0u64);
    for g in &batch.lines {
        roots += u64::from(g.max_requests);
        children += u64::from(g.max_requests) * u64::from(g.max_children);
        let _ = writeln!(
            rows,
            "{} · {} | {} | {} | {} | {} | {} | {}",
            g.id,
            g.principal,
            g.secretary,
            g.committee,
            g.chair,
            g.expires_at.to_rfc3339(),
            g.max_requests,
            g.max_children
        );
        let table=format!("{} {} ({requester})\n{} {machine}\n{}\n{}\n{rows}{} {} · {} {roots} · {} {children}",
            l.pick("确认个人派单授权","Confirm personal dispatch grants"),batch.id,
            l.pick("秘书与主席均由本机托管：","Secretaries and chairs hosted on this machine:"),
            l.pick("逐行生效，失败即停。不含合并、推送、发布、生产部署或扩权。","Lines take effect independently. Stop on failure. Excludes merging, pushing, releasing, production deployment and wider permissions."),
            l.pick("授权 ID · 本人 | 秘书 | 委员会 | 主席 | 到期 | 根额度 | 每根子额度","Grant ID · person | secretary | committee | chair | expiry | roots | children per root"),
            l.pick("总行数","Total lines"),shown+1,l.pick("根请求","roots"),l.pick("子请求上限","maximum children"));
        if table.len() > crate::app_confirmation::HELPER_LIMIT {
            break;
        }
        shown += 1;
        if shown == total {
            return Ok(table);
        }
    }
    Err(invalid(l.pick(
        format!("拒绝确认：只能完整显示 {shown}/{total} 行。"),
        format!("Confirmation refused. Only {shown}/{total} lines fit in full."),
    )))
}

#[cfg(all(test, target_os = "macos", debug_assertions))]
mod tests {
    use super::*;
    use senate_core::personal::{
        BatchReceipt, DispatchIntent, DispatchReceipt, DispatchRecord, PersonalReply, ReplyDelivery,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct Desk(Mutex<Vec<GrantBatch>>);

    #[async_trait::async_trait]
    impl PersonalDesk for Desk {
        async fn position(&self, _: &CommitteeId) -> Result<senate_core::Seq, PersonalError> {
            Ok(senate_core::Seq(7))
        }
        fn reader_blocker(&self) -> Option<&'static str> {
            None
        }
        async fn issue(&self, batch: GrantBatch) -> Result<BatchReceipt, PersonalError> {
            lock(&self.0).push(batch);
            Err(PersonalError::Unknown("lost reply".into()))
        }
        async fn confirmed(&self, id: &EventId) -> Result<Option<GrantBatch>, PersonalError> {
            Ok(lock(&self.0).iter().find(|b| &b.id == id).cloned())
        }
        async fn receipts(&self) -> Result<Vec<GrantReceipt>, PersonalError> {
            Err(PersonalError::Unknown("store unavailable".into()))
        }
        async fn revoke(&self, id: &EventId) -> Result<GrantReceipt, PersonalError> {
            let batch = lock(&self.0)[0].clone();
            assert_eq!(id, &batch.lines[0].id);
            Ok(GrantReceipt {
                sources: vec![],
                batch: batch.id.clone(),
                grant: batch.lines[0].clone(),
                line: senate_core::personal::LineState::Revoked { at: Utc::now() },
                standing: senate_core::personal::Standing::Revoked,
                bound: 2,
                submitted: 2,
                root_events: vec![EventId::derived(1, "a"), EventId::derived(1, "b")],
            })
        }
        async fn dispatched(&self) -> Result<Vec<DispatchRecord>, PersonalError> {
            unreachable!()
        }
        async fn replies(&self, _: &[SenatorName]) -> Result<Vec<PersonalReply>, PersonalError> {
            unreachable!()
        }
        async fn claim_reply(
            &self,
            _: &PersonalReply,
            _: Option<&CommitteeId>,
        ) -> Result<Option<Box<dyn ReplyDelivery>>, PersonalError> {
            unreachable!()
        }
        async fn dispatch(
            &self,
            _: &SenatorName,
            _: DispatchIntent,
            _: Arc<dyn senate_core::personal::DispatchCheck>,
        ) -> Result<DispatchReceipt, PersonalError> {
            unreachable!()
        }
    }

    fn line() -> PersonalLine {
        PersonalLine {
            committee: "ops".parse().expect("fixture committee"),
            secretary: "codex-local".parse().expect("fixture secretary"),
            expires_at: Utc::now() + chrono::TimeDelta::days(1),
            max_requests: 3,
            max_children: 2,
        }
    }

    #[test]
    fn personal_confirmation_covers_all_terms_and_refuses_a_cut_table() {
        let mut batch = GrantBatch {
            sources: vec![],
            id: EventId::new(),
            confirmed_at: Utc::now(),
            lines: vec![],
            seen: BTreeMap::new(),
        };
        for committee in ["ops", "dev"] {
            batch.lines.push(SecretaryGrant {
                id: EventId::new(),
                principal: "alice".parse().unwrap(),
                secretary: line().secretary,
                chair: "lead".parse().unwrap(),
                committee: committee.parse().unwrap(),
                expires_at: line().expires_at,
                max_requests: 3,
                max_children: if committee == "ops" { 2 } else { 0 },
            });
        }
        for (l, totals) in [
            (
                Locale::En,
                vec![
                    "Total lines 2",
                    "roots 6",
                    "maximum children 6",
                    "wider permissions",
                    "hosted on this machine: studio",
                ],
            ),
            (
                Locale::Zh,
                vec![
                    "总行数 2",
                    "根请求 6",
                    "子请求上限 6",
                    "扩权",
                    "本机托管： studio",
                ],
            ),
        ] {
            let table = confirmation(&batch, 2, "studio", "local", l).unwrap();
            for term in totals {
                assert!(table.contains(term), "{table}");
            }
            for g in &batch.lines {
                assert!(table.contains(&format!(
                    "{} · alice | codex-local | {} | lead | {} | 3 | {}",
                    g.id,
                    g.committee,
                    g.expires_at.to_rfc3339(),
                    g.max_children
                )));
            }
            let one = &batch.lines[0];
            let room = 4096
                - confirmation(
                    &GrantBatch {
                        lines: vec![one.clone()],
                        ..batch.clone()
                    },
                    1,
                    "studio",
                    "",
                    l,
                )
                .unwrap()
                .len();
            assert!(
                confirmation(&batch, 2, "studio", &"a".repeat(room), l)
                    .unwrap_err()
                    .message
                    .contains("1/2")
            );
        }
    }

    #[tokio::test]
    async fn personal_revoke_publishes_every_root_before_reply_even_on_replay() {
        let home = tempfile::tempdir().unwrap();
        let grant = SecretaryGrant {
            id: EventId::new(),
            principal: "alice".parse().unwrap(),
            committee: line().committee,
            chair: "lead".parse().unwrap(),
            secretary: line().secretary,
            expires_at: line().expires_at,
            max_requests: 3,
            max_children: 0,
        };
        let action = PersonalRequest::Revoke {
            grant: grant.id.clone(),
        };
        let desk = Arc::new(Desk(Mutex::new(vec![GrantBatch {
            sources: vec![],
            id: EventId::new(),
            confirmed_at: Utc::now(),
            lines: vec![grant],
            seen: BTreeMap::new(),
        }])));
        let front =
            machines::tests::test_front_configured(home.path(), "studio", None, |common, _| {
                common.personal = Some(desk)
            })
            .await;
        let mut changes = lock(&front.primary().seat_revocations).subscribe();
        for _ in 0..2 {
            let receipt = front.personal(action.clone()).await.unwrap().remove(0);
            for root in receipt.root_events {
                let (committee, batch::GrantChange::Revoked(event)) = changes.try_recv().unwrap()
                else {
                    panic!("expected revocation")
                };
                assert_eq!(committee, receipt.grant.committee);
                assert_eq!(event, root);
            }
        }
    }

    #[tokio::test]
    async fn personal_rechecks_after_display_and_resumes_the_original_batch() {
        let home = tempfile::tempdir().unwrap();
        senate_keystore::keychain::use_fake();
        let change = Arc::new(AtomicUsize::new(0));
        let state = change.clone();
        let transport: crate::client::LocalTransport = Arc::new(move |req| {
            let mode = state.load(Ordering::SeqCst);
            Box::pin(async move {
                let value = match req.url().path() {
                    "/v1/me" => {
                        serde_json::json!({"person":"alice","agents":["codex-local","lead","other"],"epoch":"test"})
                    }
                    "/v1/committees/ops/chair" => {
                        serde_json::json!({"committee":"ops","chair":if mode==1{"other"}else{"lead"}})
                    }
                    _ => {
                        serde_json::json!({"result":"members","principal":"alice","members":if mode==2{vec![]}else{vec!["codex-local"]}})
                    }
                };
                Ok(http::Response::builder()
                    .status(200)
                    .header("content-type", "application/json")
                    .body(reqwest::Body::from(value.to_string()))
                    .map_err(std::io::Error::other)?
                    .into())
            })
        });
        let desk = Arc::new(Desk::default());
        let front = machines::tests::test_front_configured(
            home.path(),
            "studio",
            Some(transport),
            |common, config| {
                config.token.clear();
                config.personal_dispatch.enabled = true;
                common.personal = Some(desk.clone());
            },
        )
        .await;
        // The no-listener fallback reads system pairings even with a
        // temporary HOME. Bind the fixture's own isolated authority.
        let (service, _listener) = crate::remote::Service::for_test(&home.path().join("remote"))
            .await
            .unwrap();
        front.publish_remote(service);
        let roster = || {
            *lock(&front.primary().senate) = Some((
                SenatePath::top("studio".parse().unwrap()).unwrap(),
                People::new([front.primary().config.person.clone()]),
            ));
        };
        let store = &front.primary().store;
        let native = SessionUpsert {
            session_id: "local".into(),
            cwd: home.path().into(),
            git_root: None,
            branch: None,
            inferred_committee: None,
            socket: None,
            token: None,
            claude_pid: None,
            transcript_path: None,
            ancestor_pids: vec![],
            runtime: Runtime::Codex,
            agent: line().secretary,
            agent_source: AgentSource::Session,
        };
        store.upsert_session(&native).unwrap();
        assert!(front.personal_owner(&line().secretary, None).is_err());
        let process = kernel_process::inspect(std::process::id()).unwrap();
        let owner = kernel_process::BoundProcess::capture(process.identity).unwrap();
        store.claim_native_process("local", &owner, false).unwrap();
        assert!(
            front
                .plan_personal(&[line()], &[], "fixture")
                .await
                .is_err()
        );
        roster();
        let refused = async || match front.plan_personal(&[line()], &[], "fixture").await {
            Ok(_) => panic!("offered a grant nobody could use"),
            Err(error) => error.message,
        };
        // Verified, live and appointed, but no host here runs it, so its
        // dispatches would all be refused.
        assert!(refused().await.contains("not running in a session hosted"));
        let host = EventId::new();
        let ops = line().committee;
        store
            .register_hosted_session(
                &native,
                &host,
                &ops,
                crate::state::HostedRegistration {
                    review_mode: None,
                    cursor: None,
                    model: &Default::default(),
                    private_codex: true,
                    project: Default::default(),
                },
            )
            .unwrap();
        let cx = home.path().join("cx").join(host.to_string());
        std::fs::create_dir_all(&cx).unwrap();
        std::fs::write(cx.join("owner"), serde_json::to_vec(&owner).unwrap()).unwrap();
        // The chair must be hosted here too, as every dispatch requires.
        assert!(refused().await.contains("requires chair lead hosted"));
        let (_, _, chair_lock) = intake::tests::hosted_session(
            home.path(),
            front.primary(),
            &"lead".parse().unwrap(),
            &ops,
        )
        .unwrap();
        let outside = senate_core::handover::HandoverSource {
            machine: front.machines.local().to_owned(),
            session: "codex-external".parse().unwrap(),
        };
        assert!(
            front
                .plan_personal(&[line()], std::slice::from_ref(&outside), "fixture")
                .await
                .is_err()
        );
        let external = SessionUpsert {
            session_id: "external".into(),
            agent: outside.session.clone(),
            ..native.clone()
        };
        store.upsert_session(&external).unwrap();
        let (plan, table) = front
            .plan_personal(&[line()], std::slice::from_ref(&outside), "fixture")
            .await
            .unwrap();
        assert_eq!(
            plan.batch.sources.as_slice(),
            std::slice::from_ref(&outside)
        );
        assert!(
            table.contains("codex-external")
                && table.contains(&outside.machine)
                && table.contains(&home.path().display().to_string())
        );
        for mode in [1, 2, 3, 0] {
            let lines = vec![line()];
            let request = Request::Personal(PersonalRequest::Issue {
                sources: vec![],
                lines: lines.clone(),
            });
            let wire = serde_json::to_string(&request).unwrap();
            assert_eq!(serde_json::from_str::<Request>(&wire).unwrap(), request);
            assert!(approval_guard::always_requires_touch(&request));
            assert!(crate::app_confirmation::required(&request));
            assert!(crate::app_confirmation::fixture_requires_confirmation(
                &request
            ));
            assert!(managed_acp::refusal(&request).is_some());
            let (plan, table) = front.plan_personal(&lines, &[], "fixture").await.unwrap();
            let queue = &front.app_confirmations;
            assert_eq!(queue.pending_fixture(), 0);
            let mut ticket = queue.enqueue(request, &table).unwrap();
            change.store(mode, Ordering::SeqCst);
            if mode == 3 {
                *lock(&front.primary().senate) = None;
            }
            assert_eq!(queue.answer_fixture(true), Some((true, table)));
            assert!((&mut ticket.reply).await.unwrap().is_some());
            let id = plan.batch.id.clone();
            let terms = plan.batch.lines.clone();
            let err = front.issue_personal(plan).await.unwrap_err();
            change.store(0, Ordering::SeqCst);
            roster();
            if mode != 0 {
                assert!(lock(&desk.0).is_empty());
            } else {
                assert!(err.message.contains(&id.to_string()));
                assert!(err.message.contains(&terms[0].id.to_string()));
                *lock(&front.primary().senate) = None;
                assert!(
                    front
                        .personal(PersonalRequest::Resume { batch: id.clone() })
                        .await
                        .unwrap_err()
                        .message
                        .contains("roster")
                );
                roster();
                front
                    .personal(PersonalRequest::Resume { batch: id })
                    .await
                    .unwrap_err();
                let attempts = lock(&desk.0);
                assert_eq!(attempts.len(), 2);
                assert_eq!(attempts[0].lines, terms);
                assert_eq!(attempts[0].seen[&line().committee], senate_core::Seq(7));
                assert_eq!(attempts[0], attempts[1]);
            }
        }
        // The chair's host stops while the person reads the table.
        let (plan, _) = front
            .plan_personal(&[line()], &[], "fixture")
            .await
            .unwrap();
        drop(chair_lock);
        let refused = front.issue_personal(plan).await.unwrap_err();
        assert!(refused.message.contains("requires chair lead hosted"));
        assert_eq!(lock(&desk.0).len(), 2);
    }
}
