//! Copy metadata lives with its rendered block. A frozen page keeps only
//! painted lines and eligible message bodies, never the backing tool items.
use super::{Arc, Rect, Terminal, Widths, clip_ansi};
use senate_markdown::{Document, RenderCache};
use std::ops::Range;

#[derive(Clone)]
pub(in super::super) struct CopyPage {
    pub epoch: u64,
    pub area: Rect,
    pub start: usize,
    pub lines: Arc<Vec<String>>,
    pub(super) bodies: Arc<Vec<(usize, Arc<Body>)>>,
    pub(super) working: bool,
}

impl CopyPage {
    fn locate(&self, index: usize) -> Option<(&Body, usize)> {
        let at = self.bodies.partition_point(|(start, _)| *start <= index);
        let (start, body) = self.bodies.get(at.checked_sub(1)?)?;
        let row = index - start;
        (row < body.rows.len()).then_some((body, row))
    }

    fn complete(&self, index: usize) -> Option<(&Body, usize)> {
        let (body, row) = self.locate(index)?;
        if body.source.is_none()
            || (self.working && body.assistant && index - row + body.rows.len() == self.lines.len())
        {
            return None;
        }
        Some((body, row))
    }

    pub(in super::super) fn prefix(&self, index: usize) -> u16 {
        self.locate(index)
            .map_or(0, |(body, row)| body.rows[row].prefix)
    }

    pub(in super::super) fn soft_wrap(&self, index: usize) -> bool {
        self.locate(index)
            .is_some_and(|(body, row)| body.rows[row].spaces.is_some())
    }

    pub(in super::super) fn joiner(&self, index: usize) -> &str {
        if !self.soft_wrap(index) {
            return "\n";
        }
        self.locate(index)
            .and_then(|(body, row)| body.padding.get(..body.rows[row].spaces?))
            .unwrap_or("")
    }

    pub(in super::super) fn message(&self, index: usize) -> Option<String> {
        let body = self.complete(index)?.0;
        body.plain.as_ref().or(body.source.as_ref()).cloned()
    }

    pub(in super::super) fn markdown(&self, index: usize) -> Option<String> {
        self.complete(index)?.0.source.clone()
    }

    pub(in super::super) fn code(&self, index: usize) -> Option<String> {
        let (body, row) = self.complete(index)?;
        body.code
            .iter()
            .find(|(range, _)| range.contains(&row))
            .map(|(_, text)| text.clone())
    }
}

#[derive(Default)]
pub(super) struct Body {
    pub(super) rows: Vec<Row>,
    padding: String,
    assistant: bool,
    source: Option<String>,
    plain: Option<String>,
    code: Vec<(Range<usize>, String)>,
}

pub(super) struct Row {
    prefix: u16,
    spaces: Option<usize>,
}

impl Body {
    fn push(&mut self, prefix: usize, spaces: Option<usize>) {
        if let Some(n) = spaces
            && n > self.padding.len()
        {
            self.padding = " ".repeat(n);
        }
        self.rows.push(Row {
            prefix: prefix as u16,
            spaces,
        });
    }

    pub(super) fn user(
        text: &str,
        bar: &str,
        wrap: usize,
        width: usize,
        widths: Widths,
        truncated: bool,
        out: &mut Vec<String>,
    ) -> Self {
        let mut body = Self::default();
        let prefix = widths.of("  ▎ ");
        let mut complete = !truncated && safe(text);
        let mut starts = Vec::new();
        for raw in text.lines() {
            starts.push(body.rows.len());
            if raw.trim().is_empty() {
                out.push(clip_ansi(bar, width, widths));
                body.push(prefix, None);
                continue;
            }
            let rows = textwrap::wrap(raw, wrap);
            let mut remaining = raw;
            for (i, wrapped) in rows.iter().enumerate() {
                let styled = format!("{bar}{wrapped}\x1b[0m");
                let clipped = clip_ansi(&styled, width, widths);
                complete &= clipped == styled;
                out.push(clipped);
                body.push(
                    prefix,
                    (i + 1 < rows.len()).then(|| advance(&mut remaining, wrapped)),
                );
            }
        }
        starts.push(body.rows.len());
        if complete {
            let doc = Document::parse(text);
            if !doc.has_open_fence() {
                body.source = Some(text.to_owned());
                // User text is displayed literally. Only top-level fences
                // have a direct source-line to screen-row mapping here.
                for entry in doc.blocks() {
                    if let senate_markdown::Block::Code(code) = &*entry.block
                        && code.fenced
                        && let Some(&start) = starts.get(entry.id.line)
                        && let Some(&end) = starts.get(entry.id.line + code.line_count())
                    {
                        body.code.push((start..end, code.text.clone()));
                    }
                }
            }
        }
        body
    }

    pub(super) fn assistant(
        text: &str,
        terminal: Terminal,
        dim_prefix: &str,
        width: usize,
        widths: Widths,
        truncated: bool,
        out: &mut Vec<String>,
    ) -> Self {
        let doc = Document::parse(text);
        let mut cache = RenderCache::new(terminal);
        let mut rows = cache.terminal_rows(&doc);
        // Match format::markdown_for's final trim_end before clipping.
        while rows
            .last()
            .is_some_and(|row| row.text.trim_end().is_empty())
        {
            rows.pop();
        }
        if let Some(last) = rows.last_mut() {
            last.text = last.text.trim_end();
        }
        let mut body = Self {
            assistant: true,
            ..Self::default()
        };
        let mut complete = !truncated && !doc.has_open_fence() && safe(text);
        let mut plain = String::new();
        let mut remaining = "";
        let mut previous_code: Option<&str> = None;
        for (i, row) in rows.iter().enumerate() {
            let styled = format!("{dim_prefix}  {}\x1b[0m", row.text);
            let clipped = clip_ansi(&styled, width, widths);
            complete &= clipped == styled;
            out.push(clipped);
            if let Some(line) = row.logical {
                if i != 0 {
                    plain.push('\n');
                }
                remaining = line;
                if row.code.is_some() {
                    plain.push_str(line);
                } else {
                    append_plain(&mut plain, line);
                }
            }
            if let Some(code) = row.code
                && complete
            {
                if previous_code.is_some_and(|last| std::ptr::eq(last, code)) {
                    if let Some((range, _)) = body.code.last_mut() {
                        range.end = i + 1;
                    }
                } else {
                    body.code.push((i..i + 1, code.to_owned()));
                }
            }
            previous_code = row.code;
            let split = row.prefix.min(row.text.len());
            let spaces = rows
                .get(i + 1)
                .filter(|next| next.logical.is_none())
                .map(|_| {
                    if row.code.is_some() {
                        0
                    } else {
                        advance(&mut remaining, &row.text[split..])
                    }
                });
            body.push(2 + widths.of(&row.text[..split]), spaces);
        }
        if complete {
            body.source = Some(text.to_owned());
            body.plain = Some(plain);
        } else {
            body.code.clear();
        }
        body
    }
}

// textwrap drops spaces at a line break. Consume the exact painted
// substring before measuring them, so repeated words are unambiguous.
fn advance(remaining: &mut &str, painted: &str) -> usize {
    let Some(tail) = remaining.strip_prefix(painted) else {
        return 0;
    };
    *remaining = tail.trim_start_matches(' ');
    tail.len() - remaining.len()
}

fn safe(text: &str) -> bool {
    !text
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\t' | '\r'))
}

// Terminal::new disables hyperlinks. Only renderer-generated SGR remains.
fn append_plain(out: &mut String, mut text: &str) {
    while let Some((before, rest)) = text.split_once("\x1b[") {
        out.push_str(before);
        let Some((_, tail)) = rest.split_once('m') else {
            return;
        };
        text = tail;
    }
    out.push_str(text);
}
