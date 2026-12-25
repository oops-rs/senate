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
//! - **Stuck** ([`Nudge::Stuck`]): the delivery check
//!   ([`super::delivery_check`]) found that a blocking or urgent message
//!   does not get through to a hosted session, for a reason only a person
//!   can clear: a prompt or a draft in its terminal, or no answer to any
//!   wake. A session at work is not stuck: it takes the message itself when
//!   its step ends, so nobody is told.
//!
//! Either is said once per `(committee, seq)` for the daemon's run. Never
//! for bookkeeping (it is not queued at all), the delivery check's own
//! notes, or the person's own words, and never for Senate's own sessions
//! (the companion, a managed ACP agent): nobody sits at their terminal.

use super::delivery::{DeliveryClass, classify};
use super::delivery_check::Why;
use super::*;
use crate::notify::News;
use senate_core::Mention;

/// Messages remembered as nudged: the newest this many.
const NUDGED_CAP: usize = 4096;

/// Why the person is nudged about a message (see the module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Nudge {
    Unmanaged,
    Stuck(Why),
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
}

/// Whether `event` is worth a nudge at all: something an agent acts on,
/// not bookkeeping, not the delivery check's own note, not `person`'s own
/// words.
pub(super) fn worth_nudging(event: &Event, people: &People, person: &Name) -> bool {
    classify(event, people) != DeliveryClass::Bookkeeping
        && !event.meta.contains_key(meta::DELIVERY_CHECK)
        && !event.from.as_senator().is_some_and(|s| s.name() == person)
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
        (Nudge::Stuck(Why::Prompt), Locale::Zh) => format!(
            "⏳ {seat} 的终端停在一个提示上，来自 {sender} 的消息因此送不到：用 senate attach 到终端里决定"
        ),
        (Nudge::Stuck(Why::Prompt), Locale::En) => format!(
            "⏳ A prompt in {seat}'s terminal holds up the message from {sender}: decide there \
             with senate attach"
        ),
        (Nudge::Stuck(Why::Draft), Locale::Zh) => format!(
            "⏳ {seat} 的输入框里有未发送的文字，来自 {sender} 的消息因此送不到：用 senate attach 发送或清除它"
        ),
        (Nudge::Stuck(Why::Draft), Locale::En) => format!(
            "⏳ Unsent text in {seat}'s terminal holds up the message from {sender}: send or \
             clear it with senate attach"
        ),
        (Nudge::Stuck(_), Locale::Zh) => {
            format!(
                "⏳ {seat} 没有回应，还没接收来自 {sender} 的消息：用 senate attach 看看它的终端"
            )
        }
        (Nudge::Stuck(_), Locale::En) => format!(
            "⏳ {seat} does not respond and has not taken the message from {sender}: check its \
             terminal with senate attach"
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

    /// [`Nudge::Stuck`] for what a peer waits on in `rows`, which the
    /// delivery check found stuck because of `why`. Nothing for a session
    /// that is only busy, or one Senate does not host (told already, see
    /// [`Self::nudge_unmanaged`]).
    pub(super) fn nudge_stuck(&self, session: &Session, why: Why, rows: &[&crate::state::Tracked]) {
        if matches!(why, Why::Busy | Why::NotHosted) {
            return;
        }
        let people = self.people();
        let events = rows
            .iter()
            .filter(|row| !row.stuck())
            .map(|row| &row.item.event)
            .filter(|event| {
                matches!(
                    classify(event, &people),
                    DeliveryClass::Urgent | DeliveryClass::Blocking
                )
            });
        self.nudge(Nudge::Stuck(why), session, events);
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

    #[test]
    fn a_stuck_nudge_says_what_the_person_can_do_in_either_language() {
        let line = |why, locale| nudge_line(Nudge::Stuck(why), "codex-1", "claude-a", locale);
        assert_eq!(
            line(Why::NoResponse, Locale::En),
            "⏳ codex-1 does not respond and has not taken the message from claude-a: check its terminal with senate attach"
        );
        assert_eq!(
            line(Why::Prompt, Locale::En),
            "⏳ A prompt in codex-1's terminal holds up the message from claude-a: decide there with senate attach"
        );
        assert_eq!(
            line(Why::Draft, Locale::En),
            "⏳ Unsent text in codex-1's terminal holds up the message from claude-a: send or clear it with senate attach"
        );
        for why in [Why::NoResponse, Why::Prompt, Why::Draft, Why::OldHost] {
            let zh = line(why, Locale::Zh);
            assert!(
                zh.starts_with('⏳') && zh.contains("codex-1") && zh.contains("claude-a"),
                "{zh}"
            );
        }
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
