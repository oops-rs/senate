//! A connection and its subsequent appointments are hints. Only SINS
//! decides whether an invitation is still due and who holds the seat.
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, Weak};

use axum::http::HeaderValue;
use sins::conference::{ConferenceState, SeatStatus};
use sins::{
    ChairPayload, CommitteeId, CommitteeSeatAction, CommitteeSeatChange, Name, SenatorName,
};
use tokio::sync::watch;
use tokio::task::JoinSet;

use super::{Context, Frame, LocalIdentity, Person};
use crate::{ApiFailure, auth, ops};

type Gate = tokio::sync::Mutex<()>;

/// Shared by all transports of one server. No lock is held while idle.
#[derive(Clone, Default)]
pub(crate) struct Invitations(Arc<Mutex<BTreeMap<Name, Weak<Gate>>>>);

impl Invitations {
    fn gate(&self, name: &Name) -> Arc<Gate> {
        let mut gates = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(gate) = gates.get(name).and_then(Weak::upgrade) {
            return gate;
        }
        gates.retain(|_, gate| gate.strong_count() != 0);
        let gate = Arc::new(Gate::new(()));
        gates.insert(name.clone(), Arc::downgrade(&gate));
        gate
    }
}

pub(super) struct Connection {
    pub ctx: Context,
    pub owner: Name,
    pub committee: CommitteeId,
    pub local: Option<LocalIdentity>,
    pub authorization: Option<HeaderValue>,
}

impl Connection {
    async fn identify(&self) -> Result<Person, ApiFailure> {
        if let Some(identity) = &self.local {
            return identity.identify(&self.ctx);
        }
        let bearer = self
            .authorization
            .as_ref()
            .and_then(|h| h.to_str().ok())
            .and_then(auth::bearer_token);
        ops::identify(&self.ctx, bearer).await
    }

    async fn settle(&self) -> Result<(), ApiFailure> {
        // The stream's original request scope has ended. Bind the new
        // scope to the same principal, even if the token has been reassigned.
        if self.identify().await?.into_name() != self.owner {
            return Err(ApiFailure::unauthorized());
        }
        let list = ops::conference::list(self.ctx.clone(), self.identify().await?).await?;
        for room in list.conferences {
            if room.state == ConferenceState::Adjourned
                || !room.seats.iter().any(|seat| {
                    seat.committee.as_ref() == Some(&self.committee)
                        && matches!(seat.status, SeatStatus::Absent)
                })
            {
                continue;
            }
            let person = self.identify().await?;
            if let Err(error) =
                ops::conference::settle_invites(self.ctx.clone(), person, room.id).await
            {
                tracing::warn!(
                    status = error.status(),
                    "could not deliver late conference invitations"
                );
            }
        }
        Ok(())
    }

    pub fn watch(
        self,
        gates: &Invitations,
        agent: SenatorName,
    ) -> impl FnMut(&Frame) + Send + 'static {
        let gate = gates.gate(&self.owner);
        let (signal, hints) = watch::channel(());
        // The response owns this task. Dropping the body aborts it, even
        // while waiting for another connection of the same person.
        let mut work = JoinSet::new();
        work.spawn(async move {
            run_checks(gate, hints, || async {
                if let Err(error) = auth::request(self.settle()).await {
                    tracing::warn!(
                        status = error.status(),
                        "could not check late conference invitations"
                    );
                }
            })
            .await;
        });
        move |frame| {
            let _keep_alive = &work;
            if let Frame::Event(event) = frame
                && (ChairPayload::of(event).is_some_and(|chair| chair.senator == agent)
                    || CommitteeSeatChange::of(event).is_some_and(|seat| {
                        // Unseating the prior chair can promote an existing member.
                        match seat.action {
                            CommitteeSeatAction::Join => seat.senator == agent,
                            CommitteeSeatAction::Unseat => seat.senator != agent,
                        }
                    }))
            {
                signal.send_replace(());
            }
        }
    }
}

async fn run_checks<F: Future<Output = ()>>(
    gate: Arc<Gate>,
    mut hints: watch::Receiver<()>,
    mut check: impl FnMut() -> F,
) {
    hints.mark_changed();
    while hints.changed().await.is_ok() {
        let _guard = gate.lock().await;
        // Coalesce queued hints. A change during the scan stays unread
        // and causes one more pass after this one.
        hints.borrow_and_update();
        check().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn checks_serialize_per_person_and_keep_a_hint_during_a_scan() {
        let gates = Invitations::default();
        let person = Name::new("carol").expect("synthetic person");
        let gate = gates.gate(&person);
        let other = gates.gate(&person);
        let (send, receive) = watch::channel(());
        let mut signal = Some(send);
        let mut runs = 0;
        run_checks(gate, receive, || {
            assert!(other.try_lock().is_err());
            runs += 1;
            if let Some(send) = signal.take() {
                send.send_replace(());
                send.send_replace(());
            }
            std::future::ready(())
        })
        .await;
        assert_eq!(runs, 2);
    }
}
