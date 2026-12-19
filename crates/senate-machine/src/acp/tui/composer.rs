//! A prompt is UTF-8. The cursor is a byte offset at a grapheme boundary.
//! Screen columns are measured separately, including for vertical movement.
use std::cell::Cell;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::MAX_INPUT;

#[derive(Default)]
pub(super) struct Composer {
    pub text: String,
    pub cursor: usize,
    pub overflow: bool,
    layout: Cell<Layout>,
}

// One visual-row checkpoint per eight rows. Entries are UTF-8 offsets
// at grapheme boundaries. Even newline-only input uses at most one
// offset per eight bytes and no second copy of the draft.
const STRIDE: usize = 8;

#[derive(Default)]
struct Layout {
    width: usize,
    starts: Vec<usize>,
}

impl Layout {
    fn advance(&mut self, row: usize, offset: usize) {
        if row == (self.starts.len() + 1) * STRIDE {
            self.starts.push(offset);
        }
    }
}

impl Composer {
    pub fn set(&mut self, text: &str) {
        *self = Self::default();
        self.insert(text);
    }

    // An edit can reshape the preceding cluster and move its soft wrap.
    fn invalidate(&mut self, at: usize) {
        let from = self.text[..at]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(i, _)| i);
        let starts = &mut self.layout.get_mut().starts;
        starts.truncate(starts.partition_point(|&start| start < from));
    }

    pub fn insert(&mut self, text: &str) {
        let text = super::sanitize(text);
        if self.text.len() + text.len() > MAX_INPUT {
            self.overflow = true;
            return;
        }
        self.invalidate(self.cursor);
        self.text.insert_str(self.cursor, &text);
        self.cursor += text.len();
        self.snap();
    }

    // Inserting a joiner or deleting a separator can join two clusters.
    fn snap(&mut self) {
        if self.cursor < self.text.len() {
            let start = self.line_start();
            self.cursor = self.text[start..]
                .grapheme_indices(true)
                .map(|(i, _)| i + start)
                .find(|i| *i >= self.cursor)
                .unwrap_or(self.text.len());
        }
    }

    fn previous(&self) -> usize {
        self.text[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(i, _)| i)
    }

    fn next(&self) -> usize {
        self.cursor
            + self.text[self.cursor..]
                .graphemes(true)
                .next()
                .map_or(0, str::len)
    }

    pub fn left(&mut self) {
        self.cursor = self.previous();
    }
    pub fn right(&mut self) {
        self.cursor = self.next();
    }
    pub fn backspace(&mut self) {
        self.erase_to(self.previous());
    }
    pub fn delete(&mut self) {
        self.invalidate(self.cursor);
        self.text.drain(self.cursor..self.next());
        self.snap();
    }

    pub fn erase_to(&mut self, start: usize) {
        self.invalidate(start);
        self.text.drain(start..self.cursor);
        self.cursor = start;
        self.snap();
    }

    pub fn line_start(&self) -> usize {
        self.text[..self.cursor].rfind('\n').map_or(0, |at| at + 1)
    }

    pub fn line_end(&self) -> usize {
        self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |at| self.cursor + at)
    }

    pub fn delete_word(&mut self) {
        let mut it = self.text[..self.cursor]
            .grapheme_indices(true)
            .rev()
            .peekable();
        while it.next_if(|(_, g)| g.trim().is_empty()).is_some() {}
        while it.next_if(|(_, g)| !g.trim().is_empty()).is_some() {}
        self.erase_to(it.next().map_or(0, |(i, g)| i + g.len()));
    }

    pub fn vertical(&mut self, up: bool) -> bool {
        let start = self.line_start();
        let target = if up {
            if start == 0 {
                return false;
            }
            self.text[..start - 1].rfind('\n').map_or(0, |at| at + 1)
        } else {
            let end = self.line_end();
            if end == self.text.len() {
                return false;
            }
            end + 1
        };
        let mut left = self.text[start..self.cursor]
            .graphemes(true)
            .map(cells)
            .sum::<usize>();
        self.cursor = target;
        for g in self.text[target..].graphemes(true) {
            let width = cells(g);
            if g == "\n" || width > left {
                break;
            }
            self.cursor += g.len();
            left -= width;
        }
        true
    }

    /// Retain only the lines around the cursor, even after a large paste.
    pub fn lines(&self, width: usize, rows: usize) -> (Vec<String>, (usize, usize)) {
        let mut layout = self.layout.take();
        if width != layout.width {
            layout.width = width;
            layout.starts.clear();
        }
        // Back up enough rows to fill the viewport even at EOF.
        let blocks = layout
            .starts
            .partition_point(|&start| start <= self.cursor)
            .saturating_sub(rows.div_ceil(STRIDE));
        let first = if blocks == 0 {
            0
        } else {
            layout.starts[blocks - 1]
        };
        let mut visual_row = blocks * STRIDE;
        let mut lines = std::collections::VecDeque::new();
        let mut line = String::new();
        let mut col = 0;
        let mut cursor = None;
        for (i, g) in self.text[first..]
            .grapheme_indices(true)
            .map(|(i, g)| (first + i, g))
            .chain(std::iter::once((self.text.len(), "")))
        {
            let w = cells(g);
            if g != "\n" && (col + w > width || (col == width && g.is_empty())) {
                lines.push_back(std::mem::take(&mut line));
                visual_row += 1;
                if !g.is_empty() {
                    layout.advance(visual_row, i);
                }
                col = 0;
            }
            if i == self.cursor {
                // A full line followed by a newline advances exactly once.
                cursor = Some(if col == width {
                    (lines.len() + 1, 0)
                } else {
                    (lines.len(), col)
                });
            }
            if g == "\n" {
                lines.push_back(std::mem::take(&mut line));
                visual_row += 1;
                layout.advance(visual_row, i + 1);
                col = 0;
            } else if g == "\t" {
                line.push_str("  ");
                col += w;
            } else {
                line.push_str(g);
                col += w;
            }
            if lines.len() >= rows {
                if let Some((row, _)) = cursor {
                    if row < rows / 2 || lines.len() > row + rows / 2 {
                        break;
                    }
                } else {
                    lines.pop_front();
                }
            }
        }
        self.layout.set(layout);
        lines.push_back(line);
        let (row, col) = cursor.unwrap_or_default();
        let offset = row
            .saturating_sub(rows / 2)
            .min(lines.len().saturating_sub(rows));
        (
            lines.into_iter().skip(offset).take(rows).collect(),
            (row - offset, col),
        )
    }
}

fn cells(g: &str) -> usize {
    if g == "\t" { 2 } else { g.width() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_row_and_newline_advance_once() {
        let mut draft = Composer::default();
        for first in ["12345678", "中文🙂ab"] {
            draft.set(&format!("{first}\nx"));
            draft.cursor = first.len();
            let (lines, cursor) = draft.lines(8, 3);
            assert_eq!(lines, [first, "x"]);
            assert_eq!(cursor, (1, 0));
            draft.right();
            draft.right();
            assert_eq!(draft.lines(8, 3).1, (1, 1));
        }
    }

    #[test]
    fn warm_layout_matches_cold_after_edits_and_resize() {
        let mut draft = Composer::default();
        draft.set(&"测试👩‍💻e\u{301}\tA\n12345678\n".repeat(50));
        let check = |d: &Composer, width| {
            let cold = Composer {
                text: d.text.clone(),
                cursor: d.cursor,
                ..Default::default()
            };
            assert_eq!(d.lines(width, 8), cold.lines(width, 8));
        };
        for width in [8, 15, 5, 80] {
            check(&draft, width);
            for s in ["👩", "\u{200d}", "💻", "\n", "e", "\u{301}", "中"] {
                draft.insert(s);
                check(&draft, width);
            }
            for _ in 0..10 {
                draft.backspace();
                check(&draft, width);
            }
            for _ in 0..15 {
                draft.vertical(true);
                check(&draft, width);
            }
            draft.delete();
            check(&draft, width);
            draft.cursor = draft.text.len();
            check(&draft, width);
        }
    }
}
