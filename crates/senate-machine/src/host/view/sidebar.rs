//! Navigation uses the same session indices as the terminal mirrors. Group
//! rows point at their first member and never open a separate watch socket.
use super::*;
use std::collections::BTreeSet;

const REVEAL: Duration = Duration::from_millis(500);
const SETTLE: Duration = Duration::from_millis(700);
const PEEK: Duration = Duration::from_millis(2500);
const GOLD: &str = "\x1b[27;38;2;245;158;11m";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Item {
    Header(usize),
    Session(usize),
}

impl Item {
    pub(super) fn index(self) -> usize {
        match self {
            Self::Header(i) | Self::Session(i) => i,
        }
    }
}

struct Peek {
    until: Instant,
    committee: String,
    senator: String,
}

pub(super) struct Sidebar {
    pub all: bool,
    pub header: bool,
    pub zoom: bool,
    pub focused: bool,
    pub visible: Option<bool>,
    collapsed: BTreeSet<String>,
    peek: Option<Peek>,
    new_committees: BTreeMap<String, Instant>,
    new_senators: BTreeMap<String, Instant>,
}

impl Default for Sidebar {
    fn default() -> Self {
        Self {
            all: false,
            header: true,
            zoom: false,
            focused: true,
            visible: None,
            collapsed: BTreeSet::new(),
            peek: None,
            new_committees: BTreeMap::new(),
            new_senators: BTreeMap::new(),
        }
    }
}

impl Sidebar {
    pub(super) fn panel_width(cols: u16) -> u16 {
        32.min(cols / 2)
    }

    pub fn width(&self, cols: u16) -> u16 {
        if self.visible.unwrap_or(cols >= 92) {
            Self::panel_width(cols)
        } else {
            0
        }
    }

    pub(super) fn peeking(&self) -> bool {
        self.peek.is_some()
    }

    pub(super) fn note_arrivals(&mut self, old: &[Tile], new: &[Session], cols: u16, now: Instant) {
        let committees: BTreeSet<_> = old
            .iter()
            .filter(|t| !t.session.pinned && self.includes(&t.session))
            .map(|t| t.session.committee.as_str())
            .collect();
        let senators: BTreeSet<_> = old
            .iter()
            .filter(|t| self.includes(&t.session))
            .map(|t| senator_key(&t.session))
            .collect();
        let mut arrival = None;
        for session in new {
            if !self.includes(session) {
                continue;
            }
            if !session.pinned && !committees.contains(session.committee.as_str()) {
                self.new_committees.insert(session.committee.clone(), now);
                arrival = Some(session);
            }
            if !senators.contains(&senator_key(session)) {
                self.new_senators
                    .insert(senator_key(session).to_owned(), now);
                arrival = Some(session);
            }
        }
        if let Some(session) = arrival
            && self.width(cols) == 0
        {
            self.peek = Some(Peek {
                until: now + PEEK,
                committee: session.committee.clone(),
                senator: senator_key(session).to_owned(),
            });
        }
    }

    pub(super) fn next_tick(&self, now: Instant) -> Option<Duration> {
        let animation = self
            .new_committees
            .values()
            .chain(self.new_senators.values())
            .any(|&start| now.saturating_duration_since(start) < SETTLE);
        if animation {
            Some(FRAME)
        } else if !self.new_committees.is_empty() || !self.new_senators.is_empty() {
            Some(Duration::ZERO)
        } else {
            self.peek
                .as_ref()
                .map(|peek| peek.until.saturating_duration_since(now))
        }
    }

    pub(super) fn expire(&mut self, now: Instant) {
        self.new_committees
            .retain(|_, start| now.saturating_duration_since(*start) < SETTLE);
        self.new_senators
            .retain(|_, start| now.saturating_duration_since(*start) < SETTLE);
        if self.peek.as_ref().is_some_and(|peek| peek.until <= now) {
            self.peek = None;
        }
    }

    fn includes(&self, s: &Session) -> bool {
        s.pinned || self.all || s.state != State::Stopped
    }

    fn groups<'a>(&self, tiles: &'a [Tile]) -> BTreeMap<&'a str, Vec<usize>> {
        let mut groups = BTreeMap::<&str, Vec<usize>>::new();
        for (i, t) in tiles.iter().enumerate() {
            if !t.session.pinned && self.includes(&t.session) {
                groups.entry(&t.session.committee).or_default().push(i);
            }
        }
        for members in groups.values_mut() {
            members.sort_by_key(|&i| {
                let s = &tiles[i].session;
                (
                    s.attention_tier.sort_key(s.attention_since),
                    !s.chair,
                    &s.key,
                )
            });
        }
        groups
    }

    fn rows(&self, tiles: &[Tile]) -> Vec<Item> {
        let mut rows = Vec::new();
        if let Some(i) = tiles.iter().position(|t| t.session.pinned) {
            rows.push(Item::Session(i));
        }
        for (name, members) in self.groups(tiles) {
            rows.push(Item::Header(members[0]));
            if !self.collapsed.contains(name) {
                rows.extend(members.into_iter().map(Item::Session));
            }
        }
        rows
    }
}

impl Viewer {
    pub(super) fn group_members(&self) -> Vec<usize> {
        let Some(tile) = self.tiles.get(self.focus) else {
            return vec![];
        };
        if tile.session.pinned {
            return vec![self.focus];
        }
        self.tiles
            .iter()
            .enumerate()
            .filter(|(_, t)| {
                !t.session.pinned
                    && self.sidebar.includes(&t.session)
                    && t.session.committee == tile.session.committee
            })
            .map(|(i, _)| i)
            .collect()
    }

    pub(super) fn main_tiles(&self) -> Vec<usize> {
        if self.sidebar.zoom
            && self
                .tiles
                .get(self.focus)
                .is_some_and(|t| self.sidebar.includes(&t.session))
        {
            vec![self.focus]
        } else {
            self.group_members()
        }
    }

    fn selected_row(&self, item: Item) -> bool {
        match item {
            Item::Header(i) => {
                self.sidebar.header
                    && self.tiles.get(self.focus).is_some_and(|t| {
                        !t.session.pinned && t.session.committee == self.tiles[i].session.committee
                    })
            }
            Item::Session(i) => !self.sidebar.header && self.focus == i,
        }
    }

    pub(super) fn select(&mut self, item: Item) {
        self.focus = item.index();
        self.sidebar.header = matches!(item, Item::Header(_));
        self.sidebar.zoom = !self.sidebar.header;
        if !self.sidebar.header {
            self.sidebar
                .collapsed
                .remove(&self.tiles[self.focus].session.committee);
        }
    }

    pub(super) fn initial(&mut self, preferred: Option<&str>) {
        let rows = self.sidebar.rows(&self.tiles);
        let item = rows.iter().find(|r| matches!(r, Item::Header(i) if Some(self.tiles[*i].session.committee.as_str()) == preferred)).or(rows.first());
        if let Some(&item) = item {
            self.select(item);
        }
    }

    pub(super) fn toggle_group(&mut self) {
        if let Some(t) = self.tiles.get(self.focus) {
            let group = &t.session.committee;
            if !self.sidebar.collapsed.remove(group) {
                self.sidebar.collapsed.insert(group.clone());
            }
        }
    }

    pub(super) fn sidebar_key(
        &mut self,
        key: Key,
        cols: u16,
        count: Option<usize>,
        across: usize,
        page: usize,
    ) {
        let shown = self.sidebar.width(cols) > 0;
        let peeking = self.sidebar.peeking();
        let sidebar_focus = shown && self.sidebar.focused;
        let repeats = count.unwrap_or(1);
        match key {
            Key::Sidebar => {
                self.sidebar.peek = None;
                self.sidebar.visible = Some(!(shown || peeking));
                self.sidebar.focused = !(shown || peeking);
            }
            Key::Pane => {
                self.sidebar.peek = None;
                if !shown {
                    self.sidebar.visible = Some(true);
                    self.sidebar.focused = true;
                } else {
                    self.sidebar.focused = !self.sidebar.focused;
                }
            }
            Key::Secretary => {
                if self.sidebar.peek.take().is_some() {
                    self.sidebar.visible = Some(true);
                }
                self.sidebar.focused = true;
                if let Some(i) = self.tiles.iter().position(|t| t.session.pinned) {
                    self.select(Item::Session(i));
                } else {
                    self.notice = Some(
                        self.locale
                            .pick("本机无托管秘书", "No hosted secretary")
                            .into(),
                    );
                }
            }
            Key::All => {
                self.sidebar.all = !self.sidebar.all;
                if self
                    .tiles
                    .get(self.focus)
                    .is_none_or(|t| !self.sidebar.includes(&t.session))
                {
                    self.initial(None);
                }
            }
            Key::G if self.last_g.is_none() => {
                if let Some(tile) = self.tiles.get(self.focus) {
                    self.sidebar.zoom = tile.session.pinned || !self.sidebar.zoom;
                    self.sidebar.header = !self.sidebar.zoom;
                    if self.sidebar.zoom {
                        self.sidebar.collapsed.remove(&tile.session.committee);
                    }
                }
                self.last_g = Some(std::time::Instant::now());
            }
            Key::Right | Key::Left if sidebar_focus => {
                if let Some(t) = self.tiles.get(self.focus)
                    && !t.session.pinned
                {
                    let group = t.session.committee.clone();
                    if key == Key::Left {
                        self.sidebar.collapsed.insert(group);
                        self.sidebar.header = true;
                        self.sidebar.zoom = false;
                    } else {
                        self.sidebar.collapsed.remove(&group);
                    }
                }
            }
            _ => {
                let items = if sidebar_focus {
                    self.sidebar.rows(&self.tiles)
                } else {
                    self.group_members()
                        .into_iter()
                        .map(Item::Session)
                        .collect()
                };
                if items.is_empty() {
                    return;
                }
                let at = items
                    .iter()
                    .position(|&i| {
                        if sidebar_focus {
                            self.selected_row(i)
                        } else {
                            i.index() == self.focus
                        }
                    })
                    .unwrap_or(0);
                let stride = if sidebar_focus { 1 } else { across };
                let last = items.len() - 1;
                let i = match key {
                    Key::G => count.unwrap_or(1).saturating_sub(1),
                    Key::Last => count.map_or(last, |n| n.saturating_sub(1)),
                    Key::Up => at.saturating_sub(stride * repeats),
                    Key::Down => at + stride * repeats,
                    Key::Left => at.saturating_sub(repeats),
                    Key::Right => at + repeats,
                    Key::PageUp => at.saturating_sub(page * repeats),
                    Key::PageDown => at + page * repeats,
                    _ => return,
                }
                .min(last);
                if sidebar_focus {
                    self.select(items[i]);
                } else {
                    if key == Key::G {
                        self.sidebar.zoom =
                            self.tiles[items[i].index()].session.pinned || !self.sidebar.zoom;
                        self.sidebar.header = !self.sidebar.zoom;
                    }
                    self.focus = items[i].index();
                }
                self.last_g = None;
            }
        }
    }

    pub(super) fn paint_sidebar(&self, frame: &mut Frame, height: u16, width: u16) {
        if width == 0 {
            return;
        }
        let content_width = width - 1;
        let now = Instant::now();
        let cw = usize::from(content_width);
        let rows = self.sidebar.rows(&self.tiles);
        let pinned = rows
            .first()
            .copied()
            .filter(|r| self.tiles[r.index()].session.pinned);
        let groups_map = self.sidebar.groups(&self.tiles);
        let groups = &rows[usize::from(pinned.is_some())..];
        let visible_sessions = self
            .tiles
            .iter()
            .filter(|t| self.sidebar.includes(&t.session))
            .count();

        let body_top: u16 = 5;
        let room = usize::from(height.saturating_sub(body_top));
        let selected = groups
            .iter()
            .position(|&r| self.selected_row(r))
            .unwrap_or(0);
        let anchor = self
            .sidebar
            .peek
            .as_ref()
            .and_then(|peek| {
                groups.iter().rposition(|&item| {
                    let session = &self.tiles[item.index()].session;
                    match item {
                        Item::Header(_) => session.committee == peek.committee,
                        Item::Session(_) => senator_key(session) == peek.senator,
                    }
                })
            })
            .unwrap_or(selected);
        let start = (anchor + 1).saturating_sub(room);

        for row in 0..height {
            let out = frame.region(row, 0);
            match row {
                0 => {
                    let bar_style = if self.sidebar.focused && !self.sidebar.peeking() {
                        "\x1b[0;1;7m"
                    } else {
                        "\x1b[0;2;7m"
                    };
                    let right = if self.sidebar.all {
                        format!("{} {visible_sessions}", self.locale.pick("全部", "all"))
                    } else {
                        visible_sessions.to_string()
                    };
                    out.push_str(bar_style);
                    erase(out, content_width);
                    paint_lr(out, " Senate", &right, cw, self.widths);
                    out.push_str("\x1b[0m");
                }
                1 => {
                    out.push_str("\x1b[0;2m");
                    erase(out, content_width);
                    out.push_str(&fit_with(
                        self.locale.pick(" 秘书", " SECRETARY"),
                        cw,
                        self.widths,
                    ));
                    out.push_str("\x1b[0m");
                }
                2 => {
                    if let Some(item) = pinned {
                        self.paint_session_row(out, item, 2, content_width, now);
                    } else {
                        out.push_str("\x1b[0;2m");
                        erase(out, content_width);
                        out.push_str(&fit_with(
                            self.locale.pick("   无托管会话", "   No hosted session"),
                            cw,
                            self.widths,
                        ));
                        out.push_str("\x1b[0m");
                    }
                }
                3 => {
                    out.push_str("\x1b[0m");
                    erase(out, content_width);
                }
                4 => {
                    out.push_str("\x1b[0;2m");
                    erase(out, content_width);
                    out.push_str(&fit_with(
                        self.locale.pick(" 委员会", " COMMITTEES"),
                        cw,
                        self.widths,
                    ));
                    out.push_str("\x1b[0m");
                }
                _ => {
                    if let Some(item) = groups.get(start + usize::from(row - body_top)).copied() {
                        match item {
                            Item::Header(_) => {
                                let committee = &self.tiles[item.index()].session.committee;
                                let count = groups_map.get(committee.as_str()).map_or(0, Vec::len);
                                self.paint_header_row(out, item, count, content_width, now);
                            }
                            Item::Session(_) => {
                                self.paint_session_row(out, item, 3, content_width, now);
                            }
                        }
                    } else {
                        out.push_str("\x1b[0m");
                        erase(out, content_width);
                    }
                }
            }
            let border = frame.region(row, content_width);
            border.push_str("\x1b[0;2m│\x1b[0m");
        }
    }

    fn paint_header_row(
        &self,
        out: &mut String,
        item: Item,
        count: usize,
        content_width: u16,
        now: Instant,
    ) {
        let cw = usize::from(content_width);
        let s = &self.tiles[item.index()].session;
        let collapsed = self.sidebar.collapsed.contains(&s.committee);
        let chevron = if collapsed { "▸" } else { "▾" };
        let label = if s.committee.is_empty() {
            self.locale.pick("未绑定", "Unbound")
        } else {
            &s.committee
        };
        let count_str = count.to_string();
        let selected = self.selected_row(item);

        let right_w = self.widths.of(&count_str);
        // Layout: " " + chevron(1) + " " + label + gap(>=1) + count + " "
        let prefix = format!(" {chevron} ");
        let prefix_w = self.widths.of(&prefix);
        if prefix_w > cw {
            out.push_str(&fit_with(&prefix, cw, self.widths));
            return;
        }
        let suffix_total = if cw > prefix_w + right_w + 3 {
            right_w + 2 // gap(1) + count + right margin(1)
        } else {
            0
        };
        let name_budget = cw.saturating_sub(prefix_w + suffix_total);
        let arrival = self.sidebar.new_committees.get(&s.committee);
        let name = reveal_name(
            label,
            name_budget,
            self.widths,
            arrival.map(|&start| now.saturating_duration_since(start)),
        );
        let gap = if suffix_total > 0 {
            cw.saturating_sub(prefix_w + name.width + right_w + 1)
        } else {
            cw.saturating_sub(prefix_w + name.width)
        };

        if selected {
            let style = if self.sidebar.focused && !self.sidebar.peeking() {
                "\x1b[0;1;7m"
            } else {
                "\x1b[0;2;7m"
            };
            out.push_str(style);
            erase(out, content_width);
            out.push_str(&prefix);
            name.paint(out, style);
            out.extend(std::iter::repeat_n(' ', gap));
            if suffix_total > 0 {
                out.push_str(&count_str);
                out.push(' ');
            }
            out.push_str("\x1b[0m");
        } else {
            out.push_str("\x1b[0m");
            erase(out, content_width);
            out.push_str("\x1b[0;2m");
            out.push_str(&prefix);
            out.push_str("\x1b[0;1m");
            name.paint(out, "\x1b[0;1m");
            out.push_str("\x1b[0;2m");
            out.extend(std::iter::repeat_n(' ', gap));
            if suffix_total > 0 {
                out.push_str(&count_str);
                out.push(' ');
            }
            out.push_str("\x1b[0m");
        }
    }

    fn paint_session_row(
        &self,
        out: &mut String,
        item: Item,
        indent: usize,
        content_width: u16,
        now: Instant,
    ) {
        let cw = usize::from(content_width);
        let idx = item.index();
        let s = &self.tiles[idx].session;
        let selected = self.selected_row(item);
        let active = self.focus == idx;
        let approval = s.approval.is_some();

        let (glyph, glyph_color) = session_glyph(s);
        let raw_name = s.alias.rsplit("::").next().unwrap_or(&s.alias);
        let tag = session_tag(s, self.locale);

        // Layout: indent + glyph(1) + " " + name + gap(>=1) + tag + " "
        let glyph_w = self.widths.of(glyph);
        let prefix_w = indent + glyph_w + 1;
        if prefix_w > cw {
            out.push_str(&fit_with(
                &format!("{}{glyph} ", " ".repeat(indent)),
                cw,
                self.widths,
            ));
            return;
        }
        let tag_w = self.widths.of(tag);
        let show_tag = !tag.is_empty() && cw > prefix_w + tag_w + 4;
        let right_reserve = if show_tag { tag_w + 2 } else { 1 };
        let name_budget = cw.saturating_sub(prefix_w + right_reserve);
        let arrival = self.sidebar.new_senators.get(senator_key(s));
        let name = reveal_name(
            raw_name,
            name_budget,
            self.widths,
            arrival.map(|&start| now.saturating_duration_since(start)),
        );
        let gap = if show_tag {
            cw.saturating_sub(prefix_w + name.width + tag_w + 1)
        } else {
            cw.saturating_sub(prefix_w + name.width)
        };

        if selected {
            let style = match (self.sidebar.focused && !self.sidebar.peeking(), approval) {
                (true, true) => "\x1b[0;1;7;33m",
                (true, false) => "\x1b[0;7m",
                (false, true) => "\x1b[0;2;7;33m",
                (false, false) => "\x1b[0;2;7m",
            };
            out.push_str(style);
            erase(out, content_width);
            out.extend(std::iter::repeat_n(' ', indent));
            out.push_str(glyph);
            out.push(' ');
            name.paint(out, style);
            out.extend(std::iter::repeat_n(' ', gap));
            if show_tag {
                if tag == "♛" {
                    out.push_str(GOLD);
                }
                out.push_str(tag);
                out.push(' ');
            }
            out.push_str("\x1b[0m");
        } else {
            out.push_str("\x1b[0m");
            erase(out, content_width);
            out.extend(std::iter::repeat_n(' ', indent));
            out.push_str(glyph_color);
            out.push_str(glyph);
            let name_style = if approval {
                "\x1b[0;1;33m"
            } else if active {
                "\x1b[0;1m"
            } else if s.state.dim() {
                "\x1b[0;2m"
            } else {
                "\x1b[0m"
            };
            out.push_str(name_style);
            out.push(' ');
            name.paint(out, name_style);
            if show_tag {
                out.push_str("\x1b[0;2m");
                out.extend(std::iter::repeat_n(' ', gap));
                if tag == "♛" {
                    out.push_str(GOLD);
                }
                out.push_str(tag);
                out.push(' ');
            } else {
                out.push_str("\x1b[0m");
                out.extend(std::iter::repeat_n(' ', gap));
            }
            out.push_str("\x1b[0m");
        }
    }
}

fn senator_key(session: &Session) -> &str {
    if session.primary.is_empty() {
        &session.key
    } else {
        &session.primary
    }
}

struct RevealedName {
    text: String,
    width: usize,
    widths: Widths,
    age: Option<Duration>,
}

fn reveal_name(text: &str, budget: usize, widths: Widths, age: Option<Duration>) -> RevealedName {
    let age = age.filter(|&age| age < SETTLE);
    let star = widths.of(" ✦");
    let reserve = if age.is_some() && budget > star {
        star
    } else {
        0
    };
    let text = truncate_ellipsis(text, budget - reserve, widths);
    let width = widths.of(&text) + reserve;
    RevealedName {
        text,
        width,
        widths,
        age,
    }
}

impl RevealedName {
    fn paint(&self, out: &mut String, style: &str) {
        let Some(age) = self.age else {
            out.push_str(&self.text);
            return;
        };
        let (visible, gradient_from) = if age < REVEAL {
            (
                (self.width * age.as_millis() as usize).div_ceil(REVEAL.as_millis() as usize),
                0,
            )
        } else {
            let settled = self.width * (age - REVEAL).as_millis() as usize
                / (SETTLE - REVEAL).as_millis() as usize;
            (self.width, settled)
        };
        let mut cols = 0;
        for ch in self.text.chars() {
            let w = self.widths.of(ch.encode_utf8(&mut [0; 4]));
            if cols + w > visible {
                break;
            }
            if cols >= gradient_from {
                let (r, g, b) = reveal_color(cols, self.widths.of(&self.text));
                let _ = write!(out, "\x1b[27;38;2;{r};{g};{b}m");
            }
            out.push(ch);
            cols += w;
        }
        let room = self.width.saturating_sub(cols);
        if age >= REVEAL && room >= self.widths.of(" ✦") {
            out.push_str(GOLD);
            out.push_str(" ✦");
            out.push_str(style);
            out.extend(std::iter::repeat_n(' ', room - self.widths.of(" ✦")));
        } else {
            out.push_str(style);
            out.extend(std::iter::repeat_n(' ', room));
        }
    }
}

fn reveal_color(col: usize, width: usize) -> (u8, u8, u8) {
    let stops = [[56, 189, 248], [168, 85, 247], [245, 158, 11]];
    let span = width.saturating_sub(1).max(1);
    let position = (col * 2).min(span * 2);
    let segment = usize::from(position >= span);
    let mix = position - segment * span;
    let [r, g, b] = std::array::from_fn(|i| {
        ((stops[segment][i] * (span - mix) + stops[segment + 1][i] * mix) / span) as u8
    });
    (r, g, b)
}

fn session_glyph(s: &Session) -> (&'static str, &'static str) {
    if s.approval.is_some() || s.attention_tier == crate::ipc::AttentionTier::NeedsYou {
        return ("!", "\x1b[0;1;33m");
    }
    if s.attention_tier == crate::ipc::AttentionTier::DoneUnread {
        return ("●", "\x1b[0;1;36m");
    }
    match s.state {
        State::Working => ("●", "\x1b[0;32m"),
        State::Running => ("●", "\x1b[0;34m"),
        State::Idle => ("○", "\x1b[0;2m"),
        State::Paused => ("◌", "\x1b[0;2m"),
        State::Stopped => ("·", "\x1b[0;2m"),
    }
}

fn session_tag(s: &Session, locale: Locale) -> &'static str {
    match s.state {
        State::Stopped | State::Paused => s.state.label(locale),
        _ if s.chair => "♛",
        _ if s.secretary && !s.pinned => locale.pick("秘书", "sec"),
        _ => "",
    }
}

fn truncate_ellipsis(text: &str, max_width: usize, widths: Widths) -> String {
    if max_width == 0 {
        return String::new();
    }
    let clean: String = text.chars().filter(|c| !c.is_control()).collect();
    if widths.of(&clean) <= max_width {
        return clean;
    }
    let ellipsis = if widths.of("…") <= max_width {
        "…"
    } else {
        "."
    };
    let target = max_width - widths.of(ellipsis);
    let mut out = String::new();
    let mut used = 0;
    for ch in clean.chars() {
        let w = widths.of(ch.encode_utf8(&mut [0; 4]));
        if used + w > target {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push_str(ellipsis);
    out
}

fn paint_lr(out: &mut String, left: &str, right: &str, width: usize, widths: Widths) {
    let rw = widths.of(right);
    if width > rw + 3 {
        let left_fit = truncate_ellipsis(left, width - rw - 2, widths);
        let lw = widths.of(&left_fit);
        let gap = width.saturating_sub(lw + rw + 1);
        out.push_str(&left_fit);
        out.extend(std::iter::repeat_n(' ', gap));
        out.push_str(right);
        out.push(' ');
    } else {
        out.push_str(&fit_with(left, width, widths));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::approvals::Decision;

    fn row(name: &str, committee: &str, state: State) -> Session {
        Session {
            key: name.into(),
            primary: name.into(),
            alias: name.into(),
            title: name.into(),
            committee: committee.into(),
            attention_tier: match state {
                State::Stopped | State::Paused => crate::ipc::AttentionTier::Inactive,
                State::Working => crate::ipc::AttentionTier::Working,
                _ => crate::ipc::AttentionTier::Idle,
            },
            state,
            tty: PathBuf::from(format!("/no-host/{name}/tty")),
            ..Session::default()
        }
    }

    fn viewer() -> Viewer {
        let mut v = Viewer::new(Mode::Grid, None);
        v.list(vec![
            Session {
                pinned: true,
                secretary: true,
                ..row("desk", "office", State::Stopped)
            },
            row("first", "build", State::Idle),
            row("second", "build", State::Paused),
            row("archived", "build", State::Stopped),
            Session {
                attached: true,
                ..row("peer", "review", State::Working)
            },
        ]);
        v.initial(Some("build"));
        v
    }
    #[tokio::test]
    async fn sidebar_orders_by_attention_then_oldest_in_tier() {
        use crate::ipc::AttentionTier::*;
        let mut v = Viewer::new(Mode::Grid, None);
        let inputs = [
            (Idle, None),
            (NeedsYou, Some(70)),
            (Inactive, None),
            (Working, Some(10)),
            (DoneUnread, Some(20)),
            (NeedsYou, Some(30)),
        ];
        v.list(
            inputs
                .iter()
                .enumerate()
                .map(|(i, &(tier, since))| Session {
                    attention_tier: tier,
                    attention_since: since,
                    ..row(&i.to_string(), "c", State::Running)
                })
                .collect(),
        );
        assert_eq!(v.sidebar.groups(&v.tiles)["c"], [5, 1, 4, 3, 0, 2]);
        assert!(v.paint(30, 120).contains("●"));
    }

    fn key(v: &mut Viewer, bytes: &[u8]) -> Option<Left> {
        v.input(&mut bytes.to_vec(), 30, 120).1
    }

    #[tokio::test]
    async fn pin_group_zoom_filter_and_sidebar_change_independently() {
        let mut v = viewer();
        assert_eq!(v.main_tiles(), [1, 2]);
        let grid = v.paint(30, 120);
        assert!(grid.contains("SECRETARY") && grid.contains("desk") && grid.contains("stopped"));
        assert!(grid.contains("peer") && grid.contains("●"));
        assert!(!grid.contains("attached"));
        assert!(!grid.contains("archived"));
        assert!(!grid.contains("peer working"));
        assert_eq!(*v.tiles[1].fit.as_ref().unwrap().borrow(), Some((28, 43)));
        key(&mut v, b"j");
        v.paint(30, 120);
        assert_eq!(v.main_tiles(), [1]);
        assert_eq!(*v.tiles[1].fit.as_ref().unwrap().borrow(), Some((28, 88)));
        key(&mut v, b"g");
        assert_eq!(v.main_tiles(), [1, 2]);
        key(&mut v, b"A");
        assert_eq!(v.main_tiles(), [1, 2, 3]);
        key(&mut v, b"A");
        assert_eq!(v.main_tiles(), [1, 2]);
        key(&mut v, b"h");
        assert!(v.sidebar.header);
        assert!(
            !v.sidebar
                .rows(&v.tiles)
                .iter()
                .any(|r| matches!(r, Item::Session(1)))
        );
        key(&mut v, b"l");
        assert!(
            v.sidebar
                .rows(&v.tiles)
                .iter()
                .any(|r| matches!(r, Item::Session(1)))
        );
        key(&mut v, b"b");
        assert!(!v.paint(30, 120).contains("SECRETARY"));
        assert_eq!(*v.tiles[1].fit.as_ref().unwrap().borrow(), Some((28, 59)));
        assert_eq!(Sidebar::default().width(70), 0);
        assert_eq!(Sidebar::default().width(120), 32);
        key(&mut v, b"s");
        assert_eq!(v.main_tiles(), [0]);
        assert!(
            matches!(key(&mut v,b"t\r"),Some(Left::Attach(s,_)) if s.pinned && s.state==State::Stopped)
        );
        assert!(matches!(key(&mut v,b"r"),Some(Left::Control(s,Action::Restore)) if s.pinned));
    }

    #[tokio::test]
    async fn sidebar_layout_aligns_hierarchy_glyphs_and_right_tags() {
        let mut v = Viewer::new(Mode::Grid, None);
        v.list(vec![
            Session {
                pinned: true,
                secretary: true,
                chair: true,
                ..row("secretary", "office", State::Running)
            },
            Session {
                chair: true,
                ..row(
                    "commons-knowledge",
                    "commons-remote-knowledge",
                    State::Running,
                )
            },
            Session {
                chair: true,
                ..row("release-maintainer", "ludo-ios-release", State::Idle)
            },
            Session {
                chair: true,
                ..row("main", "mobile-e2e", State::Working)
            },
            Session {
                chair: true,
                ..row("senate-main", "senate", State::Idle)
            },
        ]);
        v.sidebar.collapsed.insert("senate".into());
        v.initial(Some("mobile-e2e"));

        let mut parser = vt100::Parser::new(
            std::num::NonZeroU16::new(16).unwrap(),
            std::num::NonZeroU16::new(120).unwrap(),
            0,
        );
        let painted = v.paint(16, 120);
        assert!(painted.contains(&format!("{GOLD}♛")));
        parser.process(painted.as_bytes());
        let screen = parser.screen();
        let side = |r: u16| -> String {
            (0..32)
                .map(|c| {
                    let s = screen.cell(r, c).map_or("", |cell| cell.contents());
                    if s.is_empty() { " " } else { s }
                })
                .collect::<String>()
        };
        assert_eq!(side(0), " Senate                      5 │");
        assert_eq!(side(1), " SECRETARY                     │");
        assert_eq!(side(2), "  ● secretary               ♛  │");
        assert_eq!(side(3), "                               │");
        assert_eq!(side(4), " COMMITTEES                    │");
        assert_eq!(side(5), " ▾ commons-remote-knowledge  1 │");
        assert_eq!(side(6), "   ● commons-knowledge      ♛  │");
        assert_eq!(side(7), " ▾ ludo-ios-release          1 │");
        assert_eq!(side(8), "   ○ release-maintainer     ♛  │");
        assert_eq!(side(9), " ▾ mobile-e2e                1 │");
        assert_eq!(side(10), "   ● main                   ♛  │");
        assert_eq!(side(11), " ▸ senate                    1 │");
    }

    #[tokio::test]
    async fn secretary_peek_reveals_arrivals_and_respects_focus_and_expiry() {
        let mut v = Viewer::new(Mode::Grid, None);
        v.sidebar.visible = Some(false);
        v.sidebar.focused = false;
        let existing = row("existing", "alpha", State::Running);
        let newcomer = row("worker", "beta", State::Running);
        v.list(vec![existing.clone()]);
        let now = Instant::now();

        // Default-off, and merely opening the composer does not start work.
        v.sync(vec![existing.clone(), newcomer.clone()], 100, now);
        assert!(!v.sidebar.peeking());
        v.secretary_peek = true;
        v.open_secretary();
        v.sync(vec![existing.clone()], 100, now);
        v.sync(vec![existing.clone(), newcomer.clone()], 100, now);
        assert!(!v.sidebar.peeking());

        struct PendingSecretary;
        impl SecretaryBridge for PendingSecretary {
            fn ask(
                &self,
                _prompt: SecretaryPrompt,
                _updates: tokio::sync::mpsc::UnboundedSender<SecretaryUpdate>,
            ) -> SecretaryCall<'_> {
                Box::pin(std::future::pending())
            }

            fn open_session(&self) -> SecretaryCall<'_> {
                Box::pin(async { Ok(()) })
            }
        }
        v.list(vec![existing.clone()]);
        v.configure_secretary(SecretaryOptions {
            bridge: Some(Arc::new(PendingSecretary)),
            initial_secretary_prompt: Some("Set up a project".into()),
            secretary_peek: false,
        });
        v.sync(vec![existing.clone(), newcomer.clone()], 100, now);
        assert!(
            !v.sidebar.peeking(),
            "an active Secretary respects the opt-in"
        );

        v.secretary_peek = true;
        v.list(vec![existing.clone()]);
        v.sync(vec![existing, newcomer.clone()], 100, now);
        assert!(v.sidebar.peeking());
        assert!(!v.sidebar.focused);
        assert_eq!(
            v.sidebar.width(100),
            0,
            "a peek does not change tile geometry"
        );
        assert_eq!(v.sidebar.next_tick(now), Some(FRAME));
        assert!(v.sidebar.new_committees.contains_key("beta"));
        assert!(v.sidebar.new_senators.contains_key(senator_key(&newcomer)));
        let another = row("another", "beta", State::Running);
        v.sidebar
            .note_arrivals(&v.tiles, &[another], 100, now + Duration::from_secs(1));
        v.sidebar.expire(now + PEEK);
        assert!(v.sidebar.peeking(), "the most recent arrival extended it");
        v.sidebar.expire(now + PEEK + Duration::from_secs(1));
        assert!(!v.sidebar.peeking());
        assert_eq!(
            v.sidebar.next_tick(now + PEEK + Duration::from_secs(1)),
            None
        );
        v.sidebar
            .note_arrivals(&v.tiles[..1], &[newcomer], 100, now);
        v.sidebar_key(Key::Pane, 100, None, 1, 1);
        assert!(v.sidebar.focused);
        v.sidebar.expire(now + PEEK);
        assert_eq!(v.sidebar.width(100), 32, "focusing pins the sidebar");
    }

    #[test]
    fn arrival_reveal_progresses_by_display_columns_and_settles() {
        let widths = Widths::measured([1, 1, 1]);
        let draw = |age| {
            let name = reveal_name("新senator", 20, widths, Some(Duration::from_millis(age)));
            let mut out = String::new();
            name.paint(&mut out, "\x1b[0m");
            out
        };
        assert!(!draw(0).contains('新'));
        assert!(draw(250).contains("\x1b[27;38;2;56;189;248m新"));
        assert!(!draw(250).contains('r'));
        let settled = draw(500);
        assert!(settled.contains("\x1b[27;38;2;245;158;11mr"));
        assert!(settled.contains(" ✦"));
        assert_eq!(draw(700), "新senator");
        assert_eq!(reveal_color(4, 9), (168, 85, 247));
    }

    #[tokio::test]
    async fn prompts_hold_their_session_and_request_when_the_inventory_moves() {
        let mut v = viewer();
        v.tiles[1].session.approval = Some(Approval::Request {
            id: "42".into(),
            summary: "cargo fmt".into(),
        });
        key(&mut v, b"j");
        key(&mut v, b"x");
        assert!(v.paint(30, 120).contains("Stop first?"));
        assert!(key(&mut v, b"\r").is_none());
        assert!(v.prompt.is_none());
        assert!(matches!(key(&mut v,b"xy"),Some(Left::Control(s,Action::Stop)) if s.key=="first"));
        for (bytes, decision) in [
            (b"1", Decision::Allow),
            (b"2", Decision::AllowForSession),
            (b"d", Decision::Deny),
        ] {
            key(&mut v, b"a");
            assert!(v.paint(30, 120).contains("cargo fmt"));
            v.focus = 2;
            assert!(
                matches!(key(&mut v,bytes),Some(Left::Control(s,Action::Approve(d))) if s.key=="first" && d==decision)
            );
            v.focus = 1;
        }
        key(&mut v, b"a");
        assert!(key(&mut v, b"\x1b").is_none());
        assert!(v.prompt.is_none());
        key(&mut v, b"j");
        assert!(
            matches!(key(&mut v,b"r"),Some(Left::Control(s,Action::Restore)) if s.state==State::Paused)
        );
    }

    #[tokio::test]
    async fn finder_reveals_hidden_rows_and_groups_and_main_navigation_stays_in_group() {
        let mut v = viewer();
        key(&mut v, b"/archived\t");
        assert!(v.sidebar.all);
        assert_eq!(v.main_tiles(), [3]);
        key(&mut v, b"/review\r");
        assert!(v.sidebar.header);
        assert_eq!(v.main_tiles(), [4]);
        key(&mut v, b"gg");
        assert_eq!(v.focus, 0);
        v.initial(Some("build"));
        key(&mut v, b"\tl");
        assert_eq!(v.focus, 2);
        assert!(!v.sidebar.focused);
        key(&mut v, b"G");
        assert_eq!(v.focus, 3);
        key(&mut v, b"gg");
        assert_eq!(v.focus, 1);
        key(&mut v, b"\tG");
        assert_eq!(v.focus, 4);
        v.locale = Locale::Zh;
        key(&mut v, b"?");
        assert!(v.paint(30, 120).contains("折叠或展开"));
    }
}
