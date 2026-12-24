//! A session draft lives below the timeline, outside its scrollable rows.
use super::*;
use unicode_segmentation::UnicodeSegmentation;

pub(in super::super) struct Dock {
    area: Rect,
    title: String,
    lines: Vec<String>,
    /// The line says what can be typed; nothing is.
    hint: bool,
    cursor: Option<(u16, u16)>,
}

impl Secretary {
    pub(in super::super) fn dock(
        &self,
        area: Rect,
        idle: Option<&Session>,
        locale: Locale,
        widths: Widths,
    ) -> Option<Dock> {
        let active = self.direct();
        let task = if active {
            Some(&self.tasks[self.active].1)
        } else {
            let session = idle?;
            self.tasks
                .iter()
                .find_map(|(t, c)| matches!(t,Target::Harness(id) if *id==session.key).then_some(c))
        };
        if area.rows < 3 || area.cols < 8 {
            return None;
        }
        let label = task
            .map(|c| c.label.clone())
            .or_else(|| idle.map(|s| alias(s).to_owned()))?;
        let title = if let Some(err) = task.and_then(|c| c.error.as_deref()) {
            format!("! {err}")
        } else if task.is_some_and(Conversation::working) {
            format!("{} · {label}", locale.pick("发送中", "Sending"))
        } else {
            format!("{label} · {}", locale.pick("直发", "Direct"))
        };
        let (draft, tail) = task.map_or(("", 0), |c| (c.draft.as_str(), c.tail));
        let prefix = " ❯ ";
        let left = widths.of(prefix);
        let budget = usize::from(area.cols).checked_sub(left + 1)?;
        let mut lines = vec![String::new()];
        let mut x = 0;
        let mut caret = None;
        for (offset, g) in draft.grapheme_indices(true) {
            let display = if g == "\t" { "    " } else { g };
            let w = widths.of(display);
            if g != "\n" && x + w > budget {
                lines.push(String::new());
                x = 0;
            }
            if offset == draft.len() - tail {
                caret = Some((lines.len() - 1, x));
            }
            if g == "\n" {
                lines.push(String::new());
                x = 0;
            } else if w <= budget {
                lines.last_mut()?.push_str(display);
                x += w;
            }
        }
        let (y, x) = caret.unwrap_or((lines.len() - 1, x));
        let height = lines.len().min(usize::from(area.rows - 2)).min(5);
        let start = (y + 1).saturating_sub(height);
        let mut lines: Vec<_> = lines.into_iter().skip(start).take(height).collect();
        if draft.is_empty() {
            lines[0] = locale
                .pick(
                    if active {
                        "输入消息或 / 命令"
                    } else {
                        "i 输入 · / 命令"
                    },
                    if active {
                        "Message or /command"
                    } else {
                        "i message · / command"
                    },
                )
                .into();
        }
        let rows = height as u16 + 2;
        let area = Rect {
            row: area.row + area.rows - rows,
            rows,
            ..area
        };
        let cursor = active.then_some((
            area.row + 1 + (y - start) as u16,
            area.col + (left + x) as u16,
        ));
        Some(Dock {
            area,
            title,
            lines,
            hint: draft.is_empty(),
            cursor,
        })
    }
}

impl Dock {
    pub(in super::super) fn height(&self) -> u16 {
        self.area.rows
    }
    pub(in super::super) fn paint(&self, frame: &mut Frame, widths: Widths) -> Option<(u16, u16)> {
        let area = self.area;
        let width = usize::from(area.cols);
        let rule = "─".repeat(width / widths.of("─").max(1));
        let style = if self.cursor.is_some() {
            "\x1b[0;36m"
        } else {
            "\x1b[0;2m"
        };
        let heading = format!("─ {} ", self.title);
        row(frame, area, 0, style).push_str(&fit_with(&(heading + &rule), width, widths));
        for (i, line) in self.lines.iter().enumerate() {
            let out = row(frame, area, 1 + i as u16, style);
            out.push_str(" ❯ ");
            out.push_str(if self.cursor.is_some() && !self.hint {
                "\x1b[0m"
            } else {
                "\x1b[0;2m"
            });
            out.push_str(&clip_ansi(line, width - widths.of(" ❯ "), widths));
            out.push_str("\x1b[0m");
        }
        let last = row(frame, area, area.rows - 1, style);
        last.push_str(&rule);
        last.push_str("\x1b[0m");
        self.cursor
    }
}
