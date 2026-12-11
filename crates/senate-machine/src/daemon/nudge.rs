//! Local desktop nudges for messages waiting on one of this machine's
//! seats, so a developer is never left not knowing a message waits.
//!
//! Two cases, both through the daemon's one desktop notifier
//! ([`crate::notify::Notifications`]: bursts coalesced, quiet while the app
//! is connected, off with `[notify] desktop = false`):
//!
//! - **Unmanaged** ([`Nudge::Unmanaged`]): a session Senate does not host
//!   could not be pushed to (no push path, the push was not taken, or its
//!   runtime does not know the thread). Only its next hook or `catch_up`
//!   takes the message, so the person is told at once to trigger it in
//!   their terminal, or to use `senate spawn` for a session that is pushed
//!   to.
//! - **Unconsumed** ([`Nudge::Unconsumed`]): a blocking or urgent message
//!   for a hosted session is still not in its record [`UNCONSUMED_AFTER`]
//!   after it came in, or after a conversation's hold let it go (a
//!   conversation holds such messages on purpose, see [`super::delivery`]:
//!   the time it spent held is not time it went unread), and nobody is
//!   talking with the session.
//!
//! Either is said once per `(committee, seq)` for the daemon's run. Never
//! for bookkeeping (it is not queued at all), the delivery check's own
//! notes, or the person's own words, and never for Senate's own sessions
//! (the companion, a managed ACP agent): nobody sits at their terminal.

use super::delivery::{DIALOGUE_QUIET, DeliveryClass, classify};
use super::*;
use crate::notify::News;
use senate_core::Mention;

/// How long a blocking or urgent message may wait unseen in a hosted
/// session before the person is told.
pub(super) const UNCONSUMED_AFTER: Duration = Duration::from_secs(30);
/// Messages remembered as nudged: the newest this many.
const NUDGED_CAP: usize = 4096;

/// Why the person is nudged about a message (see the module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Nudge {
    Unmanaged,
    Unconsumed,
}

/// The messages already nudged about, `(committee, seq)`.
#[derive(Default)]
pub(super) struct Nudged(Mutex<BTreeSet<(CommitteeId, Seq)>>);

impl Nudged {
    /// Whether `seq` on `committee` is nudged about for the first time;
    /// remembers it.
    pub(super) fn first(&self, committee: &CommitteeId, seq: Seq) -> bool {
        let mut seen = lock(&self.0);
        if !seen.insert((committee.clone(), seq)) {
            return false;
        }
        while seen.len() > NUDGED_CAP {
            seen.pop_first();
        }
        true
    }

    pub(super) fn contains(&self, committee: &CommitteeId, seq: Seq) -> bool {
        lock(&self.0).contains(&(committee.clone(), seq))
    }
}

/// Whether `event` is worth a nudge at all: something an agent acts on,
/// not bookkeeping, not the delivery check's own note, not `person`'s own
/// words.
pub(super) fn worth_nudging(event: &Event, people: &People, person: &Name) -> bool {
    classify(event, people) != DeliveryClass::Bookkeeping
        && !event.meta.contains_key(meta::DELIVERY_CHECK)
        && !event.from.as_senator().is_some_and(|s| s.name() == person)
}

/// How long a message has waited unread, for [`unconsumed_due`]: since it
/// came in `enqueued_ago`, or since a conversation's hold let it go
/// `released_ago` ([`super::delivery::DialogueHolds`]), whichever is later.
pub(super) fn unconsumed_waited(
    enqueued_ago: Duration,
    released_ago: Option<Duration>,
) -> Duration {
    released_ago.map_or(enqueued_ago, |released| released.min(enqueued_ago))
}

/// When an unseen message for a hosted session is due an
/// [`Nudge::Unconsumed`]: `Some(ZERO)` now, `Some(wait)` to look again
/// then, `None` never. `waited`: since it came in; `typed_ago`: since a
/// person last typed into the session's terminal.
pub(super) fn unconsumed_due(
    class: DeliveryClass,
    waited: Duration,
    typed_ago: Option<Duration>,
) -> Option<Duration> {
    if !matches!(class, DeliveryClass::Urgent | DeliveryClass::Blocking) {
        return None;
    }
    if let Some(wait) = UNCONSUMED_AFTER
        .checked_sub(waited)
        .filter(|d| !d.is_zero())
    {
        return Some(wait);
    }
    // A person talking with the session sees it there.
    if let Some(quiet_in) = typed_ago
        .and_then(|typed| DIALOGUE_QUIET.checked_sub(typed))
        .filter(|d| !d.is_zero())
    {
        return Some(quiet_in);
    }
    Some(Duration::ZERO)
}

/// What the nudge says: `seat` and `sender` as the app names them.
pub(super) fn nudge_line(nudge: Nudge, seat: &str, sender: &str, locale: Locale) -> String {
    match (nudge, locale) {
        (Nudge::Unmanaged, Locale::Zh) => format!(
            "📩 {seat} 有来自 {sender} 的新消息待处理（非托管会话请切到终端触发，或改用 senate spawn 自动接收）"
        ),
        (Nudge::Unmanaged, Locale::En) => format!(
            "📩 {seat} has a new message from {sender} (unmanaged session: trigger it in your \
             terminal, or use senate spawn for auto-push)"
        ),
        (Nudge::Unconsumed, Locale::Zh) => format!(
            "⏳ {seat} 还没接收来自 {sender} 的消息（已等 {}s）：到它的终端或用 senate attach 看看",
            UNCONSUMED_AFTER.as_secs()
        ),
        (Nudge::Unconsumed, Locale::En) => format!(
            "⏳ {seat} has not taken the message from {sender} yet (waiting {}s): check its \
             terminal or senate attach",
            UNCONSUMED_AFTER.as_secs()
        ),
    }
}

impl Shared {
    /// Whether `session` runs in a terminal Senate hosts, its host up.
    pub(super) fn runs_hosted(&self, session: &Session) -> bool {
        self.store
            .session_host(&session.session_id)
            .ok()
            .flatten()
            .is_some_and(|host| {
                crate::host::running(&Paths::new(&self.home), &host).unwrap_or(false)
            })
    }

    /// Whether what is routed to `session` reaches it with no one at its
    /// terminal: hosted, or a runtime Senate pushes into directly. A Codex
    /// thread outside a Senate host is not loaded in the app-server Senate
    /// pushes through, so it only takes messages at its hooks.
    pub(super) fn auto_push(&self, session: &Session) -> bool {
        self.runs_hosted(session)
            || (session.runtime != Runtime::Codex && self.can_push(session).unwrap_or(false))
    }

    /// How messages reach `session`'s seat and how many wait for it.
    pub(super) fn seat_status(&self, session: &Session) -> crate::ipc::SeatStatus {
        let pending = session
            .committee()
            .and_then(|c| self.store.pending_for(&session.agent, c).ok())
            .map_or(0, |items| items.len());
        let held = self
            .store
            .queued_for(&session.session_id)
            .map_or(0, |items| items.len());
        crate::ipc::SeatStatus {
            hosted: self.runs_hosted(session),
            auto_push: self.auto_push(session),
            unread: u32::try_from(pending + held).unwrap_or(u32::MAX),
        }
    }

    /// Tell the person, once per message, that `events` wait on
    /// `session` (see the module docs).
    pub(super) fn nudge<'a>(
        &self,
        nudge: Nudge,
        session: &Session,
        events: impl IntoIterator<Item = &'a Event>,
    ) {
        let Some(notifications) = &self.notifications else {
            return;
        };
        if Self::is_companion(session) || Self::is_managed_acp(session) {
            return;
        }
        let people = self.people();
        let aliases = lock(&self.display_aliases).as_ref().map(|(_, a)| a.clone());
        let locale = self.locale;
        for event in events {
            if event.from.as_senator() == Some(&session.agent)
                || !worth_nudging(event, &people, &self.config.person)
                || !self.nudged.first(&event.committee, event.seq)
            {
                continue;
            }
            let name = |m: &Mention| {
                crate::person::shown(m, Some(&event.committee), aliases.as_ref(), locale)
            };
            let seat = name(&Mention::Senator(session.agent.clone()));
            let sender = crate::person::plain(
                &crate::person::byline(&event.from, event.on_behalf_of.as_ref()),
                name,
            );
            tracing::info!(
                session = %session.session_id,
                committee = %event.committee,
                seq = %event.seq,
                ?nudge,
                "told the person a message waits on a local seat"
            );
            notifications.push(News {
                committee: event.committee.clone(),
                line: nudge_line(nudge, &seat, &sender, locale),
            });
        }
    }

    /// [`Nudge::Unmanaged`] for `events`, when `session` is not hosted.
    pub(super) fn nudge_unmanaged<'a>(
        &self,
        session: &Session,
        events: impl IntoIterator<Item = &'a Event>,
    ) {
        if self.notifications.is_some() && !self.runs_hosted(session) {
            self.nudge(Nudge::Unmanaged, session, events);
        }
    }

    /// [`Nudge::Unconsumed`] for what in `rows` is due, `session` hosted
    /// and nothing in `rows` seen. Returns when to look again for the rest.
    pub(super) fn nudge_unconsumed(
        &self,
        session: &Session,
        rows: &[&crate::state::Tracked],
    ) -> Option<Instant> {
        self.notifications.as_ref()?;
        let people = self.people();
        let typed_ago = self.typed_ago(session);
        let now = Instant::now();
        let mut due = Vec::new();
        let mut next: Option<Duration> = None;
        for row in rows {
            let event = &row.item.event;
            if self.nudged.contains(&event.committee, event.seq)
                || !worth_nudging(event, &people, &self.config.person)
            {
                continue;
            }
            let enqueued_ago = (chrono::Utc::now() - row.item.enqueued_at)
                .to_std()
                .unwrap_or_default();
            let waited = unconsumed_waited(
                enqueued_ago,
                self.dialogue_holds.released_ago(&row.item.key(), now),
            );
            match unconsumed_due(classify(event, &people), waited, typed_ago) {
                Some(Duration::ZERO) => due.push(event),
                Some(wait) => next = Some(next.map_or(wait, |n| n.min(wait))),
                None => {}
            }
        }
        self.nudge(Nudge::Unconsumed, session, due);
        next.map(|wait| Instant::now() + wait.max(Duration::from_millis(50)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notify::{Notifications, Recording};
    use senate_core::NewEvent;
    use std::sync::atomic::AtomicUsize;

    fn people() -> People {
        People::new(["wendell".parse().unwrap()])
    }

    fn person() -> Name {
        "wendell".parse().unwrap()
    }

    fn committee() -> CommitteeId {
        "project".parse().unwrap()
    }

    fn who(name: &str) -> Address {
        Address::senator(&name.parse::<SenatorName>().unwrap())
    }

    fn event_from(from: Address, kind: Kind, seq: u64) -> Event {
        NewEvent::new(committee(), kind, from, "body")
            .to(who("codex-1"))
            .into_event(Seq(seq), chrono::Utc::now())
    }

    fn event(from: &str, kind: Kind, seq: u64) -> Event {
        event_from(who(from), kind, seq)
    }

    /// A nudger as the daemon has one: dedup in front of the coalescing
    /// queue, a recording notifier behind it.
    fn nudger(rec: &Arc<Recording>, locale: Locale) -> (Nudged, Notifications) {
        let n = Notifications::spawn(
            rec.clone(),
            Duration::from_millis(20),
            Arc::new(AtomicUsize::new(0)),
            locale,
        );
        (Nudged::default(), n)
    }

    fn offer(nudged: &Nudged, n: &Notifications, event: &Event, nudge: Nudge, locale: Locale) {
        if worth_nudging(event, &people(), &person()) && nudged.first(&event.committee, event.seq) {
            n.push(News {
                committee: event.committee.clone(),
                line: nudge_line(nudge, "codex-1", "claude-a", locale),
            });
        }
    }

    #[tokio::test]
    async fn an_unmanaged_seat_is_nudged_once_per_message_in_either_language() {
        for (locale, says) in [
            (
                Locale::En,
                "📩 codex-1 has a new message from claude-a (unmanaged session: trigger it in your terminal, or use senate spawn for auto-push)",
            ),
            (
                Locale::Zh,
                "📩 codex-1 有来自 claude-a 的新消息待处理（非托管会话请切到终端触发，或改用 senate spawn 自动接收）",
            ),
        ] {
            let rec = Recording::new();
            let (nudged, n) = nudger(&rec, locale);
            let question = event("claude-a", Kind::Question, 7);
            offer(&nudged, &n, &question, Nudge::Unmanaged, locale);
            tokio::time::sleep(Duration::from_millis(120)).await;
            // The same message again (another pass, another attempt): quiet.
            offer(&nudged, &n, &question, Nudge::Unmanaged, locale);
            tokio::time::sleep(Duration::from_millis(120)).await;
            assert_eq!(
                rec.posted(),
                [("Senate · project".to_string(), says.to_string())]
            );
        }
    }

    #[tokio::test]
    async fn a_burst_of_unmanaged_messages_is_one_notification() {
        let rec = Recording::new();
        let (nudged, n) = nudger(&rec, Locale::En);
        for seq in 1..=5 {
            offer(
                &nudged,
                &n,
                &event("claude-a", Kind::Request, seq),
                Nudge::Unmanaged,
                Locale::En,
            );
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(rec.posted().len(), 1, "{:?}", rec.posted());
        assert!(rec.posted()[0].1.starts_with("5 new for you"));
    }

    #[test]
    fn bookkeeping_the_checks_own_notes_and_the_persons_words_are_never_nudged() {
        let p = people();
        let me = person();
        assert!(worth_nudging(
            &event("claude-a", Kind::Question, 1),
            &p,
            &me
        ));
        assert!(worth_nudging(
            &event_from(Address::Speaker, Kind::Note, 2),
            &p,
            &me
        ));
        // A routine progress tick is bookkeeping.
        let tick = NewEvent::new(committee(), Kind::Status, who("claude-a"), "working")
            .in_thread(Seq(1))
            .with_meta(
                StatusPayload::META_KEY,
                serde_json::to_value(StatusPayload::new(StatusState::Processing)).unwrap(),
            )
            .into_event(Seq(3), chrono::Utc::now());
        assert_eq!(classify(&tick, &p), DeliveryClass::Bookkeeping);
        assert!(!worth_nudging(&tick, &p, &me));
        // The person's own words.
        assert!(!worth_nudging(&event("wendell", Kind::Request, 4), &p, &me));
        // The delivery check's note that something is not getting through.
        let mut note = event("claude-a", Kind::Note, 5);
        note.meta
            .insert(meta::DELIVERY_CHECK.into(), serde_json::json!({}));
        assert!(!worth_nudging(&note, &p, &me));
    }

    #[tokio::test]
    async fn a_hosted_message_unconsumed_past_the_threshold_is_nudged_once() {
        use DeliveryClass::*;
        let s = Duration::from_secs;
        // Before the threshold: look again when it is reached.
        assert_eq!(unconsumed_due(Blocking, s(10), None), Some(s(20)));
        assert_eq!(unconsumed_due(Urgent, s(30), None), Some(Duration::ZERO));
        assert_eq!(
            unconsumed_due(Blocking, s(300), Some(s(500))),
            Some(Duration::ZERO)
        );
        // Informational and bookkeeping never.
        assert_eq!(unconsumed_due(Informational, s(300), None), None);
        assert_eq!(unconsumed_due(Bookkeeping, s(300), None), None);
        // Someone talking with the session: not until they go quiet.
        assert_eq!(unconsumed_due(Urgent, s(40), Some(s(30))), Some(s(60)));

        let rec = Recording::new();
        let (nudged, n) = nudger(&rec, Locale::En);
        let question = event("claude-a", Kind::Question, 9);
        // Every delivery-check pass sees it again; one notification.
        for _ in 0..4 {
            if unconsumed_due(Blocking, s(45), None) == Some(Duration::ZERO) {
                offer(&nudged, &n, &question, Nudge::Unconsumed, Locale::En);
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            rec.posted(),
            [(
                "Senate · project".to_string(),
                "⏳ codex-1 has not taken the message from claude-a yet (waiting 30s): check its terminal or senate attach".to_string()
            )]
        );
        assert!(nudged.contains(&committee(), Seq(9)));
    }

    /// Time a conversation held a message is not time it went unread: the
    /// count starts again when the hold lets it go.
    #[test]
    fn unread_time_counts_from_the_dialogue_release() {
        use DeliveryClass::*;
        let s = Duration::from_secs;
        // Never held: from when it came in.
        assert_eq!(unconsumed_waited(s(73), None), s(73));
        // The incident: in 73s ago, held 72.85s, let go just now.
        let waited = unconsumed_waited(s(73), Some(Duration::ZERO));
        assert_eq!(waited, Duration::ZERO);
        assert_eq!(
            unconsumed_due(Blocking, waited, Some(s(90))),
            Some(UNCONSUMED_AFTER),
            "a full window to take it after the release"
        );
        // Let go 31s ago and still unread: due.
        let waited = unconsumed_waited(s(103), Some(s(31)));
        assert_eq!(
            unconsumed_due(Blocking, waited, Some(s(121))),
            Some(Duration::ZERO)
        );
        // A release can never make it look older than it is.
        assert_eq!(unconsumed_waited(s(5), Some(s(600))), s(5));
    }

    #[test]
    fn the_status_line_says_hosted_or_unmanaged_and_how_many_unread() {
        let c = committee();
        let status = |hosted, auto_push, unread| crate::ipc::SeatStatus {
            hosted,
            auto_push,
            unread,
        };
        assert_eq!(
            status(true, true, 0).line(&c, "codex-1", Locale::En),
            "Status: project · codex-1 · auto-push (hosted) · 0 unread"
        );
        assert_eq!(
            status(false, false, 3).line(&c, "codex-1", Locale::En),
            "Status: project · codex-1 · manual-pull (unmanaged) · 3 unread"
        );
        assert_eq!(
            status(false, true, 1).line(&c, "claude-a", Locale::En),
            "Status: project · claude-a · auto-push (unmanaged) · 1 unread"
        );
        assert_eq!(
            status(true, true, 2).line(&c, "codex-1", Locale::Zh),
            "状态：project · codex-1 · 自动推送（托管） · 2 条未读"
        );
        assert_eq!(
            status(false, false, 5).line(&c, "codex-1", Locale::Zh),
            "状态：project · codex-1 · 手动拉取（非托管） · 5 条未读"
        );
    }
}
