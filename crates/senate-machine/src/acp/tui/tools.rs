//! Agentamer supplies merged snapshots. Only the last one for each running
//! call is live. Keep a small window of finished calls for explicit inspection.
use super::*;

const RECENT: usize = 8;

/// Keep only the identity of oversized results for duplicate suppression.
pub(super) enum Recent {
    Detail(std::sync::Arc<ToolCall>),
    Omitted([u8; 32]),
}

impl Recent {
    pub(super) fn detail(&self) -> Option<&std::sync::Arc<ToolCall>> {
        match self {
            Self::Detail(call) => Some(call),
            Self::Omitted(_) => None,
        }
    }
}

fn fingerprint(call: &ToolCall) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    // ToolCall consists of JSON values and the sink is an in-memory digest.
    let _ = serde_json::to_writer(&mut h, call);
    h.finalize().into()
}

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
            } else {
                let mut digest = None;
                if self
                    .recent
                    .iter()
                    .rev()
                    .take(self.finished_this_turn)
                    .any(|item| match item {
                        Recent::Detail(prev) => **prev == call,
                        Recent::Omitted(hash) => {
                            hash == digest.get_or_insert_with(|| fingerprint(&call))
                        }
                    })
                {
                    return;
                }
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
                    for line in changed_lines(old_text.as_deref().unwrap_or(""), new_text) {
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
        let retain = review::fits(&call);
        if !retain {
            self.commit(
                self.style(
                    DIM,
                    self.locale
                        .pick("  … 详情过大，未缓存", "  … detail too large to cache"),
                ),
            );
        } else if more {
            self.commit(self.style(DIM, &format!("  … /tool {}", self.tool_number)));
        }
        if self.recent.len() == RECENT {
            self.recent.pop_front();
        }
        self.recent.push_back(if retain {
            Recent::Detail(std::sync::Arc::new(call))
        } else {
            Recent::Omitted(fingerprint(&call))
        });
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
            .and_then(Recent::detail)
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

#[test]
fn oversized_retries_are_deduplicated_without_retaining_the_text() {
    let mut v = View::new(80, false, "ask".into());
    let mut call = ToolCall::parse(
        &serde_json::json!({"toolCallId":"x","kind":"read","title":"read","status":"completed"}),
    )
    .expect("fixture");
    call.content
        .push(ToolContent::Text("large\n".repeat(50000)));
    v.tool(call.clone());
    v.tool(call);
    assert_eq!(v.tool_number, 1);
    assert!(matches!(v.recent.front(), Some(Recent::Omitted(_))));
}
