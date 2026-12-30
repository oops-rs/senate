//! `senate inbox` as the person reads it: one section per kind of item,
//! each with its action and command. The fixture is a synthetic committee
//! log folded as the server folds it; the expected text is in
//! `snapshots/` (rewrite with `SENATE_UPDATE_SNAPSHOTS=1`).

use super::*;
use crate::ipc::{HostState, HostedPrompt, ThreadSeen};
use crate::terminal::Terminal;
use chrono::{TimeZone, Utc};
use senate_core::{
    CommitteeId, Name, NewEvent, People, StatusPayload, StatusState, TaskBoard, meta,
};

struct Fixture {
    reply: InboxReply,
    approvals: Vec<Approval>,
    prompts: Vec<SessionRow>,
}

fn addr(text: &str) -> Address {
    text.parse().unwrap()
}

fn escalate(to: &str, reason: &str) -> StatusPayload {
    let mut p = StatusPayload::new(StatusState::Suspended);
    p.escalated_to = Some(Name::new(to).unwrap());
    p.reason = Some(reason.into());
    p
}

fn delivered() -> StatusPayload {
    let mut p = StatusPayload::new(StatusState::Active);
    p.awaiting_acceptance = true;
    p
}

/// One of each: an escalated delivery, a request the Speaker parked on
/// the person, delivered work, an unread answer, a commission in progress
/// and an agent's own thread; two hosted prompts and a relayed approval.
fn fixture() -> Fixture {
    let committee = CommitteeId::new("payments").unwrap();
    let mut board = TaskBoard::new(People::new(["alice", "bob"].map(|h| Name::new(h).unwrap())));
    let ts = Utc.with_ymd_and_hms(2026, 12, 18, 9, 0, 0).unwrap();
    let mut seq = 0;
    let mut put = |e: NewEvent| {
        seq += 1;
        board.observe(&e.into_event(Seq(seq), ts));
        Seq(seq)
    };
    let ev =
        |kind, from: &str, body: &str| NewEvent::new(committee.clone(), kind, addr(from), body);
    let status = |root: Seq, from: &str, p: StatusPayload| {
        NewEvent::new(committee.clone(), Kind::Status, addr(from), "")
            .in_thread(root)
            .with_meta(meta::STATUS, p.value())
    };

    let rollout =
        put(ev(Kind::Request, "senator::alice", "Roll out v2").to(addr("senator::codex")));
    put(status(rollout, "senator::codex", delivered()));
    put(status(
        rollout,
        "senator::codex",
        escalate("alice", "Ship v2 to all regions, or EU first?"),
    ));

    let keys = put(
        ev(Kind::Request, "senator::copilot", "Rotate the signing keys").to(addr("senator::codex")),
    );
    put(status(
        keys,
        "speaker",
        escalate("alice", "A change request goes to the person first"),
    ));

    let retry = put(
        ev(Kind::Request, "senator::alice", "Write the retry policy").to(addr("senator::codex")),
    );
    put(ev(
        Kind::Answer,
        "senator::codex",
        "Done: exponential backoff, 5 tries",
    )
    .to(addr("senator::alice"))
    .in_thread(retry));
    put(status(retry, "senator::codex", delivered()));

    let ci = put(ev(Kind::Question, "senator::alice", "Is CI green?").to(addr("senator::copilot")));
    put(
        ev(Kind::Answer, "senator::copilot", "Yes, all 412 tests pass")
            .to(addr("senator::alice"))
            .in_thread(ci),
    );

    put(ev(Kind::Request, "senator::alice", "Profile the ledger").to(addr("senator::codex")));
    put(ev(Kind::Question, "senator::bob", "Which schema version?").to(addr("senator::codex")));

    let reply = InboxReply {
        awaiting_chair: Vec::new(),
        handoffs: Vec::new(),
        committee: committee.clone(),
        agents: vec!["codex".parse().unwrap(), "copilot".parse().unwrap()],
        person: Name::new("alice").unwrap(),
        threads: board.threads(None).into_iter().cloned().collect(),
        settled: 1,
        seen: Vec::new(),
        at_desk: Vec::new(),
        pending: None,
    };

    let mut reviewer =
        crate::sessions::tests::row("claude-1", Some("reviewer"), HostState::Running);
    reviewer.committee = Some(committee.clone());
    reviewer.prompt = Some(HostedPrompt {
        notice_id: None,
        tool: Some("Bash(cargo test)".into()),
        kind: None,
        since: ts,
        screen: false,
    });
    let mut trust = crate::sessions::tests::row("claude-2", Some("docs"), HostState::Running);
    trust.committee = Some(committee);
    trust.prompt = Some(HostedPrompt {
        notice_id: None,
        tool: Some("Trust this folder?".into()),
        kind: None,
        since: ts,
        screen: true,
    });
    let idle = crate::sessions::tests::row("codex-3", Some("builder"), HostState::Running);

    let approvals = vec![Approval {
        id: "thr-9:4".into(),
        session_id: "thr-9".into(),
        kind: crate::approvals::ApprovalKind::Command,
        method: "item/commandExecution/requestApproval".into(),
        summary: "run: cargo publish --dry-run".into(),
        command: Some("cargo publish --dry-run".into()),
        cwd: None,
        reason: None,
        files: Vec::new(),
        params: serde_json::json!({}),
        received_at: ts,
    }];
    Fixture {
        reply,
        approvals,
        prompts: vec![reviewer, trust, idle],
    }
}

fn render(
    f: &Fixture,
    filter: InboxViewFilter,
    locale: Locale,
    terminal: Option<Terminal>,
) -> String {
    render_unified_inbox(
        UnifiedInbox {
            reply: &f.reply,
            approvals: &f.approvals,
            prompts: &f.prompts,
            docket: None,
            docket_has_items: false,
            proposals: &[],
        },
        InboxView {
            filter,
            all: false,
            locale,
            aliases: None,
            verbose: false,
            terminal,
        },
    )
}

/// Compare with `snapshots/<name>.txt`, or write it with
/// `SENATE_UPDATE_SNAPSHOTS=1`.
fn snapshot(name: &str, actual: &str) {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/person/snapshots")
        .join(format!("{name}.txt"));
    if std::env::var_os("SENATE_UPDATE_SNAPSHOTS").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, actual).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "{}: {e}; rerun with SENATE_UPDATE_SNAPSHOTS=1",
            path.display()
        )
    });
    assert_eq!(actual, expected, "snapshot {name} differs");
}

fn order(text: &str, needles: &[&str]) {
    let at: Vec<usize> = needles
        .iter()
        .map(|n| {
            text.find(n)
                .unwrap_or_else(|| panic!("{n:?} missing:\n{text}"))
        })
        .collect();
    assert!(at.is_sorted(), "{needles:?} out of order:\n{text}");
}

/// The command chain is on and alice is the Speaker. The server lists a question
/// inside one of her tasks, a proposal, and a question and a note to her office.
#[test]
fn what_the_server_lists_for_the_person_is_shown_once_with_its_command() {
    use crate::host::view::governance::tests::detail;
    use crate::inbox_section::tests::listed;
    let mut f = fixture();
    let mut question = listed(11, "decision", "senator::codex", "Profile the ledger");
    question.text = Some("Spend 20 dollars on a faster machine?".into());
    let proposal = listed(20, "decision", "senator::claude", "A test for each rule");
    let to_office = listed(21, "answer", "chair", "Who reviews the schema?");
    let note = listed(22, "news", "senator::copilot", "The mirror is back");
    f.reply.pending = Some(vec![question, proposal, to_office, note]);
    let mut open = detail(senate_core::ProposalEffect::Decision, "").summary();
    open.root_seq = Seq(20);
    let render = |docket: Option<&DocketReply>, locale| {
        render_unified_inbox(
            UnifiedInbox {
                reply: &f.reply,
                approvals: &[],
                prompts: &[],
                docket,
                docket_has_items: docket.is_some(),
                proposals: std::slice::from_ref(&open),
            },
            InboxView {
                filter: InboxViewFilter::All,
                all: false,
                locale,
                aliases: None,
                verbose: false,
                terminal: None,
            },
        )
    };
    snapshot("listed_en", &render(None, Locale::En));
    snapshot("listed_zh", &render(None, Locale::Zh));

    // What is on her desk is told there, with the desk's own commands.
    let event = |root: u64, to: Address, body: &str| {
        NewEvent::new(
            f.reply.committee.clone(),
            Kind::Question,
            Address::Chair,
            body,
        )
        .to(to)
        .into_event(Seq(root), Utc::now())
    };
    let item = |event, waiting| senate_core::DocketItem {
        event,
        awaiting: senate_core::Awaiting::Addressed,
        intended: None,
        waiting,
    };
    let asked = senate_core::Waiting {
        on: Address::Speaker,
        by: addr("senator::codex"),
        seq: Seq(12),
        ts: Utc::now(),
        reason: Some("Spend 20 dollars on a faster machine?".into()),
    };
    let task = event(11, addr("senator::codex"), "Profile the ledger");
    let page = senate_core::DocketPage {
        committee: f.reply.committee.clone(),
        speaker: None,
        office: None,
        items: vec![
            item(task, Some(asked)),
            item(event(21, Address::Speaker, "Who reviews the schema?"), None),
        ],
        covered: Default::default(),
        seats: Vec::new(),
        head: Seq(30),
    };
    let desk = DocketReply {
        speaker: None,
        senates: vec![crate::ipc::SenateDocket {
            senate: None,
            pages: vec![page],
            checkpoints: Vec::new(),
        }],
    };
    let en = render(Some(&desk), Locale::En);
    for once in [
        "Spend 20 dollars",
        "Who reviews the schema?",
        "A test for each rule",
        "The mirror is back",
    ] {
        assert_eq!(en.matches(once).count(), 1, "{once}:\n{en}");
    }
    let heading = "Needs your authorization (5)";
    assert!(en.contains(heading), "{heading} in {en}");
}

#[test]
fn each_kind_of_item_has_its_own_section_action_and_command() {
    let f = fixture();
    let en = render(&f, InboxViewFilter::All, Locale::En, None);
    snapshot("unified_en", &en);
    order(
        &en,
        &[
            "Needs your authorization (2) — authorize, refuse or decide; nothing is granted until you act:",
            "Hosted sessions at a prompt (3) — answer the prompt in that session:",
            "Delivered, awaiting your acceptance (1) — check the work, then accept (archive) it or follow up:",
            "Unread updates (1) — read it; no decision needed:",
            "My Commissions (payments, 1) — for your information, no action needed:",
        ],
    );
    // The parked request can be authorized; the person's own escalated
    // task is hers to decide, and says it also awaits her acceptance.
    assert!(en.contains("authorize: `senate thread authorize 4 --committee payments` · refuse: `senate thread authorize 4 --committee payments --refuse`"), "{en}");
    assert!(
        en.contains("decide: `senate reply 1 --committee payments <text>`"),
        "{en}"
    );
    assert!(en.contains("it also awaits your acceptance: after deciding, `senate inbox close 1 --committee payments`"), "{en}");
    assert!(!en.contains("senate thread authorize 1 "), "{en}");
    // Prompts: allow/deny, or the terminal for a screen-only dialog; the
    // relayed approval names the app's buttons. An idle session is not
    // listed.
    assert!(en.contains("allow: `senate session approve payments::reviewer` · deny: `senate session approve payments::reviewer --deny`"), "{en}");
    assert!(
        en.contains("answer in its terminal: `senate attach payments::docs`"),
        "{en}"
    );
    assert!(
        en.contains("(Allow or Deny in the Senate app's Inbox)"),
        "{en}"
    );
    assert!(!en.contains("builder"), "{en}");
    // Acceptance and unread updates.
    assert!(en.contains("codex answered: Done: exponential backoff, 5 tries\n    accept: `senate inbox close 6 --committee payments`"), "{en}");
    assert!(
        en.contains("mark read: `senate inbox --mark-read --committee payments`"),
        "{en}"
    );
    // Each thread in exactly one place among the sections and
    // commissions (the agents' listing below them is their own view).
    let people = &en[..en.find("open task thread(s)").unwrap()];
    for title in [
        "Roll out v2",
        "Rotate the signing keys",
        "Write the retry policy",
        "Is CI green?",
        "Profile the ledger",
    ] {
        assert_eq!(people.matches(title).count(), 1, "{title}:\n{en}");
    }

    snapshot(
        "unified_zh",
        &render(&f, InboxViewFilter::All, Locale::Zh, None),
    );
    let zh = render(&f, InboxViewFilter::All, Locale::Zh, None);
    order(
        &zh,
        &[
            "待你授权或决定（2 项）——授权、拒绝或作出决定；你操作之前不会授予任何权限：",
            "托管会话在等提示（3 项）——在该会话里回答提示：",
            "待你验收（1 项）——检查交付的工作，然后验收（归档）或追问：",
            "未读更新（1 项）——阅读即可，无需决定：",
        ],
    );
}

#[test]
fn headings_are_coloured_only_for_a_colour_terminal() {
    let f = fixture();
    let mono = render(&f, InboxViewFilter::All, Locale::En, None);
    let no_color = render(
        &f,
        InboxViewFilter::All,
        Locale::En,
        Some(Terminal::new(100, false)),
    );
    assert_eq!(mono, no_color);
    assert!(!mono.contains('\x1b'));
    let color = render(
        &f,
        InboxViewFilter::All,
        Locale::En,
        Some(Terminal::new(100, true)),
    );
    snapshot("unified_en_color", &color);
    assert!(
        color.contains("\x1b[1;36mNeeds your authorization (2)"),
        "{color:?}"
    );
    assert_eq!(
        color.matches("\x1b[1;36m").count(),
        4,
        "one per section heading"
    );
    let stripped = color.replace("\x1b[1;36m", "").replace("\x1b[0m", "");
    assert_eq!(stripped, mono);
}

#[test]
fn threads_and_prompts_open_in_the_app_and_look_the_same() {
    let f = fixture();
    let plain = Terminal::new(100, true);
    for filter in [InboxViewFilter::All, InboxViewFilter::Commissions] {
        let linked = render(&f, filter, Locale::En, Some(plain.with_links()));
        let (text, routes) = crate::terminal::unlinked(&linked);
        assert_eq!(text, render(&f, filter, Locale::En, Some(plain)));
        assert!(
            routes
                .iter()
                .any(|r| r.starts_with(&format!("thread/{}/", f.reply.committee))),
            "{routes:?}"
        );
    }
}

#[test]
fn filters_keep_their_sections() {
    let f = fixture();
    let approvals = render(&f, InboxViewFilter::Approvals, Locale::En, None);
    snapshot("unified_en_approvals", &approvals);
    assert!(
        approvals.contains("Needs your authorization (2)")
            && approvals.contains("Hosted sessions at a prompt (3)")
    );
    assert!(
        !approvals.contains("Unread updates")
            && !approvals.contains("awaiting your acceptance (")
            && !approvals.contains("My Commissions")
    );

    let threads = render(&f, InboxViewFilter::Threads, Locale::En, None);
    assert!(
        threads.contains("Delivered, awaiting your acceptance (1)")
            && threads.contains("Unread updates (1)")
    );
    assert!(!threads.contains("Needs your authorization") && !threads.contains("Hosted sessions"));

    let commissions = render(&f, InboxViewFilter::Commissions, Locale::En, None);
    assert!(
        !commissions.contains("Needs your authorization")
            && !commissions.contains("Unread updates")
    );
    assert!(
        commissions.contains("My Commissions (payments, 4)"),
        "{commissions}"
    );
}

#[test]
fn reading_clears_unread_updates_but_not_authorization_or_acceptance() {
    let mut f = fixture();
    f.reply.seen = f
        .reply
        .threads
        .iter()
        .map(|t| ThreadSeen {
            thread: t.root,
            seen: t.updated,
        })
        .collect();
    f.prompts.clear();
    f.approvals.clear();
    let en = render(&f, InboxViewFilter::All, Locale::En, None);
    snapshot("unified_en_seen", &en);
    assert!(en.contains("Needs your authorization (2)"), "{en}");
    assert!(
        en.contains("Delivered, awaiting your acceptance (1)"),
        "{en}"
    );
    assert!(
        !en.contains("Unread updates") && !en.contains("Hosted sessions"),
        "{en}"
    );
    assert!(!en.contains("new for you"), "{en}");
    // Marking read marks only what is news; it never touches the rest.
    assert!(unread_marks(&f.reply).is_empty());
}

#[test]
fn nothing_waiting_says_so_in_each_filter() {
    let mut f = fixture();
    f.reply.threads.clear();
    f.prompts.clear();
    f.approvals.clear();
    assert_eq!(
        render(&f, InboxViewFilter::Approvals, Locale::En, None),
        "Nothing waits for your authorization or at a prompt."
    );
    assert!(
        render(&f, InboxViewFilter::All, Locale::En, None)
            .starts_with("Nothing waits on you on payments.")
    );
    assert!(
        render(&f, InboxViewFilter::Threads, Locale::Zh, None)
            .contains("payments 上没有在等你的 thread。")
    );
}

#[test]
fn appointment_alone_counts_as_one_authorization() {
    let mut f = fixture();
    f.reply.threads.clear();
    let card = crate::ipc::AppointmentCard {
        id: senate_core::EventId::new(),
        senator: "worker".parse().unwrap(),
        session_id: "session".into(),
        machine: "studio".into(),
        role: crate::ipc::AppointmentRole::Chair,
        committees: vec!["payments".parse().unwrap()],
        question: "Allow worker to chair payments?".into(),
        removal: false,
        retained: vec![],
        completed: vec![],
        pending: vec![],
        reason: None,
        chair_now: None,
        quoted_alias: Some("Session’s chosen name “reviewer”".into()),
        quoted_note: None,
        recent_refusal: false,
        expires_at: Utc::now(),
        state: crate::ipc::AppointmentState::Open,
        decided_by: None,
        decided_at: None,
        retry_allowed_by: None,
    };
    for filter in [InboxViewFilter::Approvals, InboxViewFilter::All] {
        let render = |cards| {
            render_unified_inbox_with_appointments(
                UnifiedInbox {
                    reply: &f.reply,
                    approvals: &[],
                    prompts: &[],
                    docket: None,
                    docket_has_items: false,
                    proposals: &[],
                },
                InboxView {
                    filter,
                    all: false,
                    locale: Locale::En,
                    aliases: None,
                    verbose: false,
                    terminal: None,
                },
                cards,
            )
        };
        let unavailable = render(None);
        assert!(unavailable.contains("Could not read appointment requests"));
        assert!(!unavailable.contains("Nothing waits"));
        let out = render(Some(std::slice::from_ref(&card)));
        assert!(
            out.contains("(1)") && out.contains("reviewer") && out.contains(&card.question),
            "{out}"
        );
        assert!(!out.contains("Nothing waits"));
    }
}
