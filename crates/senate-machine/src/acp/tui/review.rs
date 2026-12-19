//! Frozen pages in the live region. New output still reaches scrollback.
use super::*;
use std::sync::Arc;

const MAX_ROWS: usize = 2048;
const HISTORY_BYTES: usize = 1024 * 1024;
const TOOL_BYTES: usize = 256 * 1024;

/// Budget payloads, including strings and container overhead in raw JSON.
/// Oversized results retain their number but not their in-memory detail.
pub(super) fn fits(call: &ToolCall) -> bool {
    use serde_json::Value;
    fn size(v: &Value) -> usize {
        std::mem::size_of::<Value>()
            + match v {
                Value::String(s) => s.capacity(),
                Value::Object(m) => m.iter().map(|(k, v)| k.capacity() + size(v) + 32).sum(),
                Value::Array(a) => a.iter().map(size).sum(),
                _ => 0,
            }
    }
    let content = call
        .content
        .iter()
        .map(|p| match p {
            ToolContent::Text(s) | ToolContent::Terminal(s) => s.capacity(),
            ToolContent::Diff {
                path,
                old_text,
                new_text,
            } => {
                path.capacity()
                    + old_text.as_ref().map_or(0, String::capacity)
                    + new_text.capacity()
            }
        })
        .sum::<usize>();
    content
        + call.content.capacity() * std::mem::size_of::<ToolContent>()
        + call.title.capacity()
        + call.id.capacity()
        + call
            .locations
            .iter()
            .map(|(s, _)| s.capacity() + 40)
            .sum::<usize>()
        + call.raw_input.as_ref().map_or(0, size)
        + call.raw_output.as_ref().map_or(0, size)
        <= TOOL_BYTES
}

#[derive(Default)]
pub(super) struct Review {
    history: VecDeque<String>,
    bytes: usize,
    page: Option<Page>,
    pub(super) rows: usize,
}

struct Page {
    lines: Vec<String>,
    top: usize,
    tools: Vec<Arc<ToolCall>>,
    index: usize,
}

impl Page {
    fn select(&mut self, index: usize, width: usize) {
        let Some(call) = self.tools.get(index) else {
            return;
        };
        self.index = index;
        self.top = 0;
        let lines = &mut self.lines;
        lines.clear();
        let mut add = |s: &str| {
            if lines.len() < MAX_ROWS {
                lines.extend(
                    wrap_plain(s, width)
                        .into_iter()
                        .take(MAX_ROWS - lines.len()),
                );
            }
            lines.len() < MAX_ROWS
        };
        add(&call.label());
        for (path, line) in &call.locations {
            if !add(&line.map_or_else(|| path.clone(), |n| format!("{path}:{n}"))) {
                break;
            }
        }
        for block in &call.content {
            match block {
                ToolContent::Text(s) | ToolContent::Terminal(s) => {
                    if !add(s) {
                        break;
                    }
                }
                ToolContent::Diff {
                    path,
                    old_text,
                    new_text,
                } => {
                    if !add(path) {
                        break;
                    }
                    for row in changed_lines(old_text.as_deref().unwrap_or(""), new_text) {
                        if !add(&row) {
                            break;
                        }
                    }
                }
            }
        }
        if call.content.is_empty()
            && let Some(output) = &call.raw_output
        {
            add(&output.to_string());
        }
        if lines.len() == MAX_ROWS {
            lines.push("… /tool".to_owned());
        }
    }
}

impl Review {
    pub(super) fn remember(&mut self, line: &str) {
        if line.len() > HISTORY_BYTES {
            return;
        }
        self.bytes += line.len();
        self.history.push_back(line.to_owned());
        while self.history.len() > MAX_ROWS || self.bytes > HISTORY_BYTES {
            if let Some(line) = self.history.pop_front() {
                self.bytes -= line.len();
            }
        }
    }
    pub(super) fn close(&mut self) {
        self.page = None;
    }
    pub(super) fn key(
        &mut self,
        key: &Key,
        recent: &VecDeque<tools::Recent>,
        running: &[ToolCall],
        width: usize,
    ) -> bool {
        let rows = self.rows.max(1);
        let Some(page) = &mut self.page else {
            let mut page = Page {
                lines: vec![],
                top: 0,
                tools: vec![],
                index: 0,
            };
            match key {
                Key::PageUp => {
                    page.lines = self.history.iter().cloned().collect();
                    page.top = page.lines.len().saturating_sub(rows);
                }
                Key::CtrlO => {
                    // Freeze order and content across completion, ID reuse, and eviction.
                    page.tools = running
                        .iter()
                        .rev()
                        .filter(|c| fits(c))
                        .map(|c| Arc::new(c.clone()))
                        .chain(
                            recent
                                .iter()
                                .rev()
                                .filter_map(tools::Recent::detail)
                                .cloned(),
                        )
                        .take(8)
                        .collect();
                    if page.tools.is_empty() {
                        return true;
                    }
                    page.tools.reverse();
                    page.select(page.tools.len() - 1, width);
                }
                _ => return false,
            }
            self.page = Some(page);
            return true;
        };
        let step = rows.saturating_sub(1).max(1);
        let last = page.lines.len().saturating_sub(rows);
        match key {
            Key::PageUp => page.top = page.top.saturating_sub(step),
            Key::PageDown => page.top = (page.top + step).min(last),
            Key::Home => page.top = 0,
            Key::End => page.top = last,
            Key::Up => page.top = page.top.saturating_sub(1),
            Key::Down => page.top = (page.top + 1).min(last),
            Key::Left => page.select(page.index.saturating_sub(1), width),
            Key::Right => page.select(page.index + 1, width),
            Key::Esc | Key::CtrlO | Key::Enter | Key::Char('q') => self.close(),
            Key::CtrlC => {
                self.close();
                return false;
            }
            _ => {}
        }
        true
    }
    pub(super) fn lines(
        &self,
        rows: usize,
        width: usize,
        locale: senate_core::Locale,
    ) -> Option<Vec<String>> {
        let p = self.page.as_ref()?;
        let mut lines: Vec<_> = p
            .lines
            .iter()
            .skip(p.top)
            .take(rows.saturating_sub(1))
            .map(|s| clip(s, width))
            .collect();
        let name = if p.tools.is_empty() {
            locale.pick("历史", "History")
        } else {
            locale.pick("工具 ←→", "Tool ←→")
        };
        lines.push(clip(
            &format!(
                "{name} · {}/{} · PgUp PgDn · Esc",
                p.top + lines.len(),
                p.lines.len()
            ),
            width,
        ));
        Some(lines)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    fn tool(id: &str) -> ToolCall {
        ToolCall::parse(
            &serde_json::json!({"toolCallId":id,"title":id,"kind":"read","status":"in_progress"}),
        )
        .unwrap()
    }

    #[test]
    fn snapshots_keep_tool_order_during_completion_and_eviction() {
        let mut v = View::new(72, false, "ask".into());
        let mut first = tool("alpha");
        v.tool(first.clone());
        v.tool(tool("beta"));
        v.on_key(Key::CtrlO);
        first.status = ToolStatus::Completed;
        v.tool(first);
        for i in 0..10 {
            let mut c = tool(&format!("other{i}"));
            c.status = ToolStatus::Completed;
            v.tool(c);
        }
        assert_eq!(v.live(8).0[0], "beta");
        v.on_key(Key::Left);
        assert_eq!(v.live(8).0[0], "alpha");
        v.on_key(Key::Right);
        assert_eq!(v.live(8).0[0], "beta");
        v.on_key(Key::Esc);
        assert!(v.review.page.is_none());
    }
    #[test]
    fn bounded_history_and_permission_takeover() {
        let mut v = View::new(72, false, "ask".into());
        for i in 0..MAX_ROWS + 4 {
            v.commit(format!("line {i}"))
        }
        v.on_key(Key::PageUp);
        v.on_key(Key::Home);
        assert_eq!(v.live(6).0[0], "line 4");
        v.commit("later".into());
        assert_eq!(v.live(6).0[0], "line 4");
        v.on_event(AcpEvent::PermissionRequested {
            id: 7,
            request: PermissionRequest {
                tool_call: tool("confirm"),
                options: vec![agentamer::acp::PermissionOption {
                    option_id: "n".into(),
                    name: "Reject".into(),
                    kind: PermissionOptionKind::RejectOnce,
                }],
            },
        });
        assert!(v.review.page.is_none());
        assert!(v.live(8).0.join(" ").contains("confirm"));
        let mut c = tool("large");
        c.content = vec![ToolContent::Text("x".repeat(TOOL_BYTES + 1))];
        assert!(!fits(&c));
    }
}
