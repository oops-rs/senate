//! A prompt is UTF-8. The cursor is a byte offset at a grapheme boundary.
//! Screen columns are measured separately, including for vertical movement.
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::MAX_INPUT;

#[derive(Default)]
pub(super) struct Composer {
    pub text: String,
    pub cursor: usize,
    pub overflow: bool,
}

impl Composer {
    pub fn set(&mut self, text: &str) {
        *self = Self::default();
        self.insert(text);
    }

    pub fn insert(&mut self, text: &str) {
        let text = super::sanitize(text);
        if self.text.len() + text.len() > MAX_INPUT {
            self.overflow = true;
            return;
        }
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
        self.text.drain(self.cursor..self.next());
        self.snap();
    }

    pub fn erase_to(&mut self, start: usize) {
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
        let mut lines = std::collections::VecDeque::new();
        let mut line = String::new();
        let mut col = 0;
        let mut cursor = None;
        for (i, g) in self
            .text
            .grapheme_indices(true)
            .chain(std::iter::once((self.text.len(), "")))
        {
            let w = cells(g);
            if col + w > width || (col == width && i == self.cursor) {
                lines.push_back(std::mem::take(&mut line));
                col = 0;
            }
            if i == self.cursor {
                cursor = Some((lines.len(), col));
            }
            if g == "\n" {
                lines.push_back(std::mem::take(&mut line));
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
