//! One agent's stream worker on one committee: the SSE consumer and the
//! reporter.
//!
//! Each of this bridge's agents holds its own stream on each committee it
//! is joined to (`?senator=<agent>`): the server counts that stream for the
//! agent's presence, and the agent's cursor, queue and heartbeat are its
//! own. Two agents of one person on one committee are two workers.
//!
//! Before connecting with no local cursor (never joined here, or reset)
//! the consumer seeds one ([`Shared::ensure_seeded`]). It then opens
//! `GET .../stream` with `Last-Event-ID` = the agent's durable `delivered`
//! cursor, checks the log epoch the response names, hands every event to
//! [`Shared::take_in`] (which persists before the cursor moves), and
//! reconnects with exponential backoff when the stream ends, errors, goes
//! quiet past [`Timing::stall_timeout`](crate::Timing) (the server pings
//! every 15 s) or does not open in [`OPENING_STALLS`] times that.
//!
//! An event that cannot be decoded is passed by seq, never retried: the
//! cursor moves past it with a warning. A changed epoch or a 409
//! `cursor_ahead` means the server's log was reset; the worker hands that to
//! [`Shared::resync`] and reconnects. When another worker resyncs every
//! committee, this one drops its stream and reconnects too.
//!
//! The reporter `PUT`s the agent's `delivered` cursor shortly after it
//! moves and, every heartbeat period, the cursor again plus the agent's
//! heartbeat.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::anyhow;
use chrono::Utc;
use eventsource_stream::Eventsource;
use futures::StreamExt;
use senate_core::api;
use senate_core::{CommitteeId, Event, SenatorName, Seq};
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::client;
use crate::daemon::{Incoming, Intake, Shared, Timing};
use crate::ipc::StreamState;

pub(crate) struct CommitteeWorker {
    state: Arc<Mutex<StreamState>>,
    stop: watch::Sender<bool>,
    /// Stopped because no session of the agent is bound to the committee
    /// any more: the reporter tells the server so as it goes.
    leaving: Arc<AtomicBool>,
    /// Ends the wait before the next connection attempt.
    retry: Arc<Notify>,
    tasks: Vec<JoinHandle<()>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn set(state: &Mutex<StreamState>, value: StreamState) {
    *lock(state) = value;
}

impl CommitteeWorker {
    pub(crate) fn state(&self) -> StreamState {
        lock(&self.state).clone()
    }

    pub(crate) fn stop(&self) {
        // An error means both tasks already exited.
        let _ = self.stop.send(true);
    }

    /// Stop because the agent left the committee here: no session of it
    /// is bound there any more. The server hears it at once and marks the
    /// agent away, instead of waiting out the presence threshold.
    pub(crate) fn leave(&self) {
        self.leaving.store(true, Ordering::SeqCst);
        self.stop();
    }

    /// Connect again now instead of waiting out the retry interval: what
    /// refused the stream may have changed (the agent's seat was given
    /// back). Nothing happens to a stream that is open.
    pub(crate) fn retry_now(&self) {
        if matches!(self.state(), StreamState::Backoff { .. }) {
            self.retry.notify_one();
        }
    }

    pub(crate) fn into_tasks(self) -> Vec<JoinHandle<()>> {
        self.tasks
    }
}

pub(crate) fn spawn(
    shared: Arc<Shared>,
    agent: SenatorName,
    committee: CommitteeId,
) -> CommitteeWorker {
    let (stop, rx) = watch::channel(false);
    let state = Arc::new(Mutex::new(StreamState::Connecting { attempt: 0 }));
    let dirty = Arc::new(Notify::new());
    let leaving = Arc::new(AtomicBool::new(false));
    let retry = Arc::new(Notify::new());
    let resyncs = shared.resyncs();
    let mut tasks = vec![tokio::spawn(run_stream(
        shared.clone(),
        (agent.clone(), committee.clone()),
        state.clone(),
        dirty.clone(),
        rx.clone(),
        resyncs,
        retry.clone(),
    ))];
    if !senate_core::is_conference_stream(&committee) {
        tasks.push(tokio::spawn(run_reporter(
            shared,
            agent,
            committee,
            dirty,
            rx,
            leaving.clone(),
        )));
    }
    CommitteeWorker {
        state,
        stop,
        leaving,
        retry,
        tasks,
    }
}

/// `base · 2^(attempt-1)`, capped, with ±20% jitter so laptops waking
/// together do not reconnect in step.
pub(crate) fn backoff(timing: &Timing, attempt: u32) -> Duration {
    let exp = attempt.saturating_sub(1).min(16);
    let raw = timing.backoff_base.saturating_mul(1u32 << exp);
    let capped = raw.min(timing.backoff_max);
    let noise = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() % 400)
        .unwrap_or(200);
    capped.mul_f64(0.8 + f64::from(noise) / 1000.0)
}

/// How many times the backoff cap a stream waits after the server refused
/// it outright: 5 minutes with the cap as shipped.
const REFUSED_BACKOFFS: u32 = 5;

/// How many times the stall limit a stream may take to open: 3 minutes with
/// the limit as shipped. On a compute node it may first wait in line for the
/// connection, where each one before it tries for some seconds to make one. A
/// shorter limit could cut off every try on a slow link.
const OPENING_STALLS: u32 = 4;

/// Whether the server refused the stream itself (an agent unseated from
/// the committee "must explicitly join … before connecting"), as against a
/// connection that was lost or a server that could not answer. Waiting
/// does not change a refusal.
fn refused(err: &anyhow::Error) -> bool {
    err.downcast_ref::<client::ApiClientError>()
        .is_some_and(client::ApiClientError::definitive_rejection)
}

/// How long to wait before connecting again. A lost connection backs off
/// ([`backoff`]). A refusal waits a slow fixed interval,
/// [`REFUSED_BACKOFFS`] times the backoff cap: only someone's action heals
/// it, and a seat given back wakes the worker at once
/// ([`CommitteeWorker::retry_now`]).
fn retry_delay(timing: &Timing, attempt: u32, refused: bool) -> Duration {
    if refused {
        timing.backoff_max.saturating_mul(REFUSED_BACKOFFS)
    } else {
        backoff(timing, attempt)
    }
}

/// The cause a stream's failure was last warned of. A cause is warned of
/// once, however many retries meet it again (one refusal filled 92% of a
/// daemon log with the same line); a stream that opened in between starts
/// over.
#[derive(Default)]
struct Reported(Option<String>);

impl Reported {
    /// Whether `cause` differs from the one last warned of; it is the one
    /// last warned of from here on.
    fn is_new(&mut self, cause: &str) -> bool {
        if self.0.as_deref() == Some(cause) {
            return false;
        }
        self.0 = Some(cause.to_owned());
        true
    }

    fn clear(&mut self) {
        self.0 = None;
    }
}

/// How one connection ended.
enum Ended {
    /// Asked to stop.
    Stop,
    /// Lost or refused; reconnect after a backoff.
    Lost(anyhow::Error),
    /// The server's log was reset (or another worker resynced); resync,
    /// then reconnect. Carries the resync generation the connection began in.
    Resync(crate::daemon::Resync, u64),
}

async fn run_stream(
    shared: Arc<Shared>,
    (agent, committee): (SenatorName, CommitteeId),
    state: Arc<Mutex<StreamState>>,
    dirty: Arc<Notify>,
    mut stop: watch::Receiver<bool>,
    mut resyncs: watch::Receiver<u64>,
    retry: Arc<Notify>,
) {
    let mut attempt: u32 = 0;
    let mut reported = Reported::default();
    while !*stop.borrow() {
        set(&state, StreamState::Connecting { attempt });
        let before = attempt;
        let ended = consume(
            &shared,
            (&agent, &committee),
            &state,
            &dirty,
            &mut stop,
            &mut resyncs,
            &mut attempt,
        )
        .await;
        if before > 0 && attempt == 0 {
            // It opened this time: what ends it next is news again.
            reported.clear();
        }
        let err = match ended {
            Ended::Stop => break,
            Ended::Lost(e) => e,
            Ended::Resync(resync, generation) => {
                let err = anyhow!("{resync}");
                shared.resync(&agent, &committee, resync, generation).await;
                err
            }
        };
        attempt = attempt.saturating_add(1);
        let refused = refused(&err);
        let delay = retry_delay(&shared.timing, attempt, refused);
        if !reported.is_new(&format!("{err:#}")) {
            tracing::debug!(%agent, %committee, attempt, "stream still down: {err:#}; retrying in {delay:?}");
        } else if refused {
            tracing::warn!(%agent, %committee, "stream refused: {err:#}; this does not heal by itself, so it is retried only every {delay:?} (at once when the seat is given back) and not reported again");
        } else {
            tracing::warn!(%agent, %committee, attempt, "stream lost: {err:#}; retrying in {delay:?} (a retry that fails the same way is not reported again)");
        }
        let retry_at = Utc::now()
            + chrono::Duration::from_std(delay).unwrap_or_else(|_| chrono::Duration::seconds(60));
        set(
            &state,
            StreamState::Backoff {
                attempt,
                retry_at,
                error: format!("{err:#}"),
            },
        );
        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            _ = retry.notified() => {}
            _ = stop.changed() => break,
        }
    }
    set(&state, StreamState::Stopped);
}

/// One connection, from seeding to the stream's end.
async fn consume(
    shared: &Shared,
    (agent, committee): (&SenatorName, &CommitteeId),
    state: &Mutex<StreamState>,
    dirty: &Notify,
    stop: &mut watch::Receiver<bool>,
    resyncs: &mut watch::Receiver<u64>,
    attempt: &mut u32,
) -> Ended {
    let generation = *resyncs.borrow_and_update();
    let ended = |intake: Intake| match intake {
        Intake::Resync(r) => Ended::Resync(r, generation),
        Intake::Failed(e) => Ended::Lost(e),
    };
    // A Senate that requires a duty seats no new agent without one.
    tokio::select! {
        () = shared.seat_duty_first(agent, committee) => {}
        _ = stop.changed() => return Ended::Stop,
    }
    let seeded = tokio::select! {
        r = shared.ensure_seeded(agent, committee, generation) => r,
        _ = stop.changed() => return Ended::Stop,
    };
    if let Err(e) = seeded {
        return ended(e);
    }
    let cursor = match shared.store.delivered_cursor(agent, committee) {
        Ok(c) => c,
        Err(e) => return Ended::Lost(e.into()),
    };
    let stall = shared.timing.stall_timeout;
    let limit = stall.saturating_mul(OPENING_STALLS);
    let opening = shared.api.open_delivery_stream(committee, cursor, agent);
    let opened = tokio::select! {
        r = tokio::time::timeout(limit, opening) => r,
        _ = stop.changed() => return Ended::Stop,
    };
    let response = match opened {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return ended(shared.api_failure(e)),
        Err(_) => return Ended::Lost(anyhow!("the server did not open the stream in {limit:?}")),
    };
    if let Err(e) = shared.check_epoch(client::epoch_of(response.headers()).as_deref()) {
        return ended(e);
    }
    *attempt = 0;
    // Whose work is mine, as of now; the stream's presence events keep it.
    let conference = senate_core::is_conference_stream(committee);
    if !conference {
        shared.seed_covering(agent, committee).await;
        shared.seed_chair(committee).await;
    }
    set(state, StreamState::Connected { since: Utc::now() });
    tracing::info!(%agent, %committee, after = %cursor, "stream open");
    let mut messages = response.bytes_stream().eventsource();
    loop {
        let next = tokio::select! {
            n = tokio::time::timeout(stall, messages.next()) => n,
            _ = stop.changed() => return Ended::Stop,
            Ok(()) = resyncs.changed() => {
                return Ended::Lost(anyhow!("the log was resynced; reconnecting"));
            }
        };
        let message = match next {
            Err(_) => return Ended::Lost(anyhow!("no data for {stall:?} (keepalive missed)")),
            Ok(None) => return Ended::Lost(anyhow!("the server closed the stream")),
            Ok(Some(Err(e))) => return Ended::Lost(anyhow!("reading the stream: {e}")),
            Ok(Some(Ok(m))) => m,
        };
        if message.event == api::SSE_OFFICE {
            shared.on_office(&message.data).await;
            continue;
        }
        if message.event == api::SSE_CONFERENCES && !conference {
            match serde_json::from_str(&message.data) {
                Ok(rooms) => {
                    if let Err(e) = shared
                        .set_conference_subscriptions(agent, committee, rooms, generation)
                        .await
                    {
                        return ended(e);
                    }
                }
                Err(error) => tracing::warn!(%error, "invalid conference subscriptions"),
            }
            continue;
        }
        if message.event != api::SSE_EVENT {
            continue; // `ping` and anything newer only prove liveness.
        }
        let incoming = match serde_json::from_str::<Event>(&message.data) {
            Ok(e) => Incoming::Event(Box::new(e)),
            Err(error) => {
                // The SSE id is the seq; the data may say so too.
                let seq = message.id.trim().parse().ok().map(Seq).or_else(|| {
                    serde_json::from_str::<serde_json::Value>(&message.data)
                        .ok()
                        .as_ref()
                        .and_then(client::seq_of)
                });
                let Some(seq) = seq else {
                    tracing::warn!(%agent, %committee, "skipped an undecodable stream event with no seq: {error}");
                    continue;
                };
                Incoming::Undecodable {
                    seq,
                    error: error.to_string(),
                }
            }
        };
        if let Err(e) = shared
            .take_in(agent, committee, incoming, generation, dirty)
            .await
        {
            return ended(e);
        }
    }
}

async fn run_reporter(
    shared: Arc<Shared>,
    agent: SenatorName,
    committee: CommitteeId,
    dirty: Arc<Notify>,
    mut stop: watch::Receiver<bool>,
    leaving: Arc<AtomicBool>,
) {
    let mut next_beat = Instant::now();
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(next_beat) => {
                shared.report_cursor(&agent, &committee).await;
                shared.heartbeat(&agent, &committee).await;
                next_beat = Instant::now() + shared.timing.heartbeat;
            }
            _ = dirty.notified() => {
                tokio::select! {
                    _ = tokio::time::sleep(shared.timing.cursor_debounce) => {}
                    _ = stop.changed() => break,
                }
                shared.report_cursor(&agent, &committee).await;
            }
            _ = stop.changed() => break,
        }
    }
    // Leave the server with the latest cursor.
    if tokio::time::timeout(
        Duration::from_secs(2),
        shared.report_cursor(&agent, &committee),
    )
    .await
    .is_err()
    {
        tracing::debug!(%agent, %committee, "final cursor report timed out");
    }
    // After its last heartbeat, so none of those lands after it.
    if leaving.load(Ordering::SeqCst)
        && tokio::time::timeout(Duration::from_secs(2), shared.leave(&agent, &committee))
            .await
            .is_err()
    {
        tracing::debug!(%agent, %committee, "telling the server the agent left timed out");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_and_caps() {
        let t = Timing {
            backoff_base: Duration::from_secs(1),
            backoff_max: Duration::from_secs(30),
            ..Timing::default()
        };
        let d1 = backoff(&t, 1);
        assert!(d1 >= Duration::from_millis(800) && d1 <= Duration::from_millis(1200));
        let d3 = backoff(&t, 3);
        assert!(d3 >= Duration::from_millis(3200) && d3 <= Duration::from_millis(4800));
        let big = backoff(&t, 40);
        assert!(big <= Duration::from_secs(36));
    }

    fn api_error(status: u16, code: &str) -> anyhow::Error {
        client::ApiClientError::Api {
            status,
            code: code.into(),
            message: "claude must explicitly join senate before connecting".into(),
            epoch: None,
            candidates: Vec::new(),
        }
        .into()
    }

    /// One unseated agent's stream was retried every minute for 32 hours,
    /// 2,104 times, each with a warning.
    #[test]
    fn a_refused_stream_is_retried_slowly_and_a_lost_one_backs_off() {
        let t = Timing {
            backoff_base: Duration::from_secs(1),
            backoff_max: Duration::from_secs(60),
            ..Timing::default()
        };
        assert!(refused(&api_error(400, "bad_request")));
        assert!(refused(&api_error(403, "forbidden")));
        // The server could not answer, was not the one answering, or asked
        // to try again: not a refusal.
        assert!(!refused(&api_error(500, "internal")));
        assert!(!refused(&api_error(404, "http")));
        assert!(!refused(&api_error(429, "rate_limited")));
        assert!(!refused(&anyhow!("the server closed the stream")));

        // The first refusal already waits the slow interval; attempts do
        // not shorten or lengthen it.
        for attempt in [1, 2, 40] {
            assert_eq!(retry_delay(&t, attempt, true), Duration::from_secs(300));
        }
        assert!(retry_delay(&t, 1, false) <= Duration::from_millis(1200));
        assert!(retry_delay(&t, 40, false) <= Duration::from_secs(72));
    }

    #[test]
    fn a_cause_is_reported_once_until_the_stream_opens_or_it_changes() {
        let mut reported = Reported::default();
        assert!(reported.is_new("must explicitly join"));
        assert!(!reported.is_new("must explicitly join"));
        assert!(!reported.is_new("must explicitly join"));
        assert!(reported.is_new("the server closed the stream"));
        assert!(reported.is_new("must explicitly join"));
        reported.clear();
        assert!(reported.is_new("must explicitly join"));
    }
}
