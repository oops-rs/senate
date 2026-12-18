//! A relay to an agent with no seat on the committee (commons#668): the
//! roster is the whole Senate's, so an agent it knows may have been unseated
//! from this committee, and nothing written for it is delivered or answered.
//! The Speaker writes nothing, leaves no progress waiting for an answer, and
//! says who is seated instead; also when the seat goes between a plan's
//! restatement and its yes. A seated agent and a person are reached as
//! before.
#![allow(clippy::unwrap_used)]

use senate_core::hub::FixtureBackend as _;

use std::sync::Arc;

use senate_core::{
    Account, Address, CommitteeId, CommitteeSeatAction, CommitteeSeatChange, Event, EventId, Kind,
    Locale, Principal, Roster,
};

use super::hub::MemoryHub;
use super::rig::*;
use super::surface::{Caps, FakeSurface, PLATFORM, ProgressCall};
use crate::{AgentTurn, Intent, RelayKind, ScriptedBrain, SpeakerMode};

const ASK: &str = "m_ask";
const BODY: &str = "重试上限是多少？";

/// A bound hub where alice's `claude` and bob's `copilot` sit on the
/// committee, connected.
async fn seated_hub() -> Arc<MemoryHub> {
    let hub = MemoryHub::new();
    hub.append(bind_event(&refund(), GROUP)).await.unwrap();
    hub.connect(&refund(), &agent_path("alice"));
    hub.connect(&refund(), &agent_path("bob"));
    hub
}

/// A Speaker that shows reply progress, in `mode` and `locale`.
async fn start(hub: Arc<MemoryHub>, mode: SpeakerMode, locale: Locale) -> Rig {
    let mut config = config_in(locale);
    config.mode = mode;
    let caps = Caps {
        progress: true,
        ..Caps::default()
    };
    Rig::start_config(hub, FakeSurface::with(caps), ScriptedBrain::new(), config).await
}

/// pm unseats `agent` from `committee`: its delivery there is torn down.
async fn unseat(rig: &Rig, committee: &CommitteeId, agent: &str) {
    let change = CommitteeSeatChange {
        senator: path(agent),
        action: CommitteeSeatAction::Unseat,
        by: name("pm"),
    };
    rig.append(change.event(committee.clone(), EventId::new()))
        .await;
    rig.hub.disconnect(committee, &path(agent));
    rig.settle().await;
}

fn script(rig: &Rig, mode: SpeakerMode, intent: Intent) {
    match mode {
        SpeakerMode::Intent => {
            rig.brain.interprets(Ok(intent));
        }
        SpeakerMode::Agent => {
            rig.brain.converses(Ok(AgentTurn::act("", vec![intent])));
        }
    }
}

fn relay_to(target: &str) -> Intent {
    Intent::Relay {
        targets: vec![target.into()],
        kind: RelayKind::Question,
        body: BODY.into(),
    }
}

/// What the Speaker relayed on `committee`.
fn relays(rig: &Rig, committee: &CommitteeId) -> Vec<Event> {
    rig.hub
        .events(committee)
        .into_iter()
        .filter(|e| {
            e.from == Address::Speaker
                && matches!(e.kind, Kind::Question | Kind::Request | Kind::Note)
        })
        .collect()
}

/// No progress says a message went to a seat and waits for its answer.
fn assert_nothing_routed(rig: &Rig) {
    let progress = rig.surface.progress();
    assert!(
        !progress
            .iter()
            .any(|call| matches!(call, ProgressCall::Update { .. })),
        "{progress:#?}"
    );
}

/// Case 1: an agent unseated from the committee is named, outright or as
/// its person's agent. Nothing is relayed, the progress closes with the
/// reply, and the reply names the seat and who is seated.
#[tokio::test]
async fn a_relay_to_an_unseated_agent_is_refused_and_says_who_is_seated() {
    let zh = "席位 [senator::copilot] 已退席或不在当前委员会，消息没有转出。\
              当前在席的 agent：[senator::claude]。\
              请改转给其中一位，或请该席位的负责人让它重新入席。";
    let en = "Seat [senator::copilot] is no longer seated in this committee, so nothing was sent. \
              Agents seated here now: [senator::claude]. \
              Send it to one of them, or ask the seat's owner to seat it again.";
    for mode in [SpeakerMode::Intent, SpeakerMode::Agent] {
        for (locale, expected) in [(Locale::Zh, zh), (Locale::En, en)] {
            // Named outright, and as bob's (only) agent.
            for target in ["copilot", "bob"] {
                let case = format!("{mode:?} {locale:?} {target}");
                let rig = start(seated_hub().await, mode, locale).await;
                unseat(&rig, &refund(), "copilot").await;
                let before = rig.hub.events(&refund()).len();

                script(&rig, mode, relay_to(target));
                rig.append(mention("pm", "问一下重试上限", ASK)).await;
                rig.settle().await;

                assert_eq!(
                    rig.hub.events(&refund()).len(),
                    before + 1,
                    "{case}: only the chat is in the log"
                );
                assert!(relays(&rig, &refund()).is_empty(), "{case}");
                assert_eq!(rig.surface.texts(), [expected], "{case}");
                // Closed by the reply; never left waiting for a seat.
                assert_eq!(rig.surface.timeline(ASK), ["start", "reply"], "{case}");
                assert_nothing_routed(&rig);
                assert!(
                    !rig.brain.triage_inputs().iter().any(|t| t.body == BODY),
                    "{case}: nothing is judged for a seat that is gone"
                );
                rig.stop().await;
            }
        }
    }
}

/// Case 1, with nobody left: the reply says no agent is seated.
#[tokio::test]
async fn a_relay_to_an_unseated_agent_says_so_when_no_agent_is_seated() {
    for (locale, expected) in [
        (
            Locale::Zh,
            "席位 [senator::copilot] 已退席或不在当前委员会，消息没有转出。\
             当前委员会没有在席的 agent，请该席位的负责人让它重新入席后再试。",
        ),
        (
            Locale::En,
            "Seat [senator::copilot] is no longer seated in this committee, so nothing was sent. \
             No agent is seated here now; ask the seat's owner to seat it again, then send it again.",
        ),
    ] {
        let hub = MemoryHub::new();
        hub.append(bind_event(&refund(), GROUP)).await.unwrap();
        hub.connect(&refund(), &agent_path("bob"));
        let rig = start(hub, SpeakerMode::Intent, locale).await;
        unseat(&rig, &refund(), "copilot").await;

        script(&rig, SpeakerMode::Intent, relay_to("copilot"));
        rig.append(mention("pm", "问一下重试上限", ASK)).await;
        rig.settle().await;

        assert!(relays(&rig, &refund()).is_empty(), "{locale:?}");
        assert_eq!(rig.surface.texts(), [expected], "{locale:?}");
        assert_eq!(rig.surface.timeline(ASK), ["start", "reply"], "{locale:?}");
        rig.stop().await;
    }
}

/// An agent the Senate seats that never sat on this committee is no more
/// reachable there than one unseated from it.
#[tokio::test]
async fn a_relay_to_an_agent_that_never_sat_on_the_committee_is_refused() {
    let hub = seated_hub().await;
    hub.seat(&path("codex"), "alice");
    let rig = start(hub, SpeakerMode::Intent, Locale::En).await;

    script(&rig, SpeakerMode::Intent, relay_to("codex"));
    rig.append(mention("pm", "ask codex about the retry limit", ASK))
        .await;
    rig.settle().await;

    assert!(relays(&rig, &refund()).is_empty());
    let texts = rig.surface.texts();
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(
        texts[0].starts_with("Seat [senator::codex] is no longer seated in this committee"),
        "{texts:?}"
    );
    assert!(
        texts[0].contains("[senator::claude], [senator::copilot]"),
        "{texts:?}"
    );
    assert_eq!(rig.surface.timeline(ASK), ["start", "reply"]);
    rig.stop().await;
}

/// Case 2: a relay restated in a plan (after a Bind, it waits for the yes)
/// whose seat is unseated before the yes. Confirming relays nothing and
/// says why; the plan's other steps still run.
#[tokio::test]
async fn a_seat_unseated_between_the_restatement_and_the_yes_is_not_relayed_to() {
    let v3 = committee("refund-v3");
    for (locale, yes, not_run, notice, done) in [
        (
            Locale::Zh,
            "对",
            "2. 未执行：在 refund-v3 转告 [senator::copilot]：「改到 v3 了」",
            "席位 [senator::copilot] 已退席或不在当前委员会，消息没有转出。\
             当前在席的 agent：[senator::claude]。",
            "3. 已执行",
        ),
        (
            Locale::En,
            "yes",
            "2. Not run: On refund-v3: Tell [senator::copilot]: \"改到 v3 了\".",
            "Seat [senator::copilot] is no longer seated in this committee, so nothing was sent. \
             Agents seated here now: [senator::claude].",
            "3. Done",
        ),
    ] {
        let hub = MemoryHub::new();
        hub.append(bind_event(&refund(), GROUP)).await.unwrap();
        hub.connect(&v3, &agent_path("alice"));
        hub.connect(&v3, &agent_path("bob"));
        let rig = start(hub, SpeakerMode::Agent, locale).await;
        rig.brain.converses(Ok(AgentTurn::act(
            "",
            vec![
                Intent::Bind {
                    committee: "refund-v3".into(),
                },
                Intent::Relay {
                    targets: vec!["bob".into()],
                    kind: RelayKind::Note,
                    body: "改到 v3 了".into(),
                },
                Intent::Status,
            ],
        )));
        let root = rig.append(mention("pm", "改绑、再转告", ASK)).await;
        rig.settle().await;

        // Restated while bob's agent sat there: the relay waits for the yes.
        let plan = rig
            .surface
            .posts()
            .into_iter()
            .find(|p| p.markdown.contains("[senator::copilot]") && p.markdown.contains("1. "))
            .unwrap_or_else(|| panic!("{locale:?}: no plan: {:?}", rig.surface.texts()));
        assert!(relays(&rig, &v3).is_empty(), "{locale:?}");

        unseat(&rig, &v3, "copilot").await;
        rig.append(in_thread(
            "pm",
            yes,
            "m_yes",
            root.seq,
            plan.thread_ref.clone(),
            &plan.message_ref,
        ))
        .await;
        rig.settle().await;

        let moved = rig.hub.events(&v3);
        assert!(
            moved.iter().any(|e| e.kind == Kind::Binding),
            "{locale:?}: the Bind before it ran"
        );
        assert!(
            relays(&rig, &v3).is_empty(),
            "{locale:?}: nothing relayed to the seat that is gone"
        );
        let texts = rig.surface.texts();
        let result = texts
            .iter()
            .find(|t| t.contains(not_run))
            .unwrap_or_else(|| panic!("{locale:?}: no result: {texts:#?}"));
        assert!(result.contains(not_run), "{locale:?}: {result}");
        assert!(result.contains(notice), "{locale:?}: {result}");
        assert!(
            result.contains(done),
            "{locale:?}: the step after it ran: {result}"
        );
        assert_nothing_routed(&rig);
        for message_ref in [ASK, "m_yes"] {
            assert_ne!(
                rig.surface.timeline(message_ref).last().map(String::as_str),
                Some("start"),
                "{locale:?}: progress left open under {message_ref}"
            );
        }
        rig.stop().await;
    }
}

/// Case 3: an agent seated on the committee is relayed to as before, and
/// the progress waits for its answer; so is one that is seated and offline.
#[tokio::test]
async fn a_relay_to_a_seated_agent_goes_out_as_before() {
    for mode in [SpeakerMode::Intent, SpeakerMode::Agent] {
        let hub = seated_hub().await;
        // Seated here, not connected now.
        hub.seat(&path("codex"), "alice");
        hub.sit(&refund(), &path("codex"));
        let rig = start(hub, mode, Locale::Zh).await;
        // Someone else's seat going changes nothing for the others.
        unseat(&rig, &refund(), "claude").await;

        script(&rig, mode, relay_to("copilot"));
        rig.append(mention("pm", "问一下重试上限", ASK)).await;
        rig.settle().await;

        let sent = relays(&rig, &refund());
        assert_eq!(sent.len(), 1, "{mode:?}: {sent:#?}");
        assert_eq!(sent[0].kind, Kind::Question, "{mode:?}");
        assert_eq!(sent[0].to, vec![agent("bob")], "{mode:?}");
        assert_eq!(sent[0].body, BODY, "{mode:?}");
        assert_eq!(sent[0].on_behalf_of, Some(user("pm")), "{mode:?}");
        // Routed, and waiting for the seat's answer.
        assert_eq!(rig.surface.timeline(ASK), ["start", "update"], "{mode:?}");
        assert!(rig.surface.posts().is_empty(), "{mode:?}");

        script(&rig, mode, relay_to("codex"));
        rig.append(mention("pm", "也问一下 codex", "m_ask2")).await;
        rig.settle().await;
        let sent = relays(&rig, &refund());
        assert_eq!(sent.len(), 2, "{mode:?}: {sent:#?}");
        assert_eq!(sent[1].to, vec![agent_named("alice", "codex")], "{mode:?}");
        rig.stop().await;
    }
}

/// Case 4: a person is no seat to lose. A relay to one goes out with no
/// agent seated on the committee at all, and to a person whose agent was
/// unseated when the person is written out.
#[tokio::test]
async fn a_relay_to_a_person_is_unaffected() {
    let hub = MemoryHub::new();
    hub.append(bind_event(&refund(), GROUP)).await.unwrap();
    // The usual roster plus carol, who has no agent.
    let base = roster();
    let mut principals = base.principals().to_vec();
    principals.push(Principal {
        kind: senate_core::PrincipalKind::Person,
        handle: name("carol"),
        names: vec!["Carol".into()],
        accounts: vec![Account {
            platform: PLATFORM.into(),
            id: "u_carol".into(),
        }],
        committees: None,
    });
    hub.set_roster(Roster::new(principals, base.seated().to_vec()).unwrap());
    let rig = start(hub, SpeakerMode::Intent, Locale::Zh).await;
    assert!(
        rig.hub
            .committee_agents(&refund())
            .await
            .unwrap()
            .is_empty()
    );

    script(&rig, SpeakerMode::Intent, relay_to("carol"));
    rig.append(mention("pm", "问一下 carol", ASK)).await;
    rig.settle().await;

    let sent = relays(&rig, &refund());
    assert_eq!(sent.len(), 1, "{sent:#?}");
    assert_eq!(sent[0].to, vec![user("carol")]);
    assert_eq!(sent[0].body, BODY);
    assert!(
        !rig.surface.texts().iter().any(|t| t.contains("已退席")),
        "{:?}",
        rig.surface.texts()
    );
    rig.stop().await;
}

/// The notice names every seat that is gone, and in English agrees in
/// number.
#[test]
fn the_notice_names_every_seat_that_is_gone() {
    let gone = [
        "[senator::codex]".to_owned(),
        "[senator::copilot]".to_owned(),
    ];
    let seated = ["[senator::claude]".to_owned()];
    assert_eq!(
        crate::render::not_seated(Locale::En, &gone, &seated),
        "Seats [senator::codex], [senator::copilot] are no longer seated in this committee, \
         so nothing was sent. Agents seated here now: [senator::claude]. \
         Send it to one of them, or ask the seat's owner to seat it again."
    );
    let zh = crate::render::not_seated(Locale::Zh, &gone, &seated);
    assert!(
        zh.starts_with("席位 [senator::codex]、[senator::copilot] 已退席或不在当前委员会"),
        "{zh}"
    );
    for text in [zh, crate::render::not_seated(Locale::En, &gone, &[])] {
        assert_senate_vocabulary(&text);
    }
}
