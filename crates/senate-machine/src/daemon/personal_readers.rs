//! A snapshot immediately before each new personal write. This does not
//! lock out a reconnect while the server commits. Always check again on retry.
use super::*;
use senate_core::api::ChairInfo;

pub(super) struct LegacyReader<'a>(&'a std::sync::atomic::AtomicUsize);

impl Drop for LegacyReader<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Front {
    pub(super) fn legacy_reader(&self) -> LegacyReader<'_> {
        let count = &self.primary().machines.legacy_clients;
        count.fetch_add(1, Ordering::SeqCst);
        LegacyReader(count)
    }

    pub(crate) fn requires_appointed_reader(&self) -> bool {
        self.primary()
            .machines
            .require_appointed
            .load(Ordering::SeqCst)
    }

    pub(super) async fn chair_review(&self) -> Result<Vec<ChairInfo>, IpcError> {
        let shared = self.primary();
        let me = shared.verified_me().await?;
        if self.hub.is_some()
            || !me.office.is_some_and(|o| {
                o.speaker.name().name() == &me.person && o.kind == senate_core::SenatorKind::Person
            })
        {
            return Err(IpcError::bad_request(
                "Local Speaker only / 仅本机议长可操作",
            ));
        }
        let mut list = Vec::new();
        for committee in me.committees {
            list.push(shared.api.chair(&committee).await.map_err(server_error)?);
        }
        list.sort_by(|a, b| a.committee.cmp(&b.committee));
        Ok(list)
    }

    // Reachable only after operator identity and presence verification.
    pub(super) async fn confirmed_chair_action(&self, request: &Request) -> Option<Reply> {
        match request {
            Request::Personal(ipc::PersonalRequest::EnableChairs { reviewed }) => {
                Some(wrap(self.enable_chairs(reviewed).await))
            }
            Request::SetChair {
                session,
                committee: Some(c),
                senator,
            } if *session == SessionSelector::default() && self.requires_appointed_reader() => {
                let _guard = self.primary().chair_change(c).await;
                Some(wrap(
                    self.primary().appoint_confirmed(c, senator.clone()).await,
                ))
            }
            _ => None,
        }
    }

    async fn enable_chairs(&self, reviewed: &[ChairInfo]) -> Result<Vec<CommitteeId>, IpcError> {
        let shared = self.primary();
        let desk = shared
            .personal
            .as_ref()
            .ok_or_else(|| IpcError::bad_request("Local desk required / 需要本机议长台"))?;
        let current = self.chair_review().await?;
        if current
            .iter()
            .map(|c| &c.committee)
            .ne(reviewed.iter().map(|c| &c.committee))
        {
            return Err(IpcError::bad_request(
                "Chair list changed. Review again / 主席清单有变，请重新确认",
            ));
        }
        // Close admission before inspecting registered readers. On cancellation
        // during persistence keep admission closed until restart.
        let gate = &shared.machines.require_appointed;
        if gate.swap(true, Ordering::SeqCst) {
            return Err(IpcError::bad_request("Already enabled / 已启用"));
        }
        if let Err(e) = shared.personal_readers_ready() {
            gate.store(false, Ordering::SeqCst);
            return Err(e);
        }
        desk.enable_appointed_authority()
            .await
            .map_err(|e| IpcError::bad_request(e.to_string()))?;
        let mut skipped = Vec::new();
        for info in reviewed {
            if info.source == Some(senate_core::chair::ChairSource::Set)
                && let Some(chair) = &info.chair
            {
                let _guard = shared.chair_change(&info.committee).await;
                if !shared
                    .verified_chair_info(&info.committee)
                    .await
                    .is_ok_and(|now| &now == info)
                    || shared
                        .appoint_confirmed(&info.committee, chair.clone())
                        .await
                        .is_err()
                {
                    skipped.push(info.committee.clone());
                }
            }
        }
        Ok(skipped)
    }
}

impl Shared {
    pub(crate) async fn chair_change(
        &self,
        committee: &CommitteeId,
    ) -> tokio::sync::OwnedMutexGuard<()> {
        self.chair_changes.enter(committee).await
    }

    /// Caller holds chair_change and has verified the Speaker's decision.
    pub(crate) async fn appoint_confirmed(
        &self,
        committee: &CommitteeId,
        chair: SenatorName,
    ) -> Result<ChairInfo, IpcError> {
        let desk = self
            .personal
            .as_ref()
            .ok_or_else(|| IpcError::bad_request("Local desk required / 需要本机议长台"))?;
        let info = match desk.appoint_chair(committee, chair.clone()).await {
            Ok(info) => info,
            Err(error) => {
                // Never repeat an uncertain write. Recover a lost reply only
                // when the intended appointment is actually current.
                let info = self.verified_chair_info(committee).await?;
                if !info.appointment().is_some_and(|term| {
                    term.chair == chair && term.by.name() == &self.config.person
                }) {
                    return Err(IpcError::bad_request(error.to_string()));
                }
                info
            }
        };
        self.note_chair(&info);
        Ok(info)
    }
}

impl Shared {
    pub(crate) fn personal_readers_ready(&self) -> Result<(), IpcError> {
        let blocked = |reason: &str| {
            IpcError::new(
                codes::BAD_REQUEST,
                format!(
                    "Personal write blocked: {reason}. Upgrade and reconnect all paired readers or revoke unused pairings. Remove unverified external access before retrying."
                ),
            )
        };
        if self.machines.require_appointed.load(Ordering::SeqCst)
            && self.machines.legacy_clients.load(Ordering::SeqCst) > 0
        {
            return Err(blocked(ipc::OLD_CHAIR_READER));
        }
        if !self.config.token.is_empty() {
            return Err(blocked("configured bearer token"));
        }
        let desk = self
            .personal
            .as_ref()
            .ok_or_else(|| blocked("no local control plane"))?;
        if let Some(reason) = desk.reader_blocker() {
            return Err(blocked(reason));
        }
        if self
            .observe
            .as_ref()
            .is_some_and(|registry| !registry.list().is_empty())
        {
            return Err(blocked("active observer grants"));
        }
        if self.uplink.is_some() || !lock(&self.children).is_empty() {
            return Err(blocked("uplink or child Senate"));
        }
        let people = lock(&self.senate);
        if !people
            .as_ref()
            .is_some_and(|(_, known)| known == &People::new([self.config.person.clone()]))
        {
            return Err(blocked("unverified roster or other principals"));
        }
        drop(people);
        if !self.config.a2a_secretaries.is_empty()
            || !self.config.managed.a2a_senators.is_empty()
            || !self.config.managed.acp_senators.is_empty()
            || !lock(&self.server_managed).is_empty()
        {
            return Err(blocked("configured A2A or ACP seats"));
        }
        let devices = match self.remote.get() {
            Some(service) => service
                .personal_devices(self.machines.require_appointed.load(Ordering::SeqCst))
                .map_err(|reason| blocked(&reason))?,
            None => {
                // Listener startup is asynchronous and it can be disabled
                // while the administrator still has paired devices on record.
                let profile = crate::remote::authority_for(&Paths::new(&self.home))
                    .and_then(|store| store.read())
                    .map_err(|_| blocked("cannot verify remote pairings"))?;
                if !profile
                    .live_devices(chrono::Utc::now().timestamp())
                    .is_empty()
                {
                    return Err(blocked("paired devices without an active listener"));
                }
                Vec::new()
            }
        };
        self.machines
            .check_personal_nodes(&devices)
            .map_err(|reason| blocked(&reason))
    }
}
