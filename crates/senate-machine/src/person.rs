//! What comes back to the person, in words: their inbox, and (below) what
//! `senate inbox --follow`, `--wait` and the desktop notification say.
//!
//! The decision is core's ([`senate_core::ThreadSummary::waits_on_person`]);
//! this module only writes it down, in either language, with ids as
//! bracketed mentions. Read state is this machine's: the highest seq of each
//! thread the person has seen ([`crate::state::Store::mark_seen`]).

use std::collections::HashSet;

use senate_core::{
    Address, CommissionBucket, Directed, Kind, Locale, Mention, Pending, ProposalSummary, Seq,
    ThreadSummary,
};

use crate::approvals::Approval;
use crate::format;
use crate::inbox_section::{self, InboxSection};
use crate::ipc::{DocketReply, InboxReply, SessionRow};
use crate::mcp::{self, ShowAll};
use crate::preside;
use crate::terminal::Terminal;

/// Who wrote an event addressed to the person, as a mention.
pub fn byline(from: &Address, on_behalf_of: Option<&Address>) -> String {
    Mention::author(from, on_behalf_of)
        .map(|m| format::one_line(&m.to_string()))
        .unwrap_or_else(|| format::mention(from))
}

/// How people are shown a mention, as the app shows it everywhere (its
/// README, "Names"): an agent by its alias on `committee`, else its
/// runtime and the first eight hex digits of its id (`agy-36358e84`); a
/// person by their name; `copilot (Speaker)`; never brackets, `senator::`
/// or a whole id. `aliases` is what is known of the Senate's aliases;
/// without them, the short form. A seat in another Senate is its short
/// name with that Senate's name (the app knows the alias a child declares,
/// and says that instead).
pub fn shown(
    mention: &Mention,
    committee: Option<&senate_core::CommitteeId>,
    aliases: Option<&senate_core::alias::KnownAliases>,
    locale: Locale,
) -> String {
    let senator = |p: &senate_core::SenatorName, c: Option<&senate_core::CommitteeId>| {
        senate_core::alias::display_name(aliases, c, p)
    };
    match mention {
        Mention::Senator(p) => senator(p, committee),
        Mention::AnyAgent => locale.pick("任一代理", "any agent").to_string(),
        Mention::Speaker => "Speaker".to_string(),
        Mention::SpeakerFor(p) => role(locale, &senator(p, committee), "Speaker"),
        Mention::Chair => locale.pick("主席", "chair").to_string(),
        Mention::Committee => locale.pick("委员会", "committee").to_string(),
        Mention::Guest(g) => g.to_string(),
        Mention::Locator(loc) => {
            let c = loc.committee();
            match (Mention::of(loc.address()), loc.senate()) {
                (Some(Mention::Senator(p)), Some(senate)) => role(
                    locale,
                    &senate_core::alias::short_name(&p),
                    senate.name().as_str(),
                ),
                (Some(Mention::Senator(p)), None) => {
                    let name = senator(&p, c);
                    c.map_or(name.clone(), |c| role(locale, &name, c.as_str()))
                }
                (Some(other), _) => {
                    let name = shown(&other, c, aliases, locale);
                    c.map_or(name.clone(), |c| role(locale, &name, c.as_str()))
                }
                (None, _) => loc.to_string(),
            }
        }
    }
}

/// `name (what)` / `name（what）`.
pub fn role(locale: Locale, name: &str, what: &str) -> String {
    match locale {
        Locale::Zh => format!("{name}（{what}）"),
        Locale::En => format!("{name} ({what})"),
    }
}

/// `text` with every bracketed mention in it written as people are shown
/// it (`name`: [`shown`], or the app's own resolution). Brackets that
/// hold anything else (`[1]`, `[draft]`) stay.
pub fn plain(text: &str, name: impl Fn(&Mention) -> String) -> String {
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for found in Mention::scan(text) {
        out.push_str(&text[at..found.range.start]);
        out.push_str(&name(&found.mention));
        at = found.range.end;
    }
    out.push_str(&text[at..]);
    out
}

/// What a desktop notification says about an event addressed to the
/// person: who, what they did, and its first line, every mention named
/// by `name` (`agy-36358e84 sent you a request: …`). The daemon's
/// notifier and the app say it the same way.
pub fn notification_line(
    from: &Address,
    on_behalf_of: Option<&Address>,
    kind: &Kind,
    escalated: bool,
    text: &str,
    locale: Locale,
    name: impl Fn(&Mention) -> String,
) -> String {
    let by = plain(&byline(from, on_behalf_of), &name);
    let verb = did(kind, escalated, locale);
    let line = plain(
        &format::one_line(text.lines().next().unwrap_or_default().trim()),
        &name,
    );
    if line.is_empty() {
        format!("{by} {verb}")
    } else {
        format!("{by} {verb}{}{line}", locale.pick("：", ": "))
    }
}

/// What the writer did, in a clause that follows their byline.
pub fn did(kind: &Kind, escalated: bool, locale: Locale) -> &'static str {
    if escalated {
        return locale.pick("把它转给了你", "escalated this to you");
    }
    match kind {
        Kind::Answer => locale.pick("回答了", "answered"),
        Kind::Note => locale.pick("留了一条 note", "left a note"),
        // A status that is no escalation asks an office that they hold.
        Kind::Question | Kind::Status => locale.pick("问了你", "asked you"),
        Kind::Request => locale.pick("向你提了一个 request", "sent you a request"),
        Kind::Decision => locale.pick("记了一个决定", "recorded a decision"),
        _ => locale.pick("写了", "wrote"),
    }
}

/// The commands for reading, answering and taking over thread `root`.
pub fn commands(
    committee: &senate_core::CommitteeId,
    root: senate_core::Seq,
    locale: Locale,
) -> String {
    match locale {
        Locale::Zh => format!(
            "读：`senate thread {root} --committee {committee}` · 回复：`senate reply {root} \
             --committee {committee} <文字>` · 接管：`senate take {root} --committee {committee}`"
        ),
        Locale::En => format!(
            "read: `senate thread {root} --committee {committee}` · reply: `senate reply {root} \
             --committee {committee} <text>` · take over: `senate take {root} --committee {committee}`"
        ),
    }
}

fn indented_lines(text: &str, max: usize, root: senate_core::Seq, locale: Locale) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = String::new();
    for line in lines.iter().take(max) {
        out.push_str("\n      ");
        out.push_str(&format::one_line(line));
    }
    if lines.len() > max {
        let more = lines.len() - max;
        out.push_str(&match locale {
            Locale::Zh => format!("\n      …（还有 {more} 行，见 `senate thread {root}`）"),
            Locale::En => format!("\n      … ({more} more lines: `senate thread {root}`)"),
        });
    }
    out
}

/// `thread 42`, which opens it.
fn thread_link(reply: &InboxReply, root: Seq, terminal: Option<Terminal>) -> String {
    let route = format!("thread/{}/{root}", reply.committee);
    crate::terminal::link(terminal, &format!("thread {root}"), &route)
}

/// What waits for the person and is no task thread: a proposal, or something
/// for an office they hold.
fn pending_line(
    reply: &InboxReply,
    row: &Pending,
    is_proposal: bool,
    locale: Locale,
    display_byline: &impl Fn(String) -> String,
    terminal: Option<Terminal>,
) -> String {
    let (c, root) = (&reply.committee, row.root);
    let thread = thread_link(reply, root, terminal);
    let title = format::one_line(&row.title);
    let by = display_byline(byline(&row.from, None));
    let mut out = format!("\n- {thread} · {title} · {by}");
    if let Some(text) = &row.text {
        out.push_str(&indented_lines(text, 24, root, locale));
    }
    out.push_str("\n    ");
    out.push_str(&match (is_proposal, locale) {
        (false, _) => commands(c, root, locale),
        (true, Locale::Zh) => format!(
            "议案，读：`senate proposal show {root} --committee {c}` · 批准：`senate proposal approve {root} \
             --committee {c}` · 否决：`senate proposal reject {root} --committee {c}`"
        ),
        (true, Locale::En) => format!(
            "a proposal, read: `senate proposal show {root} --committee {c}` · approve: `senate proposal approve \
             {root} --committee {c}` · reject: `senate proposal reject {root} --committee {c}`"
        ),
    });
    out
}

/// One thread that waits on the person: its title, what is new (who wrote
/// it, what kind, its first line), the escalation with its reason, and the
/// commands to read and answer.
fn person_thread(
    reply: &InboxReply,
    t: &ThreadSummary,
    locale: Locale,
    display_byline: &impl Fn(String) -> String,
    terminal: Option<Terminal>,
) -> String {
    let seen = reply.seen_of(t.root);
    let unread = t.unread_for(&reply.person, seen);
    let title = format::one_line(&t.title);
    let thread = thread_link(reply, t.root, terminal);
    let mut out = format!("\n- {thread} · {title}");
    if let Some((_, info)) = reply.handoffs.iter().find(|(seq, _)| *seq == t.root) {
        out.push_str(&format!(" · {}", crate::ipc::handoff_label(info, locale)));
    }
    if !unread.is_empty() {
        out.push_str(locale.pick(" · 对你是新的", " · new for you"));
    }
    let mut shown_escalation = false;
    let escalation = t.escalation.as_ref().filter(|e| e.to == reply.person);
    for d in &unread {
        if d.escalated {
            shown_escalation = true;
        }
        out.push_str(&directed_line(t, d, escalation, locale, display_byline));
    }
    if let Some(e) = escalation
        && !shown_escalation
    {
        // Seen, but it still waits: it lasts until they act.
        let by = display_byline(byline(&e.by, None));
        out.push_str(&format!(
            "\n    {by} {}{}",
            did(&Kind::Status, true, locale),
            locale.pick(
                "（你已看过，等你处理）：",
                " (seen; it waits until you act):"
            )
        ));
        out.push_str(&reason_lines(e.reason.as_deref(), t.root, locale));
    }
    // Asked of an office that they hold, so the thread does not name them.
    let asked = (reply.pending.iter().flatten())
        .filter(|row| row.root == t.root && escalation.is_none())
        .filter(|row| inbox_section::pending_section(row.reason) == InboxSection::Authorization)
        .filter(|row| !unread.iter().any(|d| d.seq == row.seq));
    for row in asked {
        if let Some(text) = &row.text {
            let by = display_byline(byline(&row.from, None));
            let verb = did(&Kind::Question, false, locale);
            out.push_str(&format!("\n    {by} {verb}{}", locale.pick("：", ":")));
            out.push_str(&indented_lines(text, 24, t.root, locale));
        }
    }
    out.push_str("\n    ");
    out.push_str(&commands(&reply.committee, t.root, locale));
    out
}

fn reason_lines(reason: Option<&str>, root: senate_core::Seq, locale: Locale) -> String {
    match reason.map(str::trim).filter(|r| !r.is_empty()) {
        Some(r) => indented_lines(r, 24, root, locale),
        None => format!(
            "\n      {}",
            locale.pick("（没有写原因）", "(no reason given)")
        ),
    }
}

/// One event addressed to the person, in a thread: `[by] answered: first
/// line`, or for an escalation the full reason under it.
fn directed_line(
    t: &ThreadSummary,
    d: &Directed,
    escalation: Option<&senate_core::Escalation>,
    locale: Locale,
    display_byline: &impl Fn(String) -> String,
) -> String {
    let by = display_byline(byline(&d.from, d.on_behalf_of.as_ref()));
    let verb = did(&d.kind, d.escalated, locale);
    if d.escalated {
        let reason = escalation
            .filter(|e| e.seq == d.seq)
            .and_then(|e| e.reason.as_deref())
            .unwrap_or(&d.line);
        return format!(
            "\n    {by} {verb}{}{}",
            locale.pick("：", ":"),
            reason_lines(Some(reason), t.root, locale)
        );
    }
    let line = format::one_line(&d.line);
    if line.trim().is_empty() {
        format!("\n    {by} {verb}")
    } else {
        format!(
            "\n    {by} {verb}{line_sep}{line}",
            line_sep = locale.pick("：", ": ")
        )
    }
}

/// What [`render_unified_inbox`] shows: the inbox and its companion lists.
#[derive(Clone, Copy)]
pub struct UnifiedInbox<'a> {
    pub reply: &'a InboxReply,
    pub approvals: &'a [Approval],
    pub prompts: &'a [SessionRow],
    pub docket: Option<&'a DocketReply>,
    pub docket_has_items: bool,
    /// The committee's open proposals, when [`InboxReply::pending`] can name one.
    pub proposals: &'a [ProposalSummary],
}

/// How [`render_unified_inbox`] shows it.
#[derive(Clone, Copy)]
pub struct InboxView<'a> {
    pub filter: InboxViewFilter,
    pub all: bool,
    pub locale: Locale,
    pub aliases: Option<&'a senate_core::alias::KnownAliases>,
    pub verbose: bool,
    /// The terminal it is printed to: section headings in colour there
    /// (unless `NO_COLOR`), plain when piped or `None`.
    pub terminal: Option<Terminal>,
}

/// Filter for [`render_unified_inbox`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InboxViewFilter {
    All,
    /// The authorization and hosted-prompt sections.
    Approvals,
    /// The acceptance and unread sections, and the agents' threads.
    Threads,
    Commissions,
}

impl InboxViewFilter {
    fn shows(self, section: InboxSection) -> bool {
        match self {
            Self::All => true,
            Self::Approvals => matches!(
                section,
                InboxSection::Authorization | InboxSection::HostedPrompt
            ),
            Self::Threads => matches!(section, InboxSection::Acceptance | InboxSection::Unread),
            Self::Commissions => false,
        }
    }
}

/// A section's heading: its name, how many, and the action it needs.
fn section_heading(
    section: InboxSection,
    n: usize,
    locale: Locale,
    terminal: Option<Terminal>,
) -> String {
    let title = section.title(locale);
    let action = section.action(locale);
    let heading = match locale {
        Locale::Zh => format!("{title}（{n} 项）——{action}："),
        Locale::En => format!("{title} ({n}) — {action}:"),
    };
    match terminal {
        Some(terminal) => terminal.emphasis(&heading).into_owned(),
        None => heading,
    }
}

fn render_prompt_line(row: &SessionRow, locale: Locale, terminal: Option<Terminal>) -> String {
    let label = row.label();
    let committee_tag = row
        .committee
        .as_ref()
        .map(|c| format!(" ({c})"))
        .unwrap_or_default();
    let tool = row
        .prompt
        .as_ref()
        .and_then(|p| p.tool.as_deref())
        .unwrap_or_else(|| locale.pick("权限请求", "permission prompt"));
    let screen_only = row.prompt.as_ref().is_some_and(|p| p.screen);
    let action = if screen_only {
        match locale {
            Locale::Zh => format!("在终端里回答：`senate attach {label}`"),
            Locale::En => format!("answer in its terminal: `senate attach {label}`"),
        }
    } else {
        match locale {
            Locale::Zh => format!(
                "允许：`senate session approve {label}` · 拒绝：`senate session approve {label} --deny`"
            ),
            Locale::En => format!(
                "allow: `senate session approve {label}` · deny: `senate session approve {label} --deny`"
            ),
        }
    };
    let name = crate::terminal::link(terminal, &label, &format!("session/{}", row.session_id));
    format!("\n- [prompt] {name}{committee_tag} · {tool}\n    {action}")
}

fn render_approval_line(approval: &Approval, locale: Locale) -> String {
    let summary = format::one_line(&approval.summary);
    let detail = approval
        .command
        .as_deref()
        .or(approval.cwd.as_deref())
        .map(format::one_line)
        .filter(|s| !s.is_empty());
    let mut out = format!("\n- [approval] {summary}");
    if let Some(detail) = detail {
        out.push_str(&format!(" · {detail}"));
    }
    let id = &approval.id;
    out.push_str(&match locale {
        Locale::Zh => format!("\n    编号：{id}（在 Senate App 的收件箱里点“允许”或“拒绝”）"),
        Locale::En => format!("\n    id: {id} (Allow or Deny in the Senate app's Inbox)"),
    });
    out
}

/// The section-specific action under a thread, above the read / reply /
/// take-over commands every thread has.
fn section_action(
    reply: &InboxReply,
    t: &ThreadSummary,
    section: InboxSection,
    locale: Locale,
) -> String {
    let c = &reply.committee;
    let root = t.root;
    let person = &reply.person;
    let mut out = String::new();
    match section {
        InboxSection::Authorization if inbox_section::authorizable_request(t, person) => {
            out.push_str(&match locale {
                Locale::Zh => format!(
                    "\n    授权：`senate thread authorize {root} --committee {c}` · 拒绝：`senate thread authorize {root} --committee {c} --refuse`"
                ),
                Locale::En => format!(
                    "\n    authorize: `senate thread authorize {root} --committee {c}` · refuse: `senate thread authorize {root} --committee {c} --refuse`"
                ),
            });
        }
        InboxSection::Authorization => {
            out.push_str(&match locale {
                Locale::Zh => format!("\n    决定：`senate reply {root} --committee {c} <文字>`"),
                Locale::En => format!("\n    decide: `senate reply {root} --committee {c} <text>`"),
            });
        }
        InboxSection::Acceptance => {
            // What was delivered, unless the news line above already says.
            if let Some(line) = t.answer_line.as_deref().map(format::one_line)
                && !line.trim().is_empty()
                && t.unread_for(person, reply.seen_of(root)).is_empty()
            {
                out.push_str(&match locale {
                    Locale::Zh => format!("\n    交付：{line}"),
                    Locale::En => format!("\n    delivered: {line}"),
                });
            }
            out.push_str(&match locale {
                Locale::Zh => format!("\n    验收：`senate inbox close {root} --committee {c}`"),
                Locale::En => format!("\n    accept: `senate inbox close {root} --committee {c}`"),
            });
        }
        InboxSection::Unread => {
            out.push_str(&match locale {
                Locale::Zh => format!("\n    标为已读：`senate inbox --mark-read --committee {c}`"),
                Locale::En => {
                    format!("\n    mark read: `senate inbox --mark-read --committee {c}`")
                }
            });
        }
        InboxSection::HostedPrompt => {}
    }
    if section == InboxSection::Authorization && inbox_section::awaits_acceptance_of(t, person) {
        out.push_str(&match locale {
            Locale::Zh => format!(
                "\n    它也在等你验收：决定之后用 `senate inbox close {root} --committee {c}` 验收"
            ),
            Locale::En => format!(
                "\n    it also awaits your acceptance: after deciding, `senate inbox close {root} --committee {c}`"
            ),
        });
    }
    out
}

/// Render the unified CLI `senate inbox` view, one section per kind of
/// item ([`InboxSection`]), each saying the action it needs and giving its
/// command: authorization (with the Speaker's desk), hosted prompts,
/// acceptance, unread updates; then My Commissions (what the person
/// sponsored that is in none of them) and the agents' own threads.
pub fn render_unified_inbox(inbox: UnifiedInbox<'_>, view: InboxView<'_>) -> String {
    render_unified_inbox_with_appointments(inbox, view, Some(&[]))
}

/// Include the private cards in the authorization count before deciding
/// whether the Speaker has an empty inbox. None means the read failed.
pub fn render_unified_inbox_with_appointments(
    inbox: UnifiedInbox<'_>,
    view: InboxView<'_>,
    appointments: Option<&[crate::ipc::AppointmentCard]>,
) -> String {
    let UnifiedInbox {
        reply,
        approvals,
        prompts,
        docket,
        docket_has_items,
        proposals,
    } = inbox;
    let InboxView {
        filter,
        all,
        locale,
        aliases,
        verbose,
        terminal,
    } = view;
    let display_byline = |by: String| -> String {
        if verbose {
            by
        } else {
            senate_core::alias::display_mentions(&by, aliases, Some(&reply.committee))
        }
    };

    let waiting_prompts: Vec<&SessionRow> = prompts
        .iter()
        .filter(|r| inbox_section::session_section(r).is_some())
        .collect();
    // What the server lists as the person's is on the desk below, or here.
    let on_desk: HashSet<Seq> = docket
        .iter()
        .filter(|_| reply.pending.is_some())
        .flat_map(|desk| desk.senates.iter().flat_map(|senate| &senate.pages))
        .filter(|page| page.committee == reply.committee)
        .flat_map(|page| page.items.iter().map(|item| item.event.seq))
        .collect();
    let mut sectioned: Vec<(InboxSection, &ThreadSummary)> = Vec::new();
    let mut rest: Vec<&ThreadSummary> = Vec::new();
    for t in reply.threads.iter().filter(|t| !on_desk.contains(&t.root)) {
        match reply.section_of(t) {
            Some(section) => sectioned.push((section, t)),
            None => rest.push(t),
        }
    }
    let other: Vec<&Pending> = (reply.pending.iter().flatten())
        .filter(|row| !on_desk.contains(&row.root))
        .filter(|row| !reply.threads.iter().any(|t| t.root == row.root))
        .collect();
    // News first within a section; the daemon's order otherwise.
    sectioned.sort_by_key(|(section, t)| {
        (
            *section,
            reply.waits_on_person(t).is_none_or(|w| w.unread.is_none()),
        )
    });
    let listed: HashSet<Seq> = sectioned.iter().map(|(_, t)| t.root).collect();
    let of = |section: InboxSection| -> Vec<&ThreadSummary> {
        sectioned
            .iter()
            .filter(|(s, _)| *s == section)
            .map(|(_, t)| *t)
            .collect()
    };

    let mut sponsored: Vec<(CommissionBucket, &ThreadSummary)> = Vec::new();
    let mut others: Vec<&ThreadSummary> = Vec::new();
    for t in rest {
        let seen = reply.seen_of(t.root);
        let bucket = t.commission_bucket(seen);
        if t.is_sponsored_by(&reply.person) && bucket != CommissionBucket::CompletedRead {
            sponsored.push((bucket, t));
            if !t.is_settled() {
                others.push(t);
            }
        } else {
            others.push(t);
        }
    }
    // In Commissions-only mode, every sponsored thread, sectioned or not.
    if filter == InboxViewFilter::Commissions {
        for (_, t) in &sectioned {
            let bucket = t.commission_bucket(reply.seen_of(t.root));
            if t.is_sponsored_by(&reply.person) && bucket != CommissionBucket::CompletedRead {
                sponsored.push((bucket, *t));
            }
        }
    }
    sponsored.sort_by_key(|(bucket, t)| (*bucket, std::cmp::Reverse(t.updated), t.root));

    let docket_count: usize = docket.map_or(0, |d| {
        d.senates
            .iter()
            .flat_map(|s| &s.pages)
            .map(|p| p.items.len())
            .sum()
    });
    let show_docket = docket.is_some_and(|d| !d.senates.is_empty() && (docket_has_items || all));

    let mut sections: Vec<String> = Vec::new();
    let mut showed_thread_or_commission = false;

    for section in InboxSection::ALL {
        if !filter.shows(section) {
            continue;
        }
        let threads = of(section);
        let mut other: Vec<&Pending> = other.clone();
        other.retain(|row| inbox_section::pending_section(row.reason) == section);
        let mut body = String::new();
        let mut n = threads.len() + other.len();
        match section {
            InboxSection::HostedPrompt => {
                n += waiting_prompts.len() + approvals.len();
                for row in &waiting_prompts {
                    body.push_str(&render_prompt_line(row, locale, terminal));
                }
                for item in approvals {
                    body.push_str(&render_approval_line(item, locale));
                }
            }
            InboxSection::Authorization => {
                if appointments.is_none() {
                    sections.push(locale.pick(
                        "无法读取任命申请。请运行 senate appointment list 重试。",
                        "Could not read appointment requests. Retry with senate appointment list.",
                    ).to_owned());
                }
                let appointments = appointments.unwrap_or_default();
                n += docket_count + appointments.len();
                for card in appointments {
                    let state = if card.state == crate::ipc::AppointmentState::Approved {
                        locale.pick("已同意，等待任命", "Approved, appointment pending")
                    } else {
                        locale.pick("等待 Speaker 答复", "Awaiting the Speaker")
                    };
                    body.push_str(&format!("\n  {} · {state} · {}", card.id, card.question));
                    for (label, items) in [
                        (locale.pick("已完成", "Completed"), &card.completed),
                        (locale.pick("待处理", "Pending"), &card.pending),
                    ] {
                        if !items.is_empty() {
                            let names = items
                                .iter()
                                .map(ToString::to_string)
                                .collect::<Vec<_>>()
                                .join(", ");
                            body.push_str(&format!("\n    {label} · {names}"));
                        }
                    }
                    if let Some(reason) = &card.reason {
                        body.push_str(&format!("\n    {reason}"));
                    }
                    if let Some(alias) = &card.quoted_alias {
                        body.push_str(&format!("\n    {alias}"))
                    }
                    if let Some(note) = &card.quoted_note {
                        body.push_str(&format!("\n    {note}"))
                    }
                    if card.recent_refusal {
                        body.push_str(locale.pick(
                            "\n    过去一天内拒绝过同一人对该委员会的申请。",
                            "\n    A session of this person was refused for this committee in the last day.",
                        ))
                    }
                }
            }

            InboxSection::Acceptance | InboxSection::Unread => {}
        }
        for row in other {
            let is_proposal = proposals.iter().any(|p| p.root_seq == row.root);
            let line = pending_line(reply, row, is_proposal, locale, &display_byline, terminal);
            body.push_str(&line);
        }
        for t in &threads {
            let mut line = person_thread(reply, t, locale, &display_byline, terminal);
            // The section's own action goes above the commands line.
            let action = section_action(reply, t, section, locale);
            match line.rfind("\n    ") {
                Some(at) => line.insert_str(at, &action),
                None => line.push_str(&action),
            }
            body.push_str(&line);
            showed_thread_or_commission = true;
        }
        let docket_here = section == InboxSection::Authorization && show_docket;
        if n == 0 && !docket_here {
            continue;
        }
        let mut sec = section_heading(section, n, locale, terminal);
        sec.push_str(&body);
        if docket_here && let Some(docket_reply) = docket {
            sec.push_str("\n\n");
            sec.push_str(preside::render_docket(docket_reply, locale).trim_end());
        }
        sections.push(sec);
    }
    if sections.is_empty() && filter == InboxViewFilter::Approvals {
        sections.push(
            locale
                .pick(
                    "没有待授权的事项或待回答的提示。",
                    "Nothing waits for your authorization or at a prompt.",
                )
                .to_string(),
        );
    }
    if filter == InboxViewFilter::Threads
        && !sectioned.iter().any(|(s, _)| filter.shows(*s))
        && others.is_empty()
        && !mcp::has_receipts(reply)
    {
        let c = &reply.committee;
        sections.push(match locale {
            Locale::Zh => format!("{c} 上没有在等你的 thread。"),
            Locale::En => format!("No threads waiting on you on {c}."),
        });
    }

    if matches!(filter, InboxViewFilter::All | InboxViewFilter::Commissions) {
        let shown_commissions: Vec<(CommissionBucket, &ThreadSummary)> =
            if filter == InboxViewFilter::All {
                sponsored
                    .into_iter()
                    .filter(|(_, t)| !listed.contains(&t.root))
                    .collect()
            } else {
                sponsored
            };
        if !shown_commissions.is_empty() {
            let c = &reply.committee;
            let n = shown_commissions.len();
            let mut sec = match locale {
                Locale::Zh => format!("委派追踪（{c}，{n} 个）——进展供你了解，无需操作："),
                Locale::En => {
                    format!("My Commissions ({c}, {n}) — for your information, no action needed:")
                }
            };
            for (bucket, t) in shown_commissions {
                sec.push_str(&commission_line(
                    reply,
                    t,
                    bucket,
                    locale,
                    &display_byline,
                    terminal,
                ));
            }
            sections.push(sec);
            showed_thread_or_commission = true;
        } else if filter == InboxViewFilter::Commissions {
            let c = &reply.committee;
            sections.push(match locale {
                Locale::Zh => format!("{c} 上没有进行中的委派追踪。"),
                Locale::En => format!("No active commissions on {c}."),
            });
        }
    }

    let how = if all { ShowAll::Flag } else { ShowAll::Param };
    if matches!(filter, InboxViewFilter::All | InboxViewFilter::Threads) {
        if others.is_empty() && !mcp::has_receipts(reply) {
            if sections.is_empty() {
                let c = &reply.committee;
                let mut empty = match locale {
                    Locale::Zh => format!("{c} 上没有在等你的事项。"),
                    Locale::En => format!("Nothing waits on you on {c}."),
                };
                if let Some(line) = mcp::settled_line(reply.settled, how, locale) {
                    empty.push('\n');
                    empty.push_str(&line);
                }
                sections.push(empty);
            } else if let Some(line) = mcp::settled_line(reply.settled, how, locale) {
                sections.push(line);
            }
        } else {
            let rest = InboxReply {
                threads: others.into_iter().cloned().collect(),
                ..reply.clone()
            };
            sections.push(mcp::render_inbox(&rest, locale, how));
        }
    }

    if (showed_thread_or_commission || reply.settled > 0)
        && matches!(
            filter,
            InboxViewFilter::All | InboxViewFilter::Threads | InboxViewFilter::Commissions
        )
    {
        let c = &reply.committee;
        sections.push(match locale {
            Locale::Zh => {
                format!("关闭已完成的 thread：`senate inbox close <seq> --committee {c}`")
            }
            Locale::En => {
                format!("Close a settled thread: `senate inbox close <seq> --committee {c}`")
            }
        });
    }

    sections.join("\n\n")
}

/// `senate inbox`: first what waits on the person (the news for them
/// marked, who wrote it, the kind, its first line, an escalation's reason),
/// then the threads that wait on their agents or are parked on them, then
/// how many settled ones were left out. With nothing for the person it is
/// the agents' listing ([`mcp::render_inbox`]).
pub fn render_inbox(reply: &InboxReply, locale: Locale, how: ShowAll) -> String {
    render_person_inbox(reply, locale, how, |by| by)
}

fn commission_bucket_label(bucket: CommissionBucket, locale: Locale) -> &'static str {
    match (bucket, locale) {
        (CommissionBucket::Blocked, Locale::Zh) => "阻塞中",
        (CommissionBucket::Blocked, Locale::En) => "blocked",
        (CommissionBucket::PendingAcceptance, Locale::Zh) => "待验收",
        (CommissionBucket::PendingAcceptance, Locale::En) => "pending acceptance",
        (CommissionBucket::CompletedUnread, Locale::Zh) => "已完成（未读）",
        (CommissionBucket::CompletedUnread, Locale::En) => "completed (unread)",
        (CommissionBucket::InProgress, Locale::Zh) => "推进中",
        (CommissionBucket::InProgress, Locale::En) => "in progress",
        (CommissionBucket::CompletedRead, Locale::Zh) => "已完成",
        (CommissionBucket::CompletedRead, Locale::En) => "completed",
    }
}

fn commission_line(
    reply: &InboxReply,
    t: &ThreadSummary,
    bucket: CommissionBucket,
    locale: Locale,
    display_byline: &impl Fn(String) -> String,
    terminal: Option<Terminal>,
) -> String {
    let title = format::one_line(&t.title);
    let label = commission_bucket_label(bucket, locale);
    let c = &reply.committee;
    let thread = thread_link(reply, t.root, terminal);
    let mut out = format!("\n- [{label}] {thread} · {title}");
    if let Some(phase) = t.phase.as_deref() {
        out.push_str(&format!(" · {phase}"));
    }
    if let Some(next_owner) = &t.next_owner {
        let who = display_byline(next_owner.in_text());
        out.push_str(&match locale {
            Locale::Zh => format!(" · 下一责任人：{who}"),
            Locale::En => format!(" · next owner: {who}"),
        });
    }
    let detail = match bucket {
        CommissionBucket::Blocked => t
            .escalation
            .as_ref()
            .and_then(|e| e.reason.as_deref())
            .or(t.reason.as_deref()),
        CommissionBucket::CompletedUnread | CommissionBucket::CompletedRead => {
            t.answer_line.as_deref()
        }
        CommissionBucket::PendingAcceptance => t
            .answer_line
            .as_deref()
            .or_else(|| t.steps.last().map(|s| s.label.as_str())),
        CommissionBucket::InProgress => t.steps.last().map(|s| s.label.as_str()),
    };
    if let Some(detail) = detail {
        let detail = display_byline(format::one_line(detail));
        if !detail.is_empty() {
            out.push_str(&format!("\n    {detail}"));
        }
    }
    if !t.artifacts.is_empty() {
        let list = t
            .artifacts
            .iter()
            .map(|a| format!("{}={}", a.label, a.value))
            .collect::<Vec<_>>()
            .join(", ");
        out.push_str(&match locale {
            Locale::Zh => format!("\n    产物：{list}"),
            Locale::En => format!("\n    artifacts: {list}"),
        });
    }
    if let Some(downstream) = &t.linked_downstream {
        let authorization = downstream
            .forwarded_request_state
            .map(|state| format!(" · {}", state.label(locale)))
            .unwrap_or_default();
        let ds_phase = downstream
            .phase
            .as_deref()
            .map(|p| format!(" · {p}"))
            .unwrap_or_default();
        let ds_steps = if downstream.steps_total > 0 {
            format!(" · {}/{}", downstream.steps_done, downstream.steps_total)
        } else {
            String::new()
        };
        out.push_str(&match locale {
            Locale::Zh => format!(
                "\n    下游状态：{} #{} · {}{authorization}{ds_phase}{ds_steps}",
                downstream.committee, downstream.root, downstream.state
            ),
            Locale::En => format!(
                "\n    downstream: {} #{} · {}{authorization}{ds_phase}{ds_steps}",
                downstream.committee, downstream.root, downstream.state
            ),
        });
    }
    let root = t.root;
    out.push_str(&match locale {
        Locale::Zh => format!("\n    阅读：`senate thread {root} --committee {c}`"),
        Locale::En => format!("\n    read: `senate thread {root} --committee {c}`"),
    });
    out
}

fn render_person_inbox(
    reply: &InboxReply,
    locale: Locale,
    how: ShowAll,
    display_byline: impl Fn(String) -> String,
) -> String {
    let (mut mine, rest): (Vec<&ThreadSummary>, Vec<&ThreadSummary>) = reply
        .threads
        .iter()
        .partition(|t| reply.waits_on_person(t).is_some());
    let mut sponsored: Vec<(CommissionBucket, &ThreadSummary)> = Vec::new();
    let mut others: Vec<&ThreadSummary> = Vec::new();
    for t in rest {
        let seen = reply.seen_of(t.root);
        let bucket = t.commission_bucket(seen);
        if t.is_sponsored_by(&reply.person) && bucket != CommissionBucket::CompletedRead {
            sponsored.push((bucket, t));
            if !t.is_settled() {
                others.push(t);
            }
        } else {
            others.push(t);
        }
    }
    if mine.is_empty() && sponsored.is_empty() {
        return mcp::render_inbox(reply, locale, how);
    }
    let mut out = String::new();
    if !mine.is_empty() {
        // News first; the order of the daemon's listing within each.
        mine.sort_by_key(|t| reply.waits_on_person(t).is_none_or(|w| w.unread.is_none()));
        let news = mine
            .iter()
            .filter(|t| reply.waits_on_person(t).is_some_and(|w| w.unread.is_some()))
            .count();
        let me = Address::senior(&reply.person).in_text();
        let c = &reply.committee;
        let n = mine.len();
        out.push_str(&match locale {
            Locale::Zh => {
                format!("{c} 上有 {n} 个 thread 在等你（{me}），其中 {news} 个有新内容：")
            }
            Locale::En => format!("{n} thread(s) on {c} wait on you ({me}); {news} with news:"),
        });
        for t in &mine {
            out.push_str(&person_thread(reply, t, locale, &display_byline, None));
        }
    }
    if !sponsored.is_empty() {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        sponsored.sort_by_key(|(bucket, t)| (*bucket, std::cmp::Reverse(t.updated), t.root));
        let c = &reply.committee;
        let n = sponsored.len();
        out.push_str(&match locale {
            Locale::Zh => format!("委派追踪（{c}，{n} 个）："),
            Locale::En => format!("My Commissions ({c}, {n}):"),
        });
        for (bucket, t) in sponsored {
            out.push_str(&commission_line(
                reply,
                t,
                bucket,
                locale,
                &display_byline,
                None,
            ));
        }
    }
    if others.is_empty() && !mcp::has_receipts(reply) {
        if let Some(line) = mcp::settled_line(reply.settled, how, locale) {
            out.push('\n');
            out.push_str(&line);
        }
    } else {
        out.push_str("\n\n");
        let rest = InboxReply {
            threads: others.into_iter().cloned().collect(),
            ..reply.clone()
        };
        out.push_str(&mcp::render_inbox(&rest, locale, how));
    }
    out
}

/// The threads [`render_inbox`] lists as waiting on the person or completed
/// commissions unread by them, with the seq to mark each seen up to (its last event).
pub fn unread_marks(reply: &InboxReply) -> Vec<crate::ipc::ThreadSeen> {
    reply
        .threads
        .iter()
        .filter(|t| {
            reply.waits_on_person(t).is_some_and(|w| w.unread.is_some())
                || (t.is_sponsored_by(&reply.person)
                    && t.commission_bucket(reply.seen_of(t.root))
                        == CommissionBucket::CompletedUnread)
        })
        .map(|t| crate::ipc::ThreadSeen {
            thread: t.root,
            seen: t.updated,
        })
        .collect()
}

/// `senate inbox --mark-read`: what it did.
pub fn render_marked(n: usize, locale: Locale) -> String {
    match locale {
        Locale::Zh => format!("已把 {n} 个 thread 标为已读（升级转给你的仍在等你处理）。"),
        Locale::En => {
            format!("Marked {n} thread(s) as read (escalations to you still wait until you act).")
        }
    }
}

/// Most lines of an event's text a `watch` block shows.
const NEWS_LINES: usize = 6;

/// One event addressed to the person, as `senate inbox --follow` prints it: the
/// byline, what it did, when, where; the first lines of what it says; the
/// commands to read and reply.
pub fn render_news(
    event: &senate_core::Event,
    escalated: bool,
    text: &str,
    locale: Locale,
) -> String {
    render_news_with(event, escalated, text, locale, None, format::Clock::Utc)
}

/// [`render_news`] with the text laid out by `lay_out` (Markdown for a
/// terminal: [`format::terminal_markdown`]) before its first lines are
/// taken.
pub fn render_news_with(
    event: &senate_core::Event,
    escalated: bool,
    text: &str,
    locale: Locale,
    lay_out: Option<&dyn Fn(&str) -> String>,
    clock: format::Clock,
) -> String {
    let root = event.thread.unwrap_or(event.seq);
    let by = format::author(event, locale);
    let verb = did(&event.kind, escalated, locale);
    let c = &event.committee;
    let mut out = match locale {
        Locale::Zh => format!(
            "{by} {verb} · {} · {c} · thread {root}",
            clock.stamp(event.ts)
        ),
        Locale::En => format!(
            "{by} {verb} · {} · {c} · thread {root}",
            clock.stamp(event.ts)
        ),
    };
    let text = if event.from.as_guest().is_some()
        || event
            .on_behalf_of
            .as_ref()
            .is_some_and(|by| by.as_guest().is_some())
    {
        std::borrow::Cow::Owned(senate_core::worker::display_body(text))
    } else {
        std::borrow::Cow::Borrowed(text)
    };
    let laid_out = lay_out.map(|lay_out| lay_out(text.trim()));
    let lines: Vec<&str> = laid_out
        .as_deref()
        .unwrap_or(&text)
        .trim()
        .lines()
        .collect();
    if lines.is_empty() {
        out.push_str(&format!(
            "\n  {}",
            locale.pick("（没有写原因）", "(nothing written)")
        ));
    }
    for line in lines.iter().take(NEWS_LINES) {
        out.push_str("\n  ");
        if laid_out.is_some() {
            // Already made printable, with its styles kept.
            out.push_str(line);
        } else {
            out.push_str(&format::one_line(line));
        }
    }
    if lines.len() > NEWS_LINES {
        out.push_str("\n  …");
    }
    out.push_str(&match locale {
        Locale::Zh => format!(
            "\n  读：`senate thread {root} --committee {c}` · 回复：`senate reply {root} --committee {c} <文字>`"
        ),
        Locale::En => format!(
            "\n  read: `senate thread {root} --committee {c}` · reply: `senate reply {root} --committee {c} <text>`"
        ),
    });
    out
}

/// What `senate inbox --follow` says on stderr when it starts.
pub fn render_watching(
    committee: Option<&senate_core::CommitteeId>,
    locale: Locale,
    clock: format::Clock,
) -> String {
    let watching = watching(committee, locale);
    match (clock.zone(), locale) {
        (None, _) => watching,
        (Some(zone), Locale::Zh) => format!("{watching}（本地时间，{zone}）"),
        (Some(zone), Locale::En) => format!("{watching} Times are local ({zone})."),
    }
}

fn watching(committee: Option<&senate_core::CommitteeId>, locale: Locale) -> String {
    match (committee, locale) {
        (Some(c), Locale::Zh) => format!("正在看 {c} 上给你的消息（Ctrl-C 结束）……"),
        (Some(c), Locale::En) => {
            format!("Watching what is addressed to you on {c} (Ctrl-C to stop)…")
        }
        (None, Locale::Zh) => "正在看这台机器上各委员会里给你的消息（Ctrl-C 结束）……".to_string(),
        (None, Locale::En) => {
            "Watching what is addressed to you on this machine's committees (Ctrl-C to stop)…"
                .to_string()
        }
    }
}

/// `senate inbox --follow` lost the daemon.
pub fn render_watch_closed(locale: Locale) -> &'static str {
    locale.pick(
        "守护进程关闭了连接；重新运行 `senate inbox --follow`。",
        "the daemon closed the connection; run `senate inbox --follow` again.",
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use senate_core::alias::{CommitteeAliases, KnownAliases};
    use senate_core::{CommitteeId, SenatorName};

    const AGY: &str = "agy-36358e84-ac54-409e-beb4-9b57f93310e0";

    fn c(name: &str) -> CommitteeId {
        CommitteeId::new(name).unwrap()
    }

    fn senator(name: &str) -> Address {
        Address::senator(&name.parse::<SenatorName>().unwrap())
    }

    /// `ledger` is an alias of a Codex session on `payments`.
    fn aliases() -> KnownAliases {
        let mut t = CommitteeAliases::new();
        t.set(
            &c("payments"),
            "ledger".parse().unwrap(),
            "codex-01a206b8-8ed9-7a73-934c-f967b877774a"
                .parse()
                .unwrap(),
        )
        .unwrap();
        KnownAliases::Scoped(t)
    }

    fn line(
        from: &Address,
        kind: Kind,
        text: &str,
        committee: &str,
        aliases: Option<&KnownAliases>,
    ) -> String {
        let committee = c(committee);
        notification_line(from, None, &kind, false, text, Locale::En, |m| {
            shown(m, Some(&committee), aliases, Locale::En)
        })
    }

    #[test]
    fn wendells_two_notifications_name_the_agent_by_its_short_form() {
        // As seen on 0.10.0 (before): the whole id, bracketed, in the
        // byline and in the quoted line.
        let request = format!("From `ibot::chair` ([senator::{AGY}]): please review the dial plan");
        assert_eq!(
            line(&senator(AGY), Kind::Request, &request, "ibot", None),
            "agy-36358e84 sent you a request: From `ibot::chair` (agy-36358e84): please review the dial plan"
        );
        assert_eq!(
            line(
                &senator(AGY),
                Kind::Question,
                "(Re-sending from `ibot` thread 99 because `dial::chair` is currently not seated.)",
                "ibot",
                None,
            ),
            "agy-36358e84 asked you: (Re-sending from `ibot` thread 99 because `dial::chair` is currently not seated.)"
        );
    }

    #[test]
    fn an_agent_with_an_alias_a_person_and_the_speaker() {
        let a = aliases();
        let ledger = senator("codex-01a206b8-8ed9-7a73-934c-f967b877774a");
        // With its alias on the committee in view.
        assert_eq!(
            line(&ledger, Kind::Answer, "done", "payments", Some(&a)),
            "ledger answered: done"
        );
        // On another committee, where it has none: the short form.
        assert_eq!(
            line(&ledger, Kind::Answer, "done", "docs", Some(&a)),
            "codex-01a206b8 answered: done"
        );
        // A person by their name.
        assert_eq!(
            line(
                &senator("alice"),
                Kind::Note,
                "hi [senator::bob]",
                "docs",
                None
            ),
            "alice left a note: hi bob"
        );
        // The Speaker, and the Speaker speaking for an agent.
        let speaker = Address::Speaker;
        assert_eq!(
            line(&speaker, Kind::Question, "", "docs", None),
            "Speaker asked you"
        );
        assert_eq!(
            shown(
                &Mention::SpeakerFor("copilot".parse().unwrap()),
                None,
                None,
                Locale::En
            ),
            "copilot (Speaker)"
        );
        // Brackets that are not a mention stay.
        assert_eq!(
            plain("see [1] and [draft]", |_| "x".into()),
            "see [1] and [draft]"
        );
    }
}

#[cfg(test)]
#[test]
fn followed_news_is_laid_out_as_markdown_only_when_asked() {
    use senate_core::{Address, CommitteeId, Kind, Name, NewEvent, Seq};
    let event = NewEvent::new(
        CommitteeId::new("refund").unwrap(),
        Kind::Answer,
        "senator::rev".parse::<Address>().unwrap(),
        "The **limit** is in `config.rs`.",
    )
    .to(Address::senior(&Name::new("alice").unwrap()))
    .into_event(Seq(9), chrono::Utc::now());
    let raw = render_news(&event, false, &event.body, Locale::En);
    assert!(
        raw.contains("\n  The **limit** is in `config.rs`."),
        "{raw}"
    );
    let plain = senate_markdown::Terminal::new(60, senate_markdown::Color::None);
    let lay_out = |text: &str| format::markdown_for(plain, text);
    let laid = render_news_with(
        &event,
        false,
        &event.body,
        Locale::En,
        Some(&lay_out),
        format::Clock::Local,
    );
    assert!(!laid.contains(" UTC ·"), "{laid}");
    assert!(laid.contains("\n  The limit is in config.rs."), "{laid}");
    assert!(
        laid.contains("read: `senate thread 9 --committee refund`"),
        "{laid}"
    );
}

#[cfg(test)]
#[test]
fn sponsored_commissions_render_sorted_and_mark_unread_completions() {
    use chrono::Utc;
    use senate_core::{CommitteeId, Name, SenatorName, Seq, StatusState};

    let alice = Name::new("alice").unwrap();
    let alice_senator: SenatorName = "alice".parse().unwrap();
    let codex: SenatorName = "codex".parse().unwrap();
    let now = Utc::now();
    let thread = |root: u64, state: StatusState, answer_seq: Option<u64>| {
        let root_seq = Seq(root);
        let updated = Seq(answer_seq.unwrap_or(root + 1));
        serde_json::from_value::<ThreadSummary>(serde_json::json!({
            "root": root_seq,
            "kind": Kind::Request,
            "from": Address::senator(&alice_senator),
            "to": vec![Address::senator(&codex)],
            "agents": vec![codex.clone()],
            "title": format!("task {root}"),
            "state": state,
            "since": root_seq,
            "since_ts": now,
            "updated": updated,
            "answered": answer_seq.is_some(),
            "answered_by": answer_seq.map(|_| Address::senator(&codex)),
            "answer_seq": answer_seq.map(Seq),
            "answer_line": answer_seq.map(|_| "done")
        }))
        .expect("valid fixture")
    };
    let reply = InboxReply {
        awaiting_chair: Vec::new(),
        handoffs: Vec::new(),
        committee: CommitteeId::new("refund").unwrap(),
        agents: vec![alice_senator.clone()],
        person: alice,
        threads: vec![
            thread(1, StatusState::Processing, None),
            thread(2, StatusState::Active, Some(10)),
            thread(3, StatusState::Suspended, None),
            thread(4, StatusState::Active, Some(15)),
        ],
        settled: 0,
        seen: vec![crate::ipc::ThreadSeen {
            thread: Seq(4),
            seen: Seq(15),
        }],
        at_desk: Vec::new(),
        pending: None,
    };
    let rendered = render_inbox(&reply, Locale::En, ShowAll::Flag);
    let commissions_section = rendered.split("\n\n").next().unwrap();
    assert!(
        commissions_section.contains("My Commissions (refund, 3):"),
        "{rendered}"
    );
    let idx_blocked = commissions_section.find("[blocked] thread 3").unwrap();
    let idx_completed = commissions_section
        .find("[completed (unread)] thread 2")
        .unwrap();
    let idx_progress = commissions_section.find("[in progress] thread 1").unwrap();
    assert!(
        idx_blocked < idx_completed && idx_completed < idx_progress,
        "{rendered}"
    );
    assert!(
        !commissions_section.contains("thread 4"),
        "CompletedRead should be hidden from My Commissions: {rendered}"
    );

    let marks = unread_marks(&reply);
    assert_eq!(marks.len(), 1);
    assert_eq!(marks[0].thread, Seq(2));
    assert_eq!(marks[0].seen, Seq(10));

    // PendingAcceptance + structured metadata + linked_downstream rendering
    let mut pa = thread(5, StatusState::Active, Some(18));
    pa.phase = Some("staging-verified".into());
    pa.next_owner = Some(Address::senator(&alice_senator));
    pa.awaiting_acceptance = true;
    pa.artifacts = vec![senate_core::ArtifactRef {
        label: "commit".into(),
        value: "792bbadf".into(),
    }];
    pa.linked_downstream = Some(senate_core::LinkedTaskSummary {
        committee: CommitteeId::new("feishu-botd").unwrap(),
        root: Seq(99),
        state: StatusState::Suspended,
        phase: Some("wait-secret".into()),
        steps_done: 2,
        steps_total: 3,
        escalation: None,
        artifacts: Vec::new(),
        next_owner: None,
        awaiting_acceptance: false,
        updated: Seq(105),
        forwarded_request_state: None,
    });
    let pa_reply = InboxReply {
        threads: vec![pa],
        seen: vec![crate::ipc::ThreadSeen {
            thread: Seq(5),
            seen: Seq(18),
        }],
        ..reply
    };
    let pa_rendered = render_inbox(&pa_reply, Locale::En, ShowAll::Flag);
    assert!(
        pa_rendered.contains("[pending acceptance] thread 5 · task 5 · staging-verified · next owner: [senator::alice]"),
        "{pa_rendered}"
    );
    assert!(
        pa_rendered.contains("artifacts: commit=792bbadf"),
        "{pa_rendered}"
    );
    assert!(
        pa_rendered.contains("downstream: feishu-botd #99 · suspended · wait-secret · 2/3"),
        "{pa_rendered}"
    );
}

#[cfg(test)]
mod unified_tests;
