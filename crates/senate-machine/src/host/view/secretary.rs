//! The viewer's messaging overlay. IPC stays behind the bridge.

use std::collections::BTreeMap;
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};
use std::time::{Duration, Instant};

use senate_core::{
    CommitteeId, ConferenceDetail, ConferenceId, ConferenceList, Locale, SenatorName, Seq,
};
use senate_markdown::{Color, Terminal};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::{Frame, Left, Rect, Session, Trigger, Widths, fit_with, scroll};

pub type SecretaryCall<'a, T = ()> = Pin<Box<dyn Future<Output = anyhow::Result<T>> + Send + 'a>>;

/// The operator's selected session when the composer was opened.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SecretaryContext {
    pub committee: String,
    pub alias: String,
}

#[derive(Debug, PartialEq, Eq)]
pub struct SecretaryPrompt {
    pub senator: Option<SenatorTarget>,
    pub text: String,
    pub context: Option<SecretaryContext>,
    pub thread: Option<SecretaryThread>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SenatorTarget {
    pub committee: CommitteeId,
    pub primary: SenatorName,
}

impl SenatorTarget {
    fn of(session: &Session) -> Option<Self> {
        Some(Self {
            committee: session.committee.parse().ok()?,
            primary: session.primary.parse().ok()?,
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
enum Target {
    #[default]
    Secretary,
    Context(SecretaryContext),
    Senator(SenatorTarget),
    Conference(ConferenceId),
}

fn alias(session: &Session) -> &str {
    session.alias.rsplit("::").next().unwrap_or(&session.alias)
}

fn secretary_label(locale: Locale) -> &'static str {
    locale.pick("✦ 秘书", "✦ sec")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecretaryThread {
    pub committee: CommitteeId,
    pub root: Seq,
}

#[derive(Debug, PartialEq, Eq)]
pub enum SecretaryUpdate {
    Thread(SecretaryThread),
    Progress { status: String, steps: Vec<String> },
    Reply(String),
}

/// Runs on the viewer's runtime. Opening the full session runs after the
/// viewer gives up its raw terminal.
pub trait SecretaryBridge: Send + Sync {
    fn ask(
        &self,
        prompt: SecretaryPrompt,
        updates: mpsc::UnboundedSender<SecretaryUpdate>,
    ) -> SecretaryCall<'_>;

    fn open_session(&self) -> SecretaryCall<'_>;

    fn conferences(&self) -> SecretaryCall<'_, ConferenceList> {
        Box::pin(async {
            Ok(ConferenceList {
                conferences: Vec::new(),
            })
        })
    }

    fn read_conference(&self, _id: ConferenceId) -> SecretaryCall<'_, ConferenceDetail> {
        Box::pin(async { anyhow::bail!("Conference reading is unavailable") })
    }

    fn post_conference(&self, _id: ConferenceId, _body: String) -> SecretaryCall<'_> {
        Box::pin(async { anyhow::bail!("Conference posting is unavailable") })
    }
}

#[derive(Default)]
pub struct SecretaryOptions {
    pub initial_secretary_prompt: Option<String>,
    pub secretary_peek: bool,
    pub bridge: Option<Arc<dyn SecretaryBridge>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Input {
    Insert(char),
    Backspace,
    Clear,
    Switch,
    Secretary,
    Send,
    Close,
    New,
    Open,
    Scroll(isize),
}

#[derive(Default)]
pub(super) struct Secretary {
    pub(super) expanded: bool,
    pub(super) bridge: Option<Arc<dyn SecretaryBridge>>,
    target: Target,
    selected: Option<Session>,
    conversations: BTreeMap<Target, Conversation>,
    pasting: bool,
}

#[derive(Default)]
struct Conversation {
    label: String,
    draft: String,
    scroll: usize,
    started: Option<Instant>,
    last_activity: Option<Instant>,
    unread: bool,
    status: String,
    steps: Vec<String>,
    reply: Option<String>,
    thread: Option<SecretaryThread>,
    error: Option<String>,
    request: Option<ActiveRequest>,
}

struct ActiveRequest {
    updates: mpsc::UnboundedReceiver<SecretaryUpdate>,
    job: JoinHandle<anyhow::Result<()>>,
    conference_draft: Option<String>,
}

impl Drop for ActiveRequest {
    fn drop(&mut self) {
        self.job.abort();
    }
}

impl Secretary {
    pub(super) fn working(&self) -> bool {
        self.conversations.values().any(Conversation::working)
    }

    pub(super) fn recently_active(&self, now: Instant) -> bool {
        self.conversations.iter().any(|(target, conversation)| {
            !matches!(target, Target::Senator(_) | Target::Conference(_))
                && (conversation.working()
                    || conversation.last_activity.is_some_and(|last| {
                        now.saturating_duration_since(last) <= Duration::from_secs(15)
                    }))
        })
    }

    fn select(&mut self, target: Target) {
        self.target = target;
        let conversation = self.conversations.entry(self.target.clone()).or_default();
        conversation.unread = false;
        if matches!(self.target, Target::Senator(_))
            && let Some(session) = &self.selected
        {
            let mark = if session.chair { "♛" } else { "●" };
            conversation.label = format!("{mark} {}", alias(session));
        }
    }

    fn context_target(&self) -> Target {
        match &self.selected {
            Some(session) if !session.committee.is_empty() => Target::Context(SecretaryContext {
                committee: session.committee.clone(),
                alias: alias(session).to_owned(),
            }),
            _ => Target::Secretary,
        }
    }

    pub(super) fn open(&mut self, selected: Option<&Session>) {
        self.expanded = true;
        self.selected = selected.cloned();
        self.select(self.context_target());
    }

    pub(super) fn open_senator(&mut self, session: &Session) -> bool {
        let Some(senator) = SenatorTarget::of(session) else {
            return false;
        };
        self.expanded = true;
        self.selected = Some(session.clone());
        self.select(Target::Senator(senator));
        true
    }

    pub(super) fn open_conference(&mut self, id: ConferenceId, topic: &str) {
        self.expanded = true;
        self.selected = None;
        self.select(Target::Conference(id));
        self.current_mut().label = format!("↳ {topic}");
    }

    pub(super) fn seed(&mut self, text: String, selected: Option<&Session>, locale: Locale) {
        self.open(selected);
        self.current_mut().draft = text;
        self.send(locale);
    }

    fn current_mut(&mut self) -> &mut Conversation {
        self.conversations.entry(self.target.clone()).or_default()
    }

    fn switch(&mut self) {
        let target = match &self.target {
            Target::Senator(_) => self.context_target(),
            Target::Context(_) => Target::Secretary,
            Target::Conference(_) => return,
            Target::Secretary => self
                .selected
                .as_ref()
                .and_then(SenatorTarget::of)
                .map_or_else(|| self.context_target(), Target::Senator),
        };
        self.select(target);
    }

    fn send(&mut self, locale: Locale) {
        let bridge = self.bridge.clone();
        let target = self.target.clone();
        let (senator, context) = match &target {
            Target::Senator(senator) => (Some(senator.clone()), None),
            Target::Context(context) => (None, Some(context.clone())),
            Target::Secretary | Target::Conference(_) => (None, None),
        };
        let conversation = self.current_mut();
        if conversation.working() || conversation.draft.trim().is_empty() {
            return;
        }
        let Some(bridge) = bridge else {
            conversation.error = Some(unavailable(locale).into());
            return;
        };
        let prompt = SecretaryPrompt {
            text: std::mem::take(&mut conversation.draft),
            senator,
            context,
            thread: conversation.thread.clone(),
        };
        let (send, updates) = mpsc::unbounded_channel();
        let conference_draft = matches!(target, Target::Conference(_)).then(|| prompt.text.clone());
        let job = tokio::spawn(async move {
            match target {
                Target::Conference(id) => bridge.post_conference(id, prompt.text).await,
                _ => bridge.ask(prompt, send).await,
            }
        });
        let now = Instant::now();
        *conversation = Conversation {
            label: std::mem::take(&mut conversation.label),
            started: Some(now),
            last_activity: Some(now),
            thread: conversation.thread.take(),
            request: Some(ActiveRequest {
                updates,
                job,
                conference_draft,
            }),
            ..Conversation::default()
        };
    }

    pub(super) async fn receive(&mut self, locale: Locale) {
        poll_fn(|cx| {
            for (target, conversation) in &mut self.conversations {
                let visible = self.expanded && *target == self.target;
                if let Poll::Ready(posted) = conversation.poll_receive(cx, visible, locale) {
                    if visible && posted && conversation.draft.is_empty() {
                        self.expanded = false;
                    }
                    return Poll::Ready(());
                }
            }
            Poll::Pending
        })
        .await;
    }

    pub(super) fn set_error(&mut self, error: String) {
        let conversation = self.current_mut();
        conversation.error = Some(error);
        conversation.scroll = 0;
    }

    pub(super) fn badge(&self, locale: Locale, focused: Option<&Session>, chat: bool) -> String {
        let secretary = secretary_label(locale);
        if self.expanded {
            return format!("{secretary} [^K]");
        }
        let is_focused = |senator: &SenatorTarget| {
            focused.is_some_and(|session| {
                senator.committee.as_str() == session.committee
                    && senator.primary.as_str() == session.primary
            })
        };
        // [i] always opens the current focus. Keep other pending replies
        // visible in the footer without suggesting that [i] changes focus.
        let active = self
            .conversations
            .iter()
            .filter(|(_, c)| c.working() || c.unread)
            .max_by_key(|(target, c)| {
                let priority = match target {
                    Target::Senator(s) if is_focused(s) => 2,
                    Target::Senator(_) => 1,
                    _ => 0,
                };
                (priority, c.last_activity)
            });
        let Some((target, c)) = active else {
            return format!("{secretary} [^K]");
        };
        let (label, shortcut) = match target {
            Target::Senator(s) => (
                c.label.as_str(),
                if chat && is_focused(s) { " [i]" } else { "" },
            ),
            _ => (secretary, " [^K]"),
        };
        format!("{label} · {}{shortcut}", c.indicator())
    }

    pub(super) fn input(
        &mut self,
        pending: &mut Vec<u8>,
        size: (u16, u16),
        locale: Locale,
        widths: Widths,
    ) -> (bool, Option<super::Left>) {
        let mut dirty = false;
        let mut consumed = 0;
        let (end, detach) = super::split_input(pending);
        if detach {
            pending.clear();
            return (dirty, Some(Left::Quit));
        }
        while self.expanded && consumed < end {
            let Some((len, input)) = self.decode(&pending[consumed..end]) else {
                break;
            };
            consumed += len;
            let Some(input) = input else { continue };
            dirty = true;
            let conference = matches!(self.target, Target::Conference(_));
            let targeted = conference || matches!(self.target, Target::Senator(_));
            let conversation = self.current_mut();
            match input {
                Input::Insert(ch) => conversation.draft.push(ch),
                Input::Backspace => {
                    conversation.draft.pop();
                }
                Input::Clear => conversation.draft.clear(),
                Input::Switch if conversation.draft.is_empty() => self.switch(),
                Input::Switch => {}
                Input::Send => self.send(locale),
                Input::Close => self.expanded = false,
                Input::Secretary if targeted => {
                    self.select(self.context_target());
                }
                Input::Secretary => self.expanded = false,
                Input::New if conference && conversation.working() => {}
                Input::New => {
                    *conversation = Conversation {
                        label: std::mem::take(&mut conversation.label),
                        ..Conversation::default()
                    };
                }
                Input::Open => {
                    let leave = match (&self.target, &self.selected) {
                        (Target::Senator(_), Some(session))
                            if session.tty.as_os_str().is_empty() =>
                        {
                            self.set_error(super::chat_only(locale, true).into());
                            None
                        }
                        (Target::Senator(_), Some(session)) => {
                            self.expanded = false;
                            Some(Left::Attach(session.clone(), Trigger::Overlay))
                        }
                        (Target::Conference(_), _) => None,
                        _ if self.bridge.is_some() => Some(Left::OpenSecretary),
                        _ => {
                            self.set_error(unavailable(locale).into());
                            None
                        }
                    };
                    if leave.is_some() {
                        pending.drain(..consumed);
                        return (dirty, leave);
                    }
                }
                Input::Scroll(delta) => {
                    let (width, cap) = panel_limits(size);
                    let lines = conversation
                        .lines(widths, content_width(width, widths).max(1))
                        .len();
                    let room = usize::from(panel_height(lines, cap).saturating_sub(3));
                    conversation.scroll = conversation
                        .scroll
                        .min(lines.saturating_sub(room))
                        .saturating_add_signed(delta)
                        .min(lines.saturating_sub(room));
                }
            }
        }
        pending.drain(..consumed);
        // split_input holds a trailing Escape as a possible CSI prefix.
        // The composer treats a standalone Escape as a close key.
        if self.expanded && !self.pasting && pending.as_slice() == b"\x1b" {
            pending.clear();
            self.expanded = false;
            dirty = true;
        }
        (dirty, None)
    }

    fn decode(&mut self, bytes: &[u8]) -> Option<(usize, Option<Input>)> {
        use Input::*;
        match scroll::mouse(bytes) {
            scroll::Mouse::Report { len, scroll } => {
                return Some((
                    len,
                    (!self.pasting && scroll != 0).then_some(Scroll(scroll)),
                ));
            }
            scroll::Mouse::Incomplete => return None,
            _ => {}
        }
        if bytes[0] == 0x1b {
            if bytes[1] == b'[' {
                let end = bytes[2..].iter().position(|b| (0x40..=0x7e).contains(b))? + 3;
                let key = &bytes[..end];
                match key {
                    b"\x1b[200~" => self.pasting = true,
                    b"\x1b[201~" => self.pasting = false,
                    _ if !self.pasting => {
                        let input = match key {
                            b"\x1b[A" => Some(Scroll(1)),
                            b"\x1b[B" => Some(Scroll(-1)),
                            b"\x1b[5~" => Some(Scroll(5)),
                            b"\x1b[6~" => Some(Scroll(-5)),
                            b"\x1b[13u" | b"\x1b[13;1u" | b"\x1b[13;1:1u" => Some(Send),
                            b"\x1b[9u" | b"\x1b[9;1u" | b"\x1b[9;1:1u" => Some(Switch),
                            b"\x1b[27u" | b"\x1b[27;1u" | b"\x1b[27;1:1u" => Some(Close),
                            b"\x1b[107;5u" | b"\x1b[107;5:1u" => Some(Secretary),
                            b"\x1b[110;5u" | b"\x1b[110;5:1u" => Some(New),
                            b"\x1b[111;5u" | b"\x1b[111;5:1u" => Some(Open),
                            b"\x1b[127u" | b"\x1b[127;1u" | b"\x1b[127;1:1u" => Some(Backspace),
                            _ => None,
                        };
                        return Some((end, input));
                    }
                    _ => {}
                }
                return Some((end, None));
            }
            if bytes[1] == b'O' {
                let input = match *bytes.get(2)? {
                    b'A' => Some(Scroll(1)),
                    b'B' => Some(Scroll(-1)),
                    _ => None,
                };
                return Some((3, input.filter(|_| !self.pasting)));
            }
            return Some((2, None));
        }
        if bytes[0].is_ascii_control() {
            let input = if self.pasting {
                matches!(bytes[0], b'\r' | b'\n' | b'\t').then_some(Insert(' '))
            } else {
                match bytes[0] {
                    0x03 => Some(Close),
                    0x0b => Some(Secretary),
                    0x0e => Some(New),
                    0x0f => Some(Open),
                    0x15 => Some(Clear),
                    0x08 | 0x7f => Some(Backspace),
                    b'\r' | b'\n' => Some(Send),
                    b'\t' => Some(Switch),
                    _ => None,
                }
            };
            return Some((1, input));
        }
        let len = match bytes[0] {
            0..=0x7f => 1,
            0xc2..=0xdf => 2,
            0xe0..=0xef => 3,
            0xf0..=0xf4 => 4,
            _ => return Some((1, None)),
        };
        let input = std::str::from_utf8(bytes.get(..len)?)
            .ok()
            .and_then(|s| s.chars().next())
            .filter(|ch| !ch.is_control())
            .map(Insert);
        Some((len, input))
    }

    pub(super) fn paint(
        &self,
        frame: &mut Frame,
        locale: Locale,
        widths: Widths,
    ) -> Option<(u16, u16)> {
        let (rows, cols) = frame.size;
        let (width, cap) = panel_limits(frame.size);
        let conversation = self.conversations.get(&self.target)?;
        let inner = content_width(width, widths);
        if !self.expanded || cap < 3 || inner < 1 {
            return None;
        }
        let lines = conversation.lines(widths, inner);
        let height = panel_height(lines.len(), cap);
        let area = Rect {
            row: rows - 1 - height,
            col: cols - width,
            rows: height,
            cols: width,
        };
        frame.overlay.get_or_insert(frame.regions.len());

        const BORDER: &str = "\x1b[0;2m";
        const GOLD: &str = "\x1b[0;1;33m";
        const TITLE: &str = "\x1b[0;1m";
        let header = match &self.target {
            Target::Senator(_) | Target::Conference(_) => conversation.label.clone(),
            Target::Context(ctx) => format!("{} · {}", secretary_label(locale), ctx.committee),
            Target::Secretary => secretary_label(locale).to_owned(),
        };
        let rule = |cols: usize| {
            let glyph = widths.of("─").max(1);
            format!("{}{}", "─".repeat(cols / glyph), " ".repeat(cols % glyph))
        };
        let state = conversation.indicator();
        let status_cols = if state.is_empty() || widths.of(&state) + 2 >= inner {
            0
        } else {
            widths.of(&state) + 2
        };
        let heading_cols = inner - status_cols;
        let heading = fit_with(&format!(" {header} "), heading_cols, widths);
        let heading = if inner >= 2 {
            heading.trim_end()
        } else {
            &heading
        };
        let out = row(frame, area, 0, BORDER);
        out.push('╭');
        out.push_str(if header.starts_with('●') {
            TITLE
        } else {
            GOLD
        });
        out.push_str(heading);
        out.push_str(BORDER);
        let heading_width = widths.of(heading);
        let gap = heading_cols.saturating_sub(heading_width);
        if gap > 0 {
            out.push(' ');
            out.push_str(&rule(gap - 1));
        }
        if status_cols > 0 {
            out.push(' ');
            out.push_str(GOLD);
            out.push_str(&state);
            out.push_str(BORDER);
            out.push(' ');
        }
        out.push_str("╮\x1b[0m");

        let room = usize::from(height - 3);
        let end = lines
            .len()
            .saturating_sub(conversation.scroll.min(lines.len().saturating_sub(room)));
        for (i, text) in lines[end.saturating_sub(room)..end].iter().enumerate() {
            let out = row(frame, area, i as u16 + 1, BORDER);
            out.push_str("│\x1b[0m");
            out.push_str(&fit_with(text, inner, widths));
            out.push_str(BORDER);
            out.push_str("│\x1b[0m");
        }

        let composer_row = height - 2;
        let prefix = " ❯ ";
        let prefix_width = widths.of(prefix);
        let budget = inner.saturating_sub(prefix_width + 1);
        let mut start = conversation.draft.len();
        let mut used = 0;
        for (i, ch) in conversation.draft.char_indices().rev() {
            let cols = widths.of(ch.encode_utf8(&mut [0; 4]));
            if used + cols > budget {
                break;
            }
            start = i;
            used += cols;
        }
        let out = row(frame, area, composer_row, BORDER);
        out.push_str("│\x1b[0m");
        out.push_str(&fit_with(
            &format!("{prefix}{}", &conversation.draft[start..]),
            inner,
            widths,
        ));
        out.push_str(BORDER);
        out.push_str("│\x1b[0m");

        let out = row(frame, area, height - 1, BORDER);
        out.push_str(&format!("╰{}╯\x1b[0m", rule(inner)));
        Some((
            area.row + composer_row,
            area.col + (widths.of("│") + (prefix_width + used).min(inner - 1)) as u16,
        ))
    }
}

pub(super) fn unavailable(locale: Locale) -> &'static str {
    locale.pick(
        "此查看器无法发送消息。",
        "Messaging is unavailable in this viewer.",
    )
}

impl Conversation {
    fn working(&self) -> bool {
        self.started.is_some()
    }

    fn indicator(&self) -> String {
        match self.started {
            Some(started) => format!("◌ {}s", started.elapsed().as_secs()),
            None if self.error.is_some() => "!".into(),
            None if self.reply.is_some() => "✓".into(),
            None => String::new(),
        }
    }

    fn poll_receive(&mut self, cx: &mut Context<'_>, visible: bool, locale: Locale) -> Poll<bool> {
        let Some(request) = &mut self.request else {
            return Poll::Pending;
        };
        match ready!(request.updates.poll_recv(cx)) {
            Some(SecretaryUpdate::Thread(thread)) => self.thread = Some(thread),
            Some(SecretaryUpdate::Progress { status, steps }) => {
                self.status = status;
                self.steps = steps;
            }
            Some(SecretaryUpdate::Reply(reply)) => {
                self.reply = Some(reply);
                self.unread = !visible;
                self.scroll = 0;
                self.started = None;
            }
            None => {
                let result = ready!(Pin::new(&mut request.job).poll(cx));
                let conference_draft = request.conference_draft.take();
                self.request = None;
                self.started = None;
                if let Some(text) = conference_draft {
                    if matches!(result, Ok(Ok(()))) {
                        self.last_activity = Some(Instant::now());
                        return Poll::Ready(true);
                    }
                    self.draft.insert_str(0, &text);
                }
                if self.reply.is_none() {
                    let error = match result {
                        Ok(Err(error)) => format!("{error:#}"),
                        Err(error) => error.to_string(),
                        Ok(Ok(())) => locale.pick("未收到答复。", "No reply received.").into(),
                    };
                    self.error = Some(error);
                    self.unread = !visible;
                    self.scroll = 0;
                }
            }
        }
        self.last_activity = Some(Instant::now());
        Poll::Ready(false)
    }

    fn lines(&self, widths: Widths, width: usize) -> Vec<String> {
        let mut lines = Vec::new();
        if !self.status.is_empty() {
            push_wrapped(&mut lines, &self.status, widths, width);
        }
        for step in &self.steps {
            push_wrapped(&mut lines, &format!("▸ {step}"), widths, width);
        }
        if let Some(reply) = &self.reply {
            let clean: String = reply
                .chars()
                .filter(|&ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
                .collect();
            let markdown = crate::format::markdown_for(Terminal::new(width, Color::None), &clean);
            if !lines.is_empty() {
                lines.push(String::new());
            }
            push_wrapped(&mut lines, &markdown, widths, width);
        }
        if let Some(error) = &self.error {
            push_wrapped(&mut lines, error, widths, width);
        }
        lines
    }
}

fn panel_limits((rows, cols): (u16, u16)) -> (u16, u16) {
    let width = 58
        .min((u32::from(cols) * 55 / 100).max(36) as u16)
        .min(cols);
    let cap = (u32::from(rows) * 45 / 100)
        .max(3)
        .min(u32::from(rows.saturating_sub(1))) as u16;
    (width, cap)
}

fn content_width(width: u16, widths: Widths) -> usize {
    usize::from(width).saturating_sub(2 * widths.of("│"))
}

fn panel_height(lines: usize, cap: u16) -> u16 {
    (lines.saturating_add(3).min(14) as u16).min(cap)
}

fn row<'a>(frame: &'a mut Frame, area: Rect, offset: u16, style: &str) -> &'a mut String {
    let out = frame.region(area.row + offset, area.col);
    out.push_str(style);
    super::erase(out, area.cols);
    out
}

fn push_wrapped(lines: &mut Vec<String>, text: &str, widths: Widths, width: usize) {
    for line in text.split('\n') {
        let mut wrapped = String::new();
        let mut used = 0;
        for ch in line.chars().filter(|ch| !ch.is_control()) {
            let cols = widths.of(ch.encode_utf8(&mut [0; 4]));
            if used + cols > width && !wrapped.is_empty() {
                lines.push(std::mem::take(&mut wrapped));
                used = 0;
            }
            if cols <= width {
                wrapped.push(ch);
                used += cols;
            }
        }
        lines.push(wrapped);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture(mpsc::UnboundedSender<SecretaryPrompt>);

    impl SecretaryBridge for Fixture {
        fn ask(
            &self,
            prompt: SecretaryPrompt,
            updates: mpsc::UnboundedSender<SecretaryUpdate>,
        ) -> SecretaryCall<'_> {
            Box::pin(async move {
                let committee = prompt.senator.as_ref().map_or_else(
                    || CommitteeId::new("office").unwrap(),
                    |senator| senator.committee.clone(),
                );
                self.0.send(prompt)?;
                updates.send(SecretaryUpdate::Thread(SecretaryThread {
                    committee,
                    root: Seq(1),
                }))?;
                updates.send(SecretaryUpdate::Progress {
                    status: "Inspecting".into(),
                    steps: vec!["Read inventory".into()],
                })?;
                updates.send(SecretaryUpdate::Reply("**Ready**".into()))?;
                Ok(())
            })
        }

        fn open_session(&self) -> SecretaryCall<'_> {
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test]
    async fn composer_submits_context_tracks_replies_and_resets_the_thread() {
        let (send, mut prompts) = mpsc::unbounded_channel();
        let mut secretary = Secretary {
            bridge: Some(Arc::new(Fixture(send))),
            ..Secretary::default()
        };
        let selected = Session {
            committee: "alpha".into(),
            alias: "alpha::builder".into(),
            ..Session::default()
        };
        secretary.seed("first".into(), Some(&selected), Locale::En);
        assert!(secretary.expanded);
        assert!(secretary.working());
        let first = prompts.recv().await.unwrap();
        assert_eq!(first.text, "first");
        assert_eq!(
            first.context,
            Some(SecretaryContext {
                committee: "alpha".into(),
                alias: "builder".into(),
            })
        );
        assert!(first.thread.is_none());
        let input = |secretary: &mut Secretary, keys: &[u8]| {
            secretary.input(&mut keys.to_vec(), (24, 100), Locale::En, Widths::WIDEST)
        };
        input(&mut secretary, b"\x1b");
        secretary.receive(Locale::En).await;
        secretary.receive(Locale::En).await;
        assert!(
            secretary
                .badge(Locale::En, Some(&selected), true)
                .starts_with("✦ sec · ◌ ")
        );
        secretary.receive(Locale::En).await;
        assert_eq!(
            secretary.badge(Locale::Zh, Some(&selected), true),
            "✦ 秘书 · ✓ [^K]"
        );

        secretary.open(Some(&selected));
        let lines = secretary.current_mut().lines(Widths::WIDEST, 55);
        assert!(lines.contains(&"▸ Read inventory".into()));
        assert!(lines.contains(&"Ready".into()));
        secretary.receive(Locale::En).await;
        input(&mut secretary, b"follow-up\r");
        let next = prompts.recv().await.unwrap();
        assert_eq!(next.context, first.context);
        assert_eq!(next.thread.unwrap().root, Seq(1));

        // Starting over drops the old receiver, including any pending reply.
        input(&mut secretary, b"\x0e\x1b[200~new\nthread\x1b[201~\r");
        let third = prompts.recv().await.unwrap();
        assert!(third.thread.is_none());
        assert_eq!(third.text, "new thread");
        assert!(matches!(
            input(&mut secretary, b"\x0f").1,
            Some(super::super::Left::OpenSecretary)
        ));
    }

    #[tokio::test]
    async fn switching_targets_keeps_threads_and_updates_bound_to_their_recipients() {
        let (send, mut prompts) = mpsc::unbounded_channel();
        let mut overlay = Secretary {
            bridge: Some(Arc::new(Fixture(send))),
            ..Secretary::default()
        };
        let selected = Session {
            committee: "alpha".into(),
            alias: "alpha::lead".into(),
            primary: "agy-native".into(),
            chair: true,
            ..Session::default()
        };
        let input = |overlay: &mut Secretary, keys: &[u8]| {
            overlay.input(&mut keys.to_vec(), (24, 100), Locale::En, Widths::WIDEST)
        };
        assert!(overlay.open_senator(&selected));
        input(&mut overlay, b"hello\r");
        let first = prompts.recv().await.unwrap();
        assert_eq!(first.senator, SenatorTarget::of(&selected));
        assert!(first.context.is_none() && first.thread.is_none());

        input(&mut overlay, b"\tstatus\r");
        let second = prompts.recv().await.unwrap();
        assert!(second.senator.is_none() && second.thread.is_none());
        assert_eq!(second.context.unwrap().committee, "alpha");
        input(&mut overlay, b"\tgeneral\r");
        let third = prompts.recv().await.unwrap();
        assert!(third.senator.is_none() && third.context.is_none() && third.thread.is_none());
        input(&mut overlay, b"\x1b");

        assert!(
            overlay
                .badge(Locale::En, Some(&selected), true)
                .starts_with("♛ lead · ◌ ")
        );
        for _ in 0..12 {
            overlay.receive(Locale::En).await;
        }
        assert_eq!(
            overlay.badge(Locale::En, Some(&selected), true),
            "♛ lead · ✓ [i]"
        );
        assert!(overlay.open_senator(&selected));
        input(&mut overlay, b"again\r");
        let next = prompts.recv().await.unwrap();
        assert_eq!(next.senator, first.senator);
        assert_eq!(next.thread.unwrap().committee.as_str(), "alpha");
        input(&mut overlay, b"\x0enew\r");
        assert!(prompts.recv().await.unwrap().thread.is_none());
    }

    #[test]
    fn panel_bounds_fit_tiny_and_wide_viewports() {
        assert_eq!(panel_limits((1, 5)), (5, 0));
        assert_eq!(panel_limits((4, 20)), (20, 3));
        assert_eq!(panel_limits((15, 60)), (36, 6));
        assert_eq!(panel_height(0, 9), 3);
        assert_eq!(panel_height(1, 9), 4);
        assert_eq!(panel_limits((20, 100)), (55, 9));
        assert_eq!(panel_limits((120, u16::MAX)), (58, 54));
        assert_eq!(panel_height(50, 54), 14);
    }
}
