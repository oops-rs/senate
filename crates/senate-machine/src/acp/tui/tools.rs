//! Agentamer supplies merged snapshots. Only the last one for each running
//! call is live. Keep a small window of finished calls for explicit inspection.
use super::*;

const RECENT: usize = 8;

pub(super) fn kind(kind: ToolKind) -> &'static str {
    match kind {
        ToolKind::Read => "read",
        ToolKind::Edit => "edit",
        ToolKind::Delete => "delete",
        ToolKind::Move => "move",
        ToolKind::Search => "search",
        ToolKind::Execute => "run",
        ToolKind::Think => "think",
        ToolKind::Fetch => "fetch",
        ToolKind::SwitchMode => "mode",
        ToolKind::Other => "tool",
    }
}

impl View {
    pub(super) fn tool(&mut self, call: ToolCall) {
        self.ensure_replay_banner();
        let at = self.running.iter().position(|r| r.id == call.id);
        if matches!(call.status, ToolStatus::Completed | ToolStatus::Failed) {
            if let Some(i) = at {
                self.running.remove(i);
            } else if self
                .recent
                .iter()
                .rev()
                .take(self.finished_this_turn)
                .any(|c| c == &call)
            {
                return;
            }
            self.flush_streams();
            self.finish_tool(call);
        } else if let Some(i) = at {
            self.running[i] = call;
        } else {
            self.flush_streams();
            self.running.push(call);
        }
    }

    pub(super) fn finish_tool(&mut self, call: ToolCall) {
        let exit = call
            .raw_output
            .as_ref()
            .and_then(|o| o["exitCode"].as_i64().or_else(|| o["exit_code"].as_i64()));
        let (mark, style) = match call.status {
            ToolStatus::Completed if exit.is_none_or(|code| code == 0) => ("✓", GREEN),
            ToolStatus::Completed | ToolStatus::Failed => ("✗", RED),
            _ => (self.locale.pick("未完成", "unfinished"), YELLOW),
        };
        self.tool_number += 1;
        self.finished_this_turn += 1;
        let title = label(&call.label());
        let head = format!(
            "{} {} · {} {}",
            self.style(style, mark),
            self.tool_number,
            kind(call.kind),
            self.style(BOLD, &title)
        );
        self.commit(clip(&head, self.width));
        let mut left = 6;
        let mut more = visible_width(&head) > self.width;
        let mut row = |v: &mut View, s: &str, color| {
            if left == 0 {
                more = true;
                return false;
            }
            let text = format!("  {}", label(s));
            more |= visible_width(&text) > v.width;
            v.commit(clip(&v.style(color, &text), v.width));
            left -= 1;
            true
        };
        'content: for content in &call.content {
            match content {
                ToolContent::Text(text) => {
                    for line in text.trim_end().lines() {
                        if !row(self, line, DIM) {
                            break 'content;
                        }
                    }
                }
                ToolContent::Terminal(id) => {
                    if !row(self, &format!("terminal {id}"), DIM) {
                        break;
                    }
                }
                ToolContent::Diff {
                    path,
                    old_text,
                    new_text,
                } => {
                    if !row(self, path, DIM) {
                        break;
                    }
                    for line in diff_lines(old_text.as_deref().unwrap_or(""), new_text) {
                        let color = match line.as_bytes().first() {
                            Some(b'+') => GREEN,
                            Some(b'-') => RED,
                            _ => DIM,
                        };
                        if !row(self, &line, color) {
                            break 'content;
                        }
                    }
                }
            }
        }
        if call.content.is_empty() {
            for (path, line) in &call.locations {
                let s = line.map_or_else(|| path.clone(), |n| format!("{path}:{n}"));
                if !row(self, &s, DIM) {
                    break;
                }
            }
            more |= call.raw_output.is_some();
        }
        if more {
            self.commit(self.style(DIM, &format!("  … /tool {}", self.tool_number)));
        }
        if self.recent.len() == RECENT {
            self.recent.pop_front();
        }
        self.recent.push_back(call);
    }

    pub(super) fn inspect_tool(&mut self, args: &str) {
        let offset = if args.is_empty() {
            Some(0)
        } else {
            args.parse::<usize>()
                .ok()
                .and_then(|n| self.tool_number.checked_sub(n))
        };
        let Some(call) = offset
            .and_then(|i| self.recent.iter().rev().nth(i))
            .cloned()
        else {
            self.commit(
                self.locale
                    .pick("找不到近期工具记录。", "No matching recent tool.")
                    .into(),
            );
            return;
        };
        self.commit_wrapped("", BOLD, &call.label());
        for (path, line) in &call.locations {
            let at = line.map_or_else(|| path.clone(), |n| format!("{path}:{n}"));
            self.commit_wrapped("  ", DIM, &at);
        }
        for block in &call.content {
            match block {
                ToolContent::Text(text) => self.commit_wrapped("  ", DIM, text),
                ToolContent::Terminal(id) => {
                    self.commit_wrapped("  ", DIM, &format!("terminal {id}"))
                }
                ToolContent::Diff {
                    path,
                    old_text,
                    new_text,
                } => {
                    self.commit_wrapped("  ", BOLD, path);
                    if let Some(old) = old_text {
                        self.commit_wrapped("- ", RED, old);
                    }
                    self.commit_wrapped("+ ", GREEN, new_text);
                }
            }
        }
        if call.content.is_empty()
            && let Some(value) = &call.raw_output
        {
            self.commit_wrapped("  ", DIM, &value.to_string());
        }
    }
}
