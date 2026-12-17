//! The SSE stream: replay, then live, with no gap and no duplicate.
//!
//! The handler registers the live stream *before* this stream reads the
//! backlog, so every event is either in the backlog read or arrives live (or
//! both). The stream tracks the highest seq it has sent and skips any live
//! event at or below it. Should a live event ever arrive ahead of the next
//! expected seq, the stream goes back to the store for the missing range
//! instead of skipping it.
//!
//! The Speaker's office is no committee's event, so the stream says it
//! beside the log ([`SSE_OFFICE`]): once when it opens, before anything
//! else, and again whenever it changes. A client that was away has the
//! office of now as soon as it is back.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::response::sse;
use chrono::{SecondsFormat, Utc};
use futures::Stream;
use senate_core::api::{MAX_PAGE, SSE_CONFERENCES, SSE_EVENT, SSE_OFFICE, SSE_PING};
use senate_core::conference::{ConferenceId, ConferenceSubscription};
use senate_core::{CommitteeId, Event, Hub, Name, Office, SenatorName, Seq};
use tokio::sync::watch;
use tokio::time::{Instant, Interval, MissedTickBehavior};

use crate::hub::{LiveStream, ServerHub};

pub(crate) enum Access {
    Committee {
        person: Name,
        senator: Option<SenatorName>,
        /// The committee the caller acts from, as admitted at open.
        caller: Option<CommitteeId>,
    },
    Conference {
        person: Name,
        id: ConferenceId,
        senator: Option<SenatorName>,
    },
}

struct Feed {
    hub: Arc<ServerHub>,
    committee: CommitteeId,
    access: Access,
    conferences: Option<watch::Receiver<()>>,
    subscriptions: Option<Vec<ConferenceSubscription>>,
    live: LiveStream,
    /// Highest seq sent, or the client's starting point.
    sent: Seq,
    backlog: VecDeque<Event>,
    /// Still reading stored events before going live.
    replaying: bool,
    ping: Interval,
    /// The Speaker's office; changed when the client has not been told.
    office: watch::Receiver<Option<Office>>,
}

fn event_frame(event: &Event) -> Option<sse::Event> {
    match serde_json::to_string(event) {
        Ok(json) => Some(
            sse::Event::default()
                .event(SSE_EVENT)
                .id(event.seq.to_string())
                .data(json),
        ),
        Err(error) => {
            tracing::error!(%error, seq = %event.seq, "event does not serialize; closing stream");
            None
        }
    }
}

/// The office carries no id: it is not of the log, and the client's
/// `Last-Event-ID` stays the last event's.
fn office_frame(office: Option<&Office>) -> Option<sse::Event> {
    match serde_json::to_string(&office) {
        Ok(json) => Some(sse::Event::default().event(SSE_OFFICE).data(json)),
        Err(error) => {
            tracing::error!(%error, "the office does not serialize; closing stream");
            None
        }
    }
}

fn ping_frame() -> sse::Event {
    sse::Event::default()
        .event(SSE_PING)
        .data(Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true))
}

impl Feed {
    /// Whether the reader may still see this committee. Visibility and
    /// membership can change while a frame is pending; nothing, the office
    /// included, is released once they no longer admit the reader.
    async fn admitted(&self) -> bool {
        match &self.access {
            Access::Committee { person, caller, .. } => self
                .hub
                .can_access_committee(person, &self.committee, caller.as_ref())
                .await
                .unwrap_or(false),
            // Rechecked per event in `frame`, with the room's own rules.
            Access::Conference { .. } => true,
        }
    }

    async fn frame(&self, event: &Event) -> Option<sse::Event> {
        match &self.access {
            Access::Committee { person, .. } if ServerHub::is_secretary_notice(event) => {
                let mut event = event.clone();
                if let Err(error) = self.hub.read_secretary_notice(person, &mut event).await {
                    tracing::warn!(%error, seq = %event.seq, "loading secretary notice; closing stream");
                    return None;
                }
                event_frame(&event)
            }
            Access::Conference {
                person,
                id,
                senator,
            } => {
                // An existing connection may outlive its seat. Recheck for replay
                // and live events before exposing anything from the room.
                self.hub
                    .authorize_conference_stream(person, id, senator.as_ref())
                    .await
                    .ok()?;
                event_frame(event)
            }
            Access::Committee { .. } => event_frame(event),
        }
    }

    /// The next frame, or `None` to end the response (the client reconnects
    /// with `Last-Event-ID`).
    async fn next(&mut self) -> Option<sse::Event> {
        loop {
            if self.office.has_changed().unwrap_or(false) {
                let office = self.office.borrow_and_update().clone();
                return office_frame(office.as_ref());
            }
            if let Some(changes) = &mut self.conferences
                && changes.has_changed().unwrap_or(false)
                && let Access::Committee {
                    person,
                    senator: Some(senator),
                    ..
                } = &self.access
            {
                changes.borrow_and_update();
                let subscriptions = self
                    .hub
                    .conference_subscriptions(person, senator)
                    .await
                    .ok()?;
                if self.subscriptions.as_ref() != Some(&subscriptions) {
                    let data = serde_json::to_string(&subscriptions).ok()?;
                    self.subscriptions = Some(subscriptions);
                    // No SSE id: the committee cursor belongs solely to its log.
                    return Some(sse::Event::default().event(SSE_CONFERENCES).data(data));
                }
            }
            if let Some(event) = self.backlog.pop_front() {
                if event.seq <= self.sent {
                    continue;
                }
                self.sent = event.seq;
                return self.frame(&event).await;
            }
            if self.replaying {
                match self.hub.read(&self.committee, self.sent, MAX_PAGE).await {
                    Ok(page) => {
                        self.replaying = page.len() == MAX_PAGE;
                        self.backlog.extend(page);
                    }
                    Err(error) => {
                        tracing::warn!(committee = %self.committee, %error, "replay failed; closing stream");
                        return None;
                    }
                }
                continue;
            }
            tokio::select! {
                biased;
                received = self.live.events.recv() => {
                    let event = received?;
                    if event.seq <= self.sent {
                        continue;
                    }
                    if event.seq != self.sent.next() {
                        // Missed something: fetch it (and this event) from the store.
                        self.replaying = true;
                        continue;
                    }
                    self.sent = event.seq;
                    return self.frame(&event).await;
                }
                // Told at the top of the loop.
                Ok(()) = self.office.changed() => self.office.mark_changed(),
                Some(()) = async {
                    let changes = self.conferences.as_mut()?;
                    changes.changed().await.ok()?;
                    changes.mark_changed();
                    Some(())
                } => {}
                _ = self.ping.tick() => return Some(ping_frame()),
            }
        }
    }
}

/// Every stored event with `seq > after`, then live commits, with a ping
/// every `ping_every`.
pub(crate) fn feed(
    hub: Arc<ServerHub>,
    committee: CommitteeId,
    live: LiveStream,
    after: Seq,
    ping_every: Duration,
    access: Access,
) -> impl Stream<Item = Result<sse::Event, Infallible>> + Send + 'static {
    let mut ping = tokio::time::interval_at(Instant::now() + ping_every, ping_every);
    ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // The office as it is now is the first thing said.
    let mut office = hub.office_changes();
    office.mark_changed();
    let conferences = matches!(
        access,
        Access::Committee {
            senator: Some(_),
            ..
        }
    )
    .then(|| {
        let mut changes = hub.conference_changes();
        changes.mark_changed();
        changes
    });
    let feed = Feed {
        hub,
        committee,
        access,
        conferences,
        subscriptions: None,
        live,
        sent: after,
        backlog: VecDeque::new(),
        replaying: true,
        ping,
        office,
    };
    // Response bodies are polled outside the request scope. Keep the
    // original identity through backlog, live events and idle pings.
    let proof = crate::auth::Proof::current();
    futures::stream::unfold((feed, proof), |(mut feed, proof)| async move {
        let frame = feed.next().await?;
        if let Some(auth) = &proof
            && !auth.valid(|| feed.hub.roster_now()).await
        {
            return None;
        }
        if !feed.admitted().await {
            return None;
        }
        Some((Ok(frame), (feed, proof)))
    })
}
