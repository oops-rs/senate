//! Crash claims stay unavailable to both the hook and push paths while the
//! server's read position and subsequent committee history are reconciled.
//! Old databases did not persist those acknowledgements in every queue state.

use super::*;

pub(in crate::daemon) async fn recover(
    shared: Arc<Shared>,
    groups: Vec<(SenatorName, CommitteeId)>,
    mut shutdown: watch::Receiver<bool>,
) {
    let jobs = groups.into_iter().map(|(agent, committee)| {
        let shared = &shared;
        async move {
            let mut delay = shared.timing.backoff_base;
            loop {
                match shared.reconcile_deliveries(&agent, &committee).await {
                    Ok(()) => {
                        shared.work.notify_one();
                        return;
                    }
                    Err(error) => {
                        tracing::warn!(%agent, %committee, %error, "reconciling interrupted deliveries");
                    }
                }
                tokio::time::sleep(delay).await;
                delay = delay.saturating_mul(2).min(shared.timing.backoff_max);
            }
        }
    });
    tokio::select! {
        _ = futures::future::join_all(jobs) => {}
        _ = shutdown.wait_for(|stop| *stop) => {}
    }
}

impl Shared {
    async fn reconcile_deliveries(
        &self,
        agent: &SenatorName,
        committee: &CommitteeId,
    ) -> anyhow::Result<()> {
        let generation = *self.generation.read().await;
        let mut outstanding = self.store.recovering_for(agent, committee)?;
        if outstanding.is_empty() {
            self.store.resume_deliveries(agent, committee)?;
            return Ok(());
        }

        let mut board = senate_core::TaskBoard::new(self.people());
        if let Ok(id) = committee.as_str().parse::<senate_core::ConferenceId>() {
            // Room notes have no committee read cursor or task projection.
            // Confirm that the actor can still read the room before replaying
            // its interrupted deliveries locally.
            let page = self.api.conference_events(&id, Seq::ZERO, 1, agent).await;
            match page {
                Ok(page) => self.note_epoch(page.epoch.as_deref()).await,
                Err(error)
                    if error.definitive_rejection()
                        && matches!(error.status(), Some(403 | 404)) =>
                {
                    let guard = self.generation.read().await;
                    ensure!(*guard == generation, "log changed during recovery");
                    let keys = outstanding.iter().map(QueueItem::key).collect::<Vec<_>>();
                    self.store.withdraw_settled(&keys)?;
                    return Ok(());
                }
                Err(error) => return Err(error.into()),
            }
        } else {
            let (read, epoch) = self
                .api
                .cursor_with_epoch(committee, api::CURSOR_READ, Some(agent), true)
                .await?;
            self.note_epoch(epoch.as_deref()).await;
            let guard = self.generation.read().await;
            ensure!(*guard == generation, "log changed during recovery");
            self.store.read_through(agent, committee, read, None)?;
            outstanding.retain(|item| item.event.seq > read);
            let roots: BTreeSet<_> = outstanding
                .iter()
                .map(|item| root_of(&item.event))
                .collect();
            let Some(first) = roots.first() else {
                self.store.resume_deliveries(agent, committee)?;
                return Ok(());
            };
            drop(guard);
            let mut after = Seq(first.0.saturating_sub(1));
            loop {
                let page = self
                    .api
                    .events(committee, after, Some(api::MAX_PAGE))
                    .await?;
                self.note_epoch(page.epoch.as_deref()).await;
                let guard = self.generation.read().await;
                ensure!(*guard == generation, "log changed during recovery");
                let last = page.events.iter().filter_map(client::seq_of).max();
                for value in page.events {
                    if let Decoded::Event(event) = client::decode_event(value)
                        && &event.committee == committee
                    {
                        if roots.contains(&root_of(&event)) {
                            board.observe(&event);
                        }
                        self.store.record_progress(agent, &event)?;
                    }
                }
                if !page.has_more {
                    break;
                }
                after = last
                    .filter(|seq| *seq > after)
                    .context("recovery page did not advance")?;
            }
        }

        // A runtime may have taken a push before SQLite recorded success.
        // Only positive evidence in the original session can settle that claim.
        let mut sessions = BTreeMap::new();
        for item in &outstanding {
            if (item.status == ItemStatus::Inflight || item.redelivered)
                && let Some(sid) = &item.session_id
            {
                sessions.entry(sid).or_insert_with(Vec::new).push(item);
            }
        }
        let mut observed = BTreeSet::new();
        for (sid, items) in sessions {
            let Some(session) = self.store.session(sid)? else {
                continue;
            };
            if &session.agent != agent {
                continue;
            }
            let Some(path) = Self::delivery_transcript(&session) else {
                continue;
            };
            if let Some(reader) =
                tokio::task::spawn_blocking(move || Reader::scan(None, path, session.runtime))
                    .await?
            {
                observed.extend(
                    items
                        .into_iter()
                        .filter(|item| reader.shows(item))
                        .map(QueueItem::key),
                );
            }
        }

        let guard = self.generation.read().await;
        ensure!(*guard == generation, "log changed during recovery");
        let mut settled = Vec::new();
        for item in outstanding {
            if board
                .get(root_of(&item.event))
                .is_some_and(|thread| supersedes(thread, item.event.seq))
            {
                settled.push(item.key());
            }
        }
        self.store.confirm_interrupted(&observed)?;
        self.store.withdraw_settled(&settled)?;
        self.store.resume_deliveries(agent, committee)?;
        Ok(())
    }
}
