//! What a presiding session reads: the session of an agent that works a
//! Senate's Speaker's desk ([`senate_core::Office`]): the Speaker itself
//! when it is an agent, or one of the Speaker's secretaries. Everything it
//! does as `speaker` is recorded as the Speaker's office, with the agent
//! that acted named (`meta.acted_by`).
//!
//! Such a session is in one Senate in two roles: it sits there as a
//! senator and presides over it as its Speaker. Its duties as Speaker are
//! few, and each starts from the docket ([`senate_core::docket`]):
//!
//! - **pick**: route a message for whichever agent (`senator::*`) that
//!   several agents could get to one of them (MCP `speaker_route`, IPC
//!   `route`);
//! - **cover**: answer a question to an away agent of that Senate on its
//!   behalf, from that agent's own latest checkpoint, never by rerouting it
//!   to a sibling (`speaker_cover`, `cover`);
//! - **escalate**: put what it cannot settle to the person
//!   (`speaker_escalate`, `refer`);
//! - **forward** or **refuse** an agent's message meant for another
//!   committee (`meta.intended`, put to the desk by the boundary rule):
//!   `speaker_forward` (`forward`), `speaker_refuse` (`refuse`);
//! - **name a chair** (`speaker_chair`, `set_chair`);
//! - **speak as itself**: nothing of its own; the same session uses its
//!   other tools, in its own name.
//!
//! `speaker_docket` (`docket`) lists what awaits it. The session is told it
//! presides when it starts, and is told of new items when its user next
//! writes to it. Everything here is rendered in the bridge's locale, one
//! function per message; ids are bracketed mentions; Senate, senator and
//! Speaker are not translated.

use senate_core::{
    Address, Awaiting, CheckpointRecord, DocketItem, Event, Kind, Locale, Name, SeatFacts,
    SenatePath, SenatorId, SenatorName, Seq, Waiting,
};

use crate::daemon::senate_words;
use crate::format;
use crate::ipc::{ChairDocketReply, DeskRole, DocketReply, SenateDocket};

/// Characters of an item's body shown on the docket: the whole of nearly
/// every item, since whoever presides acts on what it asks.
const ITEM_CHARS: usize = 4_000;
/// Characters of a task's body shown under a question that was asked inside it.
const ASKED_IN_CHARS: usize = 600;
/// Characters of each checkpoint file shown for an away agent.
const CHECKPOINT_FILE_CHARS: usize = 1_500;

/// A Senate named by its name alone, in words.
/// The Senate by its own name: relative, since only its name is known
/// here (`SenatePath::top` would print it as a root, `/north-desk`).
fn senate_named(senate: Option<&Name>, locale: Locale) -> String {
    let path = senate.and_then(|n| SenatePath::new(vec![n.clone()]).ok());
    senate_words(path.as_ref(), locale)
}

fn mention(path: &SenatorName) -> String {
    Address::senator(path).in_text()
}

fn mentions(paths: &[SenatorName]) -> String {
    paths.iter().map(mention).collect::<Vec<_>>().join(", ")
}

/// A presiding op from a session that does not preside.
pub fn not_presiding(agent: &SenatorName, desk: &[SenatorName], locale: Locale) -> String {
    let me = mention(agent);
    let desk = desk.iter().map(mention).collect::<Vec<_>>().join(", ");
    match (locale, desk.is_empty()) {
        (Locale::Zh, false) => format!(
            "{me} 不在 Speaker 的办公桌工作（既不是 agent 担任的 Speaker，也不是 Speaker 的 \
             secretary），所以这个会话不能使用主持工具。主持工具（speaker）用来代表 Speaker \
             办公室处理办公桌上的事项；现在在办公桌工作的是 {desk}。要找办公桌，用 ask 发给 \
             `speaker`。"
        ),
        (Locale::Zh, true) => format!(
            "{me} 不在 Speaker 的办公桌工作（既不是 agent 担任的 Speaker，也不是 Speaker 的 \
             secretary），所以这个会话不能使用主持工具。主持工具（speaker）用来代表 Speaker \
             办公室处理办公桌上的事项；要找办公桌，用 ask 发给 `speaker`。"
        ),
        (Locale::En, false) => format!(
            "{me} does not work the Speaker's desk (it is neither an agent Speaker nor one of the \
             Speaker's secretaries), so this session cannot use the presiding tools. The presiding tool \
             (`speaker`) acts for the Speaker's office on what is on its desk; the desk is worked \
             by {desk}. To reach the desk, ask `speaker`."
        ),
        (Locale::En, true) => format!(
            "{me} does not work the Speaker's desk (it is neither an agent Speaker nor one of the \
             Speaker's secretaries), so this session cannot use the presiding tools. The presiding tool \
             (`speaker`) acts for the Speaker's office on what is on its desk. To reach the desk, \
             ask `speaker`."
        ),
    }
}

/// Told at session start: this session presides, over which Senate, who
/// sits there, and how much awaits it.
pub fn orientation(
    speaker: &SenatorName,
    senate: Option<&SenatePath>,
    seated: &[SenatorName],
    waiting: usize,
    locale: Locale,
) -> String {
    orientation_as(
        DeskRole::Speaker,
        None,
        speaker,
        senate,
        seated,
        waiting,
        locale,
    )
}

/// [`orientation`] for an agent working the desk as `role`: the Speaker
/// itself, or a secretary of `office` (the Speaker, by senator id).
pub fn orientation_as(
    role: DeskRole,
    office: Option<&SenatorId>,
    speaker: &SenatorName,
    senate: Option<&SenatePath>,
    seated: &[SenatorName],
    waiting: usize,
    locale: Locale,
) -> String {
    let me = mention(speaker);
    let boss = office.map(|o| o.in_text()).unwrap_or_else(|| "?".into());
    let tail = match locale {
        Locale::Zh => {
            " 别的委员会的 agent 发来、要去另一个委员会的消息（标有「原本发给」），用 \
             mcp__senate__speaker(action=\"forward\") 转过去，或 mcp__senate__speaker(action=\"refuse\") 说明理由退回；\
             mcp__senate__speaker(action=\"chair\") 可以指定委员会主席（chair）；你的用户要求时，mcp__senate__open_committee \
             为一个项目开设委员会并启动它的主席。你代表 Speaker 办公室写的每件事都会记下是你做的。"
        }
        Locale::En => {
            " A message an agent meant for another committee (marked \"meant for\") is \
             passed on with mcp__senate__speaker(action=\"forward\") or sent back with a reason with \
             mcp__senate__speaker(action=\"refuse\"); mcp__senate__speaker(action=\"chair\") names a committee's chair; \
             at your user's request, mcp__senate__open_committee opens a committee for a project and \
             starts its chair. Everything you write for the Speaker's office records that you acted."
        }
    };
    let senate = senate_words(senate, locale);
    let others: Vec<SenatorName> = seated.iter().filter(|a| *a != speaker).cloned().collect();
    match locale {
        Locale::Zh => {
            let who = if others.is_empty() {
                "目前还没有 agent 入席".to_owned()
            } else {
                format!("在席的有 {}", mentions(&others))
            };
            let queue = if waiting == 0 {
                "现在没有等你处理的事项。".to_owned()
            } else {
                format!("现在有 {waiting} 件事等你处理。")
            };
            let opening = match role {
                DeskRole::Speaker => format!("{me} 是 {senate} 的 Speaker，由这个会话主持"),
                DeskRole::Secretary => format!(
                    "{me} 是 {senate} 的 Speaker {boss} 的 secretary，这个会话在 Speaker 的办公桌工作"
                ),
            };
            format!(
                "[senate] {opening}；{who}。作为 Speaker 你要做的：\
                 有人找某人的 agent 却没说哪一个时替他选定（mcp__senate__speaker(action=\"route\")），\
                 某个 agent 不在时依据它自己的最新 checkpoint 代它回答，绝不转给它的兄弟 agent\
                 （mcp__senate__speaker(action=\"cover\")），解决不了的交给人（mcp__senate__speaker(action=\"escalate\")）。\
                 用 mcp__senate__speaker(action=\"docket\") 查看等你处理的事项和每个 agent 的在线状态、checkpoint、\
                 未结 thread。你用其他工具说的话仍以你自己的名义。{queue}{tail}"
            )
        }
        Locale::En => {
            let who = if others.is_empty() {
                "no agent is seated there yet".to_owned()
            } else {
                format!("{} sit there", mentions(&others))
            };
            let queue = if waiting == 0 {
                "Nothing awaits you now.".to_owned()
            } else if waiting == 1 {
                "1 item awaits you now.".to_owned()
            } else {
                format!("{waiting} items await you now.")
            };
            let opening = match role {
                DeskRole::Speaker => {
                    format!("{me} is the Speaker of {senate}, and this session presides")
                }
                DeskRole::Secretary => format!(
                    "{me} is a secretary of {boss}, the Speaker of {senate}, and this session \
                     works the Speaker's desk"
                ),
            };
            format!(
                "[senate] {opening}; {who}. As \
                 Speaker you pick which agent gets a message written to someone's agent without \
                 saying which (mcp__senate__speaker(action=\"route\")), answer for an away agent from that \
                 agent's own latest checkpoint and never reroute it to a sibling \
                 (mcp__senate__speaker(action=\"cover\")), and put what you cannot settle to the person \
                 (mcp__senate__speaker(action=\"escalate\")). mcp__senate__speaker(action=\"docket\") lists what awaits \
                 you, with each agent's presence, checkpoint and open threads. What you say with \
                 the other tools is still said in your own name. {queue}{tail}"
            )
        }
    }
}

/// Told at the user's next prompt: new items await the Speaker.
pub fn nudge(new: usize, senate: Option<&SenatePath>, locale: Locale) -> String {
    let senate = senate_words(senate, locale);
    match locale {
        Locale::Zh => format!(
            "[senate] 作为 {senate} 的 Speaker，有 {new} 件新事项等你处理：调用 \
             mcp__senate__speaker(action=\"docket\") 查看。"
        ),
        Locale::En => {
            let items = if new == 1 {
                "item awaits"
            } else {
                "items await"
            };
            format!(
                "[senate] As Speaker of {senate}, {new} new {items} you: call \
                 mcp__senate__speaker(action=\"docket\")."
            )
        }
    }
}

/// The question which a task puts to `office`, when `item` is on its docket only
/// for that and the task itself is somebody else's.
pub fn asked_inside<'a>(item: &'a DocketItem, office: &Address) -> Option<&'a Waiting> {
    let own = !matches!(item.awaiting, Awaiting::Addressed) || item.event.to.contains(office);
    item.waiting.as_ref().filter(|_| !own)
}

/// The seq that names `item` on the Speaker's desk: the message's, or for
/// [`asked_inside`] the question's.
pub fn desk_seq(item: &DocketItem) -> Seq {
    asked_inside(item, &Address::Speaker).map_or(item.event.seq, |asked| asked.seq)
}

/// A question inside a task that waits for this office, or the watchdog's report
/// that somebody does not act on the task, and the tools for it.
fn render_asked(asked: &Waiting, event: &Event, who: format::Decides, locale: Locale) -> String {
    let (c, root, seq) = (&event.committee, event.seq, asked.seq);
    let (what, how) = if asked.by == Address::Committee {
        (
            locale.pick(
                format!("这个任务没有人处理（seq {seq}）"),
                format!("nobody acts on this task (seq {seq})"),
            ),
            format::how_to_go_on(c, root, who, locale),
        )
    } else {
        let by = format::mention(&asked.by);
        (
            locale.pick(
                format!("{by} 在任务里提问（seq {seq}）"),
                format!("{by} asks inside this task (seq {seq})"),
            ),
            format::how_to_decide(c, root, who, locale),
        )
    };
    let how = tools(how);
    let (question, _) = format::truncate_chars(asked.reason.as_deref().unwrap_or(""), ITEM_CHARS);
    let (task, _) = format::truncate_chars(&event.body, ASKED_IN_CHARS);
    let fenced = |text: &str| format::fence(text).replace('\n', "\n  ");
    let (question, task) = (fenced(&question), fenced(&task));
    locale.pick(
        format!("- `{c}` thread {root} · {what}。{how}\n  {question}\n  任务：\n  {task}\n"),
        format!("- `{c}` thread {root} · {what}. {how}\n  {question}\n  The task:\n  {task}\n"),
    )
}

/// The docket names a tool by its short name.
fn tools(how: String) -> String {
    how.replace("mcp__senate__", "")
}

/// Why an item awaits the chair, and the chair's tools for it.
fn why_chair(item: &DocketItem, locale: Locale) -> String {
    match (&item.awaiting, locale) {
        (Awaiting::Pick { candidates, .. }, Locale::Zh) => format!(
            "写给 {} 但没说哪一个 agent；候选：{}。用 chair(action=\"route\") 选一个，或 chair(action=\"escalate\") 交给 Speaker 的办公桌。",
            Address::any_agent().in_text(),
            mentions(candidates)
        ),
        (Awaiting::Pick { candidates, .. }, Locale::En) => format!(
            "for {}, not saying which agent; candidates: {}. Pick one with chair(action=\"route\"), or put it \
             to the Speaker's desk with chair(action=\"escalate\").",
            Address::any_agent().in_text(),
            mentions(candidates)
        ),
        (Awaiting::Addressed, Locale::Zh) => {
            "写给主席（chair）的。用 chair(action=\"route\") 交给一个成员，或 chair(action=\"escalate\") 交给 Speaker 的办公桌。"
                .to_owned()
        }
        (Awaiting::Addressed, Locale::En) => "addressed to the chair. Hand it to a member with \
             chair(action=\"route\"), or put it to the Speaker's desk with chair(action=\"escalate\")."
            .to_owned(),
        (Awaiting::Away { agents }, Locale::Zh) => format!(
            "问 {} 的问题，对方不在、还没人回答。依据它自己的 checkpoint 用 chair(action=\"cover\") 代答，\
             或 chair(action=\"escalate\") 交给 Speaker 的办公桌。",
            mentions(agents)
        ),
        (Awaiting::Away { agents }, Locale::En) => format!(
            "a question to {}, who is away, not answered yet. Answer for it from its own \
             checkpoint with chair(action=\"cover\"), or put it to the Speaker's desk with chair(action=\"escalate\").",
            mentions(agents)
        ),
        (Awaiting::ChildOffline { child }, _) => child_offline(child, locale),
    }
}

fn why(item: &DocketItem, locale: Locale) -> String {
    let intended = item.intended.is_some();
    match (&item.awaiting, locale) {
        (Awaiting::Pick { candidates, .. }, Locale::Zh) => format!(
            "写给 {} 但没说哪一个 agent；候选：{}。用 speaker(action=\"route\") 选一个，或 speaker(action=\"escalate\") 问人。",
            Address::any_agent().in_text(),
            mentions(candidates)
        ),
        (Awaiting::Pick { candidates, .. }, Locale::En) => format!(
            "for {}, not saying which agent; candidates: {}. Pick one with speaker(action=\"route\"), or \
             ask the person with speaker(action=\"escalate\").",
            Address::any_agent().in_text(),
            mentions(candidates)
        ),
        (Awaiting::Addressed, _) if intended => match locale {
            Locale::Zh => "一个 agent 要发去另一个委员会的消息（边界规则让它先到办公桌）。用 \
                 speaker(action=\"forward\") 转过去，speaker(action=\"refuse\") 说明理由退回，或留给 Speaker。"
                .to_owned(),
            Locale::En => "an agent's message meant for another committee (the boundary rule \
                 put it on the desk). Pass it on with speaker(action=\"forward\"), send it back with a reason \
                 with speaker(action=\"refuse\"), or leave it for the Speaker."
                .to_owned(),
        },
        (Awaiting::Addressed, Locale::Zh) => {
            "写给 Speaker 的。用 speaker(action=\"route\") 交给一个 agent，或 speaker(action=\"escalate\") 交给人。"
                .to_owned()
        }
        (Awaiting::Addressed, Locale::En) => "addressed to the Speaker. Hand it to an agent with \
             speaker(action=\"route\"), or to the person with speaker(action=\"escalate\")."
            .to_owned(),
        (Awaiting::Away { agents }, Locale::Zh) => format!(
            "问 {} 的问题，对方不在、还没人回答。依据它自己的 checkpoint 用 speaker(action=\"cover\") 代答，\
             或 speaker(action=\"escalate\") 交给人。",
            mentions(agents)
        ),
        (Awaiting::Away { agents }, Locale::En) => format!(
            "a question to {}, who is away, not answered yet. Answer on its behalf from its own \
             checkpoint with speaker(action=\"cover\"), or put it to the person with speaker(action=\"escalate\").",
            mentions(agents)
        ),
        (Awaiting::ChildOffline { child }, _) => child_offline(child, locale),
    }
}

/// Why a question for an offline child Senate awaits the office, and the
/// tools for it.
fn child_offline(child: &Name, locale: Locale) -> String {
    match locale {
        Locale::Zh => format!(
            "问子 Senate [{child}] 的问题，它目前离线，还没人说明。能从这里看到的内容（brief、\
             检查点、它申报的席位）回答时用 speaker(action=\"cover\") 代答；否则用 speaker(action=\"hold\") 告诉提问者\
             已保留。它重新连接后都会收到这个问题。"
        ),
        Locale::En => format!(
            "a question for the child Senate [{child}], which is offline, with nothing said of \
             it yet. Answer on its behalf with speaker(action=\"cover\") when what this Senate sees (the \
             brief, checkpoints, the seats it declared) answers it; otherwise tell the asker \
             it is held with speaker(action=\"hold\"). It gets the question when it reconnects either way."
        ),
    }
}

fn kind_word(kind: &Kind, locale: Locale) -> String {
    match (kind, locale) {
        (Kind::Question, Locale::Zh) => "问题".into(),
        (Kind::Request, Locale::Zh) => "请求".into(),
        (Kind::Note, Locale::Zh) => "留言".into(),
        (other, _) => other.to_string(),
    }
}

fn render_checkpoint(record: &CheckpointRecord, locale: Locale) -> String {
    let mut out = match locale {
        Locale::Zh => format!(
            "{} 的最新 checkpoint（seq {}，{}，分支 {}）：{}",
            mention(&record.agent),
            record.seq,
            record.ts.format("%Y-%m-%d %H:%M UTC"),
            record.checkpoint.branch,
            record.body
        ),
        Locale::En => format!(
            "Latest checkpoint of {} (seq {}, {}, branch {}): {}",
            mention(&record.agent),
            record.seq,
            record.ts.format("%Y-%m-%d %H:%M UTC"),
            record.checkpoint.branch,
            record.body
        ),
    };
    let files = &record.checkpoint.files;
    for (name, text) in [
        ("PROGRESS.md", &files.progress),
        ("DECISIONS.md", &files.decisions),
        ("OPEN.md", &files.open),
    ] {
        if let Some(text) = text.as_deref().filter(|t| !t.trim().is_empty()) {
            let (cut, _) = format::truncate_chars(text.trim(), CHECKPOINT_FILE_CHARS);
            out.push_str(&format!("\n  {name}:\n"));
            for line in cut.lines() {
                out.push_str(&format!("  │ {line}\n"));
            }
        }
    }
    out
}

/// What is true of an agent's connection right now, in words a person can
/// act on, then the presence state the server keeps. The state stays
/// `online` until the disconnect grace passes, so it never stands alone:
/// whether a session is open is the connection's own fact.
fn seat_line(seat: &SeatFacts, locale: Locale) -> String {
    let now = if seat.connected {
        locale.pick("已连接", "connected").to_owned()
    } else {
        let last = seat.last_seen.map(|t| t.format("%Y-%m-%d %H:%M UTC"));
        match (last, locale) {
            (Some(t), Locale::Zh) => format!("没有打开的会话（最后一次联络 {t}）"),
            (Some(t), Locale::En) => format!("no session open (last seen {t})"),
            (None, Locale::Zh) => "没有打开的会话".to_owned(),
            (None, Locale::En) => "no session open".to_owned(),
        }
    };
    let line = match (seat.presence, locale) {
        (Some(p), Locale::Zh) => format!(
            "{now}，presence：{}",
            senate_core::presence_label(p, seat.paused, seat.hosted, locale)
        ),
        (Some(p), Locale::En) => format!(
            "{now}, presence: {}",
            senate_core::presence_label(p, seat.paused, seat.hosted, locale)
        ),
        (None, _) => now,
    };
    match (&seat.duty, locale) {
        (Some(duty), Locale::Zh) => format!("{line}，职责：{duty}"),
        (Some(duty), Locale::En) => format!("{line}, duty: {duty}"),
        (None, _) => line,
    }
}

fn render_senate(
    docket: &SenateDocket,
    reader: Option<&SenatorName>,
    locale: Locale,
    out: &mut String,
) {
    out.push_str(&format!(
        "## {}\n",
        senate_named(docket.senate.as_ref(), locale)
    ));
    render_items(docket, false, reader, locale, out);
}

/// The items of a docket (the desk's, or a chair's), the seats, and the
/// away agents' checkpoints.
/// `reader` is the agent that works the desk, `None` for a person.
fn render_items(
    docket: &SenateDocket,
    chair: bool,
    reader: Option<&SenatorName>,
    locale: Locale,
    out: &mut String,
) {
    let items: usize = docket.pages.iter().map(|p| p.items.len()).sum();
    if items == 0 {
        out.push_str(match (chair, locale) {
            (false, _) => locale.pick(
                "没有等待 Speaker 的事项。\n",
                "Nothing awaits the Speaker.\n",
            ),
            (true, _) => locale.pick("没有等待主席的事项。\n", "Nothing awaits the chair.\n"),
        });
    }
    for page in &docket.pages {
        let office = if chair {
            Address::Chair
        } else {
            Address::Speaker
        };
        let speaker = page.office.as_ref().and_then(|office| office.desk_owner());
        let who = match reader {
            _ if chair => format::Decides::Member,
            None => format::Decides::Person,
            Some(agent) if speaker.is_none_or(|speaker| speaker == agent) => {
                format::Decides::Speaker
            }
            Some(_) => format::Decides::Desk,
        };
        for item in &page.items {
            let event = &item.event;
            if let Some(asked) = &item.waiting {
                out.push_str(&render_asked(asked, event, who, locale));
            }
            if asked_inside(item, &office).is_some() {
                continue;
            }
            let from = event
                .author()
                .map(|m| m.to_string())
                .unwrap_or_else(|| event.from.to_string());
            let (body, cut) = format::truncate_chars(&event.body, ITEM_CHARS);
            let ellipsis = match (cut, locale) {
                (false, _) => String::new(),
                (true, Locale::Zh) => format!(
                    "…（已截断：`{}` 的 thread {} 里有全文）",
                    page.committee, event.seq
                ),
                (true, Locale::En) => format!(
                    "… (cut: thread {} on `{}` has it in full)",
                    event.seq, page.committee
                ),
            };
            if !chair && senate_core::worker::is_intake(event) {
                out.push_str(locale.pick(
                    "  Desk worker 收件：可用 speaker(action=\"route\") 的 target_committee 转交到其他委员会。\n",
                    "  Desk-worker intake. Use speaker(action=\"route\") with target_committee to route it to another committee.\n",
                ));
            }
            out.push_str(&format!(
                "- `{}` seq {} · {} · {}{}: {}\n  {}{ellipsis}\n",
                page.committee,
                event.seq,
                kind_word(&event.kind, locale),
                format::one_line(&from),
                meant_for(item, locale),
                match format::how_to_put_forward(event, who, locale)
                    .or_else(|| format::how_to_see_to_prompt(event, who, locale))
                {
                    Some(how) => tools(how),
                    None if chair => why_chair(item, locale),
                    None => why(item, locale),
                },
                format::fence(&body).replace('\n', "\n  "),
            ));
        }
    }
    let seats: Vec<_> = docket
        .pages
        .iter()
        .filter(|p| !p.seats.is_empty())
        .collect();
    for page in seats {
        out.push_str(&match locale {
            Locale::Zh => format!("在席（`{}`）：\n", page.committee),
            Locale::En => format!("Seated (`{}`):\n", page.committee),
        });
        // A seat nobody can be reached at and nothing waits on says nothing
        // to pick by: counted, not listed.
        let quiet = |seat: &&SeatFacts| {
            !seat.connected && !seat.paused && seat.checkpoint.is_none() && seat.open_threads == 0
        };
        let folded = page.seats.iter().filter(quiet).count();
        for seat in page.seats.iter().filter(|seat| !quiet(seat)) {
            let presence = seat_line(seat, locale);
            let checkpoint = match (&seat.checkpoint, locale) {
                (Some(c), Locale::Zh) => format!("checkpoint seq {}：{}", c.seq, c.summary),
                (Some(c), Locale::En) => format!("checkpoint seq {}: {}", c.seq, c.summary),
                (None, Locale::Zh) => "没有 checkpoint".to_owned(),
                (None, Locale::En) => "no checkpoint".to_owned(),
            };
            out.push_str(&match locale {
                Locale::Zh => format!(
                    "- {} · {presence} · {checkpoint} · 未结 thread {}\n",
                    mention(&seat.agent),
                    seat.open_threads
                ),
                Locale::En => format!(
                    "- {} · {presence} · {checkpoint} · {} open threads\n",
                    mention(&seat.agent),
                    seat.open_threads
                ),
            });
        }
        if folded > 0 {
            out.push_str(&match locale {
                Locale::Zh => format!(
                    "- 另有 {folded} 个席位：没有打开的会话，没有 checkpoint，没有未结 thread（未列出）\n"
                ),
                Locale::En => format!(
                    "- {folded} more with no session open, no checkpoint and no open threads (not listed)\n"
                ),
            });
        }
    }
    for record in &docket.checkpoints {
        out.push_str(&render_checkpoint(record, locale));
        out.push('\n');
    }
}

/// ` · meant for [ledger::senator::codex]` for an item with an intended
/// recipient.
fn meant_for(item: &DocketItem, locale: Locale) -> String {
    match (&item.intended, locale) {
        (Some(to), Locale::Zh) => format!(" · 原本发给 {}", to.in_text()),
        (Some(to), Locale::En) => format!(" · meant for {}", to.in_text()),
        (None, _) => String::new(),
    }
}

/// What awaits a committee's chair, as its session reads it.
pub fn render_chair_docket(reply: &ChairDocketReply, locale: Locale) -> String {
    let chair = mention(&reply.chair);
    let c = &reply.page.committee;
    let mut out = match locale {
        Locale::Zh => format!("{chair} 作为委员会 `{c}` 主席（chair）的待办：\n"),
        Locale::En => format!("What awaits {chair} as chair of `{c}`:\n"),
    };
    let docket = SenateDocket {
        senate: None,
        pages: vec![reply.page.clone()],
        checkpoints: reply.checkpoints.clone(),
    };
    render_items(&docket, true, None, locale, &mut out);
    out
}

/// The docket as the presiding session (or the person) reads it.
pub fn render_docket(reply: &DocketReply, locale: Locale) -> String {
    let mut out = match (&reply.speaker, locale) {
        (Some(s), Locale::Zh) => format!("{} 作为 Speaker 的待办：\n", mention(s)),
        (Some(s), Locale::En) => format!("What awaits {} as Speaker:\n", mention(s)),
        (None, Locale::Zh) => "等待 Speaker 的事项：\n".to_owned(),
        (None, Locale::En) => "What awaits the Speaker:\n".to_owned(),
    };
    if reply.senates.is_empty() {
        out.push_str(locale.pick(
            "这台机器上没有由你的 agent 主持的 Senate。\n",
            "No Senate on this machine is presided over by one of your agents.\n",
        ));
    }
    for senate in &reply.senates {
        render_senate(senate, reply.speaker.as_ref(), locale, &mut out);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(s: &str) -> SenatorName {
        s.parse().unwrap()
    }

    #[test]
    fn a_presiding_session_is_told_where_and_over_whom_in_either_language() {
        let seated = [path("claude"), path("reviewer"), path("codex")];
        let desk: SenatePath = "acme/north-desk".parse().unwrap();
        for locale in [Locale::Zh, Locale::En] {
            let text = orientation(&path("claude"), Some(&desk), &seated, 2, locale);
            for needle in [
                "[senator::claude]",
                "[senator::reviewer]",
                "[senator::codex]",
                "Senate [acme/north-desk]",
                "Speaker",
                "Senate",
                "mcp__senate__speaker(action=\"docket\")",
                "mcp__senate__speaker(action=\"route\")",
                "mcp__senate__speaker(action=\"cover\")",
                "mcp__senate__speaker(action=\"escalate\")",
                "2",
            ] {
                assert!(text.contains(needle), "{needle} in {text}");
            }
        }
        let alone = orientation(&path("claude"), None, &[], 0, Locale::En);
        assert!(alone.contains("this Senate") && alone.contains("Nothing awaits"));
        assert!(alone.contains("no agent is seated there yet"), "{alone}");
        assert!(nudge(1, None, Locale::Zh).contains("1 件"));
        assert!(not_presiding(&path("codex"), &[], Locale::En).contains("[senator::codex]"));
        let named = not_presiding(&path("codex"), &[path("claude")], Locale::En);
        assert!(
            named.contains("the desk is worked by [senator::claude]"),
            "{named}"
        );
    }

    /// Two chairs' dockets listed 120 and 190 seats, nearly all with no
    /// session, checkpoint or thread, and cut the items that mattered.
    #[test]
    fn the_docket_counts_seats_that_say_nothing_and_shows_an_item_whole() {
        use senate_core::docket::CheckpointFacts;
        use senate_core::{Address, Awaiting, DocketItem, DocketPage, Kind, NewEvent, Seq};
        let c: senate_core::CommitteeId = "preview-fleet".parse().unwrap();
        let seat = |name: &str| SeatFacts {
            hosted: None,
            paused: false,
            agent: path(name),
            connected: false,
            presence: None,
            last_seen: None,
            checkpoint: None,
            open_threads: 0,
            duty: None,
        };
        let item = |seq: u64, len: usize| DocketItem {
            event: NewEvent::new(
                c.clone(),
                Kind::Request,
                "senator::codex".parse::<Address>().unwrap(),
                format!("ASK{}END", "x".repeat(len)),
            )
            .to(Address::Chair)
            .into_event(Seq(seq), chrono::Utc::now()),
            awaiting: Awaiting::Addressed,
            intended: None,
            waiting: None,
        };
        let mut seats: Vec<SeatFacts> = (0..40).map(|n| seat(&format!("gone{n}"))).collect();
        seats.push(SeatFacts {
            connected: true,
            ..seat("live")
        });
        seats.push(SeatFacts {
            open_threads: 2,
            ..seat("owing")
        });
        seats.push(SeatFacts {
            paused: true,
            ..seat("paused")
        });
        seats.push(SeatFacts {
            checkpoint: Some(CheckpointFacts {
                seq: Seq(57),
                ts: chrono::Utc::now(),
                summary: "handover".into(),
                branch: "main".into(),
            }),
            ..seat("noted")
        });
        let reply = ChairDocketReply {
            chair: path("main"),
            page: DocketPage {
                committee: c.clone(),
                speaker: None,
                office: None,
                items: vec![item(71, 1_200), item(73, 5_000)],
                covered: Default::default(),
                seats,
                head: Seq(92),
            },
            checkpoints: Vec::new(),
        };
        let en = render_chair_docket(&reply, Locale::En);
        for kept in ["live", "owing", "paused", "noted"] {
            assert!(
                en.contains(&format!("- [senator::{kept}] · ")),
                "{kept}: {en}"
            );
        }
        assert!(!en.contains("gone"), "{en}");
        assert!(
            en.contains(
                "- 40 more with no session open, no checkpoint and no open threads (not listed)\n"
            ),
            "{en}"
        );
        // An item of ordinary length is whole; a very long one says where
        // the rest is.
        assert!(en.contains(&format!("ASK{}END", "x".repeat(1_200))), "{en}");
        assert!(
            en.contains("… (cut: thread 73 on `preview-fleet` has it in full)"),
            "{en}"
        );
        assert!(!en.contains("thread 71 on"), "{en}");
        let zh = render_chair_docket(&reply, Locale::Zh);
        assert!(zh.contains("另有 40 个席位"), "{zh}");
        assert!(zh.contains("`preview-fleet` 的 thread 73 里有全文"), "{zh}");

        // Nothing is said of folded seats when there are none.
        let mut all_live = reply.clone();
        all_live.page.seats.retain(|seat| seat.connected);
        assert!(!render_chair_docket(&all_live, Locale::En).contains("not listed"));
    }

    /// What a task waits for the office to say is not work for the office.
    #[test]
    fn a_question_inside_a_task_is_listed_with_the_tools_that_answer_it() {
        use senate_core::{DocketPage, NewEvent, Seq};
        let c: senate_core::CommitteeId = "refund-v2".parse().unwrap();
        let now = chrono::Utc::now();
        let task = |on: Address, to: Address| DocketItem {
            event: NewEvent::new(
                c.clone(),
                Kind::Request,
                Address::senator(&path("copilot")),
                "Find the slow tests.",
            )
            .to(to)
            .into_event(Seq(5), now),
            awaiting: Awaiting::Addressed,
            intended: None,
            waiting: Some(Waiting {
                on,
                by: Address::senator(&path("codex")),
                seq: Seq(7),
                ts: now,
                reason: Some("May I drop a slow test?".into()),
            }),
        };
        let page = |item| DocketPage {
            committee: c.clone(),
            speaker: None,
            office: None,
            items: vec![item],
            covered: Default::default(),
            seats: Vec::new(),
            head: Seq(9),
        };
        let codex = || Address::senator(&path("codex"));
        let chair = |item, locale| {
            let reply = ChairDocketReply {
                chair: path("copilot"),
                page: page(item),
                checkpoints: Vec::new(),
            };
            render_chair_docket(&reply, locale)
        };
        let desk = |speaker: Option<&str>, locale| {
            let reply = DocketReply {
                speaker: speaker.map(path),
                senates: vec![SenateDocket {
                    senate: None,
                    pages: vec![page(task(Address::Speaker, codex()))],
                    checkpoints: Vec::new(),
                }],
            };
            render_docket(&reply, locale)
        };
        for (locale, asks, the_task) in [
            (
                Locale::En,
                "- `refund-v2` thread 5 · [senator::codex] asks inside this task (seq 7).",
                "The task:",
            ),
            (
                Locale::Zh,
                "- `refund-v2` thread 5 · [senator::codex] 在任务里提问（seq 7）。",
                "任务：",
            ),
        ] {
            let of_chair = chair(task(Address::Chair, codex()), locale);
            let of_speaker = desk(Some("claude"), locale);
            let of_person = desk(None, locale);
            for (text, answer) in [
                (&of_chair, "answer(thread=5)"),
                (&of_speaker, "answer(thread=5, committee=\"refund-v2\")"),
                (&of_person, "senate reply 5 --committee refund-v2"),
            ] {
                for needle in [
                    asks,
                    answer,
                    "│ May I drop a slow test?",
                    the_task,
                    "│ Find the slow tests.",
                ] {
                    assert!(text.contains(needle), "{needle} in {text}");
                }
                // One entry, by the short names of the tools.
                assert_eq!(text.matches("│ Find the slow tests.").count(), 1, "{text}");
                assert!(!text.contains("mcp__senate__"), "{text}");
                assert!(!text.contains("route"), "{text}");
            }
        }
        // A task of the chair's own that waits for it, too, is listed as both.
        let both = chair(task(Address::Chair, Address::Chair), Locale::En);
        assert!(both.contains("asks inside this task"), "{both}");
        assert!(both.contains("addressed to the chair"), "{both}");
    }

    #[test]
    fn a_seat_says_whether_a_session_is_open_and_keeps_the_presence_state() {
        use chrono::{TimeZone, Utc};
        use senate_core::PresenceState;
        let seat = |connected, presence, last_seen| SeatFacts {
            hosted: None,
            paused: false,
            agent: path("copilot"),
            connected,
            presence,
            last_seen,
            checkpoint: None,
            open_threads: 0,
            duty: None,
        };
        let seen = Some(Utc.with_ymd_and_hms(2026, 11, 16, 10, 3, 0).unwrap());
        let online = Some(PresenceState::Online);
        // Its session just ended: the state is still online, the session is gone.
        assert_eq!(
            seat_line(&seat(false, online, seen), Locale::En),
            "no session open (last seen 2026-11-16 10:03 UTC), presence: online"
        );
        assert_eq!(
            seat_line(&seat(false, online, seen), Locale::Zh),
            "没有打开的会话（最后一次联络 2026-11-16 10:03 UTC），presence：在线"
        );
        assert_eq!(
            seat_line(&seat(true, online, seen), Locale::En),
            "connected, presence: online"
        );
        assert_eq!(
            seat_line(&seat(true, online, seen), Locale::Zh),
            "已连接，presence：在线"
        );
        assert_eq!(
            seat_line(&seat(false, None, None), Locale::En),
            "no session open"
        );
        assert_eq!(
            seat_line(&seat(false, None, None), Locale::Zh),
            "没有打开的会话"
        );
        assert_eq!(seat_line(&seat(true, None, None), Locale::En), "connected");
        assert_eq!(seat_line(&seat(true, None, None), Locale::Zh), "已连接");
        let with_duty = SeatFacts {
            duty: Some("reviews the server".into()),
            ..seat(true, online, seen)
        };
        assert_eq!(
            seat_line(&with_duty, Locale::En),
            "connected, presence: online, duty: reviews the server"
        );
        assert_eq!(
            seat_line(&with_duty, Locale::Zh),
            "已连接，presence：在线，职责：reviews the server"
        );
    }
}
