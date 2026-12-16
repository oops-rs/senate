//! Keep the exact page the user saw at mouse-down. Live tiles continue to
//! update underneath, including permission cards outside the selected body.
use super::*;
use timeline::CopyPage;
use unicode_segmentation::UnicodeSegmentation;

type Position = (usize, u16);

pub(super) struct Body {
    pub area: Rect,
    page: Option<CopyPage>,
    terminal: Vec<String>,
    widths: Widths,
    top: usize,
    cursor: Position,
    anchor: Option<Position>,
    pub keyboard: bool,
    instance: std::sync::Weak<Notify>,
    approval: Option<Approval>,
}

// Consume only printable text. In particular the URL of an OSC 8 link
// and control strings are never included in visible selections.
#[derive(Default)]
struct Visible(String);

impl vte::Perform for Visible {
    fn print(&mut self, c: char) {
        if !c.is_control() {
            self.0.push(c);
        }
    }
}

fn visible(line: &str) -> String {
    let mut out = Visible::default();
    vte::Parser::new().advance(&mut out, line.as_bytes());
    out.0
}

impl Body {
    pub fn new(
        frame: &Frame,
        tile: &Tile,
        area: Rect,
        point: Point,
        widths: Widths,
        chat: bool,
    ) -> Option<Self> {
        let page = if chat {
            Some(
                frame
                    .copy_pages
                    .iter()
                    .find(|p| (p.area.row, p.area.col) == (area.row, area.col))?
                    .clone(),
            )
        } else {
            None
        };
        let mut terminal = Vec::new();
        let top = page.as_ref().map_or(0, |p| p.start);
        let area = page.as_ref().map_or(area, |p| p.area);
        if !area.contains(point) {
            return None;
        }
        if page.is_none() {
            terminal.resize(usize::from(area.rows), String::new());
            for &((row, col), ref bytes) in &frame.regions {
                if col == area.col && area.contains((row, col)) {
                    terminal[usize::from(row - area.row)].clone_from(bytes);
                }
            }
        }
        let cursor = (top + usize::from(point.0 - area.row), point.1 - area.col);
        Some(Self {
            area,
            page,
            terminal,
            widths,
            top,
            cursor,
            anchor: Some(cursor),
            keyboard: false,
            instance: Arc::downgrade(&tile.viewed),
            approval: tile.session.approval.clone(),
        })
    }

    pub fn valid(&self, tile: &Tile) -> bool {
        self.instance.ptr_eq(&Arc::downgrade(&tile.viewed))
            && self.approval == tile.session.approval
            && self
                .page
                .as_ref()
                .is_none_or(|page| timeline_state(&tile.timeline).epoch == page.epoch)
    }

    fn lines(&self) -> &[String] {
        self.page
            .as_ref()
            .map_or(&self.terminal, |p| p.lines.as_slice())
    }

    fn height(&self) -> usize {
        usize::from(self.area.rows)
    }

    pub fn has_range(&self) -> bool {
        self.anchor.is_some_and(|p| p != self.cursor)
    }

    fn line(&self, row: usize) -> String {
        self.lines()
            .get(row)
            .map_or_else(String::new, |s| visible(s))
    }

    fn prefix(&self, row: usize) -> u16 {
        self.page.as_ref().map_or(0, |p| p.prefix(row))
    }

    fn cells<'a>(&self, text: &'a str) -> impl Iterator<Item = (u16, u16, &'a str)> + 'a {
        let widths = self.widths;
        let cols = self.area.cols;
        text.graphemes(true).scan(0u16, move |col, g| {
            let left = *col;
            *col = left.saturating_add(u16::try_from(widths.of(g)).ok()?);
            (*col <= cols).then_some((left, *col, g))
        })
    }

    pub fn begin_keyboard(&mut self) {
        self.keyboard = true;
        self.anchor = None;
        let last = (self.top + self.height()).min(self.lines().len());
        let row = (self.top..last)
            .rev()
            .find(|&r| !self.line(r).trim().is_empty())
            .unwrap_or(self.top);
        self.cursor = (row, self.prefix(row).min(self.area.cols - 1));
    }

    pub fn drag(&mut self, point: Point, edge: bool) {
        let (row, col) = self.area.clamp(point);
        if edge && point.0 < self.area.row {
            self.shift(-1);
        }
        if edge && point.0 >= self.area.row + self.area.rows {
            self.shift(1);
        }
        self.cursor = (
            self.top + usize::from(row - self.area.row),
            col - self.area.col,
        );
    }

    fn shift(&mut self, delta: isize) {
        self.top = self
            .top
            .saturating_add_signed(delta)
            .min(self.lines().len().saturating_sub(self.height()));
    }

    pub fn navigate(&mut self, key: Key) -> bool {
        let (row, col) = self.cursor;
        let page = self.height() as isize;
        let delta = match key {
            Key::Scroll(n) => {
                let relative = row.saturating_sub(self.top);
                self.shift(-n);
                self.cursor.0 = self.top + relative;
                return true;
            }
            Key::PageUp => -page,
            Key::PageDown => page,
            Key::Up => -1,
            Key::Down => 1,
            Key::Left | Key::Right => {
                let text = self.line(row);
                self.cursor.1 = if key == Key::Left {
                    self.cells(&text)
                        .map(|c| c.0)
                        .take_while(|&x| x < col)
                        .last()
                        .unwrap_or(0)
                } else {
                    self.cells(&text)
                        .map(|c| c.0)
                        .find(|&x| x > col)
                        .unwrap_or(col)
                };
                return true;
            }
            Key::Copy(CopyKey::Anchor) => {
                self.anchor = Some(self.cursor);
                return true;
            }
            _ => return false,
        };
        self.cursor.0 = row
            .saturating_add_signed(delta)
            .min(self.lines().len().saturating_sub(1));
        self.top = self
            .top
            .min(self.cursor.0)
            .max((self.cursor.0 + 1).saturating_sub(self.height()));
        true
    }

    pub fn whole(&self, key: CopyKey) -> Option<String> {
        let page = self.page.as_ref()?;
        match key {
            CopyKey::Markdown => page.markdown(self.cursor.0),
            CopyKey::Message => page.message(self.cursor.0),
            CopyKey::Code => page.code(self.cursor.0),
            _ => None,
        }
    }

    /// Copy uses the very same grapheme intersections as the overlay. Only
    /// materialize offscreen rows on copy, never on a spinner tick.
    fn project(&self, copy: bool) -> String {
        let anchor = self.anchor.unwrap_or(self.cursor);
        let (start, end) = (anchor.min(self.cursor), anchor.max(self.cursor));
        let mut out = String::new();
        let first = if copy { start.0 } else { start.0.max(self.top) };
        let last = if copy {
            end.0
        } else {
            end.0.min(self.top + self.height() - 1)
        };
        for row in first..=last {
            let left = if row == start.0 { start.1 } else { 0 }.max(self.prefix(row));
            let right = if row == end.0 {
                end.1
            } else {
                self.area.cols - 1
            };
            let text = self.line(row);
            let mut part = String::new();
            let mut x = None;
            for (col, after, g) in self.cells(&text) {
                if after > left && col <= right {
                    x.get_or_insert(col);
                    part.push_str(g);
                }
            }
            if copy {
                out.push_str(part.trim_end_matches(' '));
                if row < last {
                    out.push_str(self.page.as_ref().map_or("\n", |p| p.joiner(row)));
                }
                if out.len() > 1024 * 1024 {
                    break;
                }
            } else if x.is_some() || (self.keyboard && row == self.cursor.0) {
                at(
                    &mut out,
                    self.area.row + (row - self.top) as u16,
                    self.area.col + x.unwrap_or(self.cursor.1),
                );
                out.push_str("\x1b[0m\x1b[7m");
                out.push_str(if part.is_empty() { " " } else { &part });
                out.push_str("\x1b[0m");
            }
        }
        out
    }

    pub fn text(&self) -> String {
        self.project(true)
    }

    pub fn paint(&self, frame: &mut Frame, highlight: bool) {
        if let Some(page) = &self.page {
            let Some(slot) = frame.copy_pages.iter_mut().find(|p| p.area == self.area) else {
                return;
            };
            slot.clone_from(page);
            slot.start = self.top;
        }
        for &mut ((row, col), ref mut bytes) in &mut frame.regions {
            if col != self.area.col || !self.area.contains((row, col)) {
                continue;
            }
            let index = self.top + usize::from(row - self.area.row);
            if self.page.is_some() {
                bytes.clear();
                bytes.push_str("\x1b[0m");
                erase(bytes, self.area.cols);
                if let Some(line) = self.lines().get(index) {
                    bytes.push_str(line);
                }
                bytes.push_str("\x1b[0m");
            } else {
                bytes.clone_from(&self.terminal[index]);
            }
        }
        frame
            .viewed
            .retain(|n| !self.instance.ptr_eq(&Arc::downgrade(n)));
        if highlight {
            frame.highlight = self.project(false);
        }
    }
}
