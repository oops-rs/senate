//! A snapshot immediately before each new personal write. This does not
//! lock out a reconnect while the server commits. Always check again on retry.
use super::*;
use senate_core::api::{AppointChair, AppointedChair, Me};

fn scope(me: &Me) -> String {
    format!("{}:{}:{}", me.senate, me.person, me.epoch)
}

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

    pub(super) async fn chair_review(&self) -> Result<ipc::ChairReview, IpcError> {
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
        let mut joints = shared.api.joints().await.map_err(server_error)?;
        joints.retain(|j| j.status == senate_core::joint::JointStatus::Active);
        joints.sort_by(|a, b| a.joint.mandate.name.cmp(&b.joint.mandate.name));
        Ok(ipc::ChairReview {
            enabled: me.appointed_authority,
            chairs: list,
            joints,
        })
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
                Some(wrap(self.primary().appoint_current(c, senator, None).await))
            }
            _ => None,
        }
    }

    async fn enable_chairs(
        &self,
        reviewed: &ipc::ChairReview,
    ) -> Result<Vec<CommitteeId>, IpcError> {
        let shared = self.primary();
        let desk = shared
            .personal
            .as_ref()
            .ok_or_else(|| IpcError::bad_request("Local desk required / 需要本机议长台"))?;
        let current = self.chair_review().await?;
        if current.joints != reviewed.joints
            || current
                .chairs
                .iter()
                .map(|c| &c.committee)
                .ne(reviewed.chairs.iter().map(|c| &c.committee))
        {
            return Err(IpcError::bad_request(
                "Chair list changed. Review again / 主席清单有变，请重新确认",
            ));
        }
        let me = shared.verified_me().await?;
        let scope = scope(&me);
        let changes: Vec<_> = reviewed
            .chairs
            .iter()
            .filter(|info| info.source == Some(senate_core::ChairSource::Set))
            .filter_map(|info| {
                Some(AppointChair {
                    id: EventId::new(),
                    committee: info.committee.clone(),
                    senator: info.chair.clone()?,
                    acted_by: None,
                    expected: Some(info.state()),
                })
            })
            .collect();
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
        if let Err(e) = shared.store.save_chair_rollout(&scope, &changes) {
            gate.store(false, Ordering::SeqCst);
            return Err(internal(e));
        }
        if let Err(e) = desk.enable_appointed_authority().await
            && !shared.verified_me().await?.appointed_authority
        {
            shared
                .store
                .finish_chair_rollout(&scope)
                .map_err(internal)?;
            gate.store(false, Ordering::SeqCst);
            return Err(IpcError::bad_request(e.to_string()));
        }
        shared.resume_chair_rollout(&scope).await
    }
}

impl Shared {
    pub(super) async fn recover_chair_rollout(&self, me: &Me) -> Result<(), IpcError> {
        if me.appointed_authority && self.personal.is_some() {
            for committee in self.resume_chair_rollout(&scope(me)).await? {
                tracing::warn!(%committee,"Skipped changed or refused chair / 已跳过变更或被拒绝的主席");
            }
        }
        Ok(())
    }

    async fn resume_chair_rollout(&self, scope: &str) -> Result<Vec<CommitteeId>, IpcError> {
        let mut skipped = vec![];
        let Some(changes) = self.store.chair_rollout(scope).map_err(internal)? else {
            return Ok(skipped);
        };
        for change in changes {
            let c = change.committee.clone();
            let _guard = self.chair_change(&c).await;
            let now = self.verified_chair_info(&c).await?;
            if now.appointments.iter().any(|a| a.id == change.id) {
                continue;
            }
            if now.source != Some(senate_core::ChairSource::Set)
                || Some(now.state()) != change.expected
            {
                skipped.push(c);
                continue;
            }
            let id = change.id.clone();
            if self.appoint_confirmed(change).await.is_err() {
                // A lost reply can follow a successful commit. Keep the
                // durable plan if the read fails, so restart can reconcile.
                let after = self.verified_chair_info(&c).await?;
                if !after.appointments.iter().any(|a| a.id == id) {
                    skipped.push(c);
                }
            }
        }
        self.store.finish_chair_rollout(scope).map_err(internal)?;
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

    pub(super) async fn appoint_current(
        &self,
        c: &CommitteeId,
        senator: &SenatorName,
        acted_by: Option<SenatorName>,
    ) -> Result<senate_core::api::ChairInfo, IpcError> {
        let expected = self.verified_chair_info(c).await?.state();
        Ok(self
            .appoint_confirmed(AppointChair {
                id: EventId::new(),
                committee: c.clone(),
                senator: senator.clone(),
                acted_by,
                expected: Some(expected),
            })
            .await?
            .chair)
    }

    /// Caller holds chair_change and has verified the deciding person or session.
    pub(crate) async fn appoint_confirmed(
        &self,
        change: AppointChair,
    ) -> Result<AppointedChair, IpcError> {
        let desk = self
            .personal
            .as_ref()
            .ok_or_else(|| IpcError::bad_request("Local desk required / 需要本机议长台"))?;
        let result = desk.appoint_chair(change).await.map_err(|e| match e {
            senate_core::personal::PersonalError::Appointment { code, message } => {
                IpcError::new(&code, message)
            }
            senate_core::personal::PersonalError::Unknown(message) => {
                IpcError::new(codes::SERVER, message)
            }
            other => IpcError::bad_request(other.to_string()),
        })?;
        self.note_chair(&result.chair);
        Ok(result)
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
