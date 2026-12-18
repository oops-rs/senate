//! Shared room transcript and the seat information used in the sidebar.

use std::cell::RefCell;

use senate_core::alias::{CommitteeAliases, KnownAliases};
use senate_core::conference::{ConferenceState, InvitedSeat, Stance};
use senate_core::{Address, ConferenceDetail, ConferenceId, ConferenceSummary, SeatStatus};
use senate_markdown::{Color, Terminal};

use crate::conference_author::{ConferenceAuthor, conference_author};

use super::{
    Frame, Locale, Rect, Session, Widths, erase, fit_with, paint_note, timeline::clip_ansi,
};

#[derive(Default)]
pub(super) struct Conferences {
    pub summaries: Vec<ConferenceSummary>,
    pub room: Option<Room>,
    /// Draw the room without colour (`NO_COLOR`, `TERM=dumb`): emphasis
    /// stays bold, dim and underlined, and authors are told apart by name.
    pub monochrome: bool,
}

/// Whether this terminal asks for no colour: `NO_COLOR` set and not
/// empty, or `TERM=dumb`.
pub(super) fn monochrome_env() -> bool {
    std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty())
        || std::env::var_os("TERM").is_some_and(|value| value == "dumb")
}

/// The aliases the viewer knows from its own session list: a session whose
/// name is `committee::alias` is `alias` on `committee`. The same names its
/// sidebar shows.
pub(super) fn known_aliases<'a>(sessions: impl IntoIterator<Item = &'a Session>) -> KnownAliases {
    let mut table = CommitteeAliases::new();
    for session in sessions {
        let Some((committee, alias)) = session.alias.split_once("::") else {
            continue;
        };
        if let (Ok(committee), Ok(alias), Ok(primary)) =
            (committee.parse(), alias.parse(), session.primary.parse())
            && alias != primary
        {
            // Two sessions claiming one alias: the first listed keeps it.
            let _ = table.set(&committee, alias, primary);
        }
    }
    KnownAliases::Scoped(table)
}

/// What a room's lines depend on besides its events: redrawn when any changes.
#[derive(Clone, PartialEq)]
pub(super) struct Look {
    pub cols: u16,
    pub monochrome: bool,
    pub aliases: KnownAliases,
}

/// The eight tones an author can take, as 256-colour indexes chosen to read
/// on dark and light backgrounds alike; the same eight the app's
/// conversation page gives a sender (`senderTone`).
const TONES: [u8; crate::conference_author::TONES as usize] = [33, 135, 37, 178, 205, 35, 105, 208];

impl Conferences {
    pub fn visible(&self, all: bool) -> impl Iterator<Item = (usize, &ConferenceSummary)> {
        self.summaries
            .iter()
            .enumerate()
            .filter(move |(_, summary)| all || summary.state != ConferenceState::Adjourned)
    }

    pub fn selected(&self) -> Option<&ConferenceSummary> {
        let room = self.room.as_ref()?;
        self.summaries.iter().find(|summary| summary.id == room.id)
    }

    pub fn ephemeral(&self, session: &Session) -> bool {
        self.summaries.iter().any(|summary| {
            summary.seats.iter().any(|seat| {
                matches!(
                    seat.status,
                    SeatStatus::Seated {
                        ephemeral: true,
                        ..
                    }
                ) && matches_delegate(seat, session)
            })
        })
    }
}

pub(super) fn matches_delegate(seat: &InvitedSeat, session: &Session) -> bool {
    matches!(
        &seat.status,
        SeatStatus::Seated {
            participant: Address::Senator(name),
            delegated_by,
            ephemeral,
        } if (delegated_by.is_some() || *ephemeral) && name.as_str() == session.primary
    )
}

pub(super) fn is_delegate(seat: &InvitedSeat) -> bool {
    matches!(
        seat.status,
        SeatStatus::Seated {
            delegated_by: Some(_),
            ..
        } | SeatStatus::Seated {
            ephemeral: true,
            ..
        }
    )
}

pub(super) fn seat_name(seat: &InvitedSeat) -> String {
    seat.committee
        .as_ref()
        .or_else(|| seat.target.committee())
        .map_or_else(|| seat.target.to_string(), ToString::to_string)
}

pub(super) fn stance(summary: &ConferenceSummary, seat: &InvitedSeat) -> &'static str {
    let row = summary
        .signoffs
        .iter()
        .find(|row| row.target == seat.target);
    let current = row
        .and_then(|row| row.current.as_ref())
        .or_else(|| seat.signoffs.last());
    match current.map(|signoff| signoff.stance) {
        Some(Stance::Approve) => "✓",
        Some(Stance::Concern) => "!",
        Some(Stance::Abstain) => "–",
        None if row.is_some_and(|row| row.overdue) => "!",
        None => "◌",
    }
}

pub(super) struct Room {
    pub id: ConferenceId,
    detail: Option<ConferenceDetail>,
    transcript: RefCell<Transcript>,
}

#[derive(Default)]
struct Transcript {
    cache: Option<(Look, Vec<String>)>,
    offset: usize,
    max_offset: usize,
}

impl Room {
    pub fn new(id: ConferenceId) -> Self {
        Self {
            id,
            detail: None,
            transcript: RefCell::default(),
        }
    }

    pub fn update(&mut self, detail: ConferenceDetail) {
        if self.id == detail.summary.id && self.detail.as_ref() != Some(&detail) {
            self.detail = Some(detail);
            self.transcript.get_mut().cache = None;
        }
    }

    /// The last message's text as written: what `y` copies.
    pub fn last_body(&self) -> Option<&str> {
        self.detail
            .as_ref()?
            .events
            .last()
            .map(|event| event.body.as_str())
    }

    pub fn scroll(&self, delta: isize) -> bool {
        let mut transcript = self.transcript.borrow_mut();
        let before = transcript.offset;
        transcript.offset = before
            .saturating_add_signed(delta)
            .min(transcript.max_offset);
        before != transcript.offset
    }

    pub fn paint(
        &self,
        summary: &ConferenceSummary,
        frame: &mut Frame,
        area: Rect,
        look: Look,
        locale: Locale,
        widths: Widths,
    ) {
        let width = usize::from(area.cols);
        if width == 0 {
            return;
        }
        let state = match summary.state {
            ConferenceState::Convening => "convening",
            ConferenceState::InSession => "in_session",
            ConferenceState::Adjourned => "adjourned",
        };
        let seats = summary
            .seats
            .iter()
            .map(|seat| format!("{} {}", stance(summary, seat), seat_name(seat)))
            .collect::<Vec<_>>()
            .join(" · ");

        let mut transcript = self.transcript.borrow_mut();
        if transcript
            .cache
            .as_ref()
            .is_none_or(|(cached, _)| *cached != look)
        {
            let lines = self.lines(width, &look, widths, locale);
            transcript.cache = Some((look, lines));
        }
        let body_rows = usize::from(area.rows.saturating_sub(2));
        let len = transcript
            .cache
            .as_ref()
            .map_or(0, |(_, lines)| lines.len());
        transcript.max_offset = len.saturating_sub(body_rows);
        transcript.offset = transcript.offset.min(transcript.max_offset);
        let end = len - transcript.offset;
        let start = end.saturating_sub(body_rows);
        let lines = &transcript.cache.as_ref().expect("rendered above").1[start..end];
        for row in 0..area.rows {
            if lines.is_empty() && row == 2 {
                let note = if self.detail.is_some() {
                    locale.pick("等待消息…", "Waiting for messages…")
                } else {
                    locale.pick("正在读取会议…", "Reading conference…")
                };
                paint_note(
                    frame,
                    Rect {
                        row: area.row + row,
                        rows: area.rows - row,
                        ..area
                    },
                    note,
                );
                break;
            }
            let out = frame.region(area.row + row, area.col);
            out.push_str("\x1b[0m");
            erase(out, area.cols);
            match row {
                0 => {
                    out.push_str("\x1b[1m");
                    out.push_str(&right_aligned(&summary.topic, state, width, widths));
                }
                1 => {
                    out.push_str("\x1b[2m");
                    out.push_str(&fit_with(&seats, width, widths));
                }
                _ => {
                    if let Some(line) = lines.get(usize::from(row - 2)) {
                        out.push_str(line);
                    }
                }
            }
            out.push_str("\x1b[0m");
        }
    }

    fn lines(&self, width: usize, look: &Look, widths: Widths, locale: Locale) -> Vec<String> {
        let Some(detail) = &self.detail else {
            return Vec::new();
        };
        let color = if look.monochrome {
            Color::None
        } else {
            Color::Ansi256
        };
        let mut lines = Vec::new();
        for event in &detail.events {
            if !lines.is_empty() {
                lines.push(format!(
                    "\x1b[2m{}\x1b[0m",
                    "─".repeat(width / widths.of("─").max(1))
                ));
            }
            let author = conference_author(event, &detail.summary, Some(&look.aliases), locale);
            let time = event
                .ts
                .with_timezone(&chrono::Local)
                .format("%H:%M")
                .to_string();
            lines.push(author_line(
                &author,
                &time,
                look.monochrome,
                width,
                widths,
                locale,
            ));
            append_markdown(&mut lines, &event.body, color, width, widths);
        }
        if detail.summary.state == ConferenceState::Adjourned
            && let Some(report) = &detail.summary.report
        {
            lines.push(String::new());
            let title = locale.pick("决策记录 / 报告", "Decision Record / Report");
            let heading = detail.summary.decision_record.as_ref().map_or_else(
                || title.to_owned(),
                |record| format!("{title} · {} #{}", record.committee, record.record_seq),
            );
            lines.push(format!(
                "\x1b[1m{}\x1b[0m",
                fit_with(&heading, width, widths)
            ));
            append_markdown(&mut lines, &report.summary, color, width, widths);
            for decision in &report.decisions {
                append_markdown(&mut lines, &format!("- {decision}"), color, width, widths);
            }
            for item in &report.action_items {
                let owner = item
                    .owner
                    .as_ref()
                    .map(ToString::to_string)
                    .or_else(|| item.committee.as_ref().map(ToString::to_string));
                let action = locale.pick("行动项", "Action");
                let description = owner.map_or_else(
                    || format!("**{action}** · {}", item.description),
                    |owner| format!("**{action}** · {owner} · {}", item.description),
                );
                append_markdown(&mut lines, &description, color, width, widths);
            }
        }
        lines
    }
}

/// A message's author line: the author in its tone (bold alone without
/// colour), its role dim, the full id dim when no alias names it, and the
/// time at the right. What does not fit is cut from the right of the
/// author side; the time stays.
fn author_line(
    author: &ConferenceAuthor,
    time: &str,
    monochrome: bool,
    width: usize,
    widths: Widths,
    locale: Locale,
) -> String {
    let time_width = widths.of(time);
    let (budget, time) = if time_width + 1 >= width {
        (width, "")
    } else {
        (width - time_width - 1, time)
    };
    let tone = match author.tone {
        Some(tone) if !monochrome => format!("\x1b[0;1;38;5;{}m", TONES[usize::from(tone)]),
        _ => "\x1b[0;1m".to_owned(),
    };
    let role = author
        .role
        .as_ref()
        .map(|role| crate::person::role(locale, "", role));
    let id = author
        .id
        .as_ref()
        .filter(|_| !author.aliased)
        .map(|id| format!(" · {id}"));
    let mut out = String::new();
    let mut used = 0;
    for (style, text) in [
        (tone.as_str(), Some(author.label.as_str())),
        ("\x1b[0;2m", role.as_deref()),
        ("\x1b[0;2m", id.as_deref()),
    ] {
        let Some(text) = text else { continue };
        let fitted = super::truncate_ellipsis(text, budget - used, widths);
        used += widths.of(&fitted);
        out.push_str(style);
        out.push_str(&fitted);
        if used >= budget {
            break;
        }
    }
    out.push_str("\x1b[0m");
    out.extend(std::iter::repeat_n(' ', budget - used));
    if !time.is_empty() {
        out.push_str("\x1b[0;1m ");
        out.push_str(time);
    }
    out.push_str("\x1b[0m");
    out
}

fn append_markdown(
    lines: &mut Vec<String>,
    text: &str,
    color: Color,
    width: usize,
    widths: Widths,
) {
    // Only the renderer's own escapes reach the terminal: a body's are text.
    let text: String = text
        .chars()
        .filter(|&ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
        .collect();
    let rendered = crate::format::markdown_for(Terminal::new(width, color), &text);
    lines.extend(rendered.lines().map(|line| clip_ansi(line, width, widths)));
}

fn right_aligned(left: &str, right: &str, width: usize, widths: Widths) -> String {
    let right_width = widths.of(right);
    if right_width + 1 >= width {
        return fit_with(left, width, widths);
    }
    format!(
        "{} {right}",
        fit_with(left, width - right_width - 1, widths)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::view::{Mode, RenderMode, State, Viewer};
    use senate_core::conference::Signoff;
    use senate_core::{ConferenceList, ConferenceReport, Event, EventId, FloorState, Kind};
    use std::num::NonZeroU16;
    use std::sync::Arc;
    use tokio::sync::mpsc;

    fn summary(topic: &str, state: ConferenceState) -> ConferenceSummary {
        let now = chrono::Utc::now();
        let seats: Vec<_> = [
            ("senate", Some(Stance::Approve)),
            ("commons", None),
            ("ops", Some(Stance::Concern)),
        ]
        .into_iter()
        .map(|(committee, stance)| {
            let participant = format!("senator::{committee}-delegate")
                .parse::<Address>()
                .unwrap();
            InvitedSeat {
                target: format!("{committee}::chair").parse().unwrap(),
                committee: Some(committee.parse().unwrap()),
                status: SeatStatus::Seated {
                    participant: participant.clone(),
                    delegated_by: Some(Address::Chair),
                    ephemeral: true,
                },
                signoffs: stance
                    .into_iter()
                    .map(|stance| Signoff {
                        stance,
                        by: participant.clone(),
                        updated_at: now,
                        note: None,
                    })
                    .collect(),
            }
        })
        .collect();
        serde_json::from_value(serde_json::json!({
            "id": ConferenceId::fresh(), "topic": topic, "state": state, "seats": seats,
            "convener": Address::Speaker, "floor": FloorState::default(), "origin": "senate",
            "created_at": now, "adjourned_at": (state == ConferenceState::Adjourned).then_some(now),
        }))
        .unwrap()
    }

    fn event(summary: &ConferenceSummary, seq: u64, from: Address, body: String) -> Event {
        Event {
            seq: senate_core::Seq(seq),
            committee: summary.id.as_committee_id(),
            id: EventId::new(),
            ts: summary.created_at,
            kind: Kind::Note,
            from,
            to: Vec::new(),
            thread: None,
            on_behalf_of: None,
            source: None,
            body,
            refs: None,
            mirror: None,
            meta: Default::default(),
        }
    }

    fn input(viewer: &mut Viewer, bytes: &[u8], rows: u16, cols: u16) {
        assert!(viewer.input(&mut bytes.to_vec(), rows, cols).1.is_none());
    }

    fn session(name: &str, committee: &str, state: State) -> Session {
        Session {
            key: name.into(),
            primary: name.into(),
            title: name.into(),
            alias: format!("{committee}::{name}"),
            committee: committee.into(),
            state,
            ..Session::default()
        }
    }

    #[tokio::test]
    async fn sidebar_seats_use_live_color_inverse_selection_and_archive_filter() {
        let mut viewer = Viewer::new(Mode::Grid, None);
        viewer.list(vec![
            session("lead", "senate", State::Running),
            session("senate-delegate", "senate", State::Working),
            session("commons-delegate", "commons", State::Idle),
            session("ops-delegate", "ops", State::Stopped),
        ]);
        let ended = summary("Previous review", ConferenceState::Adjourned);
        let active = summary("Orca audit", ConferenceState::InSession);
        let id = active.id.clone();
        viewer.update_conferences(
            Some(ConferenceList {
                conferences: vec![ended, active],
            }),
            None,
        );
        let painted = viewer.paint(18, 120);
        assert!(painted.find("CONFERENCES").unwrap() < painted.find("COMMITTEES").unwrap());
        let mut parsed = vt100::Parser::new(
            NonZeroU16::new(18).unwrap(),
            NonZeroU16::new(120).unwrap(),
            0,
        );
        parsed.process(painted.as_bytes());
        let rows = parsed.screen().rows(0, 31).collect::<Vec<_>>();
        assert!(rows[5].contains("▾ Orca audit"));
        assert!(rows[5].trim_end().ends_with("3/3"));
        for (row, (name, stance)) in
            rows[6..9]
                .iter()
                .zip([("senate", "✓"), ("commons", "◌"), ("ops", "!")])
        {
            assert!(
                row.trim_start().starts_with(&format!("↳ {name}")),
                "{row:?}"
            );
            assert!(row.trim_end().ends_with(stance), "{row:?}");
            assert!(!row.contains('●'));
        }
        assert!(!rows.join("\n").contains("-delegate"));
        assert!(!rows[10..].join("\n").contains("commons"));
        assert!(!rows[10..].join("\n").contains("ops"));
        assert!(!painted.contains("Previous review"));
        assert!(painted.contains("\x1b[0;32m↳"));

        input(&mut viewer, b"\x1b[<0;3;6M\x1b[<0;3;6m", 18, 120);
        assert_eq!(viewer.conferences.selected().unwrap().id, id);
        viewer.render_mode = RenderMode::Terminal;
        input(&mut viewer, b"j", 18, 120);
        assert_eq!(
            viewer.tiles[viewer.focus].session.primary,
            "senate-delegate"
        );
        assert_eq!(viewer.render_mode, RenderMode::Chat);
        parsed.process(viewer.paint(18, 120).as_bytes());
        for col in 0..31 {
            assert!(
                parsed.screen().cell(6, col).unwrap().inverse(),
                "column {col}"
            );
        }
        input(&mut viewer, b"\x1b[<0;5;8M\x1b[<0;5;8m", 18, 120);
        assert_eq!(
            viewer.tiles[viewer.focus].session.primary,
            "commons-delegate"
        );
        input(&mut viewer, b"A", 18, 120);
        assert!(viewer.paint(18, 120).contains("Previous review"));
        input(&mut viewer, b"A", 18, 120);
        viewer.locale = Locale::Zh;
        let painted = viewer.paint(18, 120);
        assert!(painted.contains("联席会议"));
        assert!(!painted.contains("Previous review"));
    }

    #[test]
    fn footer_shows_room_shortcuts_only_with_room_focus_and_post_only_when_live() {
        use crate::host::view::tests::shows;

        let mut viewer = Viewer::new(Mode::Grid, None);
        viewer.widths = Widths::measured([1, 1, 1]);
        let live = summary("Planning", ConferenceState::InSession);
        viewer.conferences.room = Some(Room::new(live.id.clone()));
        viewer.conferences.summaries = vec![live];
        let footer = |viewer: &Viewer| {
            shows(24, 120, &viewer.paint(24, 120))
                .screen()
                .rows(0, 120)
                .last()
                .unwrap()
        };
        for locale in [Locale::En, Locale::Zh] {
            viewer.locale = locale;
            viewer.conferences.summaries[0].state = ConferenceState::InSession;
            viewer.sidebar.focused = true;
            let scroll = locale.pick("↑↓ 滚动", "↑↓ scroll");
            let post = locale.pick("i 发言", "i post");
            assert!(!footer(&viewer).contains(scroll));
            input(&mut viewer, b"\t", 24, 120);
            let row = footer(&viewer);
            assert!(row.contains(scroll) && row.contains(post), "{row:?}");
            viewer.conferences.summaries[0].state = ConferenceState::Adjourned;
            let row = footer(&viewer);
            assert!(row.contains(scroll) && !row.contains(post), "{row:?}");
        }
    }

    #[test]
    fn room_scrolls_through_participants_and_finishes_on_the_adjourned_report() {
        let mut summary = summary("Orca audit", ConferenceState::Adjourned);
        summary.report = Some(ConferenceReport {
            summary: "**Accepted with follow-up**".into(),
            decisions: vec!["Keep the gateway small".into()],
            action_items: vec![],
        });
        let events = (1..=12)
            .map(|seq| {
                event(
                    &summary,
                    seq,
                    if seq % 2 == 0 {
                        Address::Speaker
                    } else {
                        "senator::senate-delegate".parse().unwrap()
                    },
                    format!("**Message {seq:02}**"),
                )
            })
            .collect();
        let mut viewer = Viewer::new(Mode::Grid, None);
        viewer.sidebar.all = true;
        viewer.update_conferences(
            Some(ConferenceList {
                conferences: vec![summary.clone()],
            }),
            Some(ConferenceDetail {
                summary: summary.clone(),
                events,
            }),
        );
        let live = viewer.paint(10, 80);
        assert!(live.contains("Orca audit") && live.contains("adjourned"));
        assert!(live.contains("✓ senate · ◌ commons · ! ops"));
        assert!(
            live.contains("Decision Record / Report") && live.contains("Accepted with follow-up")
        );
        assert!(live.contains("Keep the gateway small") && !live.contains("Message 01"));
        assert!(!live.contains("48;2;"));

        input(&mut viewer, b"\x1b[5~", 10, 80);
        let up_page = viewer.paint(10, 80);
        assert!(up_page.contains("Message 10") && !up_page.contains("Accepted with follow-up"));
        input(&mut viewer, b"k", 10, 80);
        let up_line = viewer.paint(10, 80);
        assert!(up_line.contains("Message 09") && !up_line.contains("Message 12"));
        input(&mut viewer, b"\x1b[<65;3;3M", 10, 80);
        assert_eq!(up_page, viewer.paint(10, 80));
        input(&mut viewer, b"\x1b[6~", 10, 80);
        assert_eq!(live, viewer.paint(10, 80));
        input(&mut viewer, b"\x1b[A", 10, 80);
        let scrolled = viewer.paint(10, 80);
        assert!(scrolled.contains("Message 12"));
        let time = summary
            .created_at
            .with_timezone(&chrono::Local)
            .format("%H:%M")
            .to_string();
        let mut parsed = vt100::Parser::new(
            NonZeroU16::new(10).unwrap(),
            NonZeroU16::new(80).unwrap(),
            0,
        );
        parsed.process(scrolled.as_bytes());
        assert!(parsed.screen().rows(75, 5).any(|row| row == time));
        input(&mut viewer, b"i", 10, 80);
        assert!(!viewer.secretary.expanded);
        input(&mut viewer, b"A", 10, 80);
        assert!(viewer.conferences.selected().is_none());
    }

    struct ConferencePost(mpsc::UnboundedSender<(ConferenceId, String)>);

    impl super::super::SecretaryBridge for ConferencePost {
        fn ask(
            &self,
            _: super::super::SecretaryPrompt,
            _: mpsc::UnboundedSender<super::super::SecretaryUpdate>,
        ) -> super::super::SecretaryCall<'_> {
            panic!("the overlay must post directly to a conference")
        }

        fn open_session(&self) -> super::super::SecretaryCall<'_> {
            panic!("posting must keep the viewer open")
        }

        fn post_conference(
            &self,
            id: ConferenceId,
            body: String,
        ) -> super::super::SecretaryCall<'_> {
            Box::pin(async move { Ok(self.0.send((id, body))?) })
        }
    }

    #[tokio::test]
    async fn both_interjection_keys_open_the_three_line_overlay_and_post_to_the_room() {
        let mut viewer = Viewer::new(Mode::Grid, None);
        let summary = summary("Orca audit", ConferenceState::InSession);
        let id = summary.id.clone();
        let (send, mut posts) = mpsc::unbounded_channel();
        viewer.secretary.bridge = Some(Arc::new(ConferencePost(send)));
        viewer.update_conferences(
            Some(ConferenceList {
                conferences: vec![summary],
            }),
            None,
        );
        for key in [b"i", b"\r"] {
            input(&mut viewer, key, 18, 120);
            let frame = viewer.compose(18, 120);
            assert!(viewer.secretary.expanded);
            let cursor = frame.cursor.unwrap();
            assert_eq!(cursor.0, 15);
            let painted = viewer.paint(18, 120);
            assert!(painted.contains("↳ Orca audit"));
            assert!(!painted.contains("48;2;"));
            input(&mut viewer, b"Please clarify\r", 18, 120);
            viewer.secretary.receive(Locale::En).await;
            assert_eq!(
                posts.try_recv().unwrap(),
                (id.clone(), "Please clarify".into())
            );
            assert!(!viewer.secretary.expanded);
        }
        input(&mut viewer, b"\x0b", 18, 120);
        assert!(viewer.secretary.expanded);
        let frame = viewer.compose(18, 120);
        assert!(
            !frame.regions[frame.overlay.unwrap()]
                .1
                .contains("↳ Orca audit")
        );
        assert!(frame.regions.last().unwrap().1.contains("[1] ↳ Orca audit"));

        input(&mut viewer, b"\x1b", 18, 120);
        drop(posts);
        input(&mut viewer, b"iRetry this post\r", 18, 120);
        viewer.secretary.receive(Locale::En).await;
        assert!(viewer.secretary.expanded);
        let failed = viewer.paint(18, 120);
        assert!(failed.contains("Retry this post"));
        assert!(failed.contains("channel closed"));
    }

    // ── Author labels and Markdown in the room ──────────────────────────

    const COMMONS: &str = "claude-5506523e-1ad2-4d3b-a28e-4422ace71a7b";
    const SENATE: &str = "claude-fb03577a-2a02-428d-9c7f-56c55f837cb1";
    const NEXT: &str = "codex-9f9f9f9f-0000-4000-8000-000000000000";

    fn chair_seat(committee: &str, holder: &str) -> InvitedSeat {
        InvitedSeat {
            target: format!("{committee}::chair").parse().unwrap(),
            committee: Some(committee.parse().unwrap()),
            status: SeatStatus::Seated {
                participant: format!("senator::{holder}").parse().unwrap(),
                delegated_by: None,
                ephemeral: false,
            },
            signoffs: Vec::new(),
        }
    }

    /// A room seating `seats` with `bodies` said in it, open in a viewer
    /// whose sessions are `sessions` (`(committee, alias, primary)`).
    fn room(
        seats: Vec<InvitedSeat>,
        bodies: &[(&str, &str)],
        sessions: &[(&str, &str, &str)],
        state: ConferenceState,
    ) -> Viewer {
        let mut summary = summary("Conference fixes", state);
        summary.seats = seats;
        summary.signoffs.clear();
        let events = bodies
            .iter()
            .enumerate()
            .map(|(i, (from, body))| {
                event(
                    &summary,
                    i as u64 + 1,
                    from.parse().unwrap(),
                    (*body).to_owned(),
                )
            })
            .collect();
        let mut viewer = Viewer::new(Mode::Grid, None);
        viewer.widths = Widths::measured([1, 1, 1]);
        viewer.conferences.monochrome = false;
        viewer.sidebar.all = true;
        viewer.tiles = sessions
            .iter()
            .map(|(committee, alias, primary)| {
                let mut tile =
                    crate::host::view::tests::tile(&format!("{committee}::{alias}"), "", false);
                tile.session.primary = (*primary).into();
                tile.session.committee = (*committee).into();
                tile
            })
            .collect();
        viewer.conferences.room = Some(Room::new(summary.id.clone()));
        viewer.update_conferences(
            Some(ConferenceList {
                conferences: vec![summary.clone()],
            }),
            Some(ConferenceDetail { summary, events }),
        );
        viewer.sidebar.focused = false;
        viewer
    }

    /// The room's part of the screen as text, the clock masked.
    fn room_text(viewer: &Viewer, rows: u16, cols: u16) -> String {
        let painted = viewer.paint(rows, cols);
        let side = viewer.sidebar_width(cols);
        let time = viewer
            .conferences
            .selected()
            .unwrap()
            .created_at
            .with_timezone(&chrono::Local)
            .format("%H:%M")
            .to_string();
        crate::host::view::tests::shows(rows, cols, &painted)
            .screen()
            .rows(side, cols - side)
            .take(usize::from(rows - 1))
            .map(|row| row.replace(&time, "HH:MM").trim_end().to_owned())
            .collect::<Vec<_>>()
            .join("\n")
            .trim_end()
            .to_owned()
    }

    /// The room's escapes, without the sidebar's: what its own rows wrote.
    fn room_bytes(viewer: &Viewer, rows: u16, cols: u16) -> String {
        let side = viewer.sidebar_width(cols);
        viewer
            .compose(rows, cols)
            .regions
            .iter()
            .filter(|((_, col), _)| *col == side)
            .map(|(_, text)| text.as_str())
            .collect()
    }

    /// Every SGR sequence in `bytes` that sets a colour (30–38, 40–48,
    /// 90–97, 100–107): what a monochrome terminal must never be sent.
    fn colours(bytes: &str) -> Vec<String> {
        let mut found = Vec::new();
        for sgr in bytes.split("\x1b[").skip(1) {
            let Some(end) = sgr.find(|c: char| !(c.is_ascii_digit() || c == ';')) else {
                continue;
            };
            if !sgr[end..].starts_with('m') {
                continue;
            }
            if sgr[..end].split(';').any(|p| {
                matches!(
                    p.parse::<u16>(),
                    Ok(30..=38 | 40..=48 | 90..=97 | 100..=107)
                )
            }) {
                found.push(sgr[..=end].to_owned());
            }
        }
        found
    }

    const REPORT: &str = "## Findings\n\nThe gateway **must** stay small; see `senate-ipc`.\n\n\
        - one\n- two\n\n> quoted\n\n| seat | stance |\n|---|---|\n| commons | approve |\n\n\
        ```rust\nlet n = 1;\n```";

    fn chairs() -> Viewer {
        room(
            vec![chair_seat("senate", SENATE), chair_seat("commons", COMMONS)],
            &[
                (
                    &format!("senator::{SENATE}"),
                    "Opening: **scope** is `conf-render`.",
                ),
                (&format!("senator::{COMMONS}"), REPORT),
                ("speaker", "Noted."),
            ],
            &[("senate", "main", SENATE), ("commons", "main", COMMONS)],
            ConferenceState::InSession,
        )
    }

    #[tokio::test]
    async fn authors_are_their_seats_alias_and_role_in_a_stable_tone() {
        let viewer = chairs();
        let text = room_text(&viewer, 30, 100);
        let expected = "\
Conference fixes                                          in_session
◌ senate · ◌ commons
senate::main (chair)                                           HH:MM
Opening: scope is conf-render.
────────────────────────────────────────────────────────────────────
commons::main (chair)                                          HH:MM
Findings

The gateway must stay small; see senate-ipc.

• one
• two

│ quoted

│ seat    │ stance  │
├─────────┼─────────┤
│ commons │ approve │

  let n = 1;
────────────────────────────────────────────────────────────────────
[speaker]                                                      HH:MM
Noted.";
        println!("--- colour, 100 cols ---\n{text}");
        assert_eq!(text, expected);
        let bytes = room_bytes(&viewer, 30, 100);
        let tone = |label: &str| {
            format!(
                "\x1b[0;1;38;5;{}m{label}",
                TONES[usize::from(crate::conference_author::tone(label))]
            )
        };
        assert!(bytes.contains(&tone("senate::main")), "{bytes:?}");
        assert!(bytes.contains(&tone("commons::main")), "{bytes:?}");
        // The Speaker keeps its own rendering: bold, no tone.
        assert!(bytes.contains("\x1b[0;1m[speaker]"), "{bytes:?}");
        // The body is Markdown in colour: more than the authors' tones.
        assert!(colours(&bytes).len() > 3, "{bytes:?}");
        assert!(!bytes.contains(COMMONS) && !bytes.contains("claude-5506523e"));
    }

    #[tokio::test]
    async fn monochrome_lays_out_the_same_text_without_colour() {
        let mut viewer = chairs();
        let coloured = room_text(&viewer, 30, 100);
        viewer.conferences.monochrome = true;
        let mono = room_text(&viewer, 30, 100);
        println!("--- monochrome, 100 cols ---\n{mono}");
        // Without colour a heading keeps its marker; nothing else moves.
        assert_eq!(mono.replace("## Findings", "Findings"), coloured);
        assert!(mono.contains("\n## Findings\n"), "{mono}");
        let bytes = room_bytes(&viewer, 30, 100);
        assert_eq!(colours(&bytes), Vec::<String>::new(), "{bytes:?}");
        // Emphasis survives: bold author lines and bold Markdown.
        assert!(bytes.contains("\x1b[0;1msenate::main"), "{bytes:?}");
        assert!(bytes.contains("\x1b[1m"), "{bytes:?}");
    }

    #[tokio::test]
    async fn narrow_cjk_wraps_by_cell_width_and_never_overflows() {
        let body = "## 审议结论\n\n会议决定：网关保持精简，所有宽字符按两列计算，不能在行尾被截断。\n\n- 第一项：作者标签\n- 第二项：`代码` 与 **强调**";
        let viewer = room(
            vec![chair_seat("commons", COMMONS)],
            &[(&format!("senator::{COMMONS}"), body)],
            &[("commons", "主席助理", COMMONS)],
            ConferenceState::InSession,
        );
        for (rows, cols) in [(18, 60), (18, 52)] {
            let side = viewer.sidebar_width(cols);
            let text = room_text(&viewer, rows, cols);
            println!("--- CJK, {} room cols ---\n{text}", cols - side);
            let room_width = usize::from(cols - side);
            for line in text.lines() {
                assert!(
                    viewer.widths.of(line) <= room_width,
                    "{line:?} wider than {room_width}"
                );
            }
            // Nothing lost to wrapping: every character is still shown.
            let shown: String = text.chars().filter(|c| !c.is_whitespace()).collect();
            for needle in ["审议结论", "会议决定", "不能在行尾被截断", "代码", "强调"]
            {
                let needle: String = needle.chars().collect();
                assert!(
                    shown.contains(&needle) || {
                        let joined: String = text.lines().map(str::trim).collect::<String>();
                        joined.contains(&needle)
                    },
                    "{needle} in {text}"
                );
            }
            assert!(text.contains("commons::主席助理 (chair)"), "{text}");
        }
    }

    #[tokio::test]
    async fn a_long_adjourned_report_renders_as_markdown_and_scrolls() {
        let mut viewer = room(
            vec![chair_seat("senate", SENATE), chair_seat("commons", COMMONS)],
            &[(&format!("senator::{COMMONS}"), "Ready to adjourn.")],
            &[("senate", "main", SENATE), ("commons", "main", COMMONS)],
            ConferenceState::Adjourned,
        );
        let long = (1..=30)
            .map(|i| format!("- finding {i:02}: keep `seat::{i}` *small*"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut detail = viewer
            .conferences
            .room
            .as_ref()
            .unwrap()
            .detail
            .clone()
            .unwrap();
        detail.summary.report = Some(ConferenceReport {
            summary: format!("# Report\n\n{long}\n\n```\nend of report\n```"),
            decisions: vec!["Use **aliases** in headers".into()],
            action_items: vec![],
        });
        viewer.conferences.summaries = vec![detail.summary.clone()];
        viewer.update_conferences(None, Some(detail));
        let bottom = room_text(&viewer, 16, 90);
        println!("--- long report, bottom ---\n{bottom}");
        assert!(bottom.contains("end of report") && bottom.contains("• Use aliases in headers"));
        assert!(!bottom.contains("```") && !bottom.contains("**"));
        for _ in 0..4 {
            input(&mut viewer, b"\x1b[5~", 16, 90);
        }
        let top = room_text(&viewer, 16, 90);
        println!("--- long report, top ---\n{top}");
        assert!(top.contains("commons::main (chair)") && top.contains("Ready to adjourn."));
        assert!(top.contains("Report") && !top.contains("# Report"));
        assert!(top.contains("• finding 01: keep seat::1 small"), "{top}");
    }

    #[tokio::test]
    async fn escapes_in_a_body_are_shown_as_text_and_never_reach_the_terminal() {
        let hostile = "\x1b[31mred\x1b[0m \x1b]52;c;ZXZpbA==\x07clip \x1b[2Jclear \x1b]8;;https://evil\x1b\\link\x1b]8;;\x1b\\ \u{9b}31mcsi";
        let viewer = room(
            vec![chair_seat("commons", COMMONS)],
            &[(&format!("senator::{COMMONS}"), hostile)],
            &[("commons", "main", COMMONS)],
            ConferenceState::InSession,
        );
        let bytes = room_bytes(&viewer, 12, 100);
        for injected in [
            "\x1b[31m",
            "\x1b]52",
            "\x07",
            "\x1b[2J",
            "\x1b]8;;https://evil",
            "\u{9b}",
        ] {
            assert!(
                !bytes.contains(injected),
                "{injected:?} reached the terminal"
            );
        }
        let text = room_text(&viewer, 12, 100);
        println!("--- ANSI injection ---\n{text}");
        let joined = text
            .lines()
            .map(str::trim_end)
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            joined.contains(
                "[31mred[0m ]52;c;ZXZpbA==clip [2Jclear ]8;;https://evil\\link]8;;\\ 31mcsi"
            ),
            "{text}"
        );
    }

    #[tokio::test]
    async fn a_seat_that_changes_hands_keeps_each_message_with_who_posted_it() {
        // commons::chair was COMMONS's (it signed off); NEXT holds it now
        // and has the alias `commons::main`.
        let mut seat = chair_seat("commons", NEXT);
        seat.signoffs.push(Signoff {
            stance: Stance::Approve,
            by: format!("senator::{COMMONS}").parse().unwrap(),
            updated_at: chrono::Utc::now(),
            note: None,
        });
        let viewer = room(
            vec![seat],
            &[
                (&format!("senator::{COMMONS}"), "Before the hand-over."),
                (&format!("senator::{NEXT}"), "After the hand-over."),
            ],
            &[("commons", "main", NEXT)],
            ConferenceState::InSession,
        );
        let text = room_text(&viewer, 12, 100);
        println!("--- seat change ---\n{text}");
        let expected = "\
Conference fixes                                          in_session
✓ commons
claude-5506523e (commons) · senator::claude-5506523e-1ad2-4d3… HH:MM
Before the hand-over.
────────────────────────────────────────────────────────────────────
commons::main (chair)                                          HH:MM
After the hand-over.";
        assert_eq!(text, expected);
    }

    #[tokio::test]
    async fn copying_in_the_room_gives_plain_text_and_y_the_source() {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        let mut viewer = chairs();
        let (rows, cols) = (30, 100);
        let side = viewer.sidebar_width(cols);
        let text = room_text(&viewer, rows, cols);
        let row = text
            .lines()
            .position(|l| l.starts_with("The gateway"))
            .unwrap()
            + 1;
        let col = side + 1;
        let drag = format!(
            "\x1b[<0;{col};{row}M\x1b[<32;{};{row}M\x1b[<0;{};{row}m",
            col + 40,
            col + 40
        );
        input(&mut viewer, drag.as_bytes(), rows, cols);
        let osc = viewer.clipboard.take_osc().unwrap();
        let encoded = osc
            .strip_prefix("\x1b]52;c;")
            .and_then(|o| o.strip_suffix("\x1b\\"))
            .unwrap();
        let copied = String::from_utf8(STANDARD.decode(encoded).unwrap()).unwrap();
        assert!(
            copied.starts_with("The gateway must stay small"),
            "{copied:?}"
        );
        assert!(!copied.contains('\x1b'), "{copied:?}");
        input(&mut viewer, b"\x1b", rows, cols);
        input(&mut viewer, b"y", rows, cols);
        let osc = viewer.clipboard.take_osc().unwrap();
        assert_eq!(
            osc,
            format!("\x1b]52;c;{}\x1b\\", STANDARD.encode("Noted."))
        );
    }
}
