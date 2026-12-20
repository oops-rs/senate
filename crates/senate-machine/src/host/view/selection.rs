//! Mouse gestures operate on the viewer's composed screen, never on a
//! session's input stream or on the source Markdown.
use super::*;
mod body;
use body::Body;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CopyKey {
    Begin,
    Anchor,
    Markdown,
    Message,
    Code,
}

use scroll::Button;
use std::num::NonZeroU16;

type Point = (u16, u16);

impl Rect {
    fn contains(self, (row, col): Point) -> bool {
        (self.row..self.row + self.rows).contains(&row)
            && (self.col..self.col + self.cols).contains(&col)
    }

    fn clamp(self, (row, col): Point) -> Point {
        (
            row.clamp(self.row, self.row + self.rows - 1),
            col.clamp(self.col, self.col + self.cols - 1),
        )
    }
}

#[derive(PartialEq, Eq)]
struct Target {
    key: String,
    action: Option<(Key, Approval)>,
}

pub(super) struct Selection {
    area: Rect,
    anchor: Point,
    head: Point,
    body: Option<Body>,
    dragged: bool,
    released: bool,
    target: Option<Target>,
}

impl Selection {
    /// The same cell spans drive both the highlight and the clipboard.
    fn project(&self, frame: &Frame) -> (String, String) {
        let (rows, cols) = frame.size;
        if self.anchor == self.head
            || self.area.row + self.area.rows > rows
            || self.area.col + self.area.cols > cols
        {
            return Default::default();
        }
        if let Some(target) = &self.target
            && !frame
                .tiles
                .iter()
                .any(|tile| tile.key == target.key && tile.body == self.area)
        {
            return Default::default();
        }
        let mut parser = vt100::Parser::new(
            NonZeroU16::new(rows).unwrap_or(NonZeroU16::MIN),
            NonZeroU16::new(cols).unwrap_or(NonZeroU16::MIN),
            0,
        );
        let mut bytes = String::new();
        for &((row, col), ref region) in &frame.regions {
            at(&mut bytes, row, col);
            bytes.push_str(region);
        }
        parser.process(bytes.as_bytes());
        let screen = parser.screen();
        let (start, end) = (self.anchor.min(self.head), self.anchor.max(self.head));
        let mut overlay = String::new();
        let mut lines = Vec::new();
        for row in start.0..=end.0 {
            let mut left = if row == start.0 {
                start.1
            } else {
                self.area.col
            };
            let right = if row == end.0 {
                end.1
            } else {
                self.area.col + self.area.cols - 1
            };
            if left > self.area.col
                && screen
                    .cell(row, left)
                    .is_some_and(vt100::Cell::is_wide_continuation)
            {
                left -= 1;
            }
            let mut line = String::new();
            for col in left..=right {
                let Some(cell) = screen.cell(row, col) else {
                    continue;
                };
                if cell.is_wide_continuation() {
                    continue;
                }
                if cell.has_contents() {
                    line.push_str(cell.contents());
                } else {
                    line.push(' ');
                }
            }
            at(&mut overlay, row, left);
            overlay.push_str("\x1b[0m\x1b[7m");
            overlay.push_str(&line);
            overlay.push_str("\x1b[0m");
            line.truncate(line.trim_end_matches(' ').len());
            lines.push(line);
        }
        (overlay, lines.join("\n"))
    }
}

impl TileHit {
    fn current(&self, tile: &Tile) -> bool {
        self.key == tile.session.key
            && self.instance.ptr_eq(&Arc::downgrade(&tile.viewed))
            && self.approval == tile.session.approval
    }

    fn button(&self, point: Point) -> Option<Key> {
        self.buttons
            .iter()
            .find(|(rect, _)| rect.contains(point))
            .map(|(_, key)| *key)
    }
}

impl Viewer {
    fn with_screen<T>(&self, rows: u16, cols: u16, f: impl FnOnce(&Frame) -> T) -> T {
        match &self.displayed {
            Some(frame) if frame.size == (rows, cols) => f(frame),
            _ => f(&self.compose_at(rows, cols, Instant::now())),
        }
    }

    fn begin_selection(&self, point: Point, frame: &Frame) -> Option<Selection> {
        let (rows, cols) = frame.size;
        let side = self.visible_sidebar_width(cols);
        let mut target = None;
        let mut body = None;
        let area = if let Some(panel) = frame.modal.filter(|r| r.contains(point)) {
            panel
        } else if point.1 < side {
            Rect {
                row: 0,
                col: 0,
                rows: rows.saturating_sub(1),
                cols: side - 1,
            }
        } else if let Some(tile) = frame.tiles.iter().find(|tile| tile.area.contains(point)) {
            let owner = self.tiles.iter().find(|t| tile.current(t))?;
            let session = &owner.session;
            let action = tile.button(point).zip(session.approval.clone());
            target = Some(Target {
                key: tile.key.clone(),
                action,
            });
            if tile.body.contains(point) {
                body = Body::new(
                    frame,
                    owner,
                    tile.body,
                    point,
                    self.widths,
                    self.render_mode == RenderMode::Chat,
                );
                body.as_ref().map_or(
                    Rect {
                        row: point.0,
                        col: point.1,
                        rows: 1,
                        cols: 1,
                    },
                    |b| b.area,
                )
            } else {
                // A header or gutter can focus a tile but cannot start a body drag.
                Rect {
                    row: point.0,
                    col: point.1,
                    rows: 1,
                    cols: 1,
                }
            }
        } else {
            let top = if self.conferences.room.is_some() {
                2
            } else {
                1
            };
            Rect {
                row: top,
                col: side,
                rows: rows.saturating_sub(top + 1),
                cols: cols - side,
            }
        };
        area.contains(point).then_some(Selection {
            area,
            anchor: point,
            head: point,
            body,
            dragged: false,
            released: false,
            target,
        })
    }

    pub(super) fn clicked_tile(
        &self,
        point: Point,
        rows: u16,
        cols: u16,
    ) -> Option<(usize, Option<Key>)> {
        self.with_screen(rows, cols, |frame| {
            let tile = frame.tiles.iter().find(|tile| tile.area.contains(point))?;
            let index = self.tiles.iter().position(|t| tile.current(t))?;
            Some((index, tile.button(point)))
        })
    }

    pub(super) fn mouse(
        &mut self,
        event: Button,
        point: Point,
        rows: u16,
        cols: u16,
    ) -> Option<Key> {
        if event == Button::Press {
            if let Some(dock) = self.dock(rows, cols)
                && point.0 >= rows.saturating_sub(1 + dock.height())
                && point.0 < rows.saturating_sub(1)
                && point.1 >= self.sidebar_width(cols)
            {
                self.selection = None;
                return (!self.secretary.expanded).then_some(Key::Message);
            }
            self.selection =
                self.with_screen(rows, cols, |frame| self.begin_selection(point, frame));
            return None;
        }
        if self.selection.as_ref()?.released {
            return None;
        }
        let mut selection = self.selection.take()?;
        if !self.with_screen(rows, cols, |frame| selection.valid(self, frame)) {
            return None;
        }
        selection.dragged |= event == Button::Drag || selection.anchor != point;
        if let Some(b) = &mut selection.body {
            b.drag(point, event == Button::Drag);
        }
        selection.head = selection.area.clamp(point);
        if event == Button::Release {
            if !selection.dragged {
                if self.mode == Mode::Grid
                    && !self.secretary.expanded
                    && self.finder.is_none()
                    && self.prompt.is_none()
                    && !self.help
                    && self
                        .with_screen(rows, cols, |frame| self.begin_selection(point, frame))
                        .is_some_and(|s| s.target == selection.target)
                {
                    return Some(Key::Click {
                        row: point.0,
                        col: point.1,
                    });
                }
                return None;
            }
            if !selection.has_range() {
                return None;
            }
            selection.released = true;
            let text = self.with_screen(rows, cols, |frame| selection.text(frame));
            self.clipboard.copy(text, true, self.locale);
        }
        self.selection = Some(selection);
        None
    }

    pub(super) fn copy_reply(&mut self, rows: u16, cols: u16) {
        let selection = self.selection.take();
        let text = if let Some(s) = &selection {
            self.with_screen(rows, cols, |frame| {
                if s.valid(self, frame) {
                    s.text(frame)
                } else {
                    String::new()
                }
            })
        } else if let Some(room) = &self.conferences.room {
            // In a room: the last message as written, Markdown and all.
            room.last_body().unwrap_or_default().to_owned()
        } else {
            self.selected_session_index()
                .filter(|_| self.pane(cols).is_none())
                .and_then(|index| {
                    timeline_state(&self.tiles[index].timeline)
                        .items
                        .iter()
                        .rev()
                        .find_map(|item| match &item.kind {
                            crate::ipc::TimelineKind::AssistantMessage { text } => {
                                Some(text.clone())
                            }
                            _ => None,
                        })
                })
                .unwrap_or_default()
        };
        self.clipboard.copy(text, selection.is_some(), self.locale);
    }
}

impl Selection {
    fn has_range(&self) -> bool {
        self.body
            .as_ref()
            .map_or(self.anchor != self.head, Body::has_range)
    }

    fn text(&self, frame: &Frame) -> String {
        self.body
            .as_ref()
            .map_or_else(|| self.project(frame).1, Body::text)
    }

    pub(super) fn valid(&self, viewer: &Viewer, frame: &Frame) -> bool {
        let (Some(body), Some(target)) = (&self.body, &self.target) else {
            return true;
        };
        viewer.prompt.is_none()
            && !viewer.help
            && viewer.finder.is_none()
            && !viewer.secretary.expanded
            && viewer
                .tiles
                .iter()
                .any(|t| t.session.key == target.key && body.valid(t))
            && frame.tiles.iter().any(|t| {
                t.key == target.key
                    && if viewer.render_mode == RenderMode::Chat {
                        frame.copy_pages.iter().any(|p| {
                            p.area == body.area
                                && p.area.col == t.body.col
                                && p.area.row == t.body.row
                        })
                    } else {
                        t.body == body.area
                    }
            })
    }

    pub(super) fn paint(&self, viewer: &Viewer, frame: &mut Frame) {
        if let Some(body) = &self.body {
            if self.valid(viewer, frame) {
                body.paint(frame, self.dragged || body.keyboard);
                frame.cursor = None;
            }
        } else {
            frame.highlight = self.project(frame).0;
        }
    }

    pub(super) fn hints(&self, locale: Locale) -> Option<String> {
        let body = self.body.as_ref()?;
        if !body.keyboard && !self.dragged {
            return None;
        }
        let mut hints = if body.keyboard {
            locale.pick(
                "方向键 移动 · 空格 定锚 · y 复制",
                "Arrows move · Space anchor · y copy",
            )
        } else {
            locale.pick("y 复制选区", "y copy selection")
        }
        .to_owned();
        for (action, label) in [
            (CopyKey::Message, locale.pick(" · p 正文", " · p text")),
            (CopyKey::Markdown, locale.pick(" · m 原文", " · m Markdown")),
            (CopyKey::Code, locale.pick(" · c 代码", " · c code")),
        ] {
            if body.whole(action).is_some() {
                hints.push_str(label);
            }
        }
        hints.push_str(locale.pick(" · Esc 退出", " · Esc exit"));
        Some(hints)
    }
}

impl Viewer {
    fn keyboard_selection(&self, rows: u16, cols: u16) -> Option<Selection> {
        let key = &self.tiles[self.selected_session_index()?].session.key;
        self.with_screen(rows, cols, |frame| {
            let rect = frame.tiles.iter().find(|t| t.key == *key)?.body;
            let mut selection = self.begin_selection((rect.row, rect.col), frame)?;
            selection.body.as_mut()?.begin_keyboard();
            selection.released = true;
            Some(selection)
        })
    }

    pub(super) fn copy_key(&mut self, key: Key, rows: u16, cols: u16) -> bool {
        if self.prompt.is_some() || self.help || self.finder.is_some() || self.secretary.expanded {
            return false;
        }
        if let Some(selection) = &self.selection
            && !self.with_screen(rows, cols, |f| selection.valid(self, f))
        {
            self.selection = None;
            return true;
        }
        if key == Key::Copy(CopyKey::Begin)
            && self.pane(cols).is_none()
            && !self.sidebar_focused(cols)
        {
            self.selection = self.keyboard_selection(rows, cols);
            self.count = None;
            return true;
        }
        if let Some(selection) = &mut self.selection
            && let Some(body) = &mut selection.body
        {
            if (body.keyboard || !selection.released) && body.navigate(key) {
                selection.dragged = true;
                return true;
            }
            if let Key::Copy(action @ (CopyKey::Markdown | CopyKey::Code | CopyKey::Message)) = key
            {
                let text = body.whole(action).unwrap_or_default().to_owned();
                self.clipboard.copy(text, true, self.locale);
                return true;
            }
            if body.keyboard && !matches!(key, Key::Yes | Key::Quit | Key::Detach) {
                return true;
            }
        }
        if key == Key::Yes && (self.selection.is_some() || self.render_mode == RenderMode::Chat) {
            self.copy_reply(rows, cols);
            return true;
        }
        false
    }
}
