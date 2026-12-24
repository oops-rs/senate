//! Node I/O precedes the journal writer. A reply belongs to one connection
//! generation and to the precise record that prompted the lookup.
use super::*;

const WAIT: Duration = Duration::from_secs(15);

type Connection = (String, u64);
type Skipped = Mutex<BTreeSet<(String, Option<Connection>)>>;

struct Observation {
    who: Identity,
    connection: Option<Connection>,
    result: Result<Option<Probe>, IpcError>,
}

#[derive(Default)]
pub(super) struct Probes(Vec<Observation>);

impl Probes {
    fn unchanged(&self, shared: &Shared) -> bool {
        self.0
            .iter()
            .all(|p| shared.machines.appointment_connection(&p.who.machine) == p.connection)
    }

    fn lookup(&self, shared: &Shared, who: &Identity) -> Result<Option<Probe>, IpcError> {
        if who.device.is_none() {
            if who.machine != shared.machines.local() {
                return Err(shared.appointment_denied());
            }
            return shared.appointment_probe(&who.id);
        }
        let observed = self
            .0
            .iter()
            .find(|p| p.who.same_session(who))
            .ok_or_else(|| shared.offline_appointment())?;
        if shared.machines.appointment_connection(&who.machine) != observed.connection {
            return Err(shared.offline_appointment());
        }
        observed.result.clone()
    }

    pub(super) fn current(&self, shared: &Shared, who: &Identity) -> Result<bool, IpcError> {
        Ok(self
            .lookup(shared, who)?
            .is_some_and(|s| s.senator == who.senator))
    }

    pub(super) fn live(&self, shared: &Shared, who: &Identity) -> Result<Probe, IpcError> {
        self.lookup(shared, who)?
            .filter(|s| s.live && s.incarnation == who.incarnation && s.senator == who.senator)
            .ok_or_else(|| shared.appointment_refused(&Why::Session))
    }
}

impl Shared {
    pub(super) fn replaced_device(&self, who: &Identity) -> bool {
        who.device.as_ref().is_some_and(|expected| {
            self.machines
                .appointment_connection(&who.machine)
                .is_some_and(|(actual, _)| actual != *expected)
        })
    }

    async fn observe(&self, who: &Identity, skipped: Option<&Skipped>) -> Observation {
        let machine = &who.machine;
        let gate = lock(&self.appointments.nodes)
            .entry(machine.clone())
            .or_default()
            .clone();
        let _one = gate.lock().await;
        let connection = self.machines.appointment_connection(machine);
        let key = (machine.clone(), connection.clone());
        let result = if self.replaced_device(who) {
            Ok(None)
        } else if connection.is_none() || skipped.is_some_and(|set| lock(set).contains(&key)) {
            Err(self.offline_appointment())
        } else {
            self.probe_appointment(machine, who.device.as_deref(), &who.id)
                .await
        };
        if result.is_err()
            && let Some(skipped) = skipped
        {
            lock(skipped).insert(key);
        }
        Observation {
            who: who.clone(),
            connection,
            result,
        }
    }

    // Never use a stale probe after waiting behind another decision or a
    // connection replacement. Local sessions are checked directly under the lock.
    pub(super) async fn prepare(
        &self,
        caller: Option<&Identity>,
        id: Option<&EventId>,
        skipped: Option<&Skipped>,
        listing: bool,
    ) -> Result<
        (
            Option<tokio::sync::OwnedMutexGuard<()>>,
            Probes,
            Option<Record>,
        ),
        IpcError,
    > {
        for _ in 0..2 {
            let read = || id.map(|id| self.record(id)).transpose();
            let before = read()?;
            let mut targets = Vec::new();
            if let Some(who) = caller {
                targets.push(who);
            }
            if let Some(r) = &before
                && matches!(r.card.state, State::Open | State::Approved)
                && !r.recorded
                && (r.sent || Utc::now() < r.card.expires_at)
            {
                targets.extend(r.requester.iter());
                targets.extend(r.approving_session.iter());
            }
            let mut remote: Vec<&Identity> = Vec::new();
            for who in targets {
                if who.device.is_some() && !remote.iter().any(|w| w.same_session(who)) {
                    remote.push(who);
                }
            }
            let probes = Probes(
                futures::future::join_all(remote.into_iter().map(|who| self.observe(who, skipped)))
                    .await,
            );
            let guard = if listing {
                None
            } else {
                Some(
                    tokio::time::timeout(WAIT, self.appointments.writer.clone().lock_owned())
                        .await
                        .map_err(|_| {
                            IpcError::new(
                                codes::APPOINTMENT_UNKNOWN,
                                self.locale.pick(
                                    "结果尚未确定，请稍后查看。",
                                    "Result not known yet. Check again shortly.",
                                ),
                            )
                        })?,
                )
            };
            let current = read()?;
            if current == before && probes.unchanged(self) {
                return Ok((guard, probes, current));
            }
        }
        Err(self.offline_appointment())
    }

    pub(in crate::daemon) async fn recover_appointments(self: &Arc<Self>) -> Result<(), IpcError> {
        let skipped = Skipped::default();
        let sweep = |row: Record| async {
            let id = row.card.id;
            let result = async {
                let (guard, probes, latest) =
                    self.prepare(None, Some(&id), Some(&skipped), false).await?;
                let Some(mut r) = latest else {
                    return Ok(());
                };
                match r.card.state {
                    State::Approved => {
                        // The sweep may time out or stop during shutdown. Only
                        // the owner of the write may release the journal and
                        // committee locks, after reconciliation and save.
                        let shared = self.clone();
                        tokio::spawn(async move {
                            let _writer = guard;
                            shared.apply_card(&mut r, &probes).await
                        })
                        .await
                        .map_err(IpcError::internal)?
                    }
                    State::Open => self.sweep_open_card(&mut r, &probes).await,
                    _ => Ok(()),
                }
            }
            .await;
            if let Err(e) = result
                && e.code != codes::MACHINE_OFFLINE
            {
                tracing::warn!(code=%e.code,"checking appointment");
            }
        };
        // A dropped sweep can leave a dispatched operation in flight. Its
        // durable sent marker forces ID reconciliation before any new result.
        let work =
            futures::future::join_all(self.store.active_appointments()?.into_iter().map(sweep));
        if tokio::time::timeout(WAIT, work).await.is_err() {
            tracing::warn!("appointment sweep timed out");
        }
        Ok(())
    }
}
