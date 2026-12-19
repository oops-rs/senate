//! Reuse the provisional rows while editing. The full source stays intact
//! until a block is committed by the Markdown renderer.
use super::{clip, sanitize, tail, wrap_plain};
use std::{collections::VecDeque, sync::OnceLock};

const ROWS: usize = 8;

/// Only inspect a line when its newline arrives. An unterminated code
/// fence or a long paragraph must not be rescanned on every token.
#[derive(Default)]
pub(super) struct Reply {
    pub(super) text: String,
    plain: VecDeque<String>,
    formatted: OnceLock<Vec<String>>,
    line: usize,
    fence: Option<(u8, usize)>,
}

impl Reply {
    pub(super) fn append(&mut self, chunk: &str, width: usize) -> Option<String> {
        let base = self.text.len();
        self.text.push_str(chunk);
        let mut cut = 0;
        for (i, _) in chunk.match_indices('\n') {
            let end = base + i + 1;
            let line = self.text[self.line..end].trim();
            self.line = end;
            if let Some((marker, len)) = self.fence {
                if line.len() >= len && line.bytes().all(|b| b == marker) {
                    self.fence = None;
                    cut = end;
                }
            } else if line.is_empty() {
                cut = end;
            } else if let Some(&marker @ (b'~' | b'\x60')) = line.as_bytes().first() {
                let len = line.bytes().take_while(|&b| b == marker).count();
                if len >= 3 {
                    self.fence = Some((marker, len));
                }
            }
        }
        if cut == 0 {
            self.formatted.take();
            self.extend(chunk, width);
            return None;
        }
        self.line -= cut;
        let tail = self.text.split_off(cut);
        let done = std::mem::replace(&mut self.text, tail);
        self.resize(width);
        Some(done)
    }

    fn extend(&mut self, chunk: &str, width: usize) {
        // Rewrap only the last incomplete row and incoming bytes. The
        // length cap also bounds work for pathological zero-width runs.
        let mut row = self.plain.pop_back().unwrap_or_default();
        if chunk.len() > width * 32 {
            self.resize(width);
            return;
        }
        row.push_str(chunk);
        Self::append_rows(&mut self.plain, &row, width);
    }

    fn append_rows(rows: &mut VecDeque<String>, text: &str, width: usize) {
        // Keep the wrap phase when slicing an unusually long ASCII line.
        // An arbitrary byte suffix can put its last cell in the wrong row.
        let width = width.max(1);
        let text = tail(text, ROWS + 1, text.len());
        let slice = if text.len() > width * 32 && text.is_ascii() && !text.contains(['\n', '\r']) {
            &text[(text.len() / width - ROWS - 1) * width..]
        } else {
            tail(text, ROWS + 1, width * 32)
        };
        let wrapped = wrap_plain(&sanitize(slice), width);
        // A trailing newline opens an empty row for the next chunk.
        let skip = wrapped.len().saturating_sub(ROWS + 1);
        rows.extend(wrapped.into_iter().skip(skip));
        rows.drain(..rows.len().saturating_sub(ROWS + 1));
    }

    pub(super) fn resize(&mut self, width: usize) {
        self.formatted.take();
        self.plain.clear();
        if !self.text.is_empty() {
            Self::append_rows(&mut self.plain, &self.text, width);
        }
    }

    pub(super) fn preview(
        &self,
        terminal: senate_markdown::Terminal,
        width: usize,
        lines: &mut Vec<String>,
    ) {
        if self.fence.is_none()
            && self.text.len() <= 2048
            && self.text.contains(['#', '*', '[', '|', '`', '_', '-'])
        {
            let rows = self.formatted.get_or_init(|| {
                let rendered = crate::format::markdown_for(terminal, &sanitize(&self.text));
                tail(&rendered, ROWS, rendered.len())
                    .lines()
                    .map(|line| clip(&format!("  {line}"), width + 2))
                    .collect()
            });
            lines.extend(rows.iter().cloned());
        } else {
            let end = self.plain.len() - usize::from(self.text.ends_with('\n'));
            lines.extend(
                self.plain
                    .range(end.saturating_sub(ROWS)..end)
                    .map(|line| format!("  {line}")),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use senate_markdown::{Color, Terminal};

    fn preview(reply: &Reply, width: usize) -> Vec<String> {
        let mut lines = Vec::new();
        reply.preview(Terminal::new(width, Color::None), width, &mut lines);
        lines
    }

    #[test]
    fn incremental_preview_matches_reflow_and_keeps_final_source() {
        let mut stream = Reply::default();
        let source = format!("```rust\n{}end", "x中👩‍💻e\u{301}\n".repeat(12));
        for ch in source.chars() {
            assert!(stream.append(&ch.to_string(), 12).is_none());
            let mut control = Reply::default();
            assert!(control.append(&stream.text, 12).is_none());
            control.resize(12);
            assert_eq!(preview(&stream, 12), preview(&control, 12));
        }
        let long = "a".repeat(65536);
        assert!(stream.append(&long, 12).is_none());
        stream.resize(4);
        assert_eq!(preview(&stream, 4), vec!["  aaaa"; ROWS]);
        let suffix = "\n```\n";
        assert_eq!(stream.append(suffix, 4), Some(source + &long + suffix));
        assert!(stream.plain.is_empty());
    }

    #[test]
    fn long_ascii_line_keeps_its_wrap_phase_after_resize() {
        let mut stream = Reply::default();
        stream.append(&"a".repeat(129), 4);
        assert_eq!(preview(&stream, 4).last().unwrap(), "  a");
        stream.resize(4);
        assert_eq!(preview(&stream, 4).last().unwrap(), "  a");
    }

    #[test]
    fn markdown_preview_invalidates_only_for_new_text_or_width() {
        let mut stream = Reply::default();
        assert!(stream.append("**short**", 20).is_none());
        assert!(preview(&stream, 20).join("").contains("short"));
        assert!(stream.formatted.get().is_some());
        assert!(stream.append(" then longer", 20).is_none());
        assert!(stream.formatted.get().is_none());
        assert!(preview(&stream, 20).join("").contains("longer"));
        stream.resize(8);
        assert!(stream.formatted.get().is_none());
        assert!(preview(&stream, 8).len() > 1);
    }
}
