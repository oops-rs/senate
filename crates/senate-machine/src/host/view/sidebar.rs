//! Navigation uses the same session indices as the terminal mirrors. Group
//! rows point at their first member and never open a separate watch socket.
use super::*;
use std::collections::BTreeSet;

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

pub(super) struct Sidebar {
    pub all: bool,
    pub header: bool,
    pub zoom: bool,
    pub focused: bool,
    pub visible: Option<bool>,
    collapsed: BTreeSet<String>,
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
        }
    }
}

impl Sidebar {
    pub fn width(&self, cols: u16) -> u16 {
        if self.visible.unwrap_or(cols >= 92) {
            32.min(cols / 2)
        } else {
            0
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
        let sidebar_focus = shown && self.sidebar.focused;
        let repeats = count.unwrap_or(1);
        match key {
            Key::Sidebar => {
                self.sidebar.visible = Some(!shown);
                self.sidebar.focused = !shown;
            }
            Key::Pane => {
                if !shown {
                    self.sidebar.visible = Some(true);
                    self.sidebar.focused = true;
                } else {
                    self.sidebar.focused = !self.sidebar.focused;
                }
            }
            Key::Secretary => {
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
        let rows = self.sidebar.rows(&self.tiles);
        let pinned = rows
            .first()
            .copied()
            .filter(|r| self.tiles[r.index()].session.pinned);
        let groups = &rows[usize::from(pinned.is_some())..];
        let room = usize::from(height.saturating_sub(3));
        let selected = groups
            .iter()
            .position(|&r| self.selected_row(r))
            .unwrap_or(0);
        let start = (selected + 1).saturating_sub(room);
        for row in 0..height {
            let item = match row {
                1 => pinned,
                3.. => groups.get(start + usize::from(row - 3)).copied(),
                _ => None,
            };
            let (text, style) = match item {
                Some(item) => {
                    let s = &self.tiles[item.index()].session;
                    let text = match item {
                        Item::Header(_) => format!(
                            "{} {}",
                            if self.sidebar.collapsed.contains(&s.committee) {
                                "+"
                            } else {
                                "-"
                            },
                            if s.committee.is_empty() {
                                self.locale.pick("未绑定", "Unbound")
                            } else {
                                &s.committee
                            }
                        ),
                        Item::Session(_) => {
                            let name = s.alias.rsplit("::").next().unwrap_or(&s.alias);
                            let role = if s.chair {
                                self.locale.pick(" 主席", " chair")
                            } else if s.secretary && !s.pinned {
                                self.locale.pick(" 秘书", " sec")
                            } else {
                                ""
                            };
                            let status = s.state.label(self.locale);
                            let mark = match s.attention_tier {
                                crate::ipc::AttentionTier::DoneUnread => "●",
                                crate::ipc::AttentionTier::NeedsYou => "!",
                                _ if s.approval.is_some() => "!",
                                _ => " ",
                            };
                            let badges = format!("{status}{role}");
                            let name_width =
                                usize::from(width).saturating_sub(paint_width(&badges) + 4);
                            format!(" {mark}{} {badges}", fit(name, name_width).trim_end())
                        }
                    };
                    let style = match (
                        self.selected_row(item),
                        s.approval.is_some() && matches!(item, Item::Session(_)),
                    ) {
                        (true, true) => "\x1b[0;1;7;33m",
                        (true, false) => "\x1b[0;7m",
                        (false, true) => "\x1b[0;1;33m",
                        _ => "\x1b[0m",
                    };
                    (text, style)
                }
                None => (
                    match row {
                        0 => self.locale.pick("秘书", "Secretary").into(),
                        1 => self
                            .locale
                            .pick("  无托管会话", "  No hosted session")
                            .into(),
                        2 => format!("─ {}", self.locale.pick("委员会", "Committees")),
                        _ => String::new(),
                    },
                    "\x1b[0;2m",
                ),
            };
            let content_width = width - 1;
            let out = frame.region(row, 0);
            out.push_str(style);
            erase(out, content_width);
            out.push_str(&fit_with(&text, usize::from(content_width), self.widths));
            out.push_str("\x1b[0m");
            let border = frame.region(row, content_width);
            border.push_str("\x1b[0;2m│\x1b[0m");
        }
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
        assert!(grid.contains("Secretary") && grid.contains("desk stopped"));
        assert!(grid.contains("peer working"));
        assert!(!grid.contains("attached"));
        assert!(!grid.contains("archived"));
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
        assert!(!v.paint(30, 120).contains("Secretary"));
        assert_eq!(*v.tiles[1].fit.as_ref().unwrap().borrow(), Some((28, 59)));
        assert_eq!(Sidebar::default().width(70), 0);
        assert_eq!(Sidebar::default().width(120), 32);
        key(&mut v, b"s");
        assert_eq!(v.main_tiles(), [0]);
        assert!(
            matches!(key(&mut v,b"\r"),Some(Left::Attach(s,_)) if s.pinned && s.state==State::Stopped)
        );
        assert!(matches!(key(&mut v,b"r"),Some(Left::Control(s,Action::Restore)) if s.pinned));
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
