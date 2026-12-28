//! Program Status Protocol for the outer terminal only.
use crate::host::{
    dnd::{DropTo, LocalDrop, RemoteDrop},
    view::relist::Events,
};
use crate::ipc::{self, AttentionTier as Tier, PromptKind, Request};
use base64::{Engine, engine::general_purpose::STANDARD};
use senate_core::Locale;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::sync::{Notify, oneshot, watch};

const PREFIX: &[u8] = b"\x1b]7501;?";
/// Ask the terminal whether it takes reports.
pub(in crate::host) const ASK: &[u8] = b"\x1b]7501;?\x1b\\";
pub(in crate::host) const CLEAR: &[u8] = b"\x1b]7501;state=clear\x1b\\";

/// Whether a terminal that answered `caps` takes `value` for `key`.
fn supports(caps: &str, key: &str, value: &str) -> bool {
    caps.split(':')
        .filter_map(|p| p.split_once('='))
        .find(|p| p.0 == key)
        .is_none_or(|(_, list)| list.split(',').any(|v| v == value))
}

/// One record of the protocol.
#[derive(Default)]
pub(in crate::host) struct Report<'a> {
    /// Which record; none is the terminal's own.
    pub id: Option<&'a str>,
    pub state: &'a str,
    pub kind: Option<&'a str>,
    pub app: Option<&'a str>,
    pub message: Option<&'a str>,
    pub title: &'a str,
}

impl Report<'_> {
    /// For a terminal that answered `caps`; `None` when it does not take
    /// that state.
    pub fn encode(&self, caps: &str) -> Option<String> {
        if !supports(caps, "states", self.state) {
            return None;
        }
        // A control character would make the terminal drop the whole report.
        let text = |key: &str, text: &str| {
            let text: String = text.chars().filter(|c| !c.is_control()).collect();
            let text = text[..text.floor_char_boundary(192)].trim();
            if text.is_empty() {
                String::new()
            } else {
                format!(":{key}={}", STANDARD.encode(text))
            }
        };
        let plain = |key: &str, value: Option<&str>| {
            value.map_or_else(String::new, |value| format!(":{key}={value}"))
        };
        Some(format!(
            "\x1b]7501;state={}{}{}{}{}{}\x1b\\",
            self.state,
            plain("id", self.id),
            plain(
                "kind",
                self.kind.filter(|kind| supports(caps, "kinds", kind))
            ),
            plain("app", self.app),
            text("msg", self.message.unwrap_or_default()),
            text("title", self.title),
        ))
    }
}

/// How a report words what a session waits for.
#[derive(Clone, Copy, Default)]
pub(in crate::host) struct Wording {
    pub locale: Locale,
    /// `[ui] status_commands`: name the command or tool too.
    pub commands: bool,
}

impl Wording {
    pub fn load(config: &Path) -> Self {
        Self {
            locale: crate::config::BridgeConfig::locale_at(config),
            commands: crate::config::load_ui_config(config).status_commands,
        }
    }

    /// One line for a session at `prompt`. A terminal may keep it or send it
    /// on, so `asked` is in it only where the person chose that.
    pub fn permission(self, kind: Option<PromptKind>, asked: Option<&str>) -> String {
        let l = self.locale;
        let general = match kind {
            Some(PromptKind::Command) => l.pick("请求运行命令", "Wants to run a command"),
            Some(PromptKind::Edit) => l.pick("请求修改文件", "Wants to change files"),
            Some(PromptKind::Tool) => l.pick("请求使用工具", "Wants to use a tool"),
            None => l.pick("请求许可", "Asks for permission"),
        };
        match asked.filter(|asked| self.commands && !asked.trim().is_empty()) {
            Some(asked) => {
                let asked = crate::host_approval::tool_label(asked);
                l.pick(format!("{general}：{asked}"), format!("{general}: {asked}"))
            }
            None => general.to_owned(),
        }
    }

    pub fn question(self) -> String {
        self.locale
            .pick("终端里有一个问题等待回答", "Has a question in its terminal")
            .to_owned()
    }

    pub fn prompt(self, prompt: &ipc::HostedPrompt) -> String {
        if prompt.screen {
            self.question()
        } else {
            self.permission(prompt.kind, prompt.tool.as_deref())
        }
    }
}

#[derive(Default)]
pub(in crate::host) struct Replies {
    held: Vec<u8>,
    overflow: bool,
    pub caps: Option<String>,
}

impl Replies {
    // Only ambiguous key prefixes need the same short timeout as Alt keys.
    pub fn key_pending(&self) -> bool {
        matches!(self.held.as_slice(), b"\x1b" | b"\x1b]")
    }

    pub fn flush_key(&mut self) -> Vec<u8> {
        if self.key_pending() {
            std::mem::take(&mut self.held)
        } else {
            Vec::new()
        }
    }

    pub fn feed(&mut self, input: &[u8]) -> Vec<u8> {
        let mut keys = Vec::with_capacity(input.len());
        for &b in input {
            if self.held.len() < PREFIX.len() {
                if PREFIX[self.held.len()] == b {
                    self.held.push(b);
                } else {
                    keys.append(&mut self.held);
                    if b == 27 {
                        self.held.push(b);
                    } else {
                        keys.push(b);
                    }
                }
            } else if b == 7 || (b == b'\\' && self.held.last() == Some(&27)) {
                if !self.overflow
                    && let Ok(s) = std::str::from_utf8(&self.held[PREFIX.len()..])
                {
                    let s = s.trim_end_matches('\x1b');
                    if s.is_empty() || s.starts_with(':') {
                        self.caps = Some(s.to_owned());
                    }
                }
                self.held.clear();
                self.overflow = false;
            } else if b.is_ascii_control() && b != 27 {
                // A truncated answer must not swallow Ctrl-] or Enter.
                self.held.clear();
                self.overflow = false;
                keys.push(b);
            } else if self.held.len() < 4096 {
                self.held.push(b);
            } else {
                self.overflow = true;
                self.held[4095] = b;
            }
        }
        keys
    }
}

pub(super) enum Source<'a> {
    Local(&'a LocalDrop),
    Remote(&'a RemoteDrop),
    /// A scratch terminal, opened in this directory.
    Scratch(PathBuf),
}

#[derive(Clone, Debug, PartialEq)]
struct Sample {
    app: &'static str,
    tier: Tier,
    since: Option<i64>,
    kind: Option<&'static str>,
    message: Option<String>,
}

const LIMIT: Duration = Duration::from_secs(3);

impl Source<'_> {
    fn socket(&self) -> Option<&Path> {
        match self {
            Self::Local(d) => Some(&d.daemon_socket),
            Self::Remote(RemoteDrop {
                to: DropTo::Daemon(path),
                ..
            }) => Some(path),
            _ => None,
        }
    }

    /// The directory it works in, when that is on this machine.
    pub async fn folder(&self) -> Option<PathBuf> {
        match self {
            Self::Local(drop) => {
                let rows: ipc::SessionsReply =
                    ipc::request(&drop.daemon_socket, &Request::AttachChoices, LIMIT, LIMIT)
                        .await
                        .ok()?;
                rows.rows
                    .into_iter()
                    .find(|row| row.host_id == drop.host_id)
                    .map(|row| row.dir)
            }
            Self::Remote(_) => None,
            Self::Scratch(dir) => Some(dir.clone()),
        }
    }

    async fn sample(&self, wording: Wording) -> Option<Sample> {
        if let Self::Remote(RemoteDrop {
            to: DropTo::Paired(client),
            session_id,
        }) = self
        {
            let row = client
                .watch_list()
                .await
                .ok()?
                .into_iter()
                .find(|r| r.running && r.session == *session_id)?;
            return Some(Sample {
                app: crate::session::Runtime::parse(&row.runtime)?.as_str(),
                tier: row.attention_tier?,
                since: row.attention_since,
                kind: None,
                message: None,
            });
        }
        let socket = self.socket()?;
        // AttachChoices skips transcripts. Only Sessions includes cluster nodes.
        let request = if matches!(self, Self::Local(_)) {
            Request::AttachChoices
        } else {
            Request::Sessions
        };
        let rows: ipc::SessionsReply = ipc::request(socket, &request, LIMIT, LIMIT).await.ok()?;
        let row = rows.rows.into_iter().find(|r| {
            r.is_running()
                && match self {
                    Self::Local(d) => r.host_id == d.host_id,
                    Self::Remote(d) => r.session_id == d.session_id,
                    Self::Scratch(_) => false,
                }
        })?;
        let mut message = row.prompt.as_ref().map(|prompt| wording.prompt(prompt));
        let mut kind = row
            .prompt
            .map(|p| if p.screen { "question" } else { "permission" });
        if row.attention_tier == Tier::NeedsYou
            && kind != Some("permission")
            && matches!(self, Self::Local(_))
        {
            let approvals: ipc::ApprovalsReply =
                ipc::request(socket, &Request::Approvals, LIMIT, LIMIT)
                    .await
                    .ok()?;
            let asked = approvals
                .approvals
                .iter()
                .find(|a| a.session_id == row.session_id);
            (kind, message) = match asked {
                Some(asked) => (
                    Some("permission"),
                    Some(wording.permission(Some(asked.kind.into()), Some(&asked.summary))),
                ),
                None => (Some("question"), Some(wording.question())),
            };
        }
        Some(Sample {
            app: row.runtime.as_str(),
            tier: row.attention_tier,
            since: row.attention_since,
            kind,
            message,
        })
    }

    /// Say what the session does, on `tx`, whenever that changes. `input`
    /// tells of anything the terminal sent.
    pub async fn follow(
        &self,
        support: oneshot::Receiver<String>,
        tx: watch::Sender<Option<String>>,
        input: &Notify,
        label: &str,
        wording: Wording,
    ) {
        let Ok(caps) = support.await else {
            return std::future::pending().await;
        };
        if matches!(self, Self::Scratch(_)) {
            return std::future::pending().await;
        }
        let events = self.socket().map(|path| Events::follow(path.to_owned()));
        let mut state = State::default();
        loop {
            let sample = tokio::time::timeout(LIMIT, self.sample(wording))
                .await
                .ok()
                .flatten();
            // Replace even a pending report if the state becomes unknown
            // while the screen is partway through a control string.
            tx.send_replace(sample.as_ref().and_then(|s| state.report(s, &caps, label)));
            // Activity inferred from recent output can expire without a push.
            let period =
                if events.is_some() && sample.as_ref().is_some_and(|s| s.tier != Tier::Working) {
                    5
                } else {
                    2
                };
            let earliest = tokio::time::Instant::now() + Duration::from_secs(1);
            let wake = async {
                if let Some(events) = &events {
                    events.next().await;
                    tokio::time::sleep_until(earliest).await;
                } else {
                    std::future::pending().await
                }
            };
            let seen = async {
                loop {
                    input.notified().await;
                    if let Some(sample) = sample.as_ref().filter(|_| state.seen()) {
                        tx.send_replace(state.report(sample, &caps, label));
                    }
                }
            };
            tokio::select! {
                _ = tokio::time::timeout(Duration::from_secs(period), wake) => {}
                () = seen => {}
            }
        }
    }
}

#[derive(Default)]
struct State {
    working: bool,
    done: Option<i64>,
    /// The last report was "done", which a terminal keeps until it is seen.
    shows_done: bool,
    /// The person has seen that completion.
    seen: bool,
}

impl State {
    /// The terminal sent something, so the person is there. A terminal then
    /// drops a "done" and the program's name with it, while the program
    /// still runs. Whether there is something new to report.
    fn seen(&mut self) -> bool {
        let seen = std::mem::take(&mut self.shows_done);
        self.seen |= seen;
        seen
    }

    fn report(&mut self, s: &Sample, caps: &str, label: &str) -> Option<String> {
        let state = match s.tier {
            _ if s.kind.is_some() || s.tier == Tier::NeedsYou => "blocked",
            Tier::Working => {
                self.working = true;
                self.done = None;
                self.seen = false;
                "working"
            }
            Tier::DoneUnread => {
                self.working = false;
                if self.done != s.since {
                    self.done = s.since;
                    self.seen = false;
                }
                if self.seen { "idle" } else { "done" }
            }
            // A viewer can mark a completion read before the first listing
            // after a turn. Untimed Idle is unverifiable (History::project).
            Tier::Idle if s.since.is_some() => {
                if self.working {
                    self.done = s.since;
                    self.working = false;
                }
                if self.done == s.since && !self.seen {
                    "done"
                } else {
                    "idle"
                }
            }
            _ => return None,
        };
        self.shows_done = state == "done";
        let app = if s.app == "claude" {
            "claude-code"
        } else {
            s.app
        };
        Report {
            state,
            kind: s.kind,
            app: Some(app),
            // What was asked is over once it is not waited for.
            message: s.message.as_deref().filter(|_| state == "blocked"),
            title: label,
            ..Report::default()
        }
        .encode(caps)
    }
}

/// Deduplicate at the writer, since several observations can coalesce.
#[derive(Default)]
pub(super) struct Record(Option<String>);

impl Record {
    pub fn update(&mut self, report: Option<String>) -> Option<&[u8]> {
        if report.is_none() || report == self.0 {
            return None;
        }
        self.0 = report;
        self.0.as_deref().map(str::as_bytes)
    }

    pub fn clear(&self) -> &'static [u8] {
        if self.0.is_some() { CLEAR } else { b"" }
    }
}

// A write boundary need not be a VT or even UTF-8 boundary.
#[derive(Default, Clone, Copy, PartialEq)]
pub(super) enum Boundary {
    #[default]
    Ground,
    Escape,
    Intermediate,
    Csi,
    String(bool),
    End(bool),
    Utf8(u8),
}
impl Boundary {
    pub fn feed(&mut self, bytes: &[u8]) {
        use Boundary::*;
        for &b in bytes {
            *self = match (*self, b) {
                (_, 0x18 | 0x1a) | (End(_), b'\\') | (String(true), 7) => Ground,
                (String(osc), 27) => End(osc),
                (String(osc), _) => String(osc),
                (_, 27) => Escape,
                // An ESC inside a string either ends it or cancels it and
                // starts a sequence of its own.
                (Escape | End(_), b'[') => Csi,
                (Escape | End(_), b']') => String(true),
                (Escape | End(_), b'P' | b'_' | b'^' | b'X') => String(false),
                (Escape | End(_) | Intermediate, 0x20..=0x2f) => Intermediate,
                (Escape | End(_) | Intermediate, 0x30..=0x7e) | (Csi, 0x40..=0x7e) => Ground,
                (Csi | Escape | End(_) | Intermediate, _) => *self,
                (_, 0xc2..=0xdf) => Utf8(1),
                (_, 0xe0..=0xef) => Utf8(2),
                (_, 0xf0..=0xf4) => Utf8(3),
                (Utf8(n), 0x80..=0xbf) if n > 1 => Utf8(n - 1),
                _ => Ground,
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_survives_the_probe_boundary_and_late_reads() {
        let reply = b"\x1b]7501;?:states=working,blocked:kinds=question\x1b\\";
        for at in 0..=reply.len() {
            let mut replies = Replies::default();
            let mut input = b"a\x1b[?62c".to_vec();
            input.extend_from_slice(&reply[..at]);
            let (_, mut keys, complete) = super::super::read_colors(&replies.feed(&input));
            assert!(complete);
            keys.extend(replies.feed(&reply[at..]));
            keys.extend(replies.feed(b"b\x1b[A"));
            assert_eq!(keys, b"ab\x1b[A");
            assert_eq!(
                replies.caps.as_deref(),
                Some(":states=working,blocked:kinds=question")
            );
        }
        let mut replies = Replies::default();
        assert_eq!(replies.feed(b"\x1b[?62c\x1b"), b"\x1b[?62c");
        assert_eq!(replies.flush_key(), b"\x1b");
        assert!(replies.caps.is_none());
        assert_eq!(replies.feed(b"\x1b]7501;?:states=idle\x1d"), b"\x1d");
        assert!(replies.caps.is_none());
        assert!(replies.feed(b"\x1b]7501;?\x07").is_empty());
        assert_eq!(replies.caps.as_deref(), Some(""));
    }

    fn sample(tier: Tier) -> Sample {
        Sample {
            tier,
            app: "claude",
            since: Some(1),
            kind: None,
            message: None,
        }
    }

    #[test]
    fn change_only_even_when_the_viewer_immediately_reads_the_completion() {
        let mut state = State::default();
        let mut record = Record::default();
        let mut send = |s| {
            record
                .update(state.report(&s, "", "a:\u{85}b\n"))
                .map(|b| String::from_utf8_lossy(b).into_owned())
        };
        assert_eq!(
            send(sample(Tier::Working)).as_deref(),
            Some("\x1b]7501;state=working:app=claude-code:title=YTpi\x1b\\")
        );
        assert!(send(sample(Tier::Working)).is_none());
        assert!(
            send(Sample {
                since: None,
                ..sample(Tier::Idle)
            })
            .is_none()
        );
        assert!(send(sample(Tier::Inactive)).is_none());
        assert!(send(sample(Tier::Idle)).unwrap().contains("state=done:"));
        assert!(send(sample(Tier::DoneUnread)).is_none());
        assert!(send(sample(Tier::Idle)).is_none());
        assert!(
            send(Sample {
                since: Some(2),
                ..sample(Tier::Idle)
            })
            .unwrap()
            .contains("state=idle:")
        );
    }

    /// The terminal may keep what it is told, so a command is in it only
    /// where the person asked for that.
    #[test]
    fn the_message_names_a_command_only_when_that_is_switched_on() {
        let prompt = |kind, tool: &str, screen| ipc::HostedPrompt {
            notice_id: None,
            tool: Some(tool.into()),
            kind,
            since: chrono::Utc::now(),
            screen,
        };
        let secret = "curl -H 'Authorization: token'";
        let asks = [
            (Some(PromptKind::Command), "Wants to run a command"),
            (Some(PromptKind::Edit), "Wants to change files"),
            (Some(PromptKind::Tool), "Wants to use a tool"),
            (None, "Asks for permission"),
        ];
        for (kind, words) in asks {
            let mut wording = Wording {
                locale: Locale::En,
                commands: false,
            };
            assert_eq!(wording.prompt(&prompt(kind, secret, false)), words);
            wording.commands = true;
            assert_eq!(
                wording.prompt(&prompt(kind, secret, false)),
                format!("{words}: {secret}")
            );
            assert!(!wording.prompt(&prompt(kind, secret, true)).contains(secret));
        }

        let mut s = Sample {
            kind: Some("permission"),
            message: Some("Wants to run a command".into()),
            ..sample(Tier::NeedsYou)
        };
        let message = format!(":msg={}", STANDARD.encode("Wants to run a command"));
        let mut state = State::default();
        assert!(state.report(&s, "", "").unwrap().contains(&message));
        s.kind = None;
        s.tier = Tier::Working;
        assert!(!state.report(&s, "", "").unwrap().contains(":msg="));
    }

    /// A terminal drops a "done" once the person has seen it. The program
    /// must be named again, or the terminal shows `senate` in its place.
    #[test]
    fn a_seen_completion_is_followed_by_idle_until_the_next_one() {
        for finished in [Tier::DoneUnread, Tier::Idle] {
            let mut state = State::default();
            let says = |state: &mut State, s| state.report(&s, "", "").unwrap();
            assert!(!state.seen(), "nothing reported yet");
            assert!(says(&mut state, sample(Tier::Working)).contains("state=working:"));
            // Typing during a turn does not hide its completion.
            assert!(!state.seen());
            assert!(says(&mut state, sample(finished)).contains("state=done:"));
            assert!(state.seen());
            assert!(!state.seen(), "reported once");
            for tier in [Tier::DoneUnread, Tier::Idle] {
                let idle = says(&mut state, sample(tier));
                assert!(idle.contains("state=idle:app=claude-code"), "{idle}");
            }
            // The next turn's completion is new, also when no listing
            // showed the session working.
            let next = Sample {
                since: Some(2),
                ..sample(Tier::DoneUnread)
            };
            assert!(says(&mut state, next).contains("state=done:"));
            assert!(state.seen());
            says(&mut state, sample(Tier::Working));
            assert!(says(&mut state, sample(finished)).contains("state=done:"));
        }
    }

    #[test]
    fn attention_wins_and_unsupported_kinds_are_omitted() {
        for tier in [Tier::Working, Tier::DoneUnread, Tier::Idle, Tier::NeedsYou] {
            let mut state = State::default();
            let mut s = Sample {
                kind: Some("permission"),
                ..sample(tier)
            };
            assert!(state.report(&s, ":states=idle,working", "").is_none());
            assert!(
                state
                    .report(&s, ":states=blocked:kinds=question", "")
                    .unwrap()
                    .contains("state=blocked:app=")
            );
            assert!(
                state
                    .report(&s, "", "")
                    .unwrap()
                    .contains("state=blocked:kind=permission:")
            );
            s.kind = Some("question");
            assert!(
                state
                    .report(&s, "", "")
                    .unwrap()
                    .contains("state=blocked:kind=question:")
            );
        }
    }

    #[test]
    fn reports_wait_for_complete_vt_and_utf8_sequences() {
        for seq in [
            "\x1b[?1049h",
            "\x1b(B",
            "\x1b]8;;url\x1b\\",
            "\x1b]2;label\x07",
            "\x1bPq123\x1b\\",
            "\x1b_Gabc\x1b\\",
            "界",
        ] {
            for at in 1..seq.len() {
                let mut boundary = Boundary::Ground;
                boundary.feed(&seq.as_bytes()[..at]);
                assert!(boundary != Boundary::Ground, "{seq:?} at {at}");
                boundary.feed(&seq.as_bytes()[at..]);
                assert!(boundary == Boundary::Ground);
            }
        }
        // A string cut short by another sequence does not hold reports back.
        let mut boundary = Boundary::Ground;
        boundary.feed(b"\x1b]2;label\x1b[2J");
        assert!(boundary == Boundary::Ground);
    }
}
