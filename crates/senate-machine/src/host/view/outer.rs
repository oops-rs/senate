//! What the grid says to the terminal around it, which shows it even in a
//! background tab: a title with how many things wait on the person, and the
//! program status (`OSC 7501`) of the sessions together, where the terminal
//! asks for that.

use std::collections::BTreeSet;

use super::brief::Need;
use super::{Mode, State, Viewer};
use crate::host::terminal::status;
use crate::host::title;
use crate::ipc::AttentionTier;

#[derive(Default)]
pub(super) struct Outer {
    /// Holds what the terminal answered to [`status::ASK`], if it did.
    replies: status::Replies,
    /// The start of an answer that may be a key instead, passed on as one.
    passed: Vec<u8>,
    title: String,
    report: Option<String>,
}

impl Outer {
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
        if let Some(caps) = &self.replies.caps
            && let Some(state) = viewer.outer_state(waiting)
            && let Some(report) = status::report(caps, state, None, "senate", &self.title)
            && self.report.as_ref() != Some(&report)
        {
            out.push_str(&report);
            self.report = Some(report);
        }
        out
    }

    /// A paint may have been lost: say all of it again.
    pub(super) fn forget(&mut self) {
        self.title.clear();
        if let Some(report) = &mut self.report {
            report.clear();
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

impl Viewer {
    /// How many things wait on the person: sessions at a prompt, and what
    /// the Inbox lists for them to decide or accept. News is not counted.
    fn waiting(&self) -> usize {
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
        sessions.len() + others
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

    /// The sessions' state together. One session alone is not listed again
    /// while it is watched, so its state is not known.
    fn outer_state(&self, waiting: usize) -> Option<&'static str> {
        if self.mode == Mode::One {
            return None;
        }
        let any = |test: &dyn Fn(&super::Session) -> bool| {
            self.tiles
                .iter()
                .any(|t| self.sidebar.includes(&t.session) && test(&t.session))
        };
        Some(if waiting > 0 {
            "blocked"
        } else if any(&|s| s.state == State::Working || s.attention_tier == AttentionTier::Working)
        {
            "working"
        } else if any(&|s| s.attention_tier == AttentionTier::DoneUnread) {
            "done"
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
        assert_eq!(outer.changes(&viewer), said("idle", "senate watch"));
        assert_eq!(outer.changes(&viewer), "", "said once");

        viewer.tiles[0].session.attention_tier = AttentionTier::DoneUnread;
        assert_eq!(outer.changes(&viewer), said("done", "senate watch"));
        viewer.tiles[1].session.attention_tier = AttentionTier::Working;
        assert_eq!(outer.changes(&viewer), said("working", "senate watch"));
        viewer.tiles[0].session.attention_tier = AttentionTier::NeedsYou;
        let one = "1 needs you · senate watch";
        assert_eq!(
            outer.changes(&viewer),
            format!("\x1b]2;{one}\x07{}", said("blocked", one))
        );
        viewer.tiles[1].session.attention_tier = AttentionTier::NeedsYou;
        let two = "2 need you · senate watch";
        let both = format!("\x1b]2;{two}\x07{}", said("blocked", two));
        assert_eq!(outer.changes(&viewer), both);
        outer.forget();
        assert_eq!(outer.changes(&viewer), both);
        assert_eq!(outer.close(), b"\x1b[23;0t\x1b]7501;state=clear\x1b\\");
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
