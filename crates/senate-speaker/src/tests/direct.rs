//! Single-recipient approvals in a person's one-to-one chat: the private
//! prompt, its durable binding, the crash-safe order (accepted → appended →
//! committed → acknowledged), what is refused, and that nothing falls back
//! into a group.

use senate_core::hub::FixtureBackend as _;

use std::sync::Arc;

use senate_core::{
    Address, Event, Kind, NewEvent, PROPOSAL_DECISION, Seq, StatusState, SurfaceError,
    TriagePayload, meta,
};
use serde_json::{Value, json};

use super::hub::MemoryHub;
use super::rig::{
    GROUP, Rig, STRANGER, agent, bind_event, config, in_thread, mention, refund, user,
};
use super::surface::FakeSurface;
use crate::engine::DIRECT_REGISTRY_PREFIX as PREFIX;
use crate::{Intent, ScriptedBrain};

const ASK: &str = "把网关 header 改成 Idempotency-Key";

async fn bound_hub() -> Arc<MemoryHub> {
    let hub = MemoryHub::new();
    hub.append(bind_event(&refund(), GROUP))
        .await
        .expect("bind");
    hub
}

async fn start(hub: Arc<MemoryHub>, surface: Arc<FakeSurface>) -> Rig {
    Rig::start_config(hub, surface, ScriptedBrain::new(), config()).await
}

/// bob's agent asks alice's for something only alice may approve: the
/// thread is parked on her. Returns the rig, the root, and the root's
/// copy in the group.
async fn parked(surface: Arc<FakeSurface>) -> (Rig, Seq, String) {
    let rig = start(bound_hub().await, surface).await;
    let asked = rig
        .append(NewEvent::new(refund(), Kind::Request, agent("bob"), ASK).to(agent("alice")))
        .await;
    rig.settle().await;
    let root_ref = rig.surface.posts()[0].message_ref.clone();
    (rig, asked.seq, root_ref)
}

fn direct_surface() -> Arc<FakeSurface> {
    let surface = FakeSurface::new();
    surface.set_direct(true);
    surface
}

/// The approvals in thread `root`: the root again, as the person's own task.
fn approvals(events: &[Event], root: Seq) -> Vec<Event> {
    events
        .iter()
        .filter(|e| {
            matches!(e.kind, Kind::Request | Kind::Question)
                && e.thread == Some(root)
                && TriagePayload::of(e).and_then(|t| t.rule).as_deref() == Some("approved")
        })
        .cloned()
        .collect()
}

fn thread_state(events: &[Event], root: Seq) -> Option<StatusState> {
    events
        .iter()
        .rev()
        .filter(|e| e.thread == Some(root))
        .find_map(senate_core::StatusPayload::of)
        .map(|s| s.state)
}

/// The one binding kept, as the registry holds it.
fn binding(hub: &MemoryHub) -> (String, Value) {
    let entries = hub.registry_entries(PREFIX);
    assert_eq!(entries.len(), 1, "{entries:#?}");
    entries.into_iter().next().expect("one binding")
}

fn no_group_prompt(rig: &Rig) {
    for text in rig.surface.texts() {
        assert!(
            !text.contains("回复本条"),
            "a private prompt in a group: {text}"
        );
    }
}

// ----- the offer and a yes ----------------------------------------------------------

#[tokio::test]
async fn a_parked_thread_is_offered_privately_and_a_yes_hands_it_to_her_agent() {
    let (rig, root, _) = parked(direct_surface()).await;
    let dms = rig.surface.directs();
    assert_eq!(dms.len(), 1, "{dms:#?}");
    assert_eq!(dms[0].user, "u_alice");
    assert!(dms[0].markdown.contains(ASK), "{}", dms[0].markdown);
    assert!(dms[0].markdown.contains("回复本条"));
    let (_, open) = binding(&rig.hub);
    assert_eq!(open["state"], "open");
    assert_eq!(open["action_kind"], "task_approve");
    assert_eq!(open["expected_principal"], "alice");
    assert_eq!(open["message_ref"], json!(dms[0].message_ref));
    assert_eq!(open["thread"], json!(root.0));
    // The public thread keeps its usual mention; the prompt is private.
    no_group_prompt(&rig);

    rig.reply_direct("alice", &dms[0].message_ref, "好", "dm_a1")
        .await;
    let events = rig.hub.events(&refund());
    let approved = approvals(&events, root);
    assert_eq!(approved.len(), 1, "{events:#?}");
    assert_eq!(approved[0].from, user("alice"));
    assert_eq!(approved[0].to, vec![agent("alice")]);
    assert_eq!(approved[0].body, ASK);
    assert_eq!(thread_state(&events, root), Some(StatusState::Processing));
    let (_, done) = binding(&rig.hub);
    assert_eq!(done["state"], "committed");
    assert!(done["acked_at"].is_string(), "{done:#}");
    let dms = rig.surface.directs();
    assert_eq!(dms.len(), 2, "{dms:#?}");
    assert_eq!(dms[1].user, "u_alice");
    assert_eq!(dms[1].markdown, "好的，已交给 [senator::claude]。");

    // Her hand-off in the thread now finds it already handed off: the
    // approval is stored once, whichever way it came.
    let root_ref = rig.surface.posts()[0].message_ref.clone();
    rig.append(in_thread(
        "alice",
        "交给我的 agent",
        "m_a1",
        root,
        None,
        &root_ref,
    ))
    .await;
    rig.settle().await;
    assert_eq!(approvals(&rig.hub.events(&refund()), root).len(), 1);
    // A second direct yes is told it was handled, and nothing runs again.
    rig.reply_direct("alice", &dms[0].message_ref, "好", "dm_a2")
        .await;
    assert_eq!(approvals(&rig.hub.events(&refund()), root).len(), 1);
    assert_eq!(
        rig.surface.directs().last().map(|d| d.markdown.clone()),
        Some("这条已经处理过了，无需再操作。".into())
    );
    no_group_prompt(&rig);
}

#[tokio::test]
async fn a_no_declines_and_closes_the_thread() {
    let (rig, root, root_ref) = parked(direct_surface()).await;
    let prompt = rig.surface.directs()[0].message_ref.clone();
    rig.reply_direct("alice", &prompt, "不", "dm_a1").await;
    let events = rig.hub.events(&refund());
    assert!(approvals(&events, root).is_empty());
    assert_eq!(thread_state(&events, root), Some(StatusState::Archived));
    assert_eq!(binding(&rig.hub).1["state"], "committed");
    assert_eq!(
        rig.surface.directs().last().map(|d| d.markdown.clone()),
        Some("已拒绝，任务已关闭。".into())
    );
    // The opposite decision afterwards, in the thread, hands nothing off.
    rig.append(in_thread(
        "alice",
        "交给我的 agent",
        "m_a1",
        root,
        None,
        &root_ref,
    ))
    .await;
    rig.settle().await;
    assert!(approvals(&rig.hub.events(&refund()), root).is_empty());
}

#[tokio::test]
async fn anything_but_yes_or_no_asks_again_and_changes_nothing() {
    let (rig, root, _) = parked(direct_surface()).await;
    let prompt = rig.surface.directs()[0].message_ref.clone();
    rig.reply_direct("alice", &prompt, "让我想想", "dm_a1")
        .await;
    assert!(approvals(&rig.hub.events(&refund()), root).is_empty());
    assert_eq!(binding(&rig.hub).1["state"], "open");
    assert_eq!(
        rig.surface.directs().last().map(|d| d.markdown.clone()),
        Some("请回复「好」确认，或「不」拒绝。".into())
    );
}

// ----- refusals -------------------------------------------------------------------------

#[tokio::test]
async fn another_person_or_a_guest_is_refused_and_the_binding_stays_open() {
    let (rig, root, _) = parked(direct_surface()).await;
    let prompt = rig.surface.directs()[0].message_ref.clone();
    rig.reply_direct("bob", &prompt, "好", "dm_b1").await;
    rig.reply_direct(STRANGER, &prompt, "yes", "dm_g1").await;
    assert!(approvals(&rig.hub.events(&refund()), root).is_empty());
    assert_eq!(binding(&rig.hub).1["state"], "open");
    let dms = rig.surface.directs();
    assert_eq!(dms[1].user, "u_bob");
    assert_eq!(dms[2].user, STRANGER);
    assert!(dms[1].markdown.contains("只能由它在等的人回复"));

    // alice herself still can.
    rig.reply_direct("alice", &prompt, "好", "dm_a1").await;
    assert_eq!(approvals(&rig.hub.events(&refund()), root).len(), 1);
}

#[tokio::test]
async fn a_direct_message_that_replies_to_no_prompt_is_nobodys_approval() {
    let (rig, root, root_ref) = parked(direct_surface()).await;
    // The group copy of the root is not a direct prompt.
    rig.reply_direct("alice", &root_ref, "好", "dm_a1").await;
    rig.reply_direct("alice", "dm-unknown", "好", "dm_a2").await;
    assert!(approvals(&rig.hub.events(&refund()), root).is_empty());
    assert_eq!(binding(&rig.hub).1["state"], "open");
    assert_eq!(rig.surface.directs().len(), 1, "nothing said back");
}

#[tokio::test]
async fn an_expired_binding_is_refused() {
    let (rig, root, _) = parked(direct_surface()).await;
    let prompt = rig.surface.directs()[0].message_ref.clone();
    let (key, mut value) = binding(&rig.hub);
    let past = chrono::Utc::now() - chrono::Duration::minutes(1);
    value["expires_at"] = json!(past);
    rig.hub.set_registry(&key, value);
    rig.reply_direct("alice", &prompt, "好", "dm_a1").await;
    assert!(approvals(&rig.hub.events(&refund()), root).is_empty());
    assert_eq!(binding(&rig.hub).1["state"], "open");
    assert!(
        rig.surface
            .directs()
            .last()
            .is_some_and(|d| d.markdown.contains("已过期"))
    );
}

#[tokio::test]
async fn a_thread_taken_over_or_answered_meanwhile_is_refused() {
    let (rig, root, root_ref) = parked(direct_surface()).await;
    let prompt = rig.surface.directs()[0].message_ref.clone();
    // pm steps in: the thread no longer waits on alice for this.
    rig.append(in_thread("pm", "我来处理", "m_p1", root, None, &root_ref))
        .await;
    rig.settle().await;
    rig.reply_direct("alice", &prompt, "好", "dm_a1").await;
    let events = rig.hub.events(&refund());
    assert!(approvals(&events, root).is_empty(), "{events:#?}");
    assert_eq!(binding(&rig.hub).1["state"], "open");
    assert!(
        rig.surface
            .directs()
            .last()
            .is_some_and(|d| d.markdown.contains("已经不在等你了"))
    );
}

#[tokio::test]
async fn the_same_decision_landed_elsewhere_first_is_acknowledged_without_running_again() {
    let (rig, root, root_ref) = parked(direct_surface()).await;
    let prompt = rig.surface.directs()[0].message_ref.clone();
    rig.append(in_thread(
        "alice",
        "交给我的 agent",
        "m_a1",
        root,
        None,
        &root_ref,
    ))
    .await;
    rig.settle().await;
    assert_eq!(approvals(&rig.hub.events(&refund()), root).len(), 1);
    rig.reply_direct("alice", &prompt, "好", "dm_a1").await;
    assert_eq!(approvals(&rig.hub.events(&refund()), root).len(), 1);
    assert_eq!(
        rig.surface.directs().last().map(|d| d.markdown.clone()),
        Some("这条已经处理过了，无需再操作。".into())
    );
    // The opposite, after it, is refused cleanly.
    rig.reply_direct("alice", &prompt, "不", "dm_a2").await;
    let events = rig.hub.events(&refund());
    assert_eq!(approvals(&events, root).len(), 1);
    assert_eq!(thread_state(&events, root), Some(StatusState::Processing));
    assert_eq!(
        rig.surface.directs().last().map(|d| d.markdown.clone()),
        Some("这条已经按另一个决定处理了，你的回复没有改变它。".into())
    );
}

// ----- crash safety ----------------------------------------------------------------------

#[tokio::test]
async fn a_crash_after_accepting_and_before_appending_is_committed_once_at_the_next_start() {
    let surface = direct_surface();
    let (rig, root, _) = parked(surface.clone()).await;
    let prompt = rig.surface.directs()[0].message_ref.clone();
    rig.hub.halt_after_registry_state("accepted");
    rig.reply_direct("alice", &prompt, "好", "dm_a1").await;
    // Stored as accepted, nothing appended, nothing acknowledged.
    assert_eq!(binding(&rig.hub).1["state"], "accepted");
    assert!(approvals(&rig.hub.events(&refund()), root).is_empty());
    assert_eq!(rig.surface.directs().len(), 1);
    let hub = rig.hub.clone();
    rig.stop().await;

    let rig = start(hub, surface).await;
    let events = rig.hub.events(&refund());
    assert_eq!(approvals(&events, root).len(), 1, "{events:#?}");
    assert_eq!(thread_state(&events, root), Some(StatusState::Processing));
    let (_, done) = binding(&rig.hub);
    assert_eq!(done["state"], "committed");
    assert!(done["acked_at"].is_string());
    let dms = rig.surface.directs();
    assert_eq!(dms.len(), 2, "{dms:#?}");
    assert_eq!(dms[1].markdown, "好的，已交给 [senator::claude]。");

    // A further restart changes nothing.
    let hub = rig.hub.clone();
    let surface = rig.surface.clone();
    rig.stop().await;
    let rig = start(hub, surface).await;
    assert_eq!(approvals(&rig.hub.events(&refund()), root).len(), 1);
    assert_eq!(rig.surface.directs().len(), 2);
}

#[tokio::test]
async fn a_crash_after_committing_and_before_the_ack_only_acks_at_the_next_start() {
    let surface = direct_surface();
    let (rig, root, _) = parked(surface.clone()).await;
    let prompt = rig.surface.directs()[0].message_ref.clone();
    rig.hub.halt_after_registry_state("committed");
    rig.reply_direct("alice", &prompt, "好", "dm_a1").await;
    assert_eq!(approvals(&rig.hub.events(&refund()), root).len(), 1);
    let (_, committed) = binding(&rig.hub);
    assert_eq!(committed["state"], "committed");
    assert!(committed.get("acked_at").is_none(), "{committed:#}");
    assert_eq!(rig.surface.directs().len(), 1, "not acknowledged yet");
    let attempts = rig.hub.append_attempts(ASK);
    let hub = rig.hub.clone();
    rig.stop().await;

    let rig = start(hub, surface).await;
    assert_eq!(
        rig.hub.append_attempts(ASK),
        attempts,
        "nothing executed again"
    );
    assert_eq!(approvals(&rig.hub.events(&refund()), root).len(), 1);
    assert!(binding(&rig.hub).1["acked_at"].is_string());
    let dms = rig.surface.directs();
    assert_eq!(dms.len(), 2, "{dms:#?}");
    assert_eq!(dms[1].markdown, "好的，已交给 [senator::claude]。");
}

#[tokio::test]
async fn an_approval_in_the_thread_racing_an_accepted_direct_yes_runs_once() {
    let surface = direct_surface();
    let (rig, root, root_ref) = parked(surface.clone()).await;
    let prompt = rig.surface.directs()[0].message_ref.clone();
    rig.hub.halt_after_registry_state("accepted");
    rig.reply_direct("alice", &prompt, "好", "dm_a1").await;
    // Before the direct yes is appended, the same approval lands from
    // the thread (Senate.app and the CLI reply there too).
    rig.append(in_thread(
        "alice",
        "交给我的 agent",
        "m_a1",
        root,
        None,
        &root_ref,
    ))
    .await;
    rig.settle().await;
    assert_eq!(approvals(&rig.hub.events(&refund()), root).len(), 1);
    let hub = rig.hub.clone();
    rig.stop().await;

    let rig = start(hub, surface).await;
    let events = rig.hub.events(&refund());
    assert_eq!(approvals(&events, root).len(), 1, "{events:#?}");
    let processing = events
        .iter()
        .filter(|e| e.thread == Some(root) && e.from == Address::Speaker)
        .filter(|e| {
            senate_core::StatusPayload::of(e).is_some_and(|s| s.state == StatusState::Processing)
        })
        .count();
    assert_eq!(processing, 1);
    assert_eq!(binding(&rig.hub).1["state"], "committed");
}

#[tokio::test]
async fn an_accepted_yes_the_rules_no_longer_allow_is_reopened_at_the_next_start() {
    let surface = direct_surface();
    let (rig, root, root_ref) = parked(surface.clone()).await;
    let prompt = rig.surface.directs()[0].message_ref.clone();
    rig.hub.halt_after_registry_state("accepted");
    rig.reply_direct("alice", &prompt, "好", "dm_a1").await;
    rig.append(in_thread("pm", "我来处理", "m_p1", root, None, &root_ref))
        .await;
    rig.settle().await;
    let hub = rig.hub.clone();
    rig.stop().await;

    let rig = start(hub, surface).await;
    assert!(approvals(&rig.hub.events(&refund()), root).is_empty());
    assert_eq!(binding(&rig.hub).1["state"], "open");
    assert!(
        rig.surface
            .directs()
            .last()
            .is_some_and(|d| d.markdown.contains("已经不在等你了"))
    );
}

// ----- no fallback ------------------------------------------------------------------------

#[tokio::test]
async fn without_direct_posts_nothing_falls_back_into_a_group() {
    let surface = FakeSurface::new(); // posts only
    let (rig, root, _) = parked(surface).await;
    assert_eq!(rig.surface.direct_attempts(), 1, "it tried");
    assert!(rig.surface.directs().is_empty());
    assert!(rig.hub.registry_entries(PREFIX).is_empty());
    no_group_prompt(&rig);
    assert_eq!(
        rig.cursor(&refund()).await,
        rig.hub.events(&refund()).last().unwrap().seq
    );
    // The thread still waits, as before, on the person in Senate.app.
    let board = rig.hub.tasks(&refund()).await.expect("board");
    assert_eq!(
        board.get(root).map(|t| t.state),
        Some(StatusState::Suspended)
    );
}

#[tokio::test]
async fn an_unreachable_gateway_leaves_the_item_waiting_and_the_committee_moving() {
    let surface = direct_surface();
    surface.fail_next_direct(SurfaceError::Unavailable("gateway offline".into()));
    let (rig, root, _) = parked(surface).await;
    assert!(rig.surface.directs().is_empty());
    assert!(rig.hub.registry_entries(PREFIX).is_empty());
    no_group_prompt(&rig);
    let events = rig.hub.events(&refund());
    assert_eq!(rig.cursor(&refund()).await, events.last().unwrap().seq);
    assert_eq!(thread_state(&events, root), Some(StatusState::Suspended));
}

#[tokio::test]
async fn a_person_with_several_accounts_gets_no_direct_prompt() {
    let hub = bound_hub().await;
    let mut principals = Vec::new();
    for handle in ["pm", "alice", "bob"] {
        let mut principal = super::rig::roster()
            .principal(&super::rig::name(handle))
            .cloned()
            .expect("on the roster");
        if handle == "alice" {
            principal.accounts.push(senate_core::Account {
                platform: super::surface::PLATFORM.into(),
                id: "u_alice_2".into(),
            });
        }
        principals.push(principal);
    }
    let seated = ["pm", "alice", "bob"].map(|handle| {
        senate_core::SeatedAgent::new(super::rig::agent_path(handle), super::rig::name(handle))
    });
    let roster = senate_core::Roster::new(principals, seated.to_vec()).expect("roster");
    hub.set_roster(roster);
    let rig = start(hub, direct_surface()).await;
    rig.append(NewEvent::new(refund(), Kind::Request, agent("bob"), ASK).to(agent("alice")))
        .await;
    rig.settle().await;
    assert_eq!(rig.surface.direct_attempts(), 0);
    no_group_prompt(&rig);
}

#[tokio::test]
async fn a_group_decision_is_never_offered_privately() {
    let rig = start(bound_hub().await, direct_surface()).await;
    let proposed = rig
        .append(
            NewEvent::new(
                refund(),
                Kind::Note,
                agent("alice"),
                "幂等键统一用 Idempotency-Key",
            )
            .with_meta(meta::PROPOSAL, json!(PROPOSAL_DECISION)),
        )
        .await;
    rig.settle().await;
    let root_ref = rig.surface.posts()[0].message_ref.clone();
    rig.append(in_thread("pm", "是", "m_t1", proposed.seq, None, &root_ref).to(agent("alice")))
        .await;
    rig.settle().await;
    let decisions = rig
        .hub
        .events(&refund())
        .into_iter()
        .filter(|e| e.kind == Kind::Decision)
        .count();
    assert_eq!(decisions, 1);
    assert_eq!(
        rig.surface.direct_attempts(),
        0,
        "decided in the group only"
    );
    assert!(rig.hub.registry_entries(PREFIX).is_empty());
}

// ----- restated actions ---------------------------------------------------------------------

#[tokio::test]
async fn a_restated_action_is_confirmed_privately_by_the_person_who_asked() {
    let rig = start(bound_hub().await, direct_surface()).await;
    rig.brain.interprets(Ok(Intent::Decide {
        body: "退款上限 30 天".into(),
        supersedes: None,
    }));
    rig.append(mention("pm", "记一下：退款上限 30 天", "m_h1"))
        .await;
    rig.settle().await;
    let dms = rig.surface.directs();
    assert_eq!(dms.len(), 1, "{dms:#?}");
    assert_eq!(dms[0].user, "u_pm");
    assert!(dms[0].markdown.contains("记录决策「退款上限 30 天」"));
    let (_, open) = binding(&rig.hub);
    assert_eq!(open["action_kind"], "action_confirm");

    // Only the person who asked.
    rig.reply_direct("alice", &dms[0].message_ref, "好", "dm_a1")
        .await;
    let decisions = |rig: &Rig| {
        rig.hub
            .events(&refund())
            .into_iter()
            .filter(|e| e.kind == Kind::Decision)
            .collect::<Vec<_>>()
    };
    assert!(decisions(&rig).is_empty());

    rig.reply_direct("pm", &dms[0].message_ref, "好", "dm_p1")
        .await;
    let recorded = decisions(&rig);
    assert_eq!(recorded.len(), 1, "{recorded:#?}");
    assert_eq!(recorded[0].on_behalf_of, Some(user("pm")));
    assert_eq!(binding(&rig.hub).1["state"], "committed");
    assert_eq!(
        rig.surface.directs().last().map(|d| d.markdown.clone()),
        Some("已确认，结果已在原话题回复。".into())
    );
    // Acknowledged where it was asked, as a yes there would be.
    assert_eq!(
        rig.surface.texts().last().cloned(),
        Some(format!("已记录决策（seq {}）", recorded[0].seq))
    );
    // The restatement is answered: a yes in the group now runs nothing.
    let restated = rig.surface.posts()[0].clone();
    rig.append(in_thread(
        "pm",
        "对",
        "m_h2",
        recorded[0].seq,
        restated.thread_ref.clone(),
        &restated.message_ref,
    ))
    .await;
    rig.settle().await;
    assert_eq!(decisions(&rig).len(), 1);
}

#[tokio::test]
async fn a_restated_action_confirmed_in_the_group_first_is_not_run_again_privately() {
    let rig = start(bound_hub().await, direct_surface()).await;
    rig.brain.interprets(Ok(Intent::Decide {
        body: "退款上限 30 天".into(),
        supersedes: None,
    }));
    let ask = rig
        .append(mention("pm", "记一下：退款上限 30 天", "m_h1"))
        .await;
    rig.settle().await;
    let prompt = rig.surface.directs()[0].message_ref.clone();
    let restated = rig.surface.posts()[0].clone();
    rig.append(in_thread(
        "pm",
        "对",
        "m_h2",
        ask.seq,
        restated.thread_ref.clone(),
        &restated.message_ref,
    ))
    .await;
    rig.settle().await;
    rig.reply_direct("pm", &prompt, "好", "dm_p1").await;
    let decisions = rig
        .hub
        .events(&refund())
        .into_iter()
        .filter(|e| e.kind == Kind::Decision)
        .count();
    assert_eq!(decisions, 1);
    assert_eq!(binding(&rig.hub).1["state"], "open");
    assert!(
        rig.surface
            .directs()
            .last()
            .is_some_and(|d| d.markdown.contains("已经不在等你了"))
    );
}

// ----- the grant it runs on ----------------------------------------------------------------

/// senated runs the Speaker on a handle restricted to the Services grant,
/// which is all the private offer and its binding need. The registry
/// takes only the key families SINS lists, and only on that grant: a
/// handle without it, or a key outside them, is refused and writes
/// nothing. (The Speaker reads a refusal as "no registry" and then
/// offers nothing privately.)
#[tokio::test]
async fn the_registry_takes_the_speakers_keys_on_the_services_grant_alone() {
    let hub = bound_hub().await;
    let services = sins::Admin::fixture(hub.clone())
        .restrict(sins::Administration::Services)
        .expect("a narrower grant");
    let rig = Rig::start_admin(
        hub.clone(),
        direct_surface(),
        ScriptedBrain::new(),
        config(),
        services.clone(),
    )
    .await;
    rig.append(NewEvent::new(refund(), Kind::Request, agent("bob"), ASK).to(agent("alice")))
        .await;
    rig.settle().await;
    assert_eq!(rig.surface.directs().len(), 1);
    let (key, _) = binding(&hub);

    let before = hub.registry_entries("");
    let governance = sins::Admin::fixture(hub.clone())
        .restrict(sins::Administration::Governance)
        .expect("a narrower grant");
    for refused in [
        governance.checkpoints(PREFIX).await.map(drop),
        governance.save_checkpoint(&key, None).await,
        services.checkpoints("speaker:").await.map(drop),
        services
            .save_checkpoint("speaker:other", Some(json!(true)))
            .await,
    ] {
        assert!(
            matches!(refused, Err(senate_core::HubError::Rejected(_))),
            "{refused:?}"
        );
    }
    assert_eq!(hub.registry_entries(""), before);
}
