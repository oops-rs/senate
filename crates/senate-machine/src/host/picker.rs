//! Choosing one hosted session (or one of an alias's senators) on the
//! terminal: a full-screen filterable list, one line per choice.
//!
//! | key | does |
//! | --- | --- |
//! | printable chars | filter (case-insensitive multi-term) |
//! | Backspace / Ctrl-W / Ctrl-U | edit or clear filter |
//! | ↑ ↓, Ctrl-P / Ctrl-N | move |
//! | PgUp / PgDn / Home / End | a screen up/down, first/last |
//! | Enter | choose |
//! | Esc | clear filter, or cancel when empty |
//! | Ctrl-C, Ctrl-] | cancel |
//!
//! `senate attach` with no name opens it over `senate session list`' rows
//! ([`pick_session`]); a bare alias that several committees use opens it
//! over those senators ([`pick`]).

use std::fmt::Write as _;

use senate_core::{Locale, SenatorName};
use textwrap::core::display_width;

use super::terminal::{RESET_DISPLAY, RawTerminal};
use crate::ipc::SessionRow;

/// One line of the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    /// What it is called: `committee::alias`, else the senator name.
    pub label: String,
    /// The rest of its line: committee, runtime, state, directory.
    pub detail: String,
    /// The senator chosen by choosing it.
    pub primary: SenatorName,
    /// Shown dim: a stopped session.
    pub dim: bool,
}

impl Choice {
    /// A session as `senate session list` lists it.
    pub fn of_row(row: &SessionRow) -> Self {
        Self::of_row_in(row, Locale::En)
    }

    /// A session as `senate session list` lists it, localized.
    pub fn of_row_in(row: &SessionRow, locale: Locale) -> Self {
        let state = if row.paused {
            locale.pick("已暂停", "paused")
        } else {
            match row.state.as_str() {
                "running" => locale.pick("运行中", "running"),
                "stopped" => locale.pick("已停止", "stopped"),
                other => other,
            }
        };
        let mut detail = format!("{} · {state}", row.runtime.as_str());
        if row.attached {
            detail.push_str(locale.pick(" · 已连接", " · attached"));
        }
        let _ = write!(detail, " · {}", row.dir.display());
        Self {
            label: row.label(),
            detail,
            primary: row.primary.clone(),
            dim: !row.is_running(),
        }
    }

    fn matches(&self, terms: &[String]) -> bool {
        if terms.is_empty() {
            return true;
        }
        let label = self.label.to_lowercase();
        let detail = self.detail.to_lowercase();
        let primary = self.primary.as_str().to_lowercase();
        terms
            .iter()
            .all(|term| label.contains(term) || detail.contains(term) || primary.contains(term))
    }
}

/// Lets the person choose one of `rows` under `prompt`: the chosen
/// session's senator, or `None` when they cancel. Fails when not run
/// on a terminal.
pub async fn pick_session(
    rows: &[SessionRow],
    prompt: &str,
) -> anyhow::Result<Option<SenatorName>> {
    let choices: Vec<Choice> = rows.iter().map(Choice::of_row).collect();
    pick(&choices, prompt).await
}

/// [`pick_session`] over any `choices`.
pub async fn pick(choices: &[Choice], prompt: &str) -> anyhow::Result<Option<SenatorName>> {
    pick_in(choices, prompt, Locale::En).await
}

/// [`pick`] with localized picker chrome.
pub async fn pick_in(
    choices: &[Choice],
    prompt: &str,
    locale: Locale,
) -> anyhow::Result<Option<SenatorName>> {
    anyhow::ensure!(!choices.is_empty(), "nothing to choose from");
    let terminal = RawTerminal::open(true).await?;
    let mut list = List::new_in(choices, prompt, locale);
    let mut pending = Vec::new();
    let mut buf = [0u8; 256];
    let outcome = loop {
        let (rows, cols) = terminal.window().unwrap_or((24, 80));
        terminal.draw(list.paint(rows, cols).as_bytes()).await?;
        let n = terminal.read(&mut buf).await?;
        if n == 0 {
            break None;
        }
        pending.extend_from_slice(&buf[..n]);
        let parsed = if pending == [0x1b] {
            pending.clear();
            vec![PickerKey::Escape]
        } else {
            parse_keys(&mut pending)
        };
        let mut done = None;
        for key in parsed {
            if let Some(outcome) = list.step(key, rows) {
                done = Some(outcome);
                break;
            }
        }
        if let Some(outcome) = done {
            break outcome;
        }
    };
    terminal.draw(RESET_DISPLAY).await?;
    Ok(outcome.map(|i| choices[i].primary.clone()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PickerKey {
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
    Enter,
    Backspace,
    DeleteWord,
    Clear,
    Escape,
    Cancel,
    Char(char),
}

fn parse_keys(buf: &mut Vec<u8>) -> Vec<PickerKey> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < buf.len() {
        match buf[i] {
            0x03 | 0x1d => {
                out.push(PickerKey::Cancel);
                i += 1;
            }
            0x08 | 0x7f => {
                out.push(PickerKey::Backspace);
                i += 1;
            }
            0x0e => {
                out.push(PickerKey::Down);
                i += 1;
            }
            0x10 => {
                out.push(PickerKey::Up);
                i += 1;
            }
            0x15 => {
                out.push(PickerKey::Clear);
                i += 1;
            }
            0x17 => {
                out.push(PickerKey::DeleteWord);
                i += 1;
            }
            b'\r' | b'\n' => {
                out.push(PickerKey::Enter);
                i += 1;
            }
            0x1b => {
                if i + 1 >= buf.len() {
                    break;
                }
                match buf[i + 1] {
                    b'[' => {
                        let Some(end) = buf[i + 2..]
                            .iter()
                            .position(|&b| (0x40..=0x7e).contains(&b))
                        else {
                            break;
                        };
                        let seq = &buf[i + 2..=i + 2 + end];
                        match seq {
                            b"A" => out.push(PickerKey::Up),
                            b"B" => out.push(PickerKey::Down),
                            b"H" | b"1~" => out.push(PickerKey::Home),
                            b"F" | b"4~" => out.push(PickerKey::End),
                            b"5~" => out.push(PickerKey::PageUp),
                            b"6~" => out.push(PickerKey::PageDown),
                            _ => {}
                        }
                        i += 2 + end + 1;
                    }
                    b'O' => {
                        if i + 2 >= buf.len() {
                            break;
                        }
                        match buf[i + 2] {
                            b'A' => out.push(PickerKey::Up),
                            b'B' => out.push(PickerKey::Down),
                            b'H' => out.push(PickerKey::Home),
                            b'F' => out.push(PickerKey::End),
                            _ => {}
                        }
                        i += 3;
                    }
                    0x1b => {
                        out.push(PickerKey::Escape);
                        i += 1;
                    }
                    _ => {
                        i += 2;
                    }
                }
            }
            byte if byte < 0x20 => {
                i += 1;
            }
            _ => match std::str::from_utf8(&buf[i..]) {
                Ok(text) => {
                    let Some(ch) = text.chars().next() else {
                        break;
                    };
                    if !ch.is_control() {
                        out.push(PickerKey::Char(ch));
                    }
                    i += ch.len_utf8();
                }
                Err(error) => {
                    let valid = error.valid_up_to();
                    if valid > 0 {
                        if let Ok(text) = std::str::from_utf8(&buf[i..i + valid]) {
                            for ch in text.chars() {
                                if !ch.is_control() {
                                    out.push(PickerKey::Char(ch));
                                }
                            }
                        }
                        i += valid;
                    } else if let Some(invalid_len) = error.error_len() {
                        i += invalid_len;
                    } else {
                        // Incomplete multi-byte UTF-8 sequence at the end of the buffer.
                        break;
                    }
                }
            },
        }
    }
    buf.drain(..i);
    out
}

/// The list's state: filter query, matching indices, focused row, and scroll offset.
struct List<'a> {
    choices: &'a [Choice],
    prompt: &'a str,
    locale: Locale,
    query: String,
    filtered: Vec<usize>,
    focus: usize,
    top: usize,
}

/// Rows above the list (prompt, filter bar, blank) and below it (footer).
const CHROME: u16 = 4;

impl<'a> List<'a> {
    #[cfg(test)]
    fn new(choices: &'a [Choice], prompt: &'a str) -> Self {
        Self::new_in(choices, prompt, Locale::En)
    }

    fn new_in(choices: &'a [Choice], prompt: &'a str, locale: Locale) -> Self {
        Self {
            choices,
            prompt,
            locale,
            query: String::new(),
            filtered: (0..choices.len()).collect(),
            focus: 0,
            top: 0,
        }
    }

    fn height(rows: u16) -> usize {
        usize::from(rows.saturating_sub(CHROME).max(1))
    }

    fn refilter(&mut self, rows: u16) {
        let prev = self.filtered.get(self.focus).copied();
        let terms: Vec<String> = self
            .query
            .split_whitespace()
            .map(str::to_lowercase)
            .collect();
        self.filtered = self
            .choices
            .iter()
            .enumerate()
            .filter_map(|(idx, choice)| choice.matches(&terms).then_some(idx))
            .collect();
        self.focus = prev
            .and_then(|old| self.filtered.iter().position(|&idx| idx == old))
            .unwrap_or(0);
        self.top = 0;
        self.clamp_scroll(rows);
    }

    fn clamp_scroll(&mut self, rows: u16) {
        if self.filtered.is_empty() {
            self.focus = 0;
            self.top = 0;
            return;
        }
        let last = self.filtered.len().saturating_sub(1);
        self.focus = self.focus.min(last);
        let page = Self::height(rows);
        if self.focus < self.top {
            self.top = self.focus;
        } else if self.focus >= self.top + page {
            self.top = self.focus + 1 - page;
        }
    }

    /// `Some(Some(i))`: chose choice `i` (index into `self.choices`);
    /// `Some(None)`: cancelled.
    fn step(&mut self, key: PickerKey, rows: u16) -> Option<Option<usize>> {
        let last = self.filtered.len().saturating_sub(1);
        let page = Self::height(rows);
        match key {
            PickerKey::Up => self.focus = self.focus.saturating_sub(1),
            PickerKey::Down => {
                if !self.filtered.is_empty() {
                    self.focus = (self.focus + 1).min(last);
                }
            }
            PickerKey::PageUp => self.focus = self.focus.saturating_sub(page),
            PickerKey::PageDown => {
                if !self.filtered.is_empty() {
                    self.focus = (self.focus + page).min(last);
                }
            }
            PickerKey::Home => self.focus = 0,
            PickerKey::End => self.focus = last,
            PickerKey::Enter => {
                return self.filtered.get(self.focus).copied().map(Some);
            }
            PickerKey::Escape => {
                if self.query.is_empty() {
                    return Some(None);
                }
                self.query.clear();
                self.refilter(rows);
                return None;
            }
            PickerKey::Cancel => return Some(None),
            PickerKey::Char(ch) => {
                self.query.push(ch);
                self.refilter(rows);
                return None;
            }
            PickerKey::Backspace => {
                if self.query.pop().is_some() {
                    self.refilter(rows);
                }
                return None;
            }
            PickerKey::DeleteWord => {
                let trimmed = self.query.trim_end();
                let new_len = trimmed.rfind(char::is_whitespace).map_or(0, |pos| pos + 1);
                if new_len != self.query.len() {
                    self.query.truncate(new_len);
                    self.refilter(rows);
                }
                return None;
            }
            PickerKey::Clear => {
                if !self.query.is_empty() {
                    self.query.clear();
                    self.refilter(rows);
                }
                return None;
            }
        }
        self.clamp_scroll(rows);
        None
    }

    fn paint(&self, rows: u16, cols: u16) -> String {
        let width = usize::from(cols);
        let mut out = String::from("\x1b[?25l\x1b[H\x1b[2J");
        let _ = write!(out, "\x1b[1m{}\x1b[0m\r\n", clip(self.prompt, width));
        if self.query.is_empty() {
            let prefix = clip(self.locale.pick("筛选：", "Filter: "), width);
            let hint = clip(
                self.locale.pick("输入以筛选…", "type to filter…"),
                width.saturating_sub(display_width(&prefix)),
            );
            let _ = write!(out, "{prefix}\x1b[2m{hint}\x1b[0m\r\n\r\n");
        } else {
            let filter_line = self.locale.pick(
                format!(
                    "筛选：{}  ({}/{})",
                    self.query,
                    self.filtered.len(),
                    self.choices.len()
                ),
                format!(
                    "Filter: {}  ({}/{})",
                    self.query,
                    self.filtered.len(),
                    self.choices.len()
                ),
            );
            let _ = write!(out, "{}\r\n\r\n", clip(&filter_line, width));
        }
        if self.filtered.is_empty() {
            let _ = write!(
                out,
                "\x1b[2m{}\x1b[0m\r\n",
                clip(
                    self.locale
                        .pick("  （没有匹配的会话）", "  (no matching sessions)"),
                    width
                )
            );
        } else {
            let label_width = self
                .choices
                .iter()
                .map(|c| display_width(&c.label))
                .max()
                .unwrap_or(0);
            for (pos, &idx) in self
                .filtered
                .iter()
                .enumerate()
                .skip(self.top)
                .take(Self::height(rows))
            {
                let choice = &self.choices[idx];
                let pad = label_width.saturating_sub(display_width(&choice.label));
                let line = format!(
                    "{} {}{}  {}",
                    if pos == self.focus { '>' } else { ' ' },
                    choice.label,
                    " ".repeat(pad),
                    choice.detail
                );
                let style = match (pos == self.focus, choice.dim) {
                    (true, _) => "\x1b[7m",
                    (false, true) => "\x1b[2m",
                    (false, false) => "",
                };
                let _ = write!(out, "{style}{}\x1b[0m\r\n", clip(&line, width));
            }
        }
        let _ = write!(
            out,
            "\x1b[{rows};1H\x1b[2m{}\x1b[0m",
            clip(
                self.locale.pick(
                    "输入筛选 · ↑/↓ 移动 · Enter 选择 · Esc 清空/取消",
                    "type to filter · ↑/↓ move · Enter chooses · Esc clears/cancels",
                ),
                width
            )
        );
        out
    }
}

/// `text` cut to `width` columns.
pub(super) fn clip(text: &str, width: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let w = display_width(ch.encode_utf8(&mut [0; 4]));
        if used + w > width {
            break;
        }
        used += w;
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choice(label: &str, dim: bool) -> Choice {
        Choice {
            label: label.into(),
            detail: "codex · running · /work".into(),
            primary: label.rsplit("::").next().unwrap().parse().expect("a name"),
            dim,
        }
    }

    #[test]
    fn keys_move_scroll_choose_and_cancel() {
        let choices: Vec<Choice> = (0..10)
            .map(|i| choice(&format!("c::s{i}"), false))
            .collect();
        let mut list = List::new(&choices, "Which session?");
        // Six rows: two lines of the list fit (CHROME = 4).
        assert_eq!(list.step(PickerKey::Up, 6), None);
        assert_eq!(list.focus, 0);
        list.step(PickerKey::Down, 6);
        list.step(PickerKey::Down, 6);
        assert_eq!((list.focus, list.top), (2, 1), "scrolled to keep it shown");
        list.step(PickerKey::PageDown, 6);
        assert_eq!(list.focus, 4);
        for _ in 0..20 {
            list.step(PickerKey::Down, 6);
        }
        assert_eq!(list.focus, 9, "stops at the last");
        list.step(PickerKey::PageUp, 6);
        assert_eq!(list.focus, 7);
        assert_eq!(list.step(PickerKey::Enter, 6), Some(Some(7)));
        assert_eq!(list.step(PickerKey::Escape, 6), Some(None));
        assert_eq!(list.step(PickerKey::Cancel, 6), Some(None));
    }

    #[test]
    fn typing_filters_choices_and_maps_selection_back_to_original_index() {
        let choices = vec![
            Choice {
                label: "senate::main".into(),
                detail: "agy · running · /repo/senate".into(),
                primary: "agy-1".parse().unwrap(),
                dim: false,
            },
            Choice {
                label: "ibot::main".into(),
                detail: "claude · running · /repo/ibot".into(),
                primary: "claude-2".parse().unwrap(),
                dim: false,
            },
            Choice {
                label: "commons::main".into(),
                detail: "codex · paused · /repo/commons".into(),
                primary: "codex-3".parse().unwrap(),
                dim: true,
            },
        ];
        let mut list = List::new(&choices, "Which session?");
        for ch in "ibot claude".chars() {
            assert_eq!(list.step(PickerKey::Char(ch), 12), None);
        }
        assert_eq!(list.filtered, vec![1]);
        assert_eq!(list.step(PickerKey::Enter, 12), Some(Some(1)));

        // Non-matching query prevents Enter from choosing anything; Esc clears filter first.
        list.step(PickerKey::Char('z'), 12);
        assert!(list.filtered.is_empty());
        assert_eq!(list.step(PickerKey::Enter, 12), None);
        assert!(list.paint(12, 80).contains("(no matching sessions)"));

        // First Esc clears filter; second Esc cancels.
        assert_eq!(list.step(PickerKey::Escape, 12), None);
        assert!(list.query.is_empty());
        assert_eq!(list.filtered, vec![0, 1, 2]);
        assert_eq!(list.step(PickerKey::Escape, 12), Some(None));
    }

    #[test]
    fn backspace_delete_word_and_clear_update_filter() {
        let choices = vec![choice("alpha::one", false), choice("beta::two", false)];
        let mut list = List::new(&choices, "Which session?");
        for ch in "beta two".chars() {
            list.step(PickerKey::Char(ch), 10);
        }
        assert_eq!(list.filtered, vec![1]);
        list.step(PickerKey::DeleteWord, 10);
        assert_eq!(list.query, "beta ");
        assert_eq!(list.filtered, vec![1]);
        list.step(PickerKey::Clear, 10);
        assert!(list.query.is_empty());
        assert_eq!(list.filtered, vec![0, 1]);
        list.step(PickerKey::Char('a'), 10);
        assert_eq!(list.filtered, vec![0, 1]); // both have 'a' in alpha/beta
        list.step(PickerKey::Char('l'), 10);
        assert_eq!(list.filtered, vec![0]);
        list.step(PickerKey::Backspace, 10);
        assert_eq!(list.query, "a");
        assert_eq!(list.filtered, vec![0, 1]);
    }

    #[test]
    fn the_focused_line_is_marked_and_a_stopped_one_dim() {
        let choices = vec![
            choice("refund-v2::reviewer", false),
            choice("ios::reviewer", true),
        ];
        let list = List::new(&choices, "reviewer is on several committees");
        let painted = list.paint(10, 80);
        assert!(painted.contains("reviewer is on several committees"));
        assert!(painted.contains("Filter:"));
        assert!(
            painted.contains("\x1b[7m> refund-v2::reviewer  codex"),
            "{painted:?}"
        );
        assert!(painted.contains("\x1b[2m  ios::reviewer"), "{painted:?}");
        assert!(painted.contains("Esc clears/cancels"));

        let zh = List::new_in(&choices, "要连接到哪个会话？", Locale::Zh).paint(10, 80);
        assert!(zh.contains("要连接到哪个会话？"), "{zh:?}");
        assert!(zh.contains("筛选："), "{zh:?}");
        assert!(zh.contains("Esc 清空/取消"), "{zh:?}");
    }

    #[test]
    fn raw_keys_parse_arrows_typing_backspace_and_ctrl_c() {
        let mut pending = b"ab\x7f\x1b[B\r\x03".to_vec();
        assert_eq!(
            parse_keys(&mut pending),
            [
                PickerKey::Char('a'),
                PickerKey::Char('b'),
                PickerKey::Backspace,
                PickerKey::Down,
                PickerKey::Enter,
                PickerKey::Cancel,
            ]
        );
        assert!(pending.is_empty());
    }
}
