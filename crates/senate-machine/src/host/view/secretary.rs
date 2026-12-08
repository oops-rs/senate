//! The viewer's Secretary composer and overlay. IPC stays behind the bridge.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use senate_core::{CommitteeId, Locale, Seq};
use senate_markdown::{Color, Terminal};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::{Frame, Rect, Session, Widths, fit_with, scroll};

pub type SecretaryCall<'a> = Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>>;

/// The operator's selected session when the composer was opened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecretaryContext {
    pub committee: String,
    pub alias: String,
}

#[derive(Debug, PartialEq, Eq)]
pub struct SecretaryPrompt {
    pub text: String,
    pub context: Option<SecretaryContext>,
    pub thread: Option<SecretaryThread>,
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
    Context,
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
    context: Option<SecretaryContext>,
    include_context: bool,
    draft: String,
    pasting: bool,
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
}

impl Drop for ActiveRequest {
    fn drop(&mut self) {
        self.job.abort();
    }
}

impl Secretary {
    pub(super) fn working(&self) -> bool {
        self.started.is_some()
    }

    pub(super) fn recently_active(&self, now: Instant) -> bool {
        self.working()
            || self
                .last_activity
                .is_some_and(|last| now.saturating_duration_since(last) <= Duration::from_secs(15))
    }

    pub(super) fn open(&mut self, selected: Option<&Session>) {
        self.expanded = true;
        self.unread = false;
        if self.draft.is_empty() {
            let context = selected.map(|session| SecretaryContext {
                committee: session.committee.clone(),
                alias: session
                    .alias
                    .rsplit("::")
                    .next()
                    .unwrap_or(&session.alias)
                    .to_owned(),
            });
            if context != self.context {
                self.include_context = context.is_some();
                self.context = context;
            }
        }
    }

    pub(super) fn seed(&mut self, text: String, selected: Option<&Session>, locale: Locale) {
        self.open(selected);
        self.draft = text;
        self.send(locale);
    }

    fn reset(&mut self) {
        *self = Self {
            expanded: true,
            context: self.context.take(),
            include_context: self.include_context,
            bridge: self.bridge.take(),
            last_activity: self.last_activity,
            ..Self::default()
        };
    }

    fn send(&mut self, locale: Locale) {
        if self.working() || self.draft.trim().is_empty() {
            return;
        }
        let Some(bridge) = self.bridge.clone() else {
            self.error = Some(
                locale
                    .pick(
                        "此查看器无法连接秘书。",
                        "Secretary is unavailable in this viewer.",
                    )
                    .into(),
            );
            return;
        };
        self.scroll = 0;
        self.steps.clear();
        self.reply = None;
        self.error = None;
        self.status.clear();
        self.unread = false;
        let now = Instant::now();
        self.started = Some(now);
        self.last_activity = Some(now);
        let prompt = SecretaryPrompt {
            text: std::mem::take(&mut self.draft),
            context: self.context.clone().filter(|_| self.include_context),
            thread: self.thread.clone(),
        };
        let (send, updates) = mpsc::unbounded_channel();
        let job = tokio::spawn(async move { bridge.ask(prompt, send).await });
        self.request = Some(ActiveRequest { updates, job });
    }

    pub(super) async fn receive(&mut self, locale: Locale) {
        let Some(request) = &mut self.request else {
            return std::future::pending().await;
        };
        let update = request.updates.recv().await;
        let result = if update.is_none() {
            Some((&mut request.job).await)
        } else {
            None
        };
        self.last_activity = Some(Instant::now());
        match update {
            Some(SecretaryUpdate::Thread(thread)) => self.thread = Some(thread),
            Some(SecretaryUpdate::Progress { status, steps }) => {
                self.status = status;
                self.steps = steps;
            }
            Some(SecretaryUpdate::Reply(reply)) => {
                self.reply = Some(reply);
                self.unread = !self.expanded;
                self.scroll = 0;
                self.started = None;
            }
            None => {
                self.request = None;
                self.started = None;
                if self.reply.is_none() {
                    let error = match result {
                        Some(Ok(Err(error))) => format!("{error:#}"),
                        Some(Err(error)) => error.to_string(),
                        _ => locale
                            .pick("秘书未返回答复。", "Secretary returned no reply.")
                            .into(),
                    };
                    self.set_error(error);
                }
            }
        }
    }

    pub(super) fn set_error(&mut self, error: String) {
        self.error = Some(error);
        self.scroll = 0;
    }

    pub(super) fn badge(&self, locale: Locale) -> String {
        let label = locale.pick("秘书", "sec");
        if self.expanded {
            if self.working() {
                format!("✦ ◌ {} [Esc]", locale.pick("执行中…", "working…"))
            } else {
                format!("✦ {label} [Esc]")
            }
        } else if self.working() {
            let status = self
                .status
                .lines()
                .next()
                .filter(|line| !line.trim().is_empty())
                .unwrap_or(locale.pick("执行中…", "working…"));
            let status: String = status
                .chars()
                .filter(|ch| !ch.is_control())
                .take(20)
                .collect();
            format!("✦ ◌ {status} [^K]")
        } else if self.unread {
            format!("✦ ✓ {} [^K]", locale.pick("已答复", "reply"))
        } else if self.error.is_some() {
            format!("✦ ! {} [^K]", locale.pick("失败", "error"))
        } else {
            format!("✦ {label} [^K]")
        }
    }

    pub(super) fn input(
        &mut self,
        pending: &mut Vec<u8>,
        size: (u16, u16),
        locale: Locale,
        widths: Widths,
    ) -> (bool, Option<super::Left>) {
        use super::Left;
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
            match input {
                Input::Insert(ch) => self.draft.push(ch),
                Input::Backspace => {
                    self.draft.pop();
                }
                Input::Clear => self.draft.clear(),
                Input::Context if self.draft.is_empty() && self.context.is_some() => {
                    self.include_context = !self.include_context;
                }
                Input::Context => {}
                Input::Send => self.send(locale),
                Input::Close => self.expanded = false,
                Input::New => self.reset(),
                Input::Open if self.bridge.is_some() => {
                    pending.drain(..consumed);
                    return (dirty, Some(Left::OpenSecretary));
                }
                Input::Open => self.set_error(
                    locale
                        .pick(
                            "此查看器无法连接秘书。",
                            "Secretary is unavailable in this viewer.",
                        )
                        .into(),
                ),
                Input::Scroll(delta) => {
                    let (width, cap) = panel_limits(size);
                    let lines = self.lines(locale, widths, content_width(width)).len();
                    let room = usize::from(panel_height(lines, cap).saturating_sub(3));
                    self.scroll = self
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
                            b"\x1b[9u" | b"\x1b[9;1u" | b"\x1b[9;1:1u" => Some(Context),
                            b"\x1b[27u" | b"\x1b[27;1u" | b"\x1b[27;1:1u" | b"\x1b[107;5u"
                            | b"\x1b[107;5:1u" => Some(Close),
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
                    0x03 | 0x0b => Some(Close),
                    0x0e => Some(New),
                    0x0f => Some(Open),
                    0x15 => Some(Clear),
                    0x08 | 0x7f => Some(Backspace),
                    b'\r' | b'\n' => Some(Send),
                    b'\t' => Some(Context),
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
        if !self.expanded || cap == 0 || width == 0 {
            return None;
        }
        let lines = self.lines(locale, widths, content_width(width));
        let height = panel_height(lines.len(), cap);
        let area = Rect {
            row: rows - 1 - height,
            col: cols - width,
            rows: height,
            cols: width,
        };
        frame.overlay.get_or_insert(frame.regions.len());

        let header = match &self.context {
            Some(context) if self.include_context => {
                let committee = if context.committee.is_empty() {
                    "—"
                } else {
                    &context.committee
                };
                format!(
                    "{} [ctx: {committee} · {}]",
                    locale.pick("✦ 秘书", "✦ Secretary"),
                    context.alias
                )
            }
            Some(_) => locale
                .pick("✦ 秘书 [无上下文]", "✦ Secretary [ctx off]")
                .to_owned(),
            None => locale.pick("✦ 秘书", "✦ Secretary").to_owned(),
        };
        let state = match self.started {
            Some(started) => format!("◌ {}s", started.elapsed().as_secs()),
            None if self.error.is_some() => locale.pick("! 失败", "! error").to_owned(),
            None if self.reply.is_some() => locale.pick("✓ 已答复", "✓ reply").to_owned(),
            None => locale.pick("待命", "idle").to_owned(),
        };
        if height >= 2 {
            let reserved = widths.of(&state) + 1;
            let out = row(frame, area, 0, "\x1b[0;1;38;2;245;158;11;48;2;30;35;52m");
            if reserved < usize::from(width) {
                out.push_str(&fit_with(&header, usize::from(width) - reserved, widths));
                out.push(' ');
                out.push_str(&state);
            } else {
                out.push_str(&fit_with(&header, usize::from(width), widths));
            }
            out.push_str("\x1b[0m");
        }

        let body_rows = usize::from(height.saturating_sub(3));
        let first = lines
            .len()
            .saturating_sub(body_rows + self.scroll.min(lines.len().saturating_sub(body_rows)));
        for i in 0..body_rows {
            let out = row(frame, area, i as u16 + 1, "\x1b[0;48;2;19;23;37m");
            if let Some(line) = lines.get(first + i) {
                out.push_str(&fit_with(&format!(" {line}"), usize::from(width), widths));
            }
            out.push_str("\x1b[0m");
        }

        let composer_row = height.saturating_sub(if height >= 3 { 2 } else { 1 });
        let prefix = " ❯ ";
        let prefix_width = widths.of(prefix);
        let draft: String = self.draft.chars().filter(|ch| !ch.is_control()).collect();
        let budget = usize::from(width).saturating_sub(prefix_width + 1);
        let mut used = 0;
        let mut start = draft.len();
        for (offset, ch) in draft.char_indices().rev() {
            let next = used + widths.of(ch.encode_utf8(&mut [0; 4]));
            if next > budget {
                break;
            }
            used = next;
            start = offset;
        }
        let out = row(frame, area, composer_row, "\x1b[0;1;48;2;30;35;52m");
        out.push_str(&fit_with(
            &format!("{prefix}{}", &draft[start..]),
            usize::from(width),
            widths,
        ));
        out.push_str("\x1b[0m");

        if height >= 3 {
            let out = row(frame, area, height - 1, "\x1b[0;2;48;2;19;23;37m");
            let hints = if self.draft.is_empty() && self.context.is_some() {
                locale.pick(
                    " Enter 发送 · Tab 上下文 · ^N 新建 · ^O 打开",
                    " Enter send · Tab ctx · ^N new · ^O open",
                )
            } else {
                locale.pick(
                    " Enter 发送 · ^N 新建 · ^O 打开",
                    " Enter send · ^N new · ^O open",
                )
            };
            out.push_str(&fit_with(hints, usize::from(width), widths));
            out.push_str("\x1b[0m");
        }
        Some((
            area.row + composer_row,
            area.col + ((prefix_width + used) as u16).min(width - 1),
        ))
    }

    fn lines(&self, locale: Locale, widths: Widths, width: usize) -> Vec<String> {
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
        if lines.is_empty() {
            let placeholder = if self.working() {
                locale.pick("▸ 正在联系秘书…", "▸ Contacting Secretary…")
            } else {
                locale.pick("给秘书发消息", "Message the Secretary")
            };
            push_wrapped(&mut lines, placeholder, widths, width);
        }
        lines
    }
}

fn panel_limits((rows, cols): (u16, u16)) -> (u16, u16) {
    let width = 58
        .min((u32::from(cols) * 55 / 100).max(36) as u16)
        .min(cols);
    let cap = (u32::from(rows) * 45 / 100)
        .max(7)
        .min(u32::from(rows.saturating_sub(1))) as u16;
    (width, cap)
}

fn content_width(width: u16) -> usize {
    usize::from(width).saturating_sub(2).max(1)
}

fn panel_height(lines: usize, cap: u16) -> u16 {
    (lines.saturating_add(3).clamp(7, 14) as u16).min(cap)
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
                self.0.send(prompt)?;
                updates.send(SecretaryUpdate::Thread(SecretaryThread {
                    committee: CommitteeId::new("office").unwrap(),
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
        assert_eq!(secretary.badge(Locale::En), "✦ ◌ Inspecting [^K]");
        secretary.receive(Locale::En).await;
        assert_eq!(secretary.badge(Locale::Zh), "✦ ✓ 已答复 [^K]");

        secretary.open(Some(&selected));
        let lines = secretary.lines(Locale::En, Widths::WIDEST, 55);
        assert!(lines.contains(&"▸ Read inventory".into()));
        assert!(lines.contains(&"Ready".into()));
        input(&mut secretary, b"\tfollow-up\r");
        let next = prompts.recv().await.unwrap();
        assert!(next.context.is_none());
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

    #[test]
    fn panel_bounds_fit_tiny_and_wide_viewports() {
        assert_eq!(panel_limits((1, 5)), (5, 0));
        assert_eq!(panel_limits((4, 20)), (20, 3));
        assert_eq!(panel_limits((15, 60)), (36, 7));
        assert_eq!(panel_limits((20, 100)), (55, 9));
        assert_eq!(panel_limits((120, u16::MAX)), (58, 54));
        assert_eq!(panel_height(50, 54), 14);
    }
}
