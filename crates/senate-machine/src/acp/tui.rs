//! The terminal front end of `senate acp`: an inline TUI on the primary
//! screen. Finished output (prompts, Markdown replies, collapsed thoughts,
//! tool calls with their diffs) is printed once into the terminal's own
//! scrollback, so `senate attach`, `senate watch` and the app keep
//! it; only a small live region at the bottom is redrawn: the streaming
//! reply, running tools, the plan, a permission prompt, the status bar and
//! the composer.
//!
//! It renders [`AcpEvent`]s and the same admitted prompt items used by
//! the Timeline. Interaction sends [`AcpCommand`]s through the adapter.

use std::collections::VecDeque;
use std::time::Instant;

use crate::ipc::TimelineKind;
use agentamer::acp::{
    AcpCommand, AcpEvent, AvailableCommand, ConfigOption, Modes, NoticeLevel, PermissionOptionKind,
    PermissionOutcome, PermissionRequest, PlanEntry, PromptOrigin, Resolver, StopReason, ToolCall,
    ToolContent, ToolKind, ToolStatus,
};
use tokio::sync::mpsc;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// What the harness tells the front end besides the agent's events.
// Sent once per event over a channel: boxing would only add an allocation.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum Input {
    Event(AcpEvent),
    /// The senator this session is seated as.
    Senator(String),
    /// The daemon's delivery won admission before a local submission.
    Deferred(String),
    /// A verified push was refused as busy. No delivery has been accepted.
    Waiting,
    /// An admitted prompt, projected using the boundaries known to the adapter.
    Prompt {
        origin: PromptOrigin,
        items: Vec<TimelineKind>,
    },
}

const DIM: &str = "\x1b[2m";
const BOLD: &str = "\x1b[1m";
const RESET: &str = "\x1b[0m";
const RED: &str = "\x1b[31m";
const GREEN: &str = "\x1b[32m";
const YELLOW: &str = "\x1b[33m";
const CYAN: &str = "\x1b[36m";
const MAGENTA: &str = "\x1b[35m";

/// Slash commands the front end handles itself.
const LOCAL_COMMANDS: &[(&str, &str, &str)] = &[
    ("/mode", "切换模式 · /mode <id>", "switch mode · /mode <id>"),
    (
        "/config",
        "查看设置 · /config <id> <值>",
        "settings · /config <id> <value>",
    ),
    (
        "/tool",
        "查看近期结果 · /tool [编号]",
        "recent result · /tool [number]",
    ),
    ("/thoughts", "展开或收起思考摘要", "toggle full thoughts"),
    (
        "/clear-queue",
        "清空等待中的提示",
        "discard waiting prompts",
    ),
    (
        "/resume-queue",
        "继续发送等待中的提示",
        "resume paused prompts",
    ),
    ("/cancel", "取消当前任务", "cancel the running turn"),
    ("/help", "命令和快捷键", "commands and keys"),
    ("/quit", "结束会话", "end the session"),
];

/// Split only CSI styling emitted by the renderer. Never pass peer escapes
/// through this function as trusted styles.
fn spans(mut text: &str) -> impl Iterator<Item = (&str, usize)> {
    std::iter::from_fn(move || {
        if text.is_empty() {
            return None;
        }
        let style = text.starts_with("\x1b[");
        let n = if style {
            text[2..]
                .find(|c: char| ('@'..='~').contains(&c))
                .map_or(text.len(), |i| i + 3)
        } else {
            text.find("\x1b[").unwrap_or(text.len())
        };
        let (span, rest) = text.split_at(n);
        text = rest;
        Some((span, if style { 0 } else { span.width() }))
    })
}

pub fn visible_width(text: &str) -> usize {
    spans(text).map(|(_, w)| w).sum()
}

fn wrap_plain(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines = Vec::new();
    for raw in text.split('\n') {
        let mut line = String::new();
        let mut used = 0;
        for g in raw.graphemes(true) {
            let g = if g == "\t" { " " } else { g };
            if g.chars().any(char::is_control) {
                continue;
            }
            let w = g.width();
            if used > 0 && used + w > width {
                lines.push(std::mem::take(&mut line));
                used = 0;
            }
            line.push_str(g);
            used += w;
        }
        lines.push(line);
    }
    lines
}

fn sanitize(text: &str) -> String {
    text.chars()
        .filter(|ch| *ch == '\n' || *ch == '\t' || !ch.is_control())
        .collect()
}

/// Peer-controlled names, paths and labels must occupy one terminal row.
fn label(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn clip(line: &str, width: usize) -> String {
    if visible_width(line) <= width {
        return line.to_owned();
    }
    let mut out = String::new();
    let mut used = 0;
    for (span, cells) in spans(line) {
        if used + cells < width {
            out.push_str(span);
            used += cells;
        } else {
            for g in span.graphemes(true) {
                used += g.width();
                if used >= width {
                    break;
                }
                out.push_str(g);
            }
            break;
        }
    }
    out.push('…');
    if out.contains('\x1b') {
        out.push_str(RESET);
    }
    out
}

mod review;
mod tools;

mod stream;
use stream::Reply;

fn tail(text: &str, lines: usize, bytes: usize) -> &str {
    let start = text.ceil_char_boundary(text.len().saturating_sub(bytes));
    let text = &text[start..];
    text.rmatch_indices('\n')
        .nth(lines - 1)
        .map_or(text, |(i, _)| &text[i + 1..])
}

/// A permission request waiting in the prompt box.
struct Asking {
    id: u64,
    request: PermissionRequest,
    selected: Option<usize>,
}

impl Asking {
    fn visible(&self, width: usize, rows: usize) -> std::ops::Range<usize> {
        // Leave a title and a hint. The scope must fit before we accept a choice.
        if width < 20 || rows < 3 {
            return 0..0;
        }
        let room = (rows - 2).min(self.request.options.len());
        let start = (self.selected.unwrap_or(0) + 1).saturating_sub(room);
        start..start + room
    }

    fn option(&self, i: usize, locale: senate_core::Locale) -> String {
        use PermissionOptionKind::*;
        let option = &self.request.options[i];
        let scope = match option.kind {
            AllowOnce => locale.pick("允许一次", "allow once"),
            AllowAlways => locale.pick("持续允许", "always allow"),
            RejectOnce => locale.pick("拒绝一次", "reject once"),
            RejectAlways => locale.pick("持续拒绝", "always reject"),
        };
        format!("{}. {scope} · {}", i + 1, label(&option.name))
    }

    fn title(&self) -> String {
        // The local host action title includes the literal arguments and paths.
        // A generic tool summary can shorten them or select a different label.
        if super::broker::is_host_approval_id(self.id) {
            sanitize(&self.request.tool_call.title)
        } else {
            sanitize(&self.request.summary())
        }
    }
}

/// Everything shown, independent of the terminal.
pub struct View {
    width: usize,
    locale: senate_core::Locale,
    color: bool,
    sending: bool,
    waiting: bool,
    queue: VecDeque<String>,
    queue_paused: bool,
    draft: Option<Composer>,
    /// Lines ready for the scrollback, oldest first.
    committed: VecDeque<String>,
    reply: Reply,
    thought: String,
    thought_started: Option<Instant>,
    show_thoughts: bool,
    running: Vec<ToolCall>,
    recent: VecDeque<tools::Recent>,
    review: review::Review,
    tool_number: usize,
    finished_this_turn: usize,
    plan: Vec<PlanEntry>,
    asking: VecDeque<Asking>,
    commands: Vec<AvailableCommand>,
    modes: Option<Modes>,
    config: Vec<ConfigOption>,
    turn_started: Option<Instant>,
    senator: Option<String>,
    agent: Option<String>,
    usage: Option<(u64, u64)>,
    policy: String,
    composer: Composer,
    history: Vec<String>,
    history_at: Option<usize>,
    replaying: bool,
    replay_banner_shown: bool,
    closed: bool,
    /// Ctrl-C on an empty, idle composer arms quitting.
    quit_armed: bool,
}

const MAX_INPUT: usize = 256 * 1024;
const HISTORY_LIMIT: usize = 64;

mod composer;
use composer::Composer;
const QUEUE_LIMIT: usize = 8;

/// What a key asks the session loop to do.
#[derive(Debug)]
pub enum Action {
    None,
    Send(AcpCommand),
    Quit,
}

impl PartialEq for Action {
    /// Commands carry reply channels; only the plain actions compare.
    fn eq(&self, other: &Self) -> bool {
        matches!(
            (self, other),
            (Self::None, Self::None) | (Self::Quit, Self::Quit)
        )
    }
}

impl View {
    pub fn new(width: usize, color: bool, policy: String) -> Self {
        Self {
            width: width.clamp(4, 4096),
            locale: senate_core::Locale::En,
            sending: false,
            waiting: false,
            queue: VecDeque::new(),
            queue_paused: false,
            draft: None,
            color,
            committed: VecDeque::new(),
            reply: Reply::default(),
            thought: String::new(),
            thought_started: None,
            show_thoughts: false,
            running: Vec::new(),
            recent: VecDeque::new(),
            review: review::Review::default(),
            tool_number: 0,
            finished_this_turn: 0,
            plan: Vec::new(),
            asking: VecDeque::new(),
            commands: Vec::new(),
            modes: None,
            config: Vec::new(),
            turn_started: None,
            senator: None,
            agent: None,
            usage: None,
            policy,
            composer: Composer::default(),
            history: Vec::new(),
            history_at: None,
            replaying: false,
            replay_banner_shown: false,
            closed: false,
            quit_armed: false,
        }
    }

    pub fn resize(&mut self, width: usize) {
        let width = width.clamp(4, 4096);
        if self.width != width {
            self.width = width;
            self.reply.resize(width - 2);
        }
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    fn style(&self, code: &str, text: &str) -> String {
        if self.color {
            format!("{code}{text}{RESET}")
        } else {
            text.to_owned()
        }
    }

    fn commit(&mut self, line: String) {
        self.review.remember(&line);
        self.committed.push_back(line);
    }

    fn commit_wrapped(&mut self, prefix: &str, style: &str, text: &str) {
        let indent = " ".repeat(visible_width(prefix));
        let lines = wrap_plain(
            &sanitize(text),
            self.width.saturating_sub(visible_width(prefix)),
        );
        for (index, line) in lines.into_iter().enumerate() {
            let lead = if index == 0 { prefix } else { &indent };
            let styled = self.style(style, &line);
            self.commit(format!("{lead}{styled}"));
        }
    }

    fn terminal(&self) -> senate_markdown::Terminal {
        senate_markdown::Terminal::new(
            self.width - 2,
            if self.color {
                senate_markdown::Color::Ansi16
            } else {
                senate_markdown::Color::None
            },
        )
    }

    fn commit_markdown(&mut self, text: &str) {
        if text.trim().is_empty() {
            return;
        }
        let rendered = crate::format::markdown_for(self.terminal(), &sanitize(text));
        for line in rendered.lines() {
            let line = format!("  {line}");
            self.commit(clip(&line, self.width));
        }
    }

    /// Lines for the scrollback since the last call.
    pub fn take_committed(&mut self) -> Vec<String> {
        self.committed.drain(..).collect()
    }

    fn flush_reply(&mut self) {
        if !self.reply.text.is_empty() {
            let reply = std::mem::take(&mut self.reply);
            self.commit_markdown(&reply.text);
        }
    }

    fn flush_thought(&mut self) {
        if self.thought.trim().is_empty() {
            self.thought.clear();
            return;
        }
        let thought = std::mem::take(&mut self.thought);
        let seconds = self
            .thought_started
            .take()
            .map_or(0, |started| started.elapsed().as_secs());
        if self.show_thoughts {
            self.commit(self.style(DIM, &format!("✻ Thought ({seconds}s)")));
            self.commit_wrapped("  ", DIM, thought.trim());
        } else {
            let first = thought.trim().lines().next().unwrap_or_default().to_owned();
            let line = format!("✻ Thought for {seconds}s · {}", label(&first));
            let line = clip(&self.style(DIM, &line), self.width);
            self.commit(line);
        }
    }

    fn flush_streams(&mut self) {
        self.flush_thought();
        self.flush_reply();
    }

    fn commit_plan(&mut self) {
        if self.plan.is_empty() {
            return;
        }
        self.commit(self.style(BOLD, self.locale.pick("计划", "Plan")));
        let plan = std::mem::take(&mut self.plan);
        for entry in &plan {
            let line = format!("  {} {}", plan_mark(&entry.status), label(&entry.content));
            self.commit(clip(&line, self.width));
        }
    }

    pub fn on_input(&mut self, input: Input) {
        match input {
            Input::Waiting => self.waiting = true,
            Input::Deferred(text) => {
                self.sending = false;
                self.queue.push_front(text);
            }
            Input::Prompt { origin, items } => self.begin(origin, items),
            Input::Senator(name) => {
                self.flush_streams();
                let name = label(&name);
                self.senator = Some(name.clone());
                let line = self
                    .locale
                    .pick(format!("已入席 [{name}]"), format!("Seated as [{name}]"));
                self.commit(self.style(DIM, &line));
            }
            Input::Event(event) => self.on_event(event),
        }
    }

    fn begin(&mut self, origin: PromptOrigin, items: Vec<TimelineKind>) {
        if origin == PromptOrigin::Person {
            self.sending = false;
        }
        self.waiting = false;
        self.finished_this_turn = 0;
        self.flush_streams();
        self.turn_started = Some(Instant::now());
        self.commit(String::new());
        for item in items {
            match item {
                TimelineKind::UserMessage { text } => self.commit_wrapped("› ", BOLD, &text),
                TimelineKind::SenateMessage {
                    committee,
                    thread,
                    from,
                    text,
                    ..
                } => {
                    let mut title = "⟵ Senate".to_owned();
                    if let (Some(committee), Some(thread), Some(from)) = (committee, thread, from) {
                        title.push_str(&format!(" · {committee} #{thread} · {from}"));
                    }
                    self.commit_wrapped("", MAGENTA, &title);
                    self.commit_wrapped("│ ", MAGENTA, &text);
                }
                _ => {}
            }
        }
    }

    fn ensure_replay_banner(&mut self) {
        if self.replaying && !self.replay_banner_shown {
            self.replay_banner_shown = true;
            self.commit(
                self.style(
                    DIM,
                    self.locale
                        .pick("── 会话历史 ──", "── earlier in this session ──"),
                ),
            );
        }
    }

    pub fn on_event(&mut self, event: AcpEvent) {
        match event {
            AcpEvent::Replaying => {
                self.replaying = true;
                self.replay_banner_shown = false;
            }
            AcpEvent::Ready(info) => {
                self.flush_streams();
                for call in std::mem::take(&mut self.running) {
                    self.finish_tool(call);
                }
                self.commit_plan();
                if info.loaded {
                    self.commit(self.style(DIM, self.locale.pick("── 已恢复 ──", "── resumed ──")));
                } else if info.fallback.is_some() {
                    self.commit(self.style(
                        YELLOW,
                        "── started a new ACP conversation (earlier session unavailable; handoff queued) ──",
                    ));
                }
                self.replaying = false;
                self.replay_banner_shown = false;
                self.agent = Some(label(info.agent_name.as_deref().unwrap_or("agent")));
                self.modes = info.modes;
                self.config = info.config_options;
                let agent = self.agent.clone().unwrap_or_default();
                let line = format!(
                    "{} {agent} · {}",
                    self.style(BOLD, "senate acp"),
                    self.policy
                );
                self.commit(clip(&line, self.width));
                self.commit_wrapped(
                    "",
                    DIM,
                    self.locale.pick(
                        "Enter 发送 · Ctrl-J 换行 · Esc 取消 · /help",
                        "Enter send · Ctrl-J newline · Esc cancel · /help",
                    ),
                );
            }
            AcpEvent::Usage { size, used } => {
                self.usage = Some((used, size));
            }
            AcpEvent::UserMessage { text } => {
                // A live echo has already been shown on TurnStarted. Native
                // replay carries no trusted person/host boundary.
                if self.replaying {
                    self.ensure_replay_banner();
                    self.flush_streams();
                    self.commit_wrapped("↺ ", CYAN, &text);
                }
            }
            AcpEvent::AgentMessage { text } => {
                self.ensure_replay_banner();
                if !self.thought.is_empty() {
                    self.flush_thought();
                }
                if let Some(done) = self.reply.append(&text, self.width - 2) {
                    self.commit_markdown(&done);
                }
            }
            AcpEvent::Thought { text } => {
                self.ensure_replay_banner();
                self.flush_reply();
                if self.thought.is_empty() {
                    self.thought_started = Some(Instant::now());
                }
                self.thought.push_str(&text);
            }
            AcpEvent::ToolCall(call) | AcpEvent::ToolCallUpdate(call) => self.tool(call),
            AcpEvent::Plan { entries } => self.plan = entries,
            AcpEvent::Commands { commands } => self.commands = commands,
            AcpEvent::ModeChanged { mode_id } => {
                if let Some(modes) = &mut self.modes {
                    modes.current_mode_id = mode_id.clone();
                }
                self.commit(self.style(DIM, &format!("Mode · {}", label(&mode_id))));
            }
            AcpEvent::ConfigOptions { options } => self.config = options,
            AcpEvent::TurnStarted { origin, text, .. } => {
                let parts = super::transcript::Parts {
                    start: 0,
                    origin: origin.clone(),
                };
                self.begin(origin, crate::timeline::prompt_items(&text, parts));
            }
            AcpEvent::TurnEnded {
                stop_reason, error, ..
            } => {
                self.asking.clear();
                self.flush_streams();
                for call in std::mem::take(&mut self.running) {
                    self.finish_tool(call);
                }
                self.commit_plan();
                let seconds = self
                    .turn_started
                    .take()
                    .map_or(0, |started| started.elapsed().as_secs());
                if error.is_some() || stop_reason != Some(StopReason::EndTurn) {
                    self.pause_queue();
                }
                if let Some(error) = error {
                    self.commit(self.style(RED, &format!("Turn failed: {}", label(&error))));
                } else if stop_reason == Some(StopReason::Cancelled) {
                    self.commit(
                        self.style(YELLOW, self.locale.pick("任务已取消", "Turn cancelled")),
                    );
                } else if let Some(reason) = stop_reason.filter(|r| *r != StopReason::EndTurn) {
                    self.commit(self.style(YELLOW, &format!("Turn ended: {reason:?}")));
                } else {
                    self.commit(self.style(
                        DIM,
                        &self.locale.pick(
                            format!("已完成 · {seconds}s"),
                            format!("Done in {seconds}s"),
                        ),
                    ));
                }
            }
            AcpEvent::PermissionRequested { id, request } => {
                self.review.close();
                self.flush_streams();
                self.asking.push_back(Asking {
                    id,
                    request,
                    selected: None,
                });
            }
            AcpEvent::PermissionResolved {
                id,
                request,
                outcome,
                resolver,
            } => {
                self.asking.retain(|asking| asking.id != id);
                let chosen: Option<(bool, String)> = match &outcome {
                    PermissionOutcome::Selected { option_id } => request
                        .options
                        .iter()
                        .find(|option| &option.option_id == option_id)
                        .map(|option| (option.kind.allows(), label(&option.name))),
                    PermissionOutcome::Cancelled => None,
                };
                let by_policy = resolver == Resolver::Policy;
                let by = match resolver {
                    Resolver::Policy => "by policy".to_owned(),
                    Resolver::Local => "here".to_owned(),
                    Resolver::Remote { actor } => match actor {
                        Some(actor) => format!("by {} from Senate", label(&actor)),
                        None => "from Senate".to_owned(),
                    },
                    Resolver::TurnCancelled => "turn cancelled".to_owned(),
                };
                let summary = label(&request.summary());
                let line = match &chosen {
                    Some((true, name)) => self.style(GREEN, &format!("✓ {name}: {summary} ({by})")),
                    Some((_, name)) => self.style(RED, &format!("✗ {name}: {summary} ({by})")),
                    None => self.style(YELLOW, &format!("✗ Not answered: {summary} ({by})")),
                };
                // The policy's routine allowances stay quiet.
                let routine = by_policy && chosen.as_ref().is_some_and(|(allowed, _)| *allowed);
                if !routine {
                    self.commit(clip(&line, self.width));
                }
            }
            AcpEvent::Notice { level, text } => {
                let style = match level {
                    NoticeLevel::Info => DIM,
                    NoticeLevel::Warning => YELLOW,
                    NoticeLevel::Error => RED,
                };
                self.commit_wrapped("! ", style, &text);
            }
            AcpEvent::Closed { error } => {
                self.review.close();
                self.flush_streams();
                self.asking.clear();
                for call in std::mem::take(&mut self.running) {
                    self.finish_tool(call);
                }
                self.commit_plan();
                self.turn_started = None;
                self.sending = false;
                self.discard_queue();
                match error {
                    Some(error) => {
                        self.commit(self.style(RED, &format!("The agent ended: {}", label(&error))))
                    }
                    None => self.commit(self.style(DIM, "The agent ended.")),
                }
                self.closed = true;
            }
        }
    }

    fn status_line(&self) -> String {
        let mut parts = Vec::new();
        if !self.queue.is_empty() {
            parts.push(format!(
                "{} {}",
                self.queue.len(),
                if self.queue_paused {
                    self.locale
                        .pick("已暂停 · /resume-queue", "paused · /resume-queue")
                } else {
                    self.locale.pick("排队中", "queued")
                }
            ));
        }
        if self.waiting {
            parts.push(
                self.locale
                    .pick("Senate 待处理", "Senate waiting")
                    .to_owned(),
            );
        }
        match self.turn_started {
            Some(started) => {
                let seconds = started.elapsed().as_secs();
                parts.push(self.style(
                    YELLOW,
                    &format!(
                        "◌ {} {seconds}s · Esc",
                        self.locale.pick("工作中", "working")
                    ),
                ));
            }
            None if self.sending => {
                parts.push(self.style(YELLOW, self.locale.pick("发送中", "sending")))
            }
            None if self.agent.is_none() => {
                parts.push(self.style(DIM, self.locale.pick("正在连接", "connecting")))
            }
            None => parts.push(self.style(GREEN, self.locale.pick("● 就绪", "● ready"))),
        }
        if let Some(agent) = &self.agent {
            parts.push(agent.clone());
        }
        if let Some(modes) = &self.modes {
            parts.push(format!("mode {}", label(&modes.current_mode_id)));
        }
        for option in self.config.iter().take(2) {
            if let Some(value) = option.current() {
                parts.push(label(&format!("{} {value}", option.name.to_lowercase())));
            }
        }
        if let Some((used, size)) = self.usage {
            if size > 0 {
                parts.push(format!("ctx {used}/{size}"));
            } else {
                parts.push(format!("ctx {used}"));
            }
        }
        parts.push(self.policy.clone());
        if let Some(senator) = &self.senator {
            parts.push(format!("[{senator}]"));
        }
        let separator = self.style(DIM, " · ");
        clip(&parts.join(&separator), self.width)
    }

    /// The live region's lines and the composer cursor's `(row, column)`
    /// within them.
    pub fn live(&self, max_rows: usize) -> (Vec<String>, (usize, usize)) {
        let width = self.width;
        let max_rows = max_rows.max(1);
        if let Some(asking) = self.asking.front() {
            return self.permission_lines(asking, max_rows);
        }
        if let Some(lines) = self.review.lines(max_rows, width, self.locale) {
            return (lines, (0, 0));
        }
        let mut lines = Vec::new();
        if !self.thought.is_empty() {
            let seconds = self.thought_started.map_or(0, |s| s.elapsed().as_secs());
            let last = tail(self.thought.trim_end_matches('\n'), 1, width * 4);
            lines.push(clip(
                &self.style(DIM, &format!("✻ Thinking {seconds}s · {}", sanitize(last))),
                width,
            ));
        }
        if !self.reply.text.is_empty() {
            self.reply.preview(self.terminal(), width - 2, &mut lines);
        }
        for call in self.running.iter().rev().take(4).rev() {
            let line = format!(
                "{} {} {}",
                self.style(YELLOW, "◌"),
                tools::kind(call.kind),
                label(&call.label())
            );
            lines.push(clip(&line, width));
            if let Some(ToolContent::Text(text)) = call.content.last() {
                let last = tail(text.trim_end_matches('\n'), 1, width * 4);
                lines.push(clip(&self.style(DIM, &format!("  {}", label(last))), width));
            }
        }
        if !self.plan.is_empty() {
            for entry in self.plan.iter().take(6) {
                let line = format!("  {} {}", plan_mark(&entry.status), label(&entry.content));
                lines.push(clip(&self.style(DIM, &line), width));
            }
        }
        // Slash command suggestions.
        let typed = &self.composer.text;
        if typed.starts_with('/') && !typed.contains(char::is_whitespace) {
            for (name, about) in self.suggestions(typed).into_iter().take(6) {
                let line = format!(
                    "  {} {}",
                    self.style(CYAN, &label(&name)),
                    self.style(DIM, &label(&about))
                );
                lines.push(clip(&line, width));
            }
        }
        lines.push(self.style(DIM, &"─".repeat(width)));
        let composer_top = lines.len();
        let (text_lines, cursor) = self.composer_lines(width, max_rows.saturating_sub(2).min(8));
        lines.extend(text_lines);
        lines.push(self.status_line());
        if self.quit_armed {
            lines.push(clip(&self.style(DIM, "Press Ctrl-C again to quit"), width));
        }
        // Keep the composer and what follows; drop from the top.
        let mut cursor = (composer_top + cursor.0, cursor.1);
        if lines.len() > max_rows {
            let drop = (lines.len() - max_rows).min(cursor.0);
            lines.drain(..drop);
            cursor.0 = cursor.0.saturating_sub(drop);
        }
        lines.truncate(max_rows);
        (lines, cursor)
    }

    // Give the front request its own viewport. A long draft is kept intact.
    fn permission_lines(&self, asking: &Asking, rows: usize) -> (Vec<String>, (usize, usize)) {
        let choices = asking.visible(self.width, rows);
        if choices.is_empty() {
            let hint = if asking.request.options.is_empty() {
                self.locale
                    .pick("无选项 · Esc 拒绝", "No choices · Esc deny")
            } else {
                self.locale
                    .pick("请放大终端 · Esc 拒绝", "Resize · Esc deny")
            };
            return (vec![clip(hint, self.width)], (0, 0));
        }
        let room = choices.len();
        let start = choices.start;
        let selected = asking.selected.unwrap_or(0);
        let title = format!(
            "{} · {}",
            self.locale.pick("权限", "Permission"),
            asking.title()
        );
        let mut lines = wrap_plain(&title, self.width);
        lines.truncate(rows.saturating_sub(room + 1).max(1));
        for line in &mut lines {
            *line = self.style(BOLD, line);
        }
        if let Some(input) = &asking.request.tool_call.raw_input
            && lines.len() + room + 1 < rows
        {
            lines.push(clip(
                &self.style(DIM, &label(&input.to_string())),
                self.width,
            ));
        }
        let top = lines.len();
        for i in choices {
            let marker = if Some(i) == asking.selected {
                "❯"
            } else {
                " "
            };
            let style = if asking.request.options[i].kind.allows() {
                GREEN
            } else {
                RED
            };
            lines.push(clip(
                &self.style(
                    style,
                    &format!("{marker} {}", asking.option(i, self.locale)),
                ),
                self.width,
            ));
        }
        if lines.len() < rows {
            let hint = if self.composer.text.is_empty() && !self.composer.overflow {
                self.locale.pick(
                    "↑↓ Enter · Esc 拒绝 · 数字选择",
                    "↑↓ Enter · Esc deny · 1–9 select",
                )
            } else {
                self.locale.pick(
                    "↑↓ Enter · Esc 拒绝 · 草稿已保留",
                    "↑↓ Enter · Esc deny · draft saved",
                )
            };
            let count = self.asking.len();
            let line = if count > 1 {
                format!("{hint} · +{}", count - 1)
            } else {
                hint.to_owned()
            };
            lines.push(clip(&line, self.width));
        }
        lines.truncate(rows);
        (lines, ((top + selected - start).min(rows - 1), 0))
    }

    fn composer_lines(&self, width: usize, rows: usize) -> (Vec<String>, (usize, usize)) {
        let prompt = self.style(BOLD, "› ");
        if self.composer.text.is_empty() {
            let hint = if self.busy() {
                self.locale.pick(
                    "按 Enter 排队，Esc 取消当前任务",
                    "Enter queues · Esc cancels",
                )
            } else {
                self.locale.pick(
                    "输入问题，或按 / 查看命令",
                    "Ask the agent, or / for commands",
                )
            };
            return (
                vec![clip(&format!("{prompt}{}", self.style(DIM, hint)), width)],
                (0, 2),
            );
        }
        let (mut lines, (row, col)) = self.composer.lines(width - 2, rows.max(1));
        for (i, line) in lines.iter_mut().enumerate() {
            line.insert_str(0, if i == 0 { &prompt } else { "  " });
        }
        (lines, (row, col + 2))
    }

    fn suggestions(&self, typed: &str) -> Vec<(String, String)> {
        let local = LOCAL_COMMANDS
            .iter()
            .map(|&(name, zh, en)| (name.to_owned(), self.locale.pick(zh, en).to_owned()));
        let agent = self.commands.iter().map(|command| {
            (
                format!("/{}", command.name),
                match &command.hint {
                    Some(hint) => format!("{} <{hint}>", command.description),
                    None => command.description.clone(),
                },
            )
        });
        local
            .chain(agent.filter(|(name, _)| !LOCAL_COMMANDS.iter().any(|(cmd, _, _)| name == cmd)))
            .filter(|(name, _)| name.starts_with(typed))
            .collect()
    }

    /// Whether a turn runs.
    pub fn busy(&self) -> bool {
        self.sending || self.turn_started.is_some()
    }

    fn pause_queue(&mut self) {
        if !self.queue.is_empty() && !self.queue_paused {
            self.queue_paused = true;
            self.commit(
                self.locale
                    .pick(
                        "队列已暂停。/resume-queue 继续，/clear-queue 清空。",
                        "Queue paused. Use /resume-queue to continue or /clear-queue to discard.",
                    )
                    .into(),
            );
        }
    }

    fn discard_queue(&mut self) {
        self.queue_paused = false;
        if !self.queue.is_empty() {
            self.queue.clear();
            self.commit(
                self.locale
                    .pick(
                        "已清空队列，可用 ↑ 找回提示。",
                        "Queue cleared. Recall prompts with ↑.",
                    )
                    .into(),
            );
        }
    }

    fn next_prompt(&mut self) -> Option<AcpCommand> {
        if self.queue_paused
            || self.busy()
            || self.closed
            || !self.asking.is_empty()
            || self.replaying
        {
            return None;
        }
        let text = self.queue.pop_front()?;
        self.sending = true;
        Some(AcpCommand::Prompt {
            text,
            origin: PromptOrigin::Person,
            reply: None,
        })
    }

    fn submit(&mut self) -> Action {
        if self.composer.overflow {
            self.composer = Composer::default();
            self.commit(
                self.locale
                    .pick("提示过长，已丢弃。", "Input too long. Prompt discarded.")
                    .into(),
            );
            return Action::None;
        }
        let text = self.composer.text.clone();
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Action::None;
        }
        if let Some(rest) = trimmed.strip_prefix('/') {
            let (name, args) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
            let args = args.trim();
            let local = match name {
                "quit" | "exit" => Some(Action::Quit),
                "help" => {
                    self.commit(self.style(BOLD, self.locale.pick("命令", "Commands")));
                    let lines: Vec<String> = self
                        .suggestions("/")
                        .into_iter()
                        .map(|(name, about)| label(&format!("  {name}  {about}")))
                        .collect();
                    for line in lines {
                        self.commit(clip(&line, self.width));
                    }
                    self.commit_wrapped("", DIM, self.locale.pick(
                        "Enter 发送或排队 · Ctrl-J 换行 · ↑↓ 历史 · Tab 补全\nCtrl-A/E 行首/行尾 · Ctrl-W 删词 · Ctrl-U 清除到行首\nEsc/Ctrl-C 取消 · Ctrl-D 退出 · PgUp 历史 · Ctrl-O 工具 · ←→ 切换 · Esc 返回",
                        "Enter send or queue · Ctrl-J newline · ↑↓ history · Tab complete\nCtrl-A/E line start/end · Ctrl-W delete word · Ctrl-U erase to start\nEsc/Ctrl-C cancel · Ctrl-D quit · PgUp history · Ctrl-O tools · ←→ switch · Esc back"));
                    Some(Action::None)
                }
                "tool" => {
                    self.inspect_tool(args);
                    Some(Action::None)
                }
                "thoughts" => {
                    self.show_thoughts = !self.show_thoughts;
                    let state = if self.show_thoughts {
                        "shown in full"
                    } else {
                        "collapsed"
                    };
                    self.commit(self.style(DIM, &format!("Thoughts are {state}.")));
                    Some(Action::None)
                }
                "clear-queue" => {
                    self.discard_queue();
                    Some(Action::None)
                }
                "resume-queue" => {
                    if self.queue_paused && !self.busy() && self.asking.is_empty() {
                        self.queue_paused = false;
                        Some(self.next_prompt().map_or(Action::None, Action::Send))
                    } else {
                        self.commit(
                            self.locale
                                .pick("当前无法恢复队列。", "No paused queue ready to resume.")
                                .into(),
                        );
                        Some(Action::None)
                    }
                }
                "cancel" => {
                    self.pause_queue();
                    Some(Action::Send(AcpCommand::Cancel))
                }
                "mode" => Some(match (&self.modes, args) {
                    (Some(modes), "") => {
                        let list: Vec<String> = modes
                            .available_modes
                            .iter()
                            .map(|mode| {
                                let current = if mode.id == modes.current_mode_id {
                                    "*"
                                } else {
                                    " "
                                };
                                label(&format!("  {current} {} — {}", mode.id, mode.name))
                            })
                            .collect();
                        for line in list {
                            self.commit_wrapped("  ", DIM, label(&line).trim());
                        }
                        Action::None
                    }
                    (Some(modes), id) if modes.available_modes.iter().any(|m| m.id == id) => {
                        Action::Send(AcpCommand::SetMode {
                            mode_id: id.to_owned(),
                        })
                    }
                    (Some(_), id) => {
                        self.commit(self.style(RED, &format!("No mode {id:?}; /mode lists them.")));
                        Action::None
                    }
                    (None, _) => {
                        self.commit(self.style(
                            DIM,
                            self.locale.pick(
                                "无独立模式，请查看 /config。",
                                "No separate modes. Check /config.",
                            ),
                        ));
                        Action::None
                    }
                }),
                "config" => Some({
                    let (id, value) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
                    let value = value.trim();
                    if id.is_empty() || value.is_empty() {
                        let list: Vec<String> = self
                            .config
                            .iter()
                            .map(|option| {
                                let choices: Vec<String> = option
                                    .choices()
                                    .into_iter()
                                    .map(|(value, _)| value)
                                    .collect();
                                format!(
                                    "  {} = {} ({})",
                                    option.id,
                                    option.current().unwrap_or("?"),
                                    choices.join(", ")
                                )
                            })
                            .collect();
                        if list.is_empty() {
                            self.commit(self.style(
                                DIM,
                                self.locale.pick(
                                    "此 agent 未提供设置。",
                                    "This agent offers no settings.",
                                ),
                            ));
                        }
                        for line in list {
                            self.commit_wrapped("  ", DIM, label(&line).trim());
                        }
                        Action::None
                    } else if !self.config.iter().any(|option| {
                        option.id == id
                            && option.choices().iter().any(|(choice, _)| choice == value)
                    }) {
                        self.commit(
                            self.locale
                                .pick(
                                    "请用 /config 查看可选值。",
                                    "Use /config to see available choices.",
                                )
                                .into(),
                        );
                        Action::None
                    } else {
                        Action::Send(AcpCommand::SetConfigOption {
                            config_id: id.to_owned(),
                            value: value.to_owned(),
                        })
                    }
                }),
                _ => None,
            };
            if let Some(action) = local {
                self.remember(&text);
                self.composer = Composer::default();
                return action;
            }
        }
        if self.queue.len() + usize::from(self.sending) >= QUEUE_LIMIT {
            self.commit(
                self.locale
                    .pick("队列已满，草稿已保留。", "Queue full. Draft retained.")
                    .into(),
            );
            return Action::None;
        }
        self.remember(&text);
        self.composer = Composer::default();
        self.queue.push_back(text);
        if let Some(command) = self.next_prompt() {
            Action::Send(command)
        } else {
            self.commit(self.style(
                DIM,
                if self.queue_paused {
                    self.locale.pick(
                        "已排队 · /resume-queue 继续",
                        "Queued · /resume-queue to continue",
                    )
                } else {
                    self.locale.pick(
                        "已排队 · /clear-queue 清空",
                        "Queued · /clear-queue to discard",
                    )
                },
            ));
            Action::None
        }
    }

    fn remember(&mut self, text: &str) {
        if text.len() <= MAX_INPUT && self.history.last().map(String::as_str) != Some(text) {
            if self.history.len() == HISTORY_LIMIT {
                self.history.remove(0);
            }
            self.history.push(text.to_owned());
        }
        self.history_at = None;
        self.draft = None;
    }

    fn plain_answer(&mut self, seen: Option<u64>, index: usize) -> Action {
        if self.asking.front().map(|a| a.id) == seen {
            self.answer(index)
        } else {
            Action::None
        }
    }

    fn render_plain_permission(&mut self, previous: Option<u64>) {
        if let Some(asking) = self.asking.front()
            && previous != Some(asking.id)
        {
            let mut prompt = format!(
                "{} · {}\n",
                self.locale.pick("权限", "Permission"),
                asking.title()
            );
            for index in 0..asking.request.options.len() {
                prompt.push_str(&format!("  {}\n", asking.option(index, self.locale)));
            }
            prompt.push_str(self.locale.pick("输入数字选择。", "Answer with a number."));
            self.commit(prompt);
        }
    }

    fn answer(&mut self, index: usize) -> Action {
        let Some(asking) = self.asking.front() else {
            return Action::None;
        };
        let Some(option) = asking.request.options.get(index) else {
            return Action::None;
        };
        Action::Send(AcpCommand::ResolvePermission {
            id: asking.id,
            outcome: PermissionOutcome::Selected {
                option_id: option.option_id.clone(),
            },
            resolver: Resolver::Local,
            reply: None,
        })
    }

    fn decline(&mut self) -> Action {
        let Some(asking) = self.asking.front() else {
            return Action::None;
        };
        let outcome = asking
            .request
            .option(PermissionOptionKind::RejectOnce)
            .map_or(PermissionOutcome::Cancelled, |option| {
                PermissionOutcome::Selected {
                    option_id: option.option_id.clone(),
                }
            });
        Action::Send(AcpCommand::ResolvePermission {
            id: asking.id,
            outcome,
            resolver: Resolver::Local,
            reply: None,
        })
    }

    #[cfg(any(unix, windows, test))]
    fn displayed_key(&mut self, seen: &Displayed, key: Key) -> Action {
        if seen.as_ref().map(|(id, _)| *id) != self.asking.front().map(|a| a.id) {
            // Do not apply buffered input to a new request or reinterpret
            // an old permission digit as a user prompt.
            return Action::None;
        }
        if let Some((_, visible)) = seen {
            let target = match key {
                Key::Char(ch @ '1'..='9') => Some(ch as usize - '1' as usize),
                Key::Enter => self.asking.front().and_then(|a| a.selected),
                _ => None,
            };
            if target.is_some_and(|i| !visible.contains(&i)) {
                return Action::None;
            }
        }
        self.on_key(key)
    }

    pub fn on_key(&mut self, key: Key) -> Action {
        if self.asking.is_empty()
            && self
                .review
                .key(&key, &self.recent, &self.running, self.width)
        {
            self.quit_armed = false;
            return Action::None;
        }
        if self.busy() && (key == Key::CtrlC || (key == Key::Esc && self.asking.is_empty())) {
            self.pause_queue();
        }
        if key != Key::CtrlC {
            self.quit_armed = false;
        }
        if let Some(asking) = self.asking.front_mut() {
            let count = asking.request.options.len();
            match key {
                Key::Up if count > 0 => {
                    asking.selected = Some(
                        asking
                            .selected
                            .and_then(|i| i.checked_sub(1))
                            .unwrap_or(count - 1),
                    );
                }
                Key::Down | Key::Tab if count > 0 => {
                    asking.selected = Some(asking.selected.map_or(0, |i| (i + 1) % count));
                }
                Key::Enter => {
                    if let Some(i) = asking.selected {
                        return self.answer(i);
                    }
                }
                Key::Char(ch @ '1'..='9')
                    if self.composer.text.is_empty() && !self.composer.overflow =>
                {
                    return self.answer(ch as usize - '1' as usize);
                }
                Key::Esc => return self.decline(),
                Key::CtrlC => return Action::Send(AcpCommand::Cancel),
                Key::Paste(text) => self.composer.insert(&text),
                _ => {}
            }
            return Action::None;
        }
        match key {
            Key::Char(ch) => self.composer.insert(&ch.to_string()),
            Key::Paste(text) => self.composer.insert(&text),
            Key::Newline => self.composer.insert("\n"),
            Key::Enter => return self.submit(),
            Key::Backspace => self.composer.backspace(),
            Key::Delete => self.composer.delete(),
            Key::Left => self.composer.left(),
            Key::Right => self.composer.right(),
            Key::Home | Key::CtrlA => self.composer.cursor = self.composer.line_start(),
            Key::End | Key::CtrlE => self.composer.cursor = self.composer.line_end(),
            Key::CtrlU => {
                let start = self.composer.line_start();
                self.composer.erase_to(start);
            }
            Key::CtrlW => self.composer.delete_word(),
            Key::Up => {
                if !self.composer.vertical(true) && !self.history.is_empty() {
                    if self.history_at.is_none() {
                        self.draft = Some(std::mem::take(&mut self.composer));
                    }
                    let at = self
                        .history_at
                        .map_or(self.history.len() - 1, |at| at.saturating_sub(1));
                    self.history_at = Some(at);
                    let text = self.history[at].clone();
                    self.composer.set(&text);
                }
            }
            Key::Down => {
                if !self.composer.vertical(false)
                    && let Some(at) = self.history_at
                {
                    if at + 1 < self.history.len() {
                        self.history_at = Some(at + 1);
                        let text = self.history[at + 1].clone();
                        self.composer.set(&text);
                    } else {
                        self.history_at = None;
                        self.composer = self.draft.take().unwrap_or_default();
                    }
                }
            }
            Key::Tab => {
                let typed = &self.composer.text;
                if typed.starts_with('/')
                    && !typed.contains(char::is_whitespace)
                    && let Some((name, _)) = self.suggestions(typed).into_iter().next()
                {
                    self.composer.set(&format!("{name} "));
                }
            }
            Key::Esc => {
                if self.busy() {
                    return Action::Send(AcpCommand::Cancel);
                }
            }
            Key::CtrlC => {
                if self.busy() {
                    return Action::Send(AcpCommand::Cancel);
                }
                if !self.composer.text.is_empty() {
                    self.composer = Composer::default();
                } else if self.quit_armed {
                    return Action::Quit;
                } else {
                    self.quit_armed = true;
                }
            }
            Key::CtrlD => {
                if self.composer.text.is_empty() {
                    return Action::Quit;
                }
                self.composer.delete();
            }
            Key::CtrlT => {
                self.show_thoughts = !self.show_thoughts;
            }
            Key::TooLong => self.composer.overflow = true,
            Key::Unknown | Key::CtrlO | Key::PageUp | Key::PageDown => {}
        }
        Action::None
    }
}

fn plan_mark(status: &str) -> &'static str {
    match status {
        "completed" => "☑",
        "in_progress" => "◐",
        _ => "☐",
    }
}

/// A short line diff: common prefix and suffix lines kept as context.
pub fn diff_lines(old: &str, new: &str) -> Vec<String> {
    changed_lines(old, new).collect()
}

// Scan equal edges without allocating a vector for either input. Preview
// callers consume just enough changed lines for the available rows.
fn changed_lines<'a>(old: &'a str, new: &'a str) -> impl Iterator<Item = String> + 'a {
    let (mut old, mut new) = (old.lines(), new.lines());
    let (mut before, mut after) = (None, None);
    while let (Some(a), Some(b)) = (old.clone().next(), new.clone().next()) {
        if a != b {
            break;
        }
        before = old.next();
        new.next();
    }
    while let (Some(a), Some(b)) = (old.clone().next_back(), new.clone().next_back()) {
        if a != b {
            break;
        }
        after = old.next_back();
        new.next_back();
    }
    before
        .into_iter()
        .map(|s| format!("  {s}"))
        .chain(old.map(|s| format!("- {s}")))
        .chain(new.map(|s| format!("+ {s}")))
        .chain(after.map(|s| format!("  {s}")))
}

/// A key the composer understands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Paste(String),
    Enter,
    Newline,
    Backspace,
    Delete,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    Tab,
    Esc,
    CtrlA,
    CtrlC,
    CtrlD,
    CtrlE,
    CtrlT,
    CtrlO,
    PageUp,
    PageDown,
    CtrlU,
    CtrlW,
    TooLong,
    Unknown,
}

/// Turns terminal input bytes into keys, across reads.
#[derive(Default)]
pub struct KeyParser {
    pending: Vec<u8>,
    paste: Option<Vec<u8>>,
}

const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";

impl KeyParser {
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<Key> {
        self.parse(bytes, false)
    }

    fn parse(&mut self, bytes: &[u8], wait_for_escape: bool) -> Vec<Key> {
        self.pending.extend_from_slice(bytes);
        let mut keys = Vec::new();
        loop {
            if let Some(paste) = &mut self.paste {
                match find(&self.pending, PASTE_END) {
                    Some(at) => {
                        if paste.len().saturating_add(at) > MAX_INPUT {
                            self.pending.drain(..at + PASTE_END.len());
                            self.paste = None;
                            keys.push(Key::TooLong);
                            continue;
                        }
                        paste.extend_from_slice(&self.pending[..at]);
                        self.pending.drain(..at + PASTE_END.len());
                        let text = String::from_utf8_lossy(paste)
                            .replace("\r\n", "\n")
                            .replace('\r', "\n");
                        self.paste = None;
                        keys.push(Key::Paste(text));
                        continue;
                    }
                    None => {
                        // Keep a possible partial end marker for the next read.
                        let keep = self.pending.len().min(PASTE_END.len() - 1);
                        let take = self.pending.len() - keep;
                        let remaining = (MAX_INPUT + 1).saturating_sub(paste.len());
                        paste.extend(self.pending.drain(..take).take(remaining));
                        return keys;
                    }
                }
            }
            if self.pending.is_empty() || (wait_for_escape && self.pending == b"\x1b") {
                return keys;
            }
            if self.pending.starts_with(PASTE_START) {
                self.pending.drain(..PASTE_START.len());
                self.paste = Some(Vec::new());
                continue;
            }
            match self.next_key() {
                Some((key, used)) => {
                    self.pending.drain(..used);
                    keys.push(key);
                }
                None => {
                    if self.pending.len() > MAX_INPUT {
                        self.pending.clear();
                        keys.push(Key::TooLong);
                    }
                    return keys;
                }
            }
        }
    }

    /// One key at the start of `pending`, or `None` to wait for more bytes.
    fn next_key(&self) -> Option<(Key, usize)> {
        let bytes = &self.pending;
        let first = bytes[0];
        if first == 0x1b {
            if bytes.len() == 1 {
                // A lone escape at the end of a read is the Esc key.
                return Some((Key::Esc, 1));
            }
            return Some(match bytes[1] {
                b'[' | b'O' => {
                    let end = bytes[2..].iter().position(|b| (0x40..=0x7e).contains(b))?;
                    let seq = &bytes[2..2 + end + 1];
                    let key = match seq {
                        b"A" => Key::Up,
                        b"B" => Key::Down,
                        b"C" => Key::Right,
                        b"D" => Key::Left,
                        b"H" | b"1~" | b"7~" => Key::Home,
                        b"F" | b"4~" | b"8~" => Key::End,
                        b"3~" => Key::Delete,
                        b"5~" => Key::PageUp,
                        b"6~" => Key::PageDown,
                        b"111;5u" => Key::CtrlO,
                        b"13;2u" | b"13;3u" | b"13;5u" | b"27;2;13~" => Key::Newline,
                        _ => Key::Unknown,
                    };
                    (key, 2 + end + 1)
                }
                b'\r' | b'\n' => (Key::Newline, 2),
                0x1b => (Key::Esc, 1),
                _ => (Key::Esc, 1),
            });
        }
        Some(match first {
            b'\r' => (Key::Enter, 1),
            b'\n' => (Key::Newline, 1),
            0x7f | 0x08 => (Key::Backspace, 1),
            b'\t' => (Key::Tab, 1),
            0x01 => (Key::CtrlA, 1),
            0x03 => (Key::CtrlC, 1),
            0x04 => (Key::CtrlD, 1),
            0x05 => (Key::CtrlE, 1),
            0x14 => (Key::CtrlT, 1),
            0x0f => (Key::CtrlO, 1),
            0x15 => (Key::CtrlU, 1),
            0x17 => (Key::CtrlW, 1),
            byte if byte < 0x20 => (Key::Unknown, 1),
            _ => {
                let len = match first {
                    0xc0..=0xdf => 2,
                    0xe0..=0xef => 3,
                    0xf0..=0xf7 => 4,
                    _ => 1,
                };
                if bytes.len() < len {
                    return None;
                }
                let text = String::from_utf8_lossy(&bytes[..len]);
                (Key::Char(text.chars().next().unwrap_or('\u{fffd}')), len)
            }
        })
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

type Displayed = Option<(u64, std::ops::Range<usize>)>;

/// The live region last drawn: how far the cursor is below its top.
#[cfg(any(unix, windows, test))]
#[derive(Default)]
struct Drawn {
    cursor_row: usize,
    cursor_col: usize,
    lines: Vec<String>,
    size: (usize, usize),
    displayed: Displayed,
}

/// Draw one frame: committed lines into the scrollback, then the live region.
#[cfg(any(unix, windows, test))]
fn frame(view: &mut View, drawn: &mut Drawn, rows: usize) -> String {
    let mut out = String::new();
    view.review.rows = rows.saturating_sub(2).max(1);
    let previous = drawn.displayed.as_ref().map(|(id, _)| *id);
    drawn.displayed = view
        .asking
        .front()
        .map(|a| (a.id, a.visible(view.width, rows.saturating_sub(1))));
    if let Some(asking) = view.asking.front()
        && Some(asking.id) != previous
    {
        let title = format!(
            "{} · {}",
            view.locale.pick("权限", "Permission"),
            asking.title()
        );
        // A short terminal drops the top of the live region. Preserve the
        // entire host action in scrollback once when it reaches the front.
        if wrap_plain(&title, view.width).len() + asking.request.options.len() + 8 >= rows {
            view.commit_wrapped("", BOLD, &title);
        }
    }
    let (lines, (row, col)) = view.live(rows.saturating_sub(1));
    let mut at = drawn.cursor_row;
    let size = (view.width, rows);
    if view.committed.is_empty() && drawn.size == size && lines.len() == drawn.lines.len() {
        // Cursor addressing is safe inside the already allocated region.
        for (i, line) in lines.iter().enumerate() {
            if *line != drawn.lines[i] {
                move_row(&mut out, at, i);
                out.push_str("\r\x1b[K");
                out.push_str(line);
                at = i;
            }
        }
        if out.is_empty() && (at, drawn.cursor_col) == (row, col) {
            return out;
        }
    } else {
        move_row(&mut out, at, 0);
        out.push_str("\r\x1b[J");
        for line in view.committed.drain(..) {
            out.push_str(&line);
            out.push_str("\r\n");
        }
        for (i, line) in lines.iter().enumerate() {
            if i > 0 {
                out.push_str("\r\n");
            }
            out.push_str(line);
        }
        at = lines.len().saturating_sub(1);
    }
    move_row(&mut out, at, row);
    out.push('\r');
    if col > 0 {
        out.push_str(&format!("\x1b[{col}C"));
    }
    drawn.size = size;
    drawn.lines = lines;
    drawn.cursor_row = row;
    drawn.cursor_col = col;
    out
}

#[cfg(any(unix, windows, test))]
fn move_row(out: &mut String, from: usize, to: usize) {
    if from != to {
        let direction = if from < to { 'B' } else { 'A' };
        out.push_str(&format!("\x1b[{}{direction}", from.abs_diff(to)));
    }
}

#[cfg(unix)]
mod raw {
    use rustix::termios::{OptionalActions, Termios, tcgetattr, tcsetattr};

    pub struct Raw {
        original: Termios,
    }

    impl Raw {
        pub fn enter() -> std::io::Result<Self> {
            let stdin = std::io::stdin();
            let original = tcgetattr(&stdin)?;
            let mut raw = original.clone();
            raw.make_raw();
            tcsetattr(&stdin, OptionalActions::Now, &raw)?;
            Ok(Self { original })
        }
    }

    impl Drop for Raw {
        fn drop(&mut self) {
            let _ = tcsetattr(std::io::stdin(), OptionalActions::Now, &self.original);
        }
    }
}

#[cfg(any(unix, windows))]
fn terminal_size() -> (usize, usize) {
    terminal_size::terminal_size()
        .map(|(w, h)| (usize::from(w.0), usize::from(h.0)))
        .unwrap_or((80, 24))
}

type Frame = (
    String,
    Displayed,
    tokio::sync::oneshot::Sender<std::io::Result<()>>,
);

/// A pipe can stay full indefinitely. Never hold a Tokio worker or runtime
/// shutdown hostage to it. Publish the visible choices on the writer thread
/// after flushing, before waking the frontend. An immediate reply on a pipe
/// may already be in the reader by the time the frontend gets scheduled.
pub(super) struct Output {
    tx: std::sync::mpsc::SyncSender<Frame>,
    displayed: tokio::sync::watch::Receiver<Displayed>,
}

impl Output {
    fn start(mut writer: impl std::io::Write + Send + 'static) -> Self {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Frame>(1);
        let (publish, displayed) = tokio::sync::watch::channel(None);
        std::thread::spawn(move || {
            for (text, front, ack) in rx {
                let result = writer
                    .write_all(text.as_bytes())
                    .and_then(|_| writer.flush());
                if result.is_ok() {
                    publish.send_replace(front);
                }
                if ack.send(result).is_err() {
                    break;
                }
            }
        });
        Self { tx, displayed }
    }

    pub(super) fn stdout() -> Self {
        Self::start(std::io::stdout())
    }

    pub(super) async fn write(&self, text: String) -> anyhow::Result<()> {
        self.present(text, None).await
    }

    async fn present(&self, text: String, front: Displayed) -> anyhow::Result<()> {
        if text.is_empty() && *self.displayed.borrow() == front {
            return Ok(());
        }
        let (ack, done) = tokio::sync::oneshot::channel();
        self.tx
            .try_send((text, front, ack))
            .map_err(|_| anyhow::anyhow!("terminal unavailable"))?;
        done.await??;
        Ok(())
    }
}

fn terminal_locale() -> senate_core::Locale {
    crate::paths::Paths::from_env().map_or(senate_core::Locale::En, |p| {
        crate::BridgeConfig::locale_at(&p.config())
    })
}

#[cfg(windows)]
pub(super) struct Console {
    // Drop the receiver first so a full queue cannot block reader shutdown.
    bytes: mpsc::Receiver<(Displayed, Vec<u8>)>,
    stdout: Output,
    pub(super) events: std::sync::Arc<crate::host::ConsoleEvents>,
}

#[cfg(windows)]
impl Console {
    pub(super) fn open() -> anyhow::Result<Self> {
        let stdout = Output::stdout();
        let at_input = stdout.displayed.clone();
        let (send, bytes) = mpsc::channel(16);
        let events = crate::host::ConsoleEvents::open(move |read| {
            let Ok(data) = read else {
                return false;
            };
            let seen = at_input.borrow().clone();
            send.blocking_send((seen, data)).is_ok()
        })?;
        Ok(Self {
            bytes,
            stdout,
            events: std::sync::Arc::new(events),
        })
    }
}

/// The keyboard protocol is a stack. Only pop a mode that this frontend
/// pushed, even if the supervisor has to abort it during shutdown.
#[derive(Clone, Default)]
pub(super) struct TerminalModes(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl TerminalModes {
    fn enable(&self) -> &'static str {
        self.0.store(true, std::sync::atomic::Ordering::Release);
        "\x1b[?2004h\x1b[>1u"
    }

    pub(super) fn take_reset(&self) -> Option<&'static str> {
        self.0
            .swap(false, std::sync::atomic::Ordering::AcqRel)
            .then_some("\x1b[<u\x1b[?2004l")
    }
}

/// Run the TUI on the process's terminal until the person quits or the
/// agent ends. Prompts and answers go out on `commands`.
#[cfg(unix)]
pub async fn run(
    inputs: mpsc::Receiver<Input>,
    commands: mpsc::Sender<AcpCommand>,
    policy: String,
) -> anyhow::Result<()> {
    run_interactive(TerminalModes::default(), inputs, commands, policy).await
}

#[cfg(any(unix, windows))]
pub(super) async fn run_interactive(
    #[cfg(windows)] console: Console,
    modes: TerminalModes,
    mut inputs: mpsc::Receiver<Input>,
    commands: mpsc::Sender<AcpCommand>,
    policy: String,
) -> anyhow::Result<()> {
    #[cfg(unix)]
    let _raw = raw::Raw::enter()?;
    #[cfg(windows)]
    let Console {
        mut bytes,
        stdout,
        events,
    } = console;
    let (width, mut rows) = terminal_size();
    let color = !std::env::var("TERM").is_ok_and(|t| t == "dumb")
        && std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty());
    let mut view = View::new(width, color, policy);
    view.locale = terminal_locale();
    let mut drawn = Drawn::default();
    #[cfg(unix)]
    let stdout = Output::stdout();
    // Bracketed paste on; a kitty-protocol terminal reports Shift+Enter.
    stdout.write(modes.enable().into()).await?;
    #[cfg(unix)]
    let at_input = stdout.displayed.clone();
    #[cfg(unix)]
    let (keys_send, mut bytes) = mpsc::channel(16);
    #[cfg(unix)]
    std::thread::spawn(move || {
        use std::io::Read as _;
        let mut stdin = std::io::stdin();
        let mut buf = [0u8; 4096];
        while let Ok(n @ 1..) = stdin.read(&mut buf) {
            let seen = at_input.borrow().clone();
            if keys_send.blocking_send((seen, buf[..n].to_vec())).is_err() {
                break;
            }
        }
    });
    let mut parser = KeyParser::default();
    let mut escape: Option<(tokio::time::Instant, Displayed)> = None;
    #[cfg(unix)]
    let mut resize = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change())?;
    stdout.write(frame(&mut view, &mut drawn, rows)).await?;
    let result = loop {
        let mut quit = false;
        // A read may stop between ESC and the rest of a cursor or paste
        // sequence. Arm a deadline only for that ambiguous byte and keep
        // the original display binding while other events are processed.
        let read_keys = async {
            if let Some((deadline, seen)) = &escape {
                tokio::time::timeout_at(*deadline, bytes.recv())
                    .await
                    .unwrap_or_else(|_| Some((seen.clone(), Vec::new())))
            } else {
                bytes.recv().await
            }
        };
        #[cfg(unix)]
        let resized = resize.recv();
        #[cfg(windows)]
        let resized = events.resized();
        tokio::select! {
            input = inputs.recv() => match input {
                Some(input) => {
                    view.on_input(input);
                    // Drain only the currently available burst. Bound the work
                    // per selection so keys and resize signals still get a turn.
                    for _ in 1..32 {
                        let Ok(input) = inputs.try_recv() else {break;};
                        view.on_input(input);
                    }
                }
                None => break Ok(()),
            },
            read = read_keys => match read {
                Some((seen, read)) => {
                    let keys = parser.parse(&read, !read.is_empty());
                    escape = (parser.paste.is_none() && parser.pending == b"\x1b").then(||
                        (tokio::time::Instant::now() + std::time::Duration::from_millis(35), seen.clone())
                    );
                    for key in keys {
                        match view.displayed_key(&seen, key) {
                            Action::None => {}
                            Action::Send(command) => {
                                let _ = commands.send(command).await;
                            }
                            Action::Quit => quit = true,
                        }
                    }
                }
                None => quit = true,
            },
            _ = tokio::time::sleep(std::time::Duration::from_secs(1)), if view.busy() => {}
            _ = resized => {
                let (width, height) = terminal_size();
                view.resize(width);
                rows = height;
            }
        }
        if !quit && let Some(command) = view.next_prompt() {
            commands.send(command).await?;
        }
        let frame = frame(&mut view, &mut drawn, rows);
        stdout.present(frame, drawn.displayed.clone()).await?;
        if quit || view.is_closed() {
            break Ok(());
        }
    };
    // Leave the composer on screen as typed; move below it.
    let (lines, _) = view.live(rows.saturating_sub(1));
    let below = lines
        .len()
        .saturating_sub(1)
        .saturating_sub(drawn.cursor_row);
    let down = if below > 0 {
        format!("\x1b[{below}B")
    } else {
        String::new()
    };
    if let Some(reset) = modes.take_reset() {
        let _ = stdout.write(format!("{down}\r\n{reset}")).await;
    }
    let _ = commands.send(AcpCommand::Shutdown).await;
    result
}

/// Discard an oversized line through its delimiter. Its suffix must never
/// become a separate prompt or permission answer.
fn plain_line(
    reader: &mut impl std::io::BufRead,
    displayed: &tokio::sync::watch::Receiver<Displayed>,
) -> std::io::Result<Option<(String, Option<u64>)>> {
    use std::io::{BufRead, Read};
    loop {
        // A previous prompt may still be on screen when we begin waiting.
        // Bind once input is available. Never rebind a partial line.
        if reader.fill_buf()?.is_empty() {
            return Ok(None);
        }
        let seen = displayed.borrow().as_ref().map(|(id, _)| *id);
        let mut bytes = Vec::new();
        let n = reader
            .by_ref()
            .take((MAX_INPUT + 1) as u64)
            .read_until(b'\n', &mut bytes)?;
        if n == 0 {
            return Ok(None);
        }
        if n > MAX_INPUT && bytes.last() != Some(&b'\n') {
            reader.skip_until(b'\n')?;
            continue;
        }
        if let Ok(line) = String::from_utf8(bytes) {
            return Ok(Some((line, seen)));
        }
    }
}

/// Without a terminal: replies as plain text on stdout, each stdin line a
/// prompt, and a permission request answered with its option's number.
pub async fn run_plain(
    mut inputs: mpsc::Receiver<Input>,
    commands: mpsc::Sender<AcpCommand>,
    policy: String,
) -> anyhow::Result<()> {
    let mut view = View::new(100, false, policy);
    view.locale = terminal_locale();
    let (lines_send, mut lines) = mpsc::channel(16);
    let stdout = Output::stdout();
    let at_input = stdout.displayed.clone();
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        while let Ok(Some(line)) = plain_line(&mut stdin, &at_input) {
            if lines_send.blocking_send(line).is_err() {
                break;
            }
        }
    });
    let mut stdin_open = true;
    loop {
        tokio::select! {
            input = inputs.recv() => match input {
                Some(input) => {
                    view.on_input(input);
                    view.render_plain_permission(stdout.displayed.borrow().as_ref().map(|(id, _)| *id));
                }
                None => return Ok(()),
            },
            line = lines.recv(), if stdin_open => match line {
                Some((line,seen)) => {
                    let line = line.trim().to_owned();
                    if (seen.is_some() || !view.asking.is_empty())
                        && let Ok(number @ 1..) = line.parse::<usize>()
                    {
                        if let Action::Send(command) = view.plain_answer(seen,number - 1) {
                            let _ = commands.send(command).await;
                        } else if seen != view.asking.front().map(|a| a.id) {
                            view.render_plain_permission(None);
                        }
                    } else if line == "/quit" {
                        let _ = commands.send(AcpCommand::Shutdown).await;
                        return Ok(());
                    } else if !line.is_empty() {
                        view.composer.set(&line);
                        match view.submit() {
                            Action::Send(command) => { let _ = commands.send(command).await; }
                            Action::Quit => {
                                let _ = commands.send(AcpCommand::Shutdown).await;
                                return Ok(());
                            }
                            Action::None => {}
                        }
                    }
                }
                // Stdin closing alone ends nothing: Senate can still deliver.
                None => stdin_open = false,
            },
        }
        if let Some(command) = view.next_prompt() {
            commands.send(command).await?;
        }
        let frame = view
            .take_committed()
            .into_iter()
            .map(|line| line + "\n")
            .collect();
        let front = view
            .asking
            .front()
            .map(|a| (a.id, 0..a.request.options.len()));
        stdout.present(frame, front).await?;
        if view.is_closed() {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentamer::acp::{LoadFailure, Mode, PermissionOption, SessionInfo};

    #[test]
    fn oversized_input_cannot_submit_a_prefix_or_an_answer() {
        let mut bytes = vec![b'x'; MAX_INPUT + 1];
        bytes.extend_from_slice(b"1\nnext\n");
        let mut lines = bytes.as_slice();
        let (_, displayed) = tokio::sync::watch::channel(None);
        assert_eq!(
            plain_line(&mut lines, &displayed)
                .unwrap()
                .unwrap()
                .0
                .trim(),
            "next"
        );
        let mut parser = KeyParser::default();
        parser.feed(PASTE_START);
        parser.feed(&bytes);
        assert_eq!(parser.feed(PASTE_END), vec![Key::TooLong]);
        let mut view = view();
        view.on_key(Key::Char('x'));
        view.on_key(Key::TooLong);
        assert_eq!(view.on_key(Key::Enter), Action::None);
        for i in 0..=HISTORY_LIMIT {
            view.remember(&i.to_string());
        }
        assert_eq!(view.history.len(), HISTORY_LIMIT);
        assert_eq!(view.history[0], "1");
    }

    #[tokio::test]
    async fn permission_is_published_before_the_frontend_resumes() {
        let output = Output::start(std::io::sink());
        let (ack, written) = tokio::sync::oneshot::channel();
        output
            .tx
            .try_send(("request".into(), Some((9, 0..2)), ack))
            .unwrap();
        written.await.unwrap().unwrap();
        assert_eq!(*output.displayed.borrow(), Some((9, 0..2)));
        output.present(String::new(), None).await.unwrap();
        assert_eq!(*output.displayed.borrow(), None);
    }

    #[tokio::test]
    async fn blocked_writer_does_not_hold_frontend_shutdown() {
        struct Block(tokio::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>);
        impl std::io::Write for Block {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.blocking_send(()).unwrap();
                self.1.recv().unwrap();
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let (started, mut ready) = mpsc::channel(1);
        let (release, held) = std::sync::mpsc::channel();
        let task = tokio::spawn(async move {
            Output::start(Block(started, held))
                .write("frame".into())
                .await
        });
        ready.recv().await.unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        release.send(()).unwrap();
    }

    fn view() -> View {
        let mut view = View::new(60, false, "ask".into());
        view.on_event(AcpEvent::Ready(SessionInfo {
            session_id: "s1".into(),
            agent_name: Some("fake".into()),
            ..Default::default()
        }));
        view.take_committed();
        view
    }

    fn typed(view: &mut View, text: &str) {
        for ch in text.chars() {
            view.on_key(Key::Char(ch));
        }
    }

    #[test]
    fn keys_parse_across_reads_including_paste_and_shift_enter() {
        let mut parser = KeyParser::default();
        assert_eq!(parser.feed(b"a\xc3"), vec![Key::Char('a')]);
        assert_eq!(parser.feed(b"\xa9\r"), vec![Key::Char('é'), Key::Enter]);
        assert_eq!(
            parser.feed(b"\x1b[A\x1b[13;2u\x1b\r"),
            vec![Key::Up, Key::Newline, Key::Newline]
        );
        assert_eq!(parser.feed(b"\x1b[200~line1\r\nli"), vec![]);
        assert_eq!(parser.feed(b"ne2\x1b[20"), vec![]);
        assert_eq!(
            parser.feed(b"1~x"),
            vec![Key::Paste("line1\nline2".into()), Key::Char('x')]
        );
        assert_eq!(parser.feed(b"\x1b"), vec![Key::Esc]);
        assert!(parser.parse(b"\x1b", true).is_empty());
        assert_eq!(
            parser.parse(b"[200~1\r\x1b[201~", true),
            vec![Key::Paste("1\n".into())]
        );
        assert!(parser.parse(b"\x1b", true).is_empty());
        assert_eq!(parser.parse(b"", false), vec![Key::Esc]);
        assert_eq!(parser.feed(b"\x03\x04"), vec![Key::CtrlC, Key::CtrlD]);
    }

    #[test]
    fn keyboard_mode_is_popped_once_across_frontend_and_supervisor() {
        let supervisor = TerminalModes::default();
        assert_eq!(supervisor.take_reset(), None);
        let frontend = supervisor.clone();
        assert_eq!(frontend.enable(), "\x1b[?2004h\x1b[>1u");
        assert_eq!(frontend.take_reset(), Some("\x1b[<u\x1b[?2004l"));
        assert_eq!(supervisor.take_reset(), None);
        frontend.enable();
        drop(frontend);
        assert!(supervisor.take_reset().is_some());
        assert!(supervisor.take_reset().is_none());
    }

    #[test]
    fn vt_console_records_keep_pasted_crlf_and_unicode_in_one_draft() {
        let mut parser = KeyParser::default();
        let keys: Vec<_> = "\x1b[200~文\r\n🌐\x1b[201~\x08\x1b[A\r"
            .as_bytes()
            .chunks(1)
            .flat_map(|chunk| parser.parse(chunk, true))
            .collect();
        assert_eq!(
            keys,
            [
                Key::Paste("文\n🌐".into()),
                Key::Backspace,
                Key::Up,
                Key::Enter
            ]
        );
    }

    #[test]
    fn enter_sends_and_newline_keeps_composing() {
        let mut view = view();
        typed(&mut view, "first");
        assert_eq!(view.on_key(Key::Newline), Action::None);
        typed(&mut view, "second");
        let Action::Send(AcpCommand::Prompt { text, origin, .. }) = view.on_key(Key::Enter) else {
            panic!("no prompt");
        };
        assert_eq!(text, "first\nsecond");
        assert_eq!(origin, PromptOrigin::Person);
        // History comes back with Up.
        view.on_key(Key::Up);
        assert_eq!(view.composer.text, "first\nsecond");
    }

    #[test]
    fn typeahead_survives_a_host_race_and_only_normal_completion_advances_it() {
        let mut v = view();
        typed(&mut v, "first");
        assert!(matches!(
            v.on_key(Key::Enter),
            Action::Send(AcpCommand::Prompt { .. })
        ));
        typed(&mut v, "second");
        assert_eq!(v.on_key(Key::Enter), Action::None);
        v.on_event(AcpEvent::TurnStarted {
            turn: 1,
            origin: PromptOrigin::Host,
            text: "work".into(),
        });
        v.on_input(Input::Deferred("first".into()));
        assert!(v.next_prompt().is_none());
        assert!(!v.take_committed().join("").contains("first"));
        v.on_event(AcpEvent::TurnEnded {
            turn: 1,
            stop_reason: Some(StopReason::EndTurn),
            error: None,
        });
        assert!(matches!(v.next_prompt(), Some(AcpCommand::Prompt {text,..}) if text=="first"));
        assert!(v.next_prompt().is_none());
        v.on_event(AcpEvent::TurnStarted {
            turn: 2,
            origin: PromptOrigin::Person,
            text: "first".into(),
        });
        v.on_event(AcpEvent::UserMessage {
            text: "first".into(),
        });
        v.on_event(AcpEvent::TurnEnded {
            turn: 2,
            stop_reason: Some(StopReason::Cancelled),
            error: None,
        });
        assert!(v.next_prompt().is_none());
        let output = v.take_committed().join("");
        assert_eq!(output.matches("first").count(), 1);
        assert!(!output.contains("second"));
        assert!(v.queue_paused);
        assert_eq!(v.queue.front().unwrap(), "second");
        typed(&mut v, "/resume-queue");
        assert!(
            matches!(v.on_key(Key::Enter), Action::Send(AcpCommand::Prompt { text, .. }) if text == "second")
        );
        assert!(v.next_prompt().is_none());
    }

    #[test]
    fn edits_clusters_and_keeps_the_cursor_visible_when_resized() {
        let mut v = view();
        v.remember("prior");
        v.on_key(Key::Paste("中👩‍💻e\u{301}".into()));
        v.on_key(Key::Left);
        v.on_key(Key::Backspace);
        assert_eq!(v.composer.text, "中e\u{301}");
        v.on_key(Key::Up);
        v.on_key(Key::Down);
        assert_eq!(v.composer.text, "中e\u{301}");
        v.on_key(Key::Delete);
        v.on_key(Key::Paste("\nrow".repeat(50)));
        for _ in 0..50 {
            v.on_key(Key::Up);
        }
        for width in [10, 40, 5] {
            v.resize(width);
            let (lines, (row, col)) = v.live(5);
            assert!(lines[row].contains('中'));
            assert!(col < width);
        }
    }

    #[test]
    fn escape_cancels_a_running_turn_and_ctrl_c_twice_quits_when_idle() {
        let mut view = view();
        view.on_event(AcpEvent::TurnStarted {
            turn: 1,
            origin: PromptOrigin::Person,
            text: "x".into(),
        });
        assert!(matches!(
            view.on_key(Key::Esc),
            Action::Send(AcpCommand::Cancel)
        ));
        view.on_event(AcpEvent::TurnEnded {
            turn: 1,
            stop_reason: Some(StopReason::Cancelled),
            error: None,
        });
        assert_eq!(view.on_key(Key::CtrlC), Action::None);
        assert_eq!(view.on_key(Key::CtrlC), Action::Quit);
    }

    #[test]
    fn slash_commands_switch_modes_and_settings_locally() {
        let mut view = view();
        view.modes = Some(Modes {
            current_mode_id: "code".into(),
            available_modes: vec![Mode {
                id: "plan".into(),
                name: "Plan".into(),
                description: None,
            }],
        });
        typed(&mut view, "/mo");
        let (live, _) = view.live(40);
        assert!(live.iter().any(|line| line.contains("/mode")), "{live:?}");
        view.on_key(Key::Tab);
        typed(&mut view, "plan");
        assert!(
            matches!(view.on_key(Key::Enter), Action::Send(AcpCommand::SetMode { mode_id }) if mode_id == "plan")
        );
        typed(&mut view, "/config model absent");
        assert_eq!(view.on_key(Key::Enter), Action::None);
        view.on_event(AcpEvent::ConfigOptions {options:vec![serde_json::from_value(serde_json::json!({
            "id":"model","name":"Model","type":"select","currentValue":"fast","options":[{"options":[{"value":"deep","name":"Deep"}]}]
        })).unwrap()]});
        typed(&mut view, "/config model deep");
        assert!(matches!(view.on_key(Key::Enter),
            Action::Send(AcpCommand::SetConfigOption { config_id, value }) if config_id == "model" && value == "deep"));
        // An agent command is a prompt.
        view.on_event(AcpEvent::Commands {
            commands: vec![AvailableCommand {
                name: "review".into(),
                description: "Review".into(),
                hint: None,
            }],
        });
        typed(&mut view, "/review now");
        assert!(
            matches!(view.on_key(Key::Enter), Action::Send(AcpCommand::Prompt { text, .. }) if text == "/review now")
        );
    }

    #[test]
    fn ready_banner_omits_opaque_session_id() {
        for styled in [false, true] {
            let mut view = View::new(200, styled, "ask".into());
            view.on_event(AcpEvent::Ready(SessionInfo {
                session_id: "/private/token-secret".into(),
                agent_name: Some("fake".into()),
                ..Default::default()
            }));
            let banner = view.take_committed().join("\n");
            assert!(banner.contains("fake") && banner.contains("ask"));
            assert!(!banner.contains("private") && !banner.contains("secret"));
        }
    }

    fn permission() -> PermissionRequest {
        PermissionRequest {
            tool_call: ToolCall::parse(
                &serde_json::json!({"toolCallId":"c","title":"rm -rf build","kind":"execute"}),
            )
            .unwrap(),
            options: vec![
                PermissionOption {
                    option_id: "y".into(),
                    name: "Allow".into(),
                    kind: PermissionOptionKind::AllowOnce,
                },
                PermissionOption {
                    option_id: "n".into(),
                    name: "Reject".into(),
                    kind: PermissionOptionKind::RejectOnce,
                },
            ],
        }
    }

    #[test]
    fn peer_metadata_cannot_move_the_terminal_cursor() {
        let mut v = view();
        let unsafe_label = "name\x1b[2J\r\n";
        v.on_event(AcpEvent::Ready(SessionInfo {
            agent_name: Some(unsafe_label.into()),
            ..Default::default()
        }));
        let mut req = permission();
        req.options[0].name = unsafe_label.into();
        v.on_event(AcpEvent::PermissionRequested {
            id: 1,
            request: req,
        });
        for row in v.take_committed().into_iter().chain(v.live(6).0) {
            assert!(!row.contains(['\x1b', '\n', '\r']), "{row:?}");
        }
        assert_eq!(visible_width("👩‍💻中e\u{301}"), 5);
        assert_eq!(clip("👩‍💻中文", 3), "👩‍💻…");
    }

    #[test]
    fn raw_keys_belong_to_the_painted_request_and_never_default_to_allow() {
        let mut v = view();
        typed(&mut v, "draft");
        for id in [7, 8] {
            v.on_event(AcpEvent::PermissionRequested {
                id,
                request: permission(),
            });
        }
        assert_eq!(v.displayed_key(&None, Key::Char('1')), Action::None);
        assert_eq!(v.displayed_key(&Some((7, 0..2)), Key::Enter), Action::None);
        assert_eq!(
            v.displayed_key(&Some((7, 0..2)), Key::Char('1')),
            Action::None
        );
        v.on_event(AcpEvent::PermissionResolved {
            id: 7,
            request: permission(),
            outcome: PermissionOutcome::Cancelled,
            resolver: Resolver::TurnCancelled,
        });
        assert_eq!(
            v.displayed_key(&Some((7, 0..2)), Key::Char('1')),
            Action::None
        );
        v.displayed_key(&Some((8, 0..2)), Key::Down);
        v.displayed_key(&Some((8, 0..2)), Key::Down);
        assert!(matches!(v.displayed_key(&Some((8,0..2)),Key::Enter),
            Action::Send(AcpCommand::ResolvePermission{id:8, outcome: PermissionOutcome::Selected{option_id},..}) if option_id=="n"));
        assert_eq!(v.composer.text, "draft");
        v.composer = Composer::default();
        let mut drawn = Drawn::default();
        frame(&mut v, &mut drawn, 4);
        assert_eq!(drawn.displayed, Some((8, 1..2)));
        assert_eq!(
            v.displayed_key(&drawn.displayed, Key::Char('1')),
            Action::None
        );
        v.resize(12);
        frame(&mut v, &mut drawn, 4);
        assert_eq!(v.displayed_key(&drawn.displayed, Key::Enter), Action::None);
        assert!(matches!(
            v.displayed_key(&drawn.displayed, Key::Esc),
            Action::Send(_)
        ));
    }

    #[test]
    fn an_unpainted_option_cannot_be_confirmed_in_the_same_read() {
        let mut view = View::new(80, false, "ask".into());
        let mut drawn = Drawn::default();
        view.on_event(AcpEvent::PermissionRequested {
            id: 4,
            request: permission(),
        });
        frame(&mut view, &mut drawn, 4);
        assert_eq!(drawn.displayed, Some((4, 0..1)));
        view.displayed_key(&drawn.displayed, Key::Up);
        assert_eq!(
            view.displayed_key(&drawn.displayed, Key::Enter),
            Action::None
        );
        frame(&mut view, &mut drawn, 4);
        assert_eq!(drawn.displayed, Some((4, 1..2)));
        assert!(matches!(
            view.displayed_key(&drawn.displayed, Key::Enter),
            Action::Send(AcpCommand::ResolvePermission { id: 4, .. })
        ));
    }

    #[test]
    fn failed_turn_holds_followups_until_cleared() {
        let mut v = view();
        v.on_event(AcpEvent::TurnStarted {
            turn: 1,
            origin: PromptOrigin::Person,
            text: "first".into(),
        });
        typed(&mut v, "check work");
        assert_eq!(v.on_key(Key::Enter), Action::None);
        v.on_event(AcpEvent::TurnEnded {
            turn: 1,
            stop_reason: None,
            error: Some("failed".into()),
        });
        assert!(v.next_prompt().is_none() && v.queue_paused);
        typed(&mut v, "/clear-queue");
        assert_eq!(v.on_key(Key::Enter), Action::None);
        assert!(v.queue.is_empty() && !v.queue_paused);
        assert!(v.history.iter().any(|s| s == "check work"));
    }

    #[test]
    fn plain_permission_is_bound_when_input_arrives() {
        struct NewPrompt(tokio::sync::watch::Sender<Displayed>);
        impl std::io::Read for NewPrompt {
            fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
                self.0.send_replace(Some((5, 0..2)));
                out[..2].copy_from_slice(b"1\n");
                Ok(2)
            }
        }
        let (tx, displayed) = tokio::sync::watch::channel(Some((4, 0..2)));
        let mut input = std::io::BufReader::new(NewPrompt(tx));
        assert_eq!(
            plain_line(&mut input, &displayed).unwrap(),
            Some(("1\n".into(), Some(5)))
        );
    }

    #[test]
    fn plain_digit_cannot_follow_a_replaced_prompt_mid_line() {
        struct Finish<F>(F);
        impl<F: FnMut()> std::io::Read for Finish<F> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                (self.0)();
                buf[0] = b'\n';
                Ok(1)
            }
        }
        use std::io::Read;
        let mut view = view();
        for id in [4, 5] {
            view.on_event(AcpEvent::PermissionRequested {
                id,
                request: permission(),
            });
        }
        let (display, at_input) = tokio::sync::watch::channel(Some((4, 0..2)));
        let finish = Finish(|| {
            view.on_event(AcpEvent::PermissionResolved {
                id: 4,
                request: permission(),
                outcome: PermissionOutcome::Cancelled,
                resolver: Resolver::Remote { actor: None },
            });
            view.render_plain_permission(Some(4));
            view.take_committed();
            display.send_replace(Some((5, 0..2)));
        });
        let mut input = std::io::BufReader::new(b"1".as_slice().chain(finish));
        let (line, seen) = plain_line(&mut input, &at_input).unwrap().unwrap();
        assert_eq!((line.trim(), seen), ("1", Some(4)));
        assert_eq!(view.plain_answer(seen, 0), Action::None);
        assert_eq!(view.asking.front().unwrap().id, 5);
    }

    #[test]
    fn a_permission_prompt_takes_numbers_and_escape_declines() {
        let mut view = view();
        let request = permission();
        let mut short = View::new(32, false, "ask".into());
        let mut long = request.clone();
        long.tool_call.title = format!("Run {} last-argument", "a".repeat(512));
        short.on_event(AcpEvent::PermissionRequested {
            id: super::super::broker::HOST_APPROVAL_ID_BASE,
            request: long,
        });
        let output = frame(&mut short, &mut Drawn::default(), 6).replace("\r\n", "");
        assert!(output.contains("Run aaa") && output.contains("last-argument"));
        view.on_event(AcpEvent::PermissionRequested {
            id: 4,
            request: request.clone(),
        });
        let (live, _) = view.live(40);
        assert!(
            live.iter()
                .any(|line| line.contains("Permission · rm -rf build")),
            "{live:?}"
        );
        assert!(matches!(view.on_key(Key::Char('1')),
            Action::Send(AcpCommand::ResolvePermission { id: 4, outcome: PermissionOutcome::Selected { option_id }, resolver: Resolver::Local, .. }) if option_id == "y"));
        assert!(matches!(view.on_key(Key::Esc),
            Action::Send(AcpCommand::ResolvePermission { outcome: PermissionOutcome::Selected { option_id }, .. }) if option_id == "n"));
        view.on_event(AcpEvent::PermissionRequested {
            id: 5,
            request: request.clone(),
        });
        // Answered elsewhere: the prompt goes and the scrollback says who.
        view.on_event(AcpEvent::PermissionResolved {
            id: 4,
            request,
            outcome: PermissionOutcome::Selected {
                option_id: "y".into(),
            },
            resolver: Resolver::Remote {
                actor: Some("alice".into()),
            },
        });
        view.render_plain_permission(Some(4));
        assert_eq!(view.plain_answer(Some(4), 0), Action::None);
        assert!(matches!(
            view.plain_answer(Some(5), 0),
            Action::Send(AcpCommand::ResolvePermission { id: 5, .. })
        ));
        let committed = view.take_committed();
        assert!(
            committed
                .iter()
                .any(|line| line.contains("Answer with a number"))
        );
        assert!(
            committed
                .iter()
                .any(|line| line.contains("Allow: rm -rf build (by alice from Senate)")),
            "{committed:?}"
        );
    }

    #[test]
    fn replies_commit_finished_paragraphs_and_thoughts_collapse() {
        let mut view = view();
        view.on_event(AcpEvent::TurnStarted {
            turn: 1,
            origin: PromptOrigin::Host,
            text: "[senate] hi\n│ please review".into(),
        });
        view.on_event(AcpEvent::Thought {
            text: "Let me look.\nMore detail".into(),
        });
        view.on_event(AcpEvent::AgentMessage {
            text: "First **para**.\n\nSecond".into(),
        });
        let committed = view.take_committed().join("\n");
        assert!(committed.contains("⟵ Senate"), "{committed}");
        assert!(
            committed.contains("Thought for 0s · Let me look."),
            "{committed}"
        );
        assert!(!committed.contains("More detail"), "{committed}");
        assert!(committed.contains("First para."), "{committed}");
        assert!(!committed.contains("Second"), "{committed}");
        let (live, _) = view.live(40);
        assert!(live.iter().any(|line| line.contains("Second")), "{live:?}");
        view.on_event(AcpEvent::ToolCall(ToolCall::parse(&serde_json::json!({"toolCallId":"e","title":"Edit a.rs","kind":"edit","status":"in_progress"})).unwrap()));
        let (live, _) = view.live(40);
        assert!(
            live.iter().any(|line| line.contains("Edit a.rs")),
            "{live:?}"
        );
        let mut done = ToolCall::parse(&serde_json::json!({"toolCallId":"e","title":"Edit a.rs","kind":"edit","status":"completed",
            "content":[{"type":"diff","path":"/w/a.rs","oldText":"a\nb\n","newText":"a\nc\n"}]})).unwrap();
        done.status = ToolStatus::Completed;
        view.on_event(AcpEvent::ToolCallUpdate(done));
        view.on_event(AcpEvent::TurnEnded {
            turn: 1,
            stop_reason: Some(StopReason::EndTurn),
            error: None,
        });
        let committed = view.take_committed().join("\n");
        assert!(committed.contains("Second"), "{committed}");
        assert!(
            committed.contains("- b") && committed.contains("+ c"),
            "{committed}"
        );
        assert!(committed.contains("Done in"), "{committed}");
    }

    #[test]
    fn tool_snapshots_replace_partial_results_and_keep_explicit_detail() {
        let mut v = view();
        let mut call =
            ToolCall::parse(&serde_json::json!({"toolCallId":"t","title":"List","kind":"search"}))
                .unwrap();
        v.on_event(AcpEvent::ToolCall(call.clone()));
        call.content = vec![ToolContent::Text("partial".into())];
        v.on_event(AcpEvent::ToolCallUpdate(call.clone()));
        assert!(v.live(24).0.join("").contains("partial"));
        call.content = vec![ToolContent::Text("line\n".repeat(30) + "last result")];
        call.status = ToolStatus::Completed;
        for _ in 0..2 {
            v.on_event(AcpEvent::ToolCallUpdate(call.clone()));
        }
        let short = v.take_committed().join("\n");
        assert_eq!(short.matches("List").count(), 1);
        assert!(short.contains("/tool 1") && !short.contains("last result"));
        typed(&mut v, "/tool 1");
        v.on_key(Key::Enter);
        assert!(v.take_committed().join("").contains("last result"));
        call.status = ToolStatus::InProgress;
        v.on_event(AcpEvent::ToolCall(call));
        v.on_event(AcpEvent::TurnEnded {
            turn: 1,
            stop_reason: Some(StopReason::Cancelled),
            error: None,
        });
        let out = v.take_committed().join("");
        assert!(out.contains("unfinished") && !out.contains('✓'));
    }

    #[test]
    fn a_frame_returns_the_cursor_to_the_composer() {
        let mut view = view();
        typed(&mut view, "abc");
        let mut drawn = Drawn::default();
        let first = frame(&mut view, &mut drawn, 24);
        assert!(first.starts_with("\r\x1b[J"));
        // Rule, composer, status: the cursor is on the composer, one up.
        assert_eq!(drawn.cursor_row, 1);
        let second = frame(&mut view, &mut drawn, 24);
        assert!(second.is_empty(), "{second:?}");
        typed(&mut view, "d");
        let patch = frame(&mut view, &mut drawn, 24);
        assert!(patch.contains("abcd") && !patch.contains("ready"));
        view.resize(32);
        assert!(frame(&mut view, &mut drawn, 10).contains("\x1b[J"));
    }

    #[test]
    fn stable_prefix_waits_out_open_code_fences() {
        let stable_prefix = |s: &str| Reply::default().append(s, 80).map_or(0, |s| s.len());
        let mut stream = Reply::default();
        assert!(stream.append("~~~~rust\n~", 80).is_none());
        assert!(stream.append("~~\n\n~~~", 80).is_none());
        assert_eq!(
            stream.append("~~\nok", 80).as_deref(),
            Some("~~~~rust\n~~~\n\n~~~~~\n")
        );
        assert_eq!(stream.text, "ok");
        assert_eq!(stable_prefix("one\n\ntwo"), 5);
        assert_eq!(stable_prefix("```\na\n\nb"), 0);
        assert_eq!(stable_prefix("```\na\n```\nmore"), 10);
        assert_eq!(visible_width("\x1b[1mab\x1b[0mç"), 3);
        assert_eq!(
            diff_lines("a\nb\nc\n", "a\nx\nc\n"),
            vec!["  a", "- b", "+ x", "  c"]
        );
    }

    #[test]
    fn fallback_never_shows_resumed_banner_and_usage_updates_status_line() {
        let mut fallback_view = View::new(100, false, "ask".into());
        fallback_view.on_event(AcpEvent::Replaying);
        fallback_view.on_event(AcpEvent::Ready(SessionInfo {
            session_id: "fresh-2".into(),
            loaded: false,
            fallback: Some(LoadFailure::Missing),
            agent_name: Some("fake".into()),
            ..Default::default()
        }));
        let lines = fallback_view.take_committed().join("\n");
        assert!(!lines.contains("── resumed ──"), "{lines}");
        assert!(!lines.contains("── earlier in this session ──"), "{lines}");
        assert!(lines.contains("started a new ACP conversation"), "{lines}");

        fallback_view.on_event(AcpEvent::Usage {
            size: 200_000,
            used: 42_500,
        });
        let (live, _) = fallback_view.live(24);
        assert!(
            live.iter().any(|l| l.contains("ctx 42500/200000")),
            "{live:?}"
        );
    }
}

#[cfg(test)]
mod perf;

#[cfg(test)]
mod frames;
