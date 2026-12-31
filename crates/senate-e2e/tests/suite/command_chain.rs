//! The command chain: work goes down and questions go up one level at a time,
//! as the sessions and the person see it.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use common::*;
use senate_bridge::inbox_section::InboxSection;
use senate_bridge::ipc::{
    DeskAction, DeskDecision, DeskItemDetail, DeskOutcome, DocketReply, EscalateReply, EscalatedTo,
    Forwarded, InboxReply, IpcClient, Posted, Request, SayKind, SendReply, StatusReply, WatchEvent,
    WatchStream,
};
use senate_bridge::{mcp, preside};
use senate_core::personal::PersonalDesk;
use senate_core::{
    Address, CommitteeId, CommitteeSeatAction, EventId, Handoff, Kind, Locale, Locator, NewEvent,
    PendingReason, Seq, StatusPayload, StatusState,
    api::{AppointChair, CommitteeSeatInfo, PendingPage, PendingQuery, SetCommitteeSeat},
};

struct Chain {
    desk: Desk,
    agent_presides: bool,
    speaker: FakeInbox,
    chair: FakeInbox,
    worker: FakeInbox,
    _dir: tempfile::TempDir,
}

/// `who` presides, `copilot` is the appointed chair and `codex` works there.
async fn chain(who: &str) -> Chain {
    let dir = tempfile::tempdir().unwrap();
    let local = format!("[local]\nspeaker = \"senator::{who}\"\n");
    let mut desk = Desk::new(dir.path(), "alice", Locale::En, &local);
    desk.start().await;
    let admin = desk.senate().daemon.admin.clone();
    admin.set_appointed_authority(true).await.unwrap();
    drop(admin);
    desk.stop().await;
    // The machine reads at its start that appointments count.
    desk.start().await;
    let [speaker, chair, worker] = ["s-claude", "s-copilot", "s-codex"].map(|s| desk.inbox(s));
    desk.session_start("s-claude", &speaker).await.unwrap();
    for (session, inbox, agent) in [
        ("s-copilot", &chair, "copilot"),
        ("s-codex", &worker, "codex"),
    ] {
        desk.session_start_as(session, inbox, agent).await.unwrap();
    }
    for agent in ["claude", "copilot", "codex"] {
        desk.wait_connected(agent, true).await;
    }
    let agent_presides = who != "alice";
    appoint(&desk, "copilot", agent_presides.then_some(who)).await;
    let daemon = &desk.senate().daemon;
    daemon.admin.set_command_chain(true).await.unwrap();
    // The daemon reads the switch again whenever somebody looks at its status.
    let status: StatusReply = desk.ipc(Request::Status).await;
    assert!(status.command_chain);
    Chain {
        desk,
        agent_presides,
        speaker,
        chair,
        worker,
        _dir: dir,
    }
}

/// `by`, or else the person as Speaker, appoints `agent` chair.
async fn appoint(desk: &Desk, agent: &str, by: Option<&str>) {
    appoint_on(desk, committee(), agent, by).await;
}

async fn appoint_on(desk: &Desk, committee: CommitteeId, agent: &str, by: Option<&str>) {
    let change = AppointChair {
        id: EventId::new(),
        committee,
        senator: path(agent),
        acted_by: by.map(path),
        expected: None,
        unverified: false,
    };
    let person = desk.senate().daemon.personal_desk().unwrap();
    person.appoint_chair(change).await.unwrap();
}

fn ledger() -> CommitteeId {
    CommitteeId::new("ledger").unwrap()
}

impl Chain {
    async fn event(&self, seq: Seq) -> senate_core::Event {
        let admin = &self.desk.senate().daemon.admin;
        admin.get(&committee(), seq).await.unwrap().unwrap()
    }

    /// What waits for `who`: the thread, why, and what is asked inside it.
    async fn pending(&self, who: &str) -> Vec<(Seq, PendingReason, Option<String>)> {
        let senate = self.desk.senate();
        let query = PendingQuery {
            who: Some(path(who)),
            ..Default::default()
        };
        let path = senate_core::api::pending_path(&committee());
        let answer = reqwest::Client::new()
            .post(format!("{}{path}", senate.url))
            .bearer_auth(&senate.token)
            .json(&query)
            .send()
            .await
            .unwrap();
        assert!(answer.status().is_success(), "{answer:?}");
        let page: PendingPage = answer.json().await.unwrap();
        let rows = page.items.into_iter();
        rows.map(|p| (p.root, p.reason, p.text)).collect()
    }

    /// The task at `root` waits for `who` alone, to decide on `question`.
    async fn decides(&self, who: &str, root: Seq, question: &str) {
        let row = (root, PendingReason::Decision, Some(question.to_owned()));
        for name in ["alice", "claude", "copilot", "codex"] {
            let has = self.pending(name).await.contains(&row);
            assert_eq!(has, name == who, "{name}: {question}");
        }
    }

    /// What the agent of `session` reads in its inbox.
    async fn inbox(&self, session: &str) -> String {
        let request = Request::Inbox {
            session: Laptop::session(session),
            committee: None,
            agent: None,
            all: false,
        };
        let reply: InboxReply = self.desk.ipc(request).await;
        mcp::render_inbox(&reply, Locale::En, mcp::ShowAll::Param)
    }

    /// The person's own inbox, as the command line and the app read it, and the
    /// section that it lists the task at `root` in.
    async fn my_inbox(&self, root: Seq) -> (InboxReply, Option<InboxSection>) {
        let request = Request::Inbox {
            session: Default::default(),
            committee: Some(committee()),
            agent: None,
            all: false,
        };
        let reply: InboxReply = self.desk.ipc(request).await;
        let task = reply.threads.iter().find(|thread| thread.root == root);
        let section = task.and_then(|thread| reply.section_of(thread));
        (reply, section)
    }

    /// The server looks for what nobody dealt with, as it will in `minutes`.
    async fn watchdog(&self, minutes: i64) {
        let then = chrono::Utc::now() + chrono::Duration::minutes(minutes);
        let admin = &self.desk.senate().daemon.admin;
        let config = senate_server::WatchdogConfig::default();
        admin.run_watchdog(&config, then).await.unwrap();
    }

    /// The person answers what their desk lists for the task at `root`.
    async fn says_at_the_desk(&self, root: Seq, body: &str) -> senate_core::Event {
        let request = Request::DeskItem {
            committee: committee(),
            seq: root,
        };
        let detail: DeskItemDetail = self.desk.ipc(request).await;
        assert_eq!(detail.actions, [DeskAction::Answer]);
        let id = EventId::new();
        let decide = Request::DeskDecide {
            committee: committee(),
            seq: detail.item.seq,
            item_id: detail.item.id,
            id: id.clone(),
            decision: DeskDecision::Answer { body: body.into() },
        };
        let said: DeskOutcome = self.desk.ipc(decide.clone()).await;
        let again: DeskOutcome = self.desk.ipc(decide).await;
        assert_eq!(again, said, "the same decision again");
        let events = self.desk.events_of(&committee()).await;
        events.into_iter().find(|event| event.id == id).unwrap()
    }

    async fn watch(&self) -> WatchStream {
        let wait = std::time::Duration::from_secs(5);
        let client = IpcClient::connect(&self.desk.paths.socket(), wait).await;
        client.unwrap().watch(false, wait).await.unwrap()
    }

    /// The Speaker's docket as whoever presides reads it.
    async fn docket(&self) -> String {
        let session = match self.agent_presides {
            true => Laptop::session("s-claude"),
            false => Default::default(),
        };
        let committee = Some(committee());
        let request = Request::Docket { session, committee };
        let reply: DocketReply = self.desk.ipc(request).await;
        preside::render_docket(&reply, Locale::En)
    }

    /// Another committee, which `member` is on.
    async fn open_ledger(&self, member: &str) {
        let opens = NewEvent::new(ledger(), Kind::Note, person("alice"), "ledger opens");
        let admin = &self.desk.senate().daemon.admin;
        admin.append(opens).await.unwrap();
        let seat = SetCommitteeSeat {
            senator: path(member),
            action: CommitteeSeatAction::Join,
            id: EventId::new(),
            acted_by: None,
            duty: None,
            keep_alias: false,
        };
        let seat = Request::SetCommitteeSeat {
            committee: ledger(),
            request: seat,
        };
        let _: CommitteeSeatInfo = self.desk.ipc(seat).await;
    }

    /// `codex` leaves for the other committee and chairs it.
    async fn chair_ledger(&self) {
        let join = Request::Join {
            session: Laptop::session("s-codex"),
            committee: ledger(),
        };
        let _: serde_json::Value = self.desk.ipc(join).await;
        // It can decide as soon as it hears the committee, not before.
        self.desk.wait_connected_on(&ledger(), "codex", true).await;
        let by = self.agent_presides.then_some("claude");
        appoint_on(&self.desk, ledger(), "codex", by).await;
    }

    /// A request of the agent in `session` for `at`, on another committee.
    async fn send(&self, session: &str, at: &str, body: &str) -> SendReply {
        let request = Request::Send {
            session: Laptop::session(session),
            kind: SayKind::Request,
            to: Vec::new(),
            at: Some(Locator::parse_short(at).unwrap()),
            body: body.into(),
            refs: None,
            id: None,
        };
        self.desk.ipc(request).await
    }

    /// `claude`, who presides, passes a request on to the committee it is for.
    async fn forward(&self, seq: Seq) -> Forwarded {
        let request = Request::Forward {
            session: Laptop::session("s-claude"),
            committee: committee(),
            seq,
            authorize: false,
            note: None,
            id: None,
        };
        self.desk.ipc(request).await
    }

    async fn last_word(&self, thread: Seq) -> String {
        let events = self.desk.events_of(&committee()).await;
        let mut in_it = events.into_iter().filter(|e| e.thread == Some(thread));
        in_it.next_back().unwrap().body
    }

    /// The chair takes what the Speaker asked and gives `codex` a part of it.
    async fn assign(&self, body: &str) -> Seq {
        let given = self.desk.request("s-copilot", senator("codex"), body).await;
        let heard = self.worker.wait_for(body).await;
        assert!(
            heard.contains("assigned by chair [senator::copilot]"),
            "{heard}"
        );
        given.seq
    }

    async fn escalate(
        &self,
        session: &str,
        thread: Seq,
        to: Option<&str>,
        reason: &str,
    ) -> EscalateReply {
        let request = Request::Escalate {
            session: Laptop::session(session),
            thread,
            to: to.map(name),
            reason: Some(reason.into()),
            id: None,
        };
        self.desk.ipc(request).await
    }

    /// The person reads the thread and answers in it.
    async fn person_answers(&self, thread: Seq, body: &str) -> Posted {
        let request = Request::Thread {
            session: Default::default(),
            committee: Some(committee()),
            thread,
            mark_seen: true,
        };
        let _: serde_json::Value = self.desk.ipc(request).await;
        let request = Request::Answer {
            session: Default::default(),
            thread,
            body: body.into(),
            id: None,
            committee: Some(committee()),
            agent: None,
            as_person: true,
        };
        self.desk.ipc(request).await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_question_goes_up_to_the_person_and_its_answer_comes_back() {
    let w = chain("claude").await;
    let task = "Speed up the refund tests.";
    let asked = w.desk.request("s-claude", senator("codex"), task).await;
    let handoff = Handoff::of(&w.event(asked.seq).await).unwrap();
    assert_eq!(handoff.asked_for, Some(path("codex")));
    let heard = w.chair.wait_for(task).await;
    for needle in [
        "meant for [senator::codex]",
        "chair(action=\"accept\", seq=",
        "The sender asked for [senator::codex], who was not told.",
    ] {
        assert!(heard.contains(needle), "{needle} in {heard}");
    }
    assert!(w.inbox("s-claude").await.contains("asked for codex"));
    let request = Request::ChairHandoff {
        session: Laptop::session("s-copilot"),
        seq: asked.seq,
        refusal: None,
    };
    let _: Posted = w.desk.ipc(request).await;
    let given = w.assign("Find the three slowest refund tests.").await;
    assert!(!w.worker.messages().iter().any(|m| m.contains(task)));

    // The worker names the person. The chair hears it, and the worker is told so.
    let question = "May I drop a slow test?";
    let up = w.escalate("s-codex", given, Some("alice"), question).await;
    let copilot = path("copilot");
    assert_eq!(up.went, Some(EscalatedTo::Chair { chair: copilot }));
    assert_eq!(up.instead_of, Some(name("alice")));
    let told = mcp::render_escalated(&up, given, Locale::En);
    assert!(told.contains("[senator::alice] was not told"), "{told}");
    let heard = w.chair.wait_for(question).await;
    for needle in [
        "meant for [senator::alice]",
        "for you as chair of `refund-v2`",
        "↳ This task waits for you to decide.",
    ] {
        assert!(heard.contains(needle), "{needle} in {heard}");
    }
    w.decides("copilot", given, question).await;
    for session in ["s-copilot", "s-codex"] {
        let inbox = w.inbox(session).await;
        assert!(
            inbox.contains("suspended until [chair] decides"),
            "{session}: {inbox}"
        );
        assert!(inbox.contains(question), "{session}: {inbox}");
    }

    // It is asked inside the worker's task, so the chair does not route it.
    let request = Request::ChairRoute {
        session: Laptop::session("s-copilot"),
        seq: given,
        to: path("codex"),
        id: None,
    };
    let refused = w.desk.try_ipc::<Posted>(request).await.unwrap_err();
    assert!(refused.to_string().contains("question inside"), "{refused}");

    // The chair passes it on in the same thread.
    let unsure = "It guards a rule that I do not know.";
    let up = w.escalate("s-copilot", given, None, unsure).await;
    assert_eq!(up.went, Some(EscalatedTo::Desk));
    assert_eq!(up.posted.thread, Some(given));
    let heard = w.speaker.wait_for(unsure).await;
    assert!(
        heard.contains("This task waits for you to decide as Speaker."),
        "{heard}"
    );
    w.decides("claude", given, unsure).await;
    let docket = w.docket().await;
    for needle in [
        "[senator::codex] asks inside this task",
        unsure,
        "Find the three slowest refund tests.",
    ] {
        assert!(docket.contains(needle), "{needle} in {docket}");
    }

    // Only the Speaker makes the task wait for the person.
    let money = "Spend 20 dollars on faster machines?";
    let up = w.escalate("s-claude", given, Some("alice"), money).await;
    let person = EscalatedTo::Person {
        person: name("alice"),
    };
    assert_eq!((up.went, up.instead_of), (Some(person), None));
    w.decides("alice", given, money).await;

    // The answer reaches whoever asked, and the task is still the worker's.
    let answer = "Yes, up to 20 dollars.";
    let said = w.person_answers(given, answer).await;
    assert!(said.to.contains(&senator("codex")), "{:?}", said.to);
    w.worker.wait_for(answer).await;
    assert_eq!(w.pending("alice").await, []);
    let work = (given, PendingReason::Answer, None);
    assert!(w.pending("codex").await.contains(&work));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_person_as_speaker_decides_what_the_chair_passes_on() {
    let w = chain("alice").await;
    let given = w.assign("Find the slowest refund tests.").await;
    let up = w
        .escalate("s-codex", given, Some("alice"), "May I drop a slow test?")
        .await;
    assert_eq!(up.posted.to, [Address::Chair]);
    assert_eq!(w.pending("alice").await, []);
    let unsure = "It guards a rule that I do not know.";
    let up = w.escalate("s-copilot", given, None, unsure).await;
    assert_eq!(up.posted.to, [Address::Speaker]);
    w.decides("alice", given, unsure).await;
    let docket = w.docket().await;
    let command = format!("`senate reply {given} --committee refund-v2 <text>`");
    assert!(docket.contains(&command), "{docket}");

    let answer = "Yes, drop it.";
    w.person_answers(given, answer).await;
    w.worker.wait_for(answer).await;
    assert_eq!(w.pending("alice").await, []);
}

/// A proposal for the person, or in `thread` a revision of one.
fn proposal(session: &str, thread: Option<Seq>, title: &str) -> Request {
    Request::ProposalSubmit {
        session: Laptop::session(session),
        committee: None,
        thread,
        payload: senate_core::ProposalPayload {
            v: senate_core::proposal::PROPOSAL_V1,
            title: title.into(),
            resolution: format!("{title}."),
            effect: senate_core::ProposalEffect::Decision,
            origin_order: None,
            origin_order_rev: None,
            matters: Vec::new(),
            supersedes: None,
        },
        body: String::new(),
        id: None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_proposal_reaches_the_person_when_both_offices_passed_it_on() {
    let w = chain("claude").await;
    let title = "Keep a test for each rule";
    let submit = |session: &str, thread| proposal(session, thread, title);
    let waits_for = async |who: &str, root: Seq| {
        for name in ["alice", "claude", "copilot"] {
            let rows = w.pending(name).await;
            let has = rows
                .iter()
                .any(|row| (row.0, row.1) == (root, PendingReason::Decision));
            assert_eq!(has, name == who, "{name}: {rows:?}");
        }
    };
    let plan: Posted = w.desk.ipc(submit("s-codex", None)).await;
    assert_eq!(plan.to, [Address::Chair]);
    let heard = w.chair.wait_for(title).await;
    let pass = format!("proposal(action=\"revise\", thread={})", plan.seq);
    assert!(heard.contains(&pass), "{heard}");
    waits_for("copilot", plan.seq).await;

    let passed: Posted = w.desk.ipc(submit("s-copilot", Some(plan.seq))).await;
    assert_eq!(passed.to, [Address::Speaker]);
    let heard = w.speaker.wait_for(title).await;
    assert!(
        heard.contains("Put it to the person as it stands"),
        "{heard}"
    );
    waits_for("claude", plan.seq).await;
    let docket = w.docket().await;
    assert!(
        docket.contains("A person approves this proposal"),
        "{docket}"
    );

    let _: Posted = w.desk.ipc(submit("s-claude", Some(plan.seq))).await;
    waits_for("alice", plan.seq).await;
}

/// What the person is told next, and whether it was put to them by name.
async fn told(watch: &mut WatchStream) -> (String, bool) {
    let next = async {
        loop {
            if let WatchEvent::ForPerson {
                text, escalated, ..
            } = watch.next().await.unwrap().unwrap()
            {
                return (text, escalated);
            }
        }
    };
    let wait = std::time::Duration::from_secs(20);
    tokio::time::timeout(wait, next).await.expect("a notice")
}

/// Also when the task is the person's own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_person_hears_of_a_question_when_the_speaker_puts_it_to_them() {
    let w = chain("claude").await;
    let mut watch = w.watch().await;
    let task = Request::Say {
        session: Default::default(),
        committee: Some(committee()),
        kind: senate_bridge::ipc::SayKind::Request,
        to: vec![senator("codex")],
        at: None,
        body: "Speed up the refund tests.".into(),
        thread: None,
        id: None,
    };
    let task: Posted = w.desk.ipc(task).await;
    w.worker.wait_for("Speed up the refund tests.").await;
    let mut asks = StatusPayload::new(StatusState::Suspended);
    asks.waiting_on = Some(Address::Chair);
    asks.reason = Some("May I drop a slow test?".into());
    w.desk.status("s-codex", task.seq, asks).await;
    let (inbox, section) = w.my_inbox(task.seq).await;
    assert_eq!((inbox.lists(task.seq), section), (false, None));
    let unsure = "It guards a rule that I do not know.";
    w.escalate("s-copilot", task.seq, None, unsure).await;
    let (inbox, section) = w.my_inbox(task.seq).await;
    assert_eq!((inbox.lists(task.seq), section), (false, None));

    let money = "Spend 20 dollars on faster machines?";
    w.escalate("s-claude", task.seq, Some("alice"), money).await;
    assert_eq!(told(&mut watch).await, (money.to_owned(), true));
    let (inbox, section) = w.my_inbox(task.seq).await;
    let waits = Some(InboxSection::Authorization);
    assert_eq!((inbox.lists(task.seq), section), (true, waits));
    w.person_answers(task.seq, "Yes.").await;
    let (inbox, section) = w.my_inbox(task.seq).await;
    assert_eq!((inbox.lists(task.seq), section), (false, None));
}

/// What a task asks the Speaker is an item of its own on the desk.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_person_as_speaker_answers_a_question_inside_a_task_at_the_desk() {
    let w = chain("alice").await;
    let mut watch = w.watch().await;
    let given = w.assign("Find the slowest refund tests.").await;
    let question = "May I drop a slow test?";
    w.escalate("s-codex", given, Some("alice"), question).await;
    let unsure = "It guards a rule that I do not know.";
    let asked = w.escalate("s-copilot", given, None, unsure).await;
    let asked = w.event(asked.posted.seq).await;
    assert_eq!(told(&mut watch).await, (unsure.to_owned(), false));
    let (inbox, section) = w.my_inbox(given).await;
    assert_eq!(section, Some(InboxSection::Authorization), "{inbox:?}");

    // Named by the task or by itself, it is the question that is decided.
    for seq in [given, asked.seq] {
        let request = Request::DeskItem {
            committee: committee(),
            seq,
        };
        let detail: DeskItemDetail = w.desk.ipc(request).await;
        assert_eq!(detail.item.id, asked.id);
        assert_eq!(detail.events[0].seq, given);
        assert_eq!(
            (detail.actions, detail.for_task),
            (vec![DeskAction::Answer], false)
        );
    }
    let id = EventId::new();
    let decide = |seq, item_id: &EventId, decision| Request::DeskDecide {
        committee: committee(),
        seq,
        item_id: item_id.clone(),
        id: id.clone(),
        decision,
    };
    let task = w.event(given).await;
    let reply = |body: &str| DeskDecision::Answer { body: body.into() };
    let answer = "Yes, drop it.";
    for (item, decision, why) in [
        (&task.id, reply(answer), "has changed"),
        (&asked.id, DeskDecision::Close { reason: None }, "answer it"),
        (&asked.id, DeskDecision::Forward, "another committee"),
    ] {
        let refused = w.desk.try_ipc::<DeskOutcome>(decide(given, item, decision));
        let refused = refused.await.unwrap_err().to_string();
        assert!(refused.contains(why), "{refused}");
    }
    let said: DeskOutcome = w
        .desk
        .ipc(decide(asked.seq, &asked.id, reply(answer)))
        .await;
    w.worker.wait_for(answer).await;
    assert_eq!(w.pending("alice").await, []);
    let (inbox, _) = w.my_inbox(given).await;
    assert!(!inbox.lists(given), "{inbox:?}");
    let work = (given, PendingReason::Answer, None);
    assert!(w.pending("codex").await.contains(&work), "still its task");
    // The same decision again is the same answer.
    let again: DeskOutcome = w
        .desk
        .ipc(decide(asked.seq, &asked.id, reply(answer)))
        .await;
    assert_eq!(again, said);
}

/// Nothing passes to the next office by itself. The one above is told instead.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_speaker_hears_that_the_chair_leaves_a_question() {
    let question = "May I drop a slow test?";
    let left = "waits for the chair [senator::copilot], who did not deal with it";
    for who in ["alice", "claude"] {
        let w = chain(who).await;
        let mut watch = w.watch().await;
        let given = w.assign("Find the slowest refund tests.").await;
        w.escalate("s-codex", given, Some("alice"), question).await;
        w.chair.wait_for(question).await;
        w.watchdog(31).await;
        let answer = "Yes, drop it.";
        if w.agent_presides {
            let heard = w.speaker.wait_for(left).await;
            let how = "answer it with mcp__senate__answer(thread=";
            assert!(heard.contains(how), "{heard}");
            let request = Request::Answer {
                session: Laptop::session("s-claude"),
                committee: None,
                thread: given,
                body: answer.into(),
                agent: None,
                as_person: false,
                id: None,
            };
            let _: Posted = w.desk.ipc(request).await;
        } else {
            let (text, _) = told(&mut watch).await;
            assert!(text.contains(left), "{text}");
            let (inbox, section) = w.my_inbox(given).await;
            assert_eq!(section, Some(InboxSection::Authorization), "{inbox:?}");
            let said = w.says_at_the_desk(given, answer).await;
            assert!(!said.to.contains(&Address::Committee), "{said:?}");
        }
        w.worker.wait_for(answer).await;
        for name in [who, "copilot"] {
            assert_eq!(w.pending(name).await, [], "{name}");
        }
        let work = (given, PendingReason::Answer, None);
        assert_eq!(w.pending("codex").await, [work], "still its task");
    }
}

/// What the office above says about work that an agent leaves is not its answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn work_that_an_agent_leaves_goes_on_with_a_word_from_above() {
    let w = chain("alice").await;
    let mut watch = w.watch().await;
    let given = [
        w.assign("Find the slowest refund tests.").await,
        w.assign("Profile the ledger.").await,
    ];
    w.watchdog(31).await;
    for root in &given {
        let how = format!("mcp__senate__ask(to=…, thread={root})");
        w.chair.wait_for(&how).await;
    }
    // The chair sees to one of them.
    let word = "Start with the ones that open a socket.";
    let request = Request::Ask {
        session: Laptop::session("s-copilot"),
        to: vec![senator("codex")],
        body: word.into(),
        refs: None,
        id: None,
        request: false,
        thread: Some(given[0]),
    };
    let _: Posted = w.desk.ipc(request).await;
    w.worker.wait_for(word).await;
    let rows = w.pending("copilot").await;
    assert_eq!(rows.iter().map(|row| row.0).collect::<Vec<_>>(), [given[1]]);

    w.watchdog(65).await;
    let left = "\"Profile the ledger.\" waits for the chair [senator::copilot], who did not deal";
    let (text, _) = told(&mut watch).await;
    assert!(text.contains(left), "{text}");
    assert!(w.docket().await.contains("nobody acts on this task"));
    let word = "Leave the old entries out.";
    let said = w.says_at_the_desk(given[1], word).await;
    assert_eq!(said.kind, Kind::Note);
    assert_eq!(said.to, [senator("copilot"), senator("codex")]);
    w.worker.wait_for(word).await;
    assert_eq!(w.pending("alice").await, []);
    // Both are still its tasks.
    let rows = w.pending("codex").await;
    for root in given {
        assert!(
            rows.contains(&(root, PendingReason::Answer, None)),
            "{rows:?}"
        );
    }
}

/// Such as that their Speaker is away. The server says it on `office`, where no
/// session of theirs need be.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_person_hears_what_the_server_tells_them_on_office() {
    let w = chain("claude").await;
    let mut watch = w.watch().await;
    for text in ["The Speaker is away.", "The Speaker is away again."] {
        let office = senate_core::api::OFFICE_COMMITTEE.parse().unwrap();
        let note = NewEvent::new(office, Kind::Note, Address::Committee, text);
        let about = serde_json::json!({
            "root": 0,
            "recipient": "senator::claude",
            "phase": "orphaned_recipient",
            "age_secs": 120,
        });
        let note = note.to(senator("alice")).with_meta("watchdog", about);
        w.desk.senate().daemon.admin.append(note).await.unwrap();
        assert_eq!(told(&mut watch).await, (text.to_owned(), false));
    }
}

/// Nobody has to authorize there what the Speaker passes on: its own word starts
/// the work of whoever is right below it, and else the chair there decides.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_for_another_committee_says_who_decides_on_it() {
    for who in ["claude", "alice"] {
        let w = chain(who).await;
        w.open_ledger("copilot").await;
        w.chair_ledger().await;
        let body = "Drop the old entries.";
        let sent = w.send("s-copilot", "ledger::copilot", body).await;
        let told = mcp::render_sent(&sent, SayKind::Request, Locale::En);
        let decides = "The Speaker decides whether to pass it on.";
        assert!(told.contains(decides), "{told}");
        let passed = if w.agent_presides {
            let done = w.forward(sent.posted.seq).await;
            assert_eq!(done.execution_authorized, Some(false));
            assert_eq!(done.posted.waits_for_chair(), Some(&path("codex")));
            done.posted.seq
        } else {
            let request = Request::DeskItem {
                committee: committee(),
                seq: sent.posted.seq,
            };
            let detail: DeskItemDetail = w.desk.ipc(request).await;
            let decide = Request::DeskDecide {
                committee: committee(),
                seq: detail.item.seq,
                item_id: detail.item.id,
                id: EventId::new(),
                decision: DeskDecision::Forward,
            };
            let done: DeskOutcome = w.desk.ipc(decide.clone()).await;
            let DeskOutcome::Delivered { chair, seq, .. } = &done else {
                panic!("{done:?}")
            };
            assert_eq!(chair.as_ref(), Some(&path("codex")));
            assert_eq!(w.desk.ipc::<DeskOutcome>(decide).await, done);
            *seq
        };
        let chairs = "[senator::codex], who chairs there, decides whether to take it on.";
        assert!(w.last_word(sent.posted.seq).await.contains(chairs));
        w.worker.wait_for(body).await;
        // No person has to authorize it, for whoever reads of it.
        let docket = w.inbox("s-codex").await;
        assert!(docket.contains("waiting for the chair"), "{docket}");
        assert!(!docket.contains("person authorization"), "{docket}");
        let live = w.desk.senate();
        let threads = senate_core::api::threads_path(&committee());
        let threads = format!("{}{threads}?include_discussions=true", live.url);
        let page = reqwest::Client::new().get(threads);
        let page = page.bearer_auth(&live.token).send().await.unwrap();
        let page: senate_core::api::ThreadsPage = page.json().await.unwrap();
        let asked = page.threads.iter().find(|t| t.root == sent.posted.seq);
        let linked = asked.and_then(|t| t.linked_downstream.as_ref()).unwrap();
        assert_eq!(linked.root, passed);
        assert_eq!(linked.forwarded_request_state, None);
        let request = Request::ChairHandoff {
            session: Laptop::session("s-codex"),
            seq: passed,
            refusal: Some("Not before the audit.".into()),
        };
        let _: Posted = w.desk.ipc(request).await;
        w.chair.wait_for("Not before the audit.").await;

        if w.agent_presides {
            let body = "Then archive them.";
            let sent = w.send("s-copilot", "ledger::codex", body).await;
            let done = w.forward(sent.posted.seq).await;
            assert_eq!(done.execution_authorized, Some(true));
            let word = w.last_word(sent.posted.seq).await;
            assert!(word.ends_with("Execution authorized."), "{word}");
            let heard = w.worker.wait_for(body).await;
            let by = "assigned by the Speaker, [senator::claude]";
            assert!(heard.contains(by), "{heard}");
        }
    }
}

/// It goes one step up, like everything, and the chair is the one who asks there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_asks_another_committee_through_its_chair() {
    let w = chain("alice").await;
    w.open_ledger("claude").await;
    let body = "Drop the old entries.";
    let sent = w.send("s-codex", "ledger::claude", body).await;
    let told = mcp::render_sent(&sent, SayKind::Request, Locale::En);
    assert!(told.contains("waiting for the chair"), "{told}");
    let heard = w.chair.wait_for(body).await;
    let there = "/alice-desk::ledger::senator::claude";
    let how = format!("mcp__senate__ask(to=\"{there}\", request=true)");
    assert!(heard.contains(&how), "{heard}");
    let request = Request::ChairHandoff {
        session: Laptop::session("s-copilot"),
        seq: sent.posted.seq,
        refusal: None,
    };
    let _: Posted = w.desk.ipc(request).await;
    let body = "Please drop the old entries.";
    let sent = w.send("s-copilot", there, body).await;
    assert!(sent.on_the_desk(), "{sent:?}");
    assert!(w.docket().await.contains(body));
}

/// What waits for the office of the chair passes to whoever chairs next.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_next_chair_hears_of_what_waits_and_decides_it() {
    let w = chain("alice").await;
    let next = &w.speaker;
    let title = "Keep a test for each rule";
    let _: Posted = w.desk.ipc(proposal("s-codex", None, title)).await;
    w.chair.wait_for(title).await;
    let given = w.assign("Find the slowest refund tests.").await;
    let question = "May I drop a slow test?";
    w.escalate("s-codex", given, Some("alice"), question).await;
    let mut asked = Vec::new();
    for body in ["Write the release notes.", "Profile the ledger."] {
        asked.push(w.desk.request("s-codex", senator("claude"), body).await.seq);
        w.chair.wait_for(body).await;
    }

    appoint(&w.desk, "claude", None).await;
    for (body, how) in [
        (title, "proposal(action=\"revise\""),
        (question, "This task waits for you to decide."),
        ("Write the release notes.", "chair(action=\"accept\", seq="),
        ("Profile the ledger.", "chair(action=\"refuse\", seq="),
    ] {
        let heard = next.wait_for(body).await;
        let block = heard
            .split("\n\n[senate")
            .find(|block| block.contains(body));
        let block = block.unwrap();
        assert!(block.contains("for you as chair of `refund-v2`"), "{block}");
        assert!(block.contains(how), "{how} in {block}");
    }
    let decide = |session: &str, seq, refusal: Option<&str>| Request::ChairHandoff {
        session: Laptop::session(session),
        seq,
        refusal: refusal.map(Into::into),
    };
    let late = w
        .desk
        .try_ipc::<Posted>(decide("s-copilot", asked[0], None));
    let late = late.await.unwrap_err().to_string();
    assert!(late.contains("does not chair"), "{late}");
    let reason = "Nothing has changed since the last ones.";
    // Whoever asked hears why, and once, also when the chair says it again.
    for _ in 0..2 {
        let _: Posted = w.desk.ipc(decide("s-claude", asked[0], Some(reason))).await;
    }
    let heard = w.worker.wait_for(reason).await;
    assert!(heard.contains("from [senator::claude]"), "{heard}");
    let said = w.desk.events_of(&committee()).await;
    let said = said.iter().filter(|event| event.body == reason).count();
    assert_eq!(said, 1);
    let _: Posted = w.desk.ipc(decide("s-claude", asked[1], None)).await;
    let rows = w.pending("claude").await;
    assert!(!rows.iter().any(|row| row.0 == asked[0]), "{rows:?}");
    let work = (asked[1], PendingReason::Answer, None);
    assert!(rows.contains(&work), "{rows:?}");
}

/// While nobody chairs it is the Speaker's to deal with.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_waits_for_the_chair_is_on_the_desk_while_nobody_chairs() {
    let w = chain("alice").await;
    let body = "Write the release notes.";
    let asked = w.desk.request("s-codex", senator("claude"), body).await.seq;
    w.chair.wait_for(body).await;
    assert_eq!(w.pending("alice").await, []);
    assert!(!w.docket().await.contains(body));
    let unseat = Request::SetCommitteeSeat {
        committee: committee(),
        request: SetCommitteeSeat {
            senator: path("copilot"),
            action: CommitteeSeatAction::Unseat,
            id: EventId::new(),
            acted_by: None,
            duty: None,
            keep_alias: false,
        },
    };
    let _: CommitteeSeatInfo = w.desk.ipc(unseat).await;
    let waits = [(asked, PendingReason::Handoff, None)];
    assert_eq!(w.pending("alice").await, waits);
    assert!(w.docket().await.contains(body));
    let (inbox, section) = w.my_inbox(asked).await;
    assert_eq!(section, Some(InboxSection::Authorization), "{inbox:?}");

    appoint(&w.desk, "claude", None).await;
    let heard = w.speaker.wait_for(body).await;
    assert!(heard.contains("chair(action=\"accept\", seq="), "{heard}");
    assert_eq!(w.pending("claude").await, waits);
    assert_eq!(w.pending("alice").await, []);
}

/// What the Speaker gives the chair itself needs nobody's approval.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_chair_starts_on_what_the_speaker_asks_of_it() {
    let w = chain("claude").await;
    let task = "Plan the next sprint.";
    w.desk.request("s-claude", senator("copilot"), task).await;
    let heard = w.chair.wait_for(task).await;
    assert!(
        heard.contains("assigned by the Speaker, [senator::claude]. Within this request, do the work or give it to members"),
        "{heard}"
    );
}
