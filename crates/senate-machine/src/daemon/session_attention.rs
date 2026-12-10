//! Join human requests to the runtime evidence for the displayed seat.
use super::*;
use crate::{host::evidence::Evidence, ipc::AttentionTier};
use senate_core::task::Escalation;

#[derive(Clone, Default)]
pub(super) struct Escalations {
    pub head: Seq,
    pub expired: bool,
    fetched: Option<Instant>,
    open: Vec<(Escalation, Option<senate_core::TaskOwner>)>,
}

impl Shared {
    pub(super) async fn human_attention<'a>(
        &self,
        sessions: impl Iterator<Item = &'a Session>,
    ) -> HashMap<String, i64> {
        let sessions: Vec<_> = sessions.filter(|s| s.is_live()).collect();
        let committees: BTreeSet<_> = sessions
            .iter()
            .filter_map(|s| s.committee())
            .cloned()
            .collect();
        let missing: Vec<_> = {
            let mut cache = lock(&self.escalations);
            cache.retain(|c, _| committees.contains(c));
            committees
                .into_iter()
                .filter(|c| {
                    cache.get(c).is_none_or(|e| {
                        e.expired
                            || e.fetched
                                .is_none_or(|at| at.elapsed() >= Duration::from_secs(30))
                    })
                })
                .collect()
        };
        futures::future::join_all(missing.into_iter().map(|c| async move {
            if let Ok(Ok(page)) =
                tokio::time::timeout(Duration::from_secs(2), self.api.threads(&c, None)).await
            {
                let open = page
                    .threads
                    .into_iter()
                    .filter(|t| t.state != senate_core::StatusState::Archived)
                    .filter_map(|t| {
                        Some((
                            t.escalation.filter(|e| e.to == self.config.person)?,
                            t.owner,
                        ))
                    })
                    .collect();
                let mut cache = lock(&self.escalations);
                if cache.get(&c).is_none_or(|old| old.head <= page.head) {
                    cache.insert(
                        c,
                        Escalations {
                            head: page.head,
                            expired: false,
                            fetched: Some(Instant::now()),
                            open,
                        },
                    );
                }
            }
        }))
        .await;
        let approvals = self.relay.list();
        let cache = lock(&self.escalations);
        sessions
            .into_iter()
            .filter_map(|s| {
                let pending = approvals
                    .iter()
                    .filter(|a| a.session_id == s.session_id)
                    .map(|a| a.received_at.timestamp_millis());
                let escalated = s
                    .committee()
                    .and_then(|c| cache.get(c))
                    .into_iter()
                    .flat_map(|e| &e.open)
                    .filter(|(e, owner)| {
                        e.by.as_senator() == Some(&s.agent)
                            && owner
                                .as_ref()
                                .is_none_or(|o| o.agent != s.agent || o.session == s.session_id)
                    })
                    .map(|(e, _)| e.ts.timestamp_millis());
                Some((s.session_id.clone(), pending.chain(escalated).min()?))
            })
            .collect()
    }

    pub(super) fn session_attention(
        &self,
        session: &Session,
        prompt: Option<i64>,
        host: Option<&crate::host::HostFacts>,
    ) -> Result<(Evidence, AttentionTier, Option<i64>), IpcError> {
        let history = self.store.attention_history(session).map_err(internal)?;
        let result = history.project(
            chrono::Utc::now().timestamp_millis(),
            crate::host::evidence::Signals {
                running: host.map_or_else(|| session.is_live(), |h| h.running),
                prompt,
                program: host.and_then(|h| h.program),
                input: host.and_then(|h| h.input_at),
                output: host.and_then(|h| h.output_at),
                view: host.and_then(|h| h.viewed_at),
            },
        );
        if let Evidence::Completed(at) = result.0
            && history.completed_at.is_none_or(|previous| previous < at)
        {
            self.store
                .remember_completion(session, at)
                .map_err(internal)?;
        }
        Ok(result)
    }
}
