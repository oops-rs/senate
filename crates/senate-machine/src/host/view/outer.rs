//! What the grid says to the terminal around it, which shows it even in a
//! background tab: a title with how many things wait on the person, and the
//! program status (`OSC 7501`), where the terminal takes that. Each session
//! has a record of its own. The grid's says whether anything works, and
//! whether something other than a session waits on the person.

use std::collections::{BTreeMap, BTreeSet};
use std::hash::{DefaultHasher, Hash as _, Hasher as _};

use super::brief::Need;
use super::{Approval, Mode, Session, State, Viewer};
use crate::host::terminal::status;
use crate::host::title;
use crate::ipc::AttentionTier;

/// How many sessions are reported. A terminal keeps a limited number.
const SESSIONS: usize = 64;

/// What was last said of a session.
struct Said {
    report: String,
    /// The completion that "done" stood for.
    done: Option<Option<i64>>,
}

#[derive(Default)]
pub(super) struct Outer {
    wording: status::Wording,
    /// By record ID.
    sessions: BTreeMap<String, Said>,
    /// Completions the person has seen, and those from before the first
    /// report: they are no news.
    seen: BTreeMap<String, Option<i64>>,
    listed: bool,
    /// Holds what the terminal answered to [`status::ASK`], if it did.
    replies: status::Replies,
    /// The start of an answer that may be a key instead, passed on as one.
    passed: Vec<u8>,
    title: String,
    report: Option<String>,
}

impl Outer {
    pub(super) fn new(wording: status::Wording) -> Self {
        Self {
            wording,
            ..Self::default()
        }
    }

    /// Sent before anything else is asked, so that its answer comes first.
    pub(super) const ASK: &[u8] = status::ASK;

    /// Take the terminal's answer out of what was `typed`. Over a slow
    /// connection it can come late and in pieces, and must never be read as
    /// keys. An Escape is passed on at once.
    pub(super) fn answered(&mut self, typed: &[u8]) -> Vec<u8> {
        let passed = std::mem::take(&mut self.passed);
        let known = self.replies.caps.is_some();
        let mut keys = self.replies.feed(&passed);
        keys.extend(self.replies.feed(typed));
        self.passed = self.replies.flush_key();
        keys.extend_from_slice(&self.passed);
        let was_answer = !known && self.replies.caps.is_some();
        if !was_answer && keys.starts_with(&passed) {
            keys.drain(..passed.len());
        }
        keys
    }

    /// The person typed. A terminal then drops every "done", so those
    /// sessions have to be reported again. Whether there are any.
    pub(super) fn attended(&mut self) -> bool {
        let mut any = false;
        for (id, said) in &mut self.sessions {
            if let Some(since) = said.done.take() {
                self.seen.insert(id.clone(), since);
                any = true;
            }
        }
        any
    }

    /// Save the terminal's title before the first [`Self::changes`].
    pub(super) fn open(&mut self, viewer: &Viewer) -> Vec<u8> {
        self.title = viewer.outer_title(viewer.waiting());
        title::set(&self.title)
    }

    /// What to write so that the terminal says what the view shows now.
    pub(super) fn changes(&mut self, viewer: &Viewer) -> String {
        let waiting = viewer.waiting();
        let mut out = String::new();
        let title = viewer.outer_title(waiting);
        if title != self.title {
            out.push_str(&title::change(&title));
            self.title = title;
        }
        let Some(caps) = self.replies.caps.clone() else {
            return out;
        };
        if let Some(state) = viewer.outer_state()
            && let Some(report) = (status::Report {
                state,
                app: Some("senate"),
                title: &self.title,
                ..status::Report::default()
            })
            .encode(&caps)
            && self.report.as_ref() != Some(&report)
        {
            out.push_str(&report);
            self.report = Some(report);
        }
        if viewer.mode != Mode::One {
            self.sessions(viewer, &caps, &mut out);
        }
        out
    }

    fn sessions(&mut self, viewer: &Viewer, caps: &str, out: &mut String) {
        let mut wording = self.wording;
        wording.locale = viewer.locale;
        let mut listed = BTreeSet::new();
        for session in viewer.reported_sessions() {
            let id = record_id(session);
            let since = session.attention_since;
            let (state, kind, message) = match session.approval.as_ref() {
                Some(Approval::Request { summary, .. }) => (
                    "blocked",
                    Some("permission"),
                    Some(wording.permission(None, Some(summary))),
                ),
                Some(Approval::Hosted(prompt)) => (
                    "blocked",
                    Some(if prompt.screen {
                        "question"
                    } else {
                        "permission"
                    }),
                    Some(wording.prompt(prompt)),
                ),
                None => match session.attention_tier {
                    AttentionTier::NeedsYou => {
                        ("blocked", Some("question"), Some(wording.question()))
                    }
                    _ if session.works() => ("working", None, None),
                    AttentionTier::DoneUnread => {
                        if !self.listed {
                            self.seen.insert(id.clone(), since);
                        }
                        if self.seen.get(&id) == Some(&since) {
                            ("idle", None, None)
                        } else {
                            ("done", None, None)
                        }
                    }
                    _ => ("idle", None, None),
                },
            };
            if state == "working" {
                self.seen.remove(&id);
            }
            // No `app`: a terminal may show the first it finds as the tab's.
            let report = status::Report {
                id: Some(&id),
                state,
                kind,
                message: message.as_deref(),
                title: &format!("{}::{}", session.committee, session.alias),
                ..status::Report::default()
            };
            let Some(report) = report.encode(caps) else {
                continue;
            };
            let done = (state == "done").then_some(since);
            if self
                .sessions
                .get(&id)
                .is_none_or(|said| said.report != report)
            {
                out.push_str(&report);
                self.sessions.insert(id.clone(), Said { report, done });
            }
            listed.insert(id);
        }
        self.listed = true;
        self.sessions.retain(|id, _| {
            let stays = listed.contains(id);
            if !stays {
                out.push_str(&format!("\x1b]7501;state=clear:id={id}\x1b\\"));
            }
            stays
        });
        self.seen.retain(|id, _| listed.contains(id));
    }

    /// A paint may have been lost: say all of it again.
    pub(super) fn forget(&mut self) {
        self.title.clear();
        if let Some(report) = &mut self.report {
            report.clear();
        }
        for said in self.sessions.values_mut() {
            said.report.clear();
        }
    }

    pub(super) fn close(&self) -> Vec<u8> {
        let mut out = title::RESTORE.to_vec();
        if self.report.is_some() {
            out.extend_from_slice(status::CLEAR);
        }
        out
    }
}

/// A record ID takes few characters, and a session's key has others.
fn record_id(session: &Session) -> String {
    let mut hasher = DefaultHasher::new();
    session.key.hash(&mut hasher);
    format!("session/{:016x}", hasher.finish())
}

impl Session {
    fn works(&self) -> bool {
        self.state == State::Working || self.attention_tier == AttentionTier::Working
    }
}

impl Viewer {
    /// The sessions the terminal is told of one by one.
    fn reported_sessions(&self) -> impl Iterator<Item = &Session> {
        self.tiles
            .iter()
            .map(|tile| &tile.session)
            .filter(|s| {
                s.state != State::Stopped
                    && s.attention_tier != AttentionTier::Inactive
                    && self.sidebar.includes(s)
                    && !self.conferences.ephemeral(s)
            })
            .take(SESSIONS)
    }

    /// How many things wait on the person: sessions at a prompt, and what
    /// the Inbox lists for them to decide or accept. News is not counted.
    fn waiting(&self) -> usize {
        let (sessions, others) = self.waits();
        sessions + others
    }

    /// Sessions, and other things, that wait on the person.
    fn waits(&self) -> (usize, usize) {
        let sessions: BTreeSet<usize> = self
            .tiles
            .iter()
            .enumerate()
            .filter(|(_, t)| {
                (t.session.approval.is_some()
                    || t.session.attention_tier == AttentionTier::NeedsYou)
                    && self.sidebar.includes(&t.session)
                    && !self.conferences.ephemeral(&t.session)
            })
            .map(|(i, _)| i)
            .collect();
        let others = self
            .needs_you()
            .into_iter()
            .filter(|item| !matches!(item.need, Need::Prompt | Need::Unread))
            .filter(|item| item.tile.is_none_or(|tile| !sessions.contains(&tile)))
            .count();
        (sessions.len(), others)
    }

    fn outer_title(&self, waiting: usize) -> String {
        if self.mode == Mode::One {
            return self
                .tiles
                .first()
                .map_or_else(|| "senate".to_owned(), |t| t.session.alias.clone());
        }
        match waiting {
            0 => "senate watch".to_owned(),
            n => self.locale.pick(
                format!("{n} 项等你处理 · senate watch"),
                format!(
                    "{n} {} you · senate watch",
                    if n == 1 { "needs" } else { "need" }
                ),
            ),
        }
    }

    /// The grid's own state: what the records of the sessions do not say.
    /// One session alone is not listed again while it is watched, so its
    /// state is not known.
    fn outer_state(&self) -> Option<&'static str> {
        if self.mode == Mode::One {
            return None;
        }
        Some(if self.waits().1 > 0 {
            "blocked"
        } else if self
            .tiles
            .iter()
            .any(|t| self.sidebar.includes(&t.session) && t.session.works())
        {
            "working"
        } else {
            "idle"
        })
    }
}

#[cfg(test)]
mod tests {
    use base64::{Engine as _, engine::general_purpose::STANDARD};

    use super::*;
    use crate::host::view::tests::viewer_session;

    fn said(state: &str, title: &str) -> String {
        format!(
            "\x1b]7501;state={state}:app=senate:title={}\x1b\\",
            STANDARD.encode(title)
        )
    }

    #[tokio::test]
    async fn the_title_counts_what_waits_and_the_status_follows() {
        let mut viewer = Viewer::new(Mode::Grid, None);
        viewer.locale = senate_core::Locale::En;
        viewer.list(vec![viewer_session("north"), viewer_session("south")]);
        let mut outer = Outer::default();
        assert_eq!(
            outer.answered(b"a\x1b]7501;?:states=idle,working,done,blocked\x1b\\\x1b"),
            b"a\x1b",
            "what was typed is kept, an Escape too"
        );
        assert_eq!(
            outer.open(&viewer),
            b"\x1b[22;0t\x1b]2;senate watch\x07",
            "the terminal's own title is saved first"
        );
        let mut changes = |viewer: &Viewer| own(&outer.changes(viewer));
        assert_eq!(changes(&viewer), said("idle", "senate watch"));
        assert_eq!(changes(&viewer), "", "said once");

        viewer.tiles[1].session.attention_tier = AttentionTier::Working;
        assert_eq!(changes(&viewer), said("working", "senate watch"));
        // The session's own record says that it waits.
        viewer.tiles[0].session.attention_tier = AttentionTier::NeedsYou;
        let one = "1 needs you · senate watch";
        let first = format!("\x1b]2;{one}\x07{}", said("working", one));
        assert_eq!(changes(&viewer), first);
        outer.forget();
        assert_eq!(own(&outer.changes(&viewer)), first);
        assert_eq!(outer.close(), b"\x1b[23;0t\x1b]7501;state=clear\x1b\\");
    }

    /// `changes` without the records of the sessions.
    fn own(changes: &str) -> String {
        let records = changes.split_inclusive("\x1b\\");
        records.filter(|r| !r.contains(":id=")).collect()
    }

    /// The records of the sessions in `changes`: state, kind, message, title.
    fn records(changes: &str) -> Vec<String> {
        let records = changes.split_inclusive("\x1b\\");
        records
            .filter(|r| r.contains(":id=session/"))
            .map(|r| {
                let body = r
                    .trim_start_matches("\x1b]7501;")
                    .trim_end_matches("\x1b\\");
                assert!(!body.contains("app="), "{body}");
                let words = body.split(':').filter_map(|pair| {
                    let (key, value) = pair.split_once('=')?;
                    match key {
                        "id" => None,
                        "msg" | "title" => {
                            Some(String::from_utf8(STANDARD.decode(value).unwrap()).unwrap())
                        }
                        _ => Some(value.to_owned()),
                    }
                });
                words.collect::<Vec<_>>().join(" | ")
            })
            .collect()
    }

    #[tokio::test]
    async fn each_session_has_its_own_record() {
        let mut viewer = Viewer::new(Mode::Grid, None);
        viewer.locale = senate_core::Locale::En;
        let session = |alias: &str, tier| Session {
            committee: "refund".into(),
            attention_tier: tier,
            attention_since: Some(1),
            ..viewer_session(alias)
        };
        let done = AttentionTier::DoneUnread;
        viewer.list(vec![
            session("north", AttentionTier::Working),
            session("south", done),
        ]);
        let mut outer = Outer::default();
        outer.answered(b"\x1b]7501;?\x07");
        outer.open(&viewer);
        // What was done before the grid opened is no news.
        assert_eq!(
            records(&outer.changes(&viewer)),
            ["working | refund::north", "idle | refund::south"]
        );
        assert!(outer.changes(&viewer).is_empty(), "said once");

        viewer.tiles[0].session.attention_tier = done;
        assert_eq!(
            records(&outer.changes(&viewer)),
            ["done | refund::north"],
            "only what changed"
        );
        // The terminal drops a "done" at the next key.
        assert!(outer.attended());
        assert!(!outer.attended());
        assert_eq!(records(&outer.changes(&viewer)), ["idle | refund::north"]);
        viewer.tiles[0].session.attention_since = Some(2);
        assert_eq!(records(&outer.changes(&viewer)), ["done | refund::north"]);
        assert!(outer.attended(), "the next completion is news again");

        // No command unless it is switched on.
        let command = "curl -H 'Authorization: token'";
        viewer.tiles[0].session.approval = Some(Approval::Hosted(crate::ipc::HostedPrompt {
            notice_id: None,
            tool: Some(command.into()),
            kind: Some(crate::ipc::PromptKind::Command),
            since: chrono::Utc::now(),
            screen: false,
        }));
        viewer.tiles[1].session.approval = Some(Approval::Request {
            id: "1".into(),
            summary: command.into(),
        });
        let asks = "blocked | permission |";
        assert_eq!(
            records(&outer.changes(&viewer)),
            [
                format!("{asks} Wants to run a command | refund::north"),
                format!("{asks} Asks for permission | refund::south"),
            ]
        );
        outer.wording.commands = true;
        assert_eq!(
            records(&outer.changes(&viewer)),
            [
                format!("{asks} Wants to run a command: {command} | refund::north"),
                format!("{asks} Asks for permission: {command} | refund::south"),
            ]
        );

        // One that is gone is taken back, and no other.
        viewer.list(vec![session("north", AttentionTier::Idle)]);
        assert_eq!(
            records(&outer.changes(&viewer)),
            ["idle | refund::north", "clear"]
        );
    }

    #[test]
    fn a_late_answer_in_pieces_is_never_typed() {
        let answer = b"\x1b]7501;?:states=idle,done\x1b\\";
        for split in 1..answer.len() {
            let mut outer = Outer::default();
            assert_eq!(outer.answered(b"j\x1b"), b"j\x1b");
            let mut keys = outer.answered(&answer[..split]);
            keys.extend(outer.answered(&answer[split..]));
            keys.extend(outer.answered(b"k\x1b[A"));
            let typed: Vec<u8> = keys.into_iter().filter(|b| !b"\x1b]".contains(b)).collect();
            assert_eq!(typed, b"k[A", "split at {split}");
            assert_eq!(outer.replies.caps.as_deref(), Some(":states=idle,done"));
        }
    }

    #[tokio::test]
    async fn a_terminal_that_did_not_answer_gets_the_title_only() {
        let mut viewer = Viewer::new(Mode::Grid, None);
        viewer.locale = senate_core::Locale::En;
        viewer.list(vec![viewer_session("north")]);
        viewer.tiles[0].session.attention_tier = AttentionTier::NeedsYou;
        let mut outer = Outer::default();
        assert_eq!(outer.answered(b"q"), b"q");
        outer.open(&viewer);
        assert_eq!(outer.changes(&viewer), "");
        assert_eq!(outer.close(), title::RESTORE);

        // One session: its name, and no state that could be out of date.
        let mut one = Viewer::new(Mode::One, None);
        one.list(vec![viewer_session("north")]);
        outer.answered(b"\x1b]7501;?\x07");
        assert!(outer.open(&one).ends_with(b"north\x07"));
        assert_eq!(outer.changes(&one), "");
    }
}
