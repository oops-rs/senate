//! The mirror group's presence card: seats going online, disconnected and
//! absent are one card edited in place, posted once and found again after
//! a restart, with one line instead where the surface has no cards. The
//! alerts (a takeover, a reassignment, an agent back) keep their lines.

use senate_core::hub::FixtureBackend as _;

use std::sync::Arc;
use std::time::Duration;

use senate_core::{PostTarget, PresencePayload, PresenceState, Seq, SurfaceError};
use serde_json::{Value, json};

use super::announcement::pass;
use super::continuity::{AGENTS, agents_hub, presence_of};
use super::hub::MemoryHub;
use super::rig::{Rig, agent_path, path, refund};
use super::surface::{Caps, CardPost, FakeSurface};
use crate::ScriptedBrain;

/// The card debounce (2 s by default), and a little more.
const DEBOUNCE: Duration = Duration::from_millis(2_100);
/// The pause before a deferred refresh is tried again, and a little more.
const RETRY: Duration = Duration::from_millis(2_100);
const TITLE: &str = "席位在场状态 · refund-v2";
const KEY: &str = "presence-card:refund-v2:agents";
const SEATS: [&str; 6] = ["claude", "copilot", "aider", "codex", "cline", "devin"];

/// A surface with cards, and a Speaker on `hub` past its startup posts.
async fn start(hub: Arc<MemoryHub>, surface: &Arc<FakeSurface>) -> Rig {
    let rig = Rig::start_with(hub, surface.clone(), ScriptedBrain::new()).await;
    pass(&rig, DEBOUNCE).await;
    rig
}

fn cards() -> Arc<FakeSurface> {
    FakeSurface::with(Caps::ADOPTED)
}

/// Every presence card on the surface, as each stands now.
fn boards(surface: &FakeSurface) -> Vec<CardPost> {
    surface
        .cards()
        .into_iter()
        .filter(|c| c.first.title == TITLE)
        .collect()
}

/// The one presence card.
fn board(surface: &FakeSurface) -> CardPost {
    let boards = boards(surface);
    assert_eq!(boards.len(), 1, "one presence card: {boards:?}");
    boards.into_iter().next().expect("a card")
}

/// The calls made for the presence card (the pinned and task cards have
/// keys of their own).
fn board_calls(surface: &FakeSurface) -> Vec<String> {
    surface
        .card_calls()
        .into_iter()
        .filter(|call| call.contains(":presence-card:"))
        .collect()
}

/// The card's entry in the registry.
fn stored(hub: &MemoryHub) -> Option<Value> {
    hub.registry_entries(KEY)
        .into_iter()
        .find(|(key, _)| key == KEY)
        .map(|(_, value)| value)
}

async fn all(rig: &Rig, seats: &[&str], state: PresenceState, offset_ms: i64) {
    for (n, seat) in seats.iter().enumerate() {
        rig.append(presence_of(&path(seat), state, offset_ms + n as i64))
            .await;
    }
}

async fn head(rig: &Rig) -> Seq {
    rig.hub
        .events(&refund())
        .last()
        .map(|e| e.seq)
        .expect("an event")
}

// ----- one card -----------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn a_burst_of_seats_going_away_is_one_edit_of_one_card() {
    let surface = cards();
    let rig = start(agents_hub().await, &surface).await;
    let lines = surface.texts().len();

    all(&rig, &SEATS, PresenceState::Online, 0).await;
    rig.settle().await;
    assert!(boards(&surface).is_empty(), "nothing before the debounce");
    pass(&rig, DEBOUNCE).await;
    let first = board(&surface);
    assert_eq!(
        first.target,
        PostTarget::NewRoot {
            group_id: AGENTS.into()
        }
    );
    assert_eq!(first.updates, 0, "six seats, one post");
    assert!(
        first.now.markdown.starts_with("**在线 · 6**\n"),
        "{}",
        first.now.markdown
    );

    // Three drop, three are gone for good, all at once.
    all(&rig, &SEATS[..3], PresenceState::Disconnected, 100).await;
    all(&rig, &SEATS[3..], PresenceState::Absent, 200).await;
    pass(&rig, DEBOUNCE).await;
    let now = board(&surface);
    assert_eq!(now.message_ref, first.message_ref);
    assert_eq!(now.updates, 1, "six transitions, one edit");
    let text = &now.now.markdown;
    assert!(text.starts_with("**在线 · 0**\n\n**失联 · 3**\n"), "{text}");
    assert!(text.contains("\n**缺席 · 3**\n"), "{text}");
    for seat in SEATS {
        assert!(text.contains(&format!("- [senator::{seat}]")), "{text}");
    }
    assert!(text.contains("\n最近变化：[senator::devin] 缺席"), "{text}");
    assert_eq!(board_calls(&surface).len(), 2, "a post and an update");
    assert_eq!(surface.texts().len(), lines, "and no line per seat");
    assert_eq!(rig.cursor(&refund()).await, head(&rig).await);
}

#[tokio::test(start_paused = true)]
async fn a_refresh_that_changes_nothing_sends_nothing() {
    let surface = cards();
    let rig = start(agents_hub().await, &surface).await;
    rig.append(presence_of(&agent_path("alice"), PresenceState::Online, 0))
        .await;
    pass(&rig, DEBOUNCE).await;
    let before = board(&surface);
    let calls = board_calls(&surface);

    // A flap inside one debounce: the card would say what it says.
    rig.append(presence_of(
        &agent_path("alice"),
        PresenceState::Disconnected,
        1,
    ))
    .await;
    rig.append(presence_of(&agent_path("alice"), PresenceState::Online, 2))
        .await;
    pass(&rig, DEBOUNCE).await;
    assert_eq!(board(&surface), before);
    assert_eq!(board_calls(&surface), calls, "no update at all");
}

/// Content the card showed before is a new update, not a replay of the old
/// one's key (which the gateway would swallow as a duplicate).
#[tokio::test(start_paused = true)]
async fn going_away_and_back_again_is_an_edit_each_time() {
    let surface = cards();
    let rig = start(agents_hub().await, &surface).await;
    let alice = agent_path("alice");
    rig.append(presence_of(&alice, PresenceState::Online, 0))
        .await;
    pass(&rig, DEBOUNCE).await;
    let online = board(&surface).now;
    rig.append(presence_of(&alice, PresenceState::Disconnected, 1))
        .await;
    pass(&rig, DEBOUNCE).await;
    assert_ne!(board(&surface).now, online);
    rig.append(presence_of(&alice, PresenceState::Online, 2))
        .await;
    pass(&rig, DEBOUNCE).await;
    let back = board(&surface);
    assert_eq!(back.now, online, "the card says online again");
    assert_eq!(back.updates, 2);
    // Away once more, within the same minute: the very card the first
    // edit carried, and still an edit of its own.
    rig.append(presence_of(&alice, PresenceState::Disconnected, 3))
        .await;
    pass(&rig, DEBOUNCE).await;
    let away = board(&surface);
    assert_ne!(away.now, online);
    assert_eq!(away.updates, 3);
    assert_eq!(surface.duplicates(), 0);
    assert_eq!(surface.conflicts(), 0);
}

// ----- found again ----------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn a_restarted_speaker_edits_the_card_it_posted() {
    let surface = cards();
    let hub = agents_hub().await;
    let rig = start(hub.clone(), &surface).await;
    rig.append(presence_of(&agent_path("alice"), PresenceState::Online, 0))
        .await;
    pass(&rig, DEBOUNCE).await;
    let first = board(&surface);
    let entry = stored(&hub).expect("the card's entry");
    assert_eq!(entry["message_ref"], json!(first.message_ref));
    assert_eq!(entry["generation"], json!(0));
    assert!(entry["last_hash"].is_string(), "{entry}");
    assert!(entry.get("posting").is_none(), "{entry}");
    rig.stop().await;

    // The restart alone sends nothing: the card shows the presence now.
    let calls = board_calls(&surface);
    let again = start(hub.clone(), &surface).await;
    assert_eq!(board_calls(&surface), calls);

    again
        .append(presence_of(&agent_path("alice"), PresenceState::Absent, 1))
        .await;
    pass(&again, DEBOUNCE).await;
    let now = board(&surface);
    assert_eq!(now.message_ref, first.message_ref, "edited in place");
    assert_eq!(now.updates, 1);
    assert!(
        now.now
            .markdown
            .contains("**缺席 · 1**\n- [senator::claude]"),
        "{}",
        now.now.markdown
    );
    let entry = stored(&hub).expect("the card's entry");
    assert_eq!(entry["message_ref"], json!(first.message_ref));
    assert_eq!(entry["generation"], json!(0));
}

/// A transition processed just before a crash never got its refresh: the
/// restart brings the card up to date.
#[tokio::test(start_paused = true)]
async fn a_restart_brings_a_stale_card_up_to_date() {
    let surface = cards();
    let hub = agents_hub().await;
    let rig = start(hub.clone(), &surface).await;
    rig.append(presence_of(&agent_path("alice"), PresenceState::Online, 0))
        .await;
    pass(&rig, DEBOUNCE).await;
    rig.append(presence_of(&agent_path("alice"), PresenceState::Absent, 1))
        .await;
    rig.settle().await;
    assert_eq!(rig.cursor(&refund()).await, head(&rig).await);
    rig.stop().await; // before the debounce

    let again = start(hub, &surface).await;
    let now = board(&surface);
    assert_eq!(now.updates, 1);
    assert!(
        now.now.markdown.contains("**缺席 · 1**"),
        "{}",
        now.now.markdown
    );
    again.stop().await;
}

/// The post landed and the Speaker died before it could keep the card's
/// ref. The next one posts the same card under the same key, which the
/// gateway answers with the card it made, and then edits it.
#[tokio::test(start_paused = true)]
async fn a_crash_between_the_post_and_its_ref_posts_no_second_card() {
    let surface = cards();
    let hub = agents_hub().await;
    let rig = start(hub.clone(), &surface).await;
    // What the post carries is written; the ref after it is not.
    hub.fail_registry_puts_after(Some(1));
    rig.append(presence_of(&agent_path("alice"), PresenceState::Online, 0))
        .await;
    pass(&rig, DEBOUNCE).await;
    let first = board(&surface);
    let entry = stored(&hub).expect("the post's entry");
    assert!(entry.get("message_ref").is_none(), "{entry}");
    assert_eq!(entry["posting"]["title"], json!(TITLE));
    rig.stop().await;
    hub.fail_registry_puts_after(None);

    // The presence moved on while it was down.
    hub.append(presence_of(&agent_path("bob"), PresenceState::Absent, 5))
        .await
        .expect("append");
    let again = start(hub.clone(), &surface).await;
    let now = board(&surface);
    assert_eq!(now.message_ref, first.message_ref, "no second card");
    assert_eq!(now.first, first.first);
    assert_eq!(now.updates, 1, "what changed meanwhile is an edit");
    assert!(
        now.now
            .markdown
            .contains("**缺席 · 1**\n- [senator::copilot]"),
        "{}",
        now.now.markdown
    );
    let posts: Vec<String> = board_calls(&surface)
        .into_iter()
        .filter(|call| call.starts_with("post:"))
        .collect();
    assert_eq!(
        posts,
        vec!["post:senate:presence-card:refund-v2:agents:g0"; 2],
        "the same post, twice"
    );
    assert_eq!(surface.duplicates(), 1);
    assert_eq!(surface.conflicts(), 0);
    let entry = stored(&hub).expect("the card's entry");
    assert_eq!(entry["message_ref"], json!(first.message_ref));
    assert!(entry.get("posting").is_none(), "{entry}");
    again.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_deleted_card_is_posted_again_as_the_next_generation() {
    let surface = cards();
    let hub = agents_hub().await;
    let rig = start(hub.clone(), &surface).await;
    rig.append(presence_of(&agent_path("alice"), PresenceState::Online, 0))
        .await;
    pass(&rig, DEBOUNCE).await;
    let first = board(&surface);
    surface.delete_card(&first.message_ref);

    rig.append(presence_of(&agent_path("alice"), PresenceState::Absent, 1))
        .await;
    pass(&rig, DEBOUNCE).await;
    let fresh = board(&surface);
    assert_ne!(fresh.message_ref, first.message_ref);
    assert_eq!(
        fresh.operation_id,
        "senate:presence-card:refund-v2:agents:g1"
    );
    assert!(
        fresh.now.markdown.contains("**缺席 · 1**"),
        "{}",
        fresh.now.markdown
    );
    let entry = stored(&hub).expect("the card's entry");
    assert_eq!(entry["message_ref"], json!(fresh.message_ref));
    assert_eq!(entry["generation"], json!(1));

    // And the fresh one is the card edited from now on.
    rig.append(presence_of(&agent_path("alice"), PresenceState::Online, 2))
        .await;
    pass(&rig, DEBOUNCE).await;
    let now = board(&surface);
    assert_eq!(now.message_ref, fresh.message_ref);
    assert_eq!(now.updates, 1);
}

/// The surface does not say why it refused an update. When the fresh post
/// is refused too, the card there was is not given up: the next transition
/// edits it.
#[tokio::test(start_paused = true)]
async fn a_refused_update_and_post_keep_the_card_there_was() {
    let surface = cards();
    let hub = agents_hub().await;
    let rig = start(hub.clone(), &surface).await;
    let alice = agent_path("alice");
    rig.append(presence_of(&alice, PresenceState::Online, 0))
        .await;
    pass(&rig, DEBOUNCE).await;
    let first = board(&surface);

    surface.fail_next_card_update(SurfaceError::Rejected("content refused".into()));
    surface.fail_next_card_post(SurfaceError::Rejected("content refused".into()));
    rig.append(presence_of(&alice, PresenceState::Disconnected, 1))
        .await;
    pass(&rig, DEBOUNCE).await;
    assert_eq!(board(&surface), first, "nothing landed");
    let entry = stored(&hub).expect("the card's entry");
    assert_eq!(entry["message_ref"], json!(first.message_ref));
    assert!(entry.get("posting").is_none(), "{entry}");

    rig.append(presence_of(&alice, PresenceState::Absent, 2))
        .await;
    pass(&rig, DEBOUNCE).await;
    let now = board(&surface);
    assert_eq!(now.message_ref, first.message_ref);
    assert_eq!(now.updates, 1);
    assert!(
        now.now.markdown.contains("**缺席 · 1**"),
        "{}",
        now.now.markdown
    );
    assert_eq!(rig.cursor(&refund()).await, head(&rig).await);
}

#[tokio::test(start_paused = true)]
async fn a_hub_without_a_registry_keeps_the_card_for_this_run() {
    let surface = cards();
    let hub = agents_hub().await;
    hub.drop_registry();
    let rig = start(hub.clone(), &surface).await;
    rig.append(presence_of(&agent_path("alice"), PresenceState::Online, 0))
        .await;
    pass(&rig, DEBOUNCE).await;
    let first = board(&surface);
    rig.append(presence_of(
        &agent_path("alice"),
        PresenceState::Disconnected,
        1,
    ))
    .await;
    pass(&rig, DEBOUNCE).await;
    let now = board(&surface);
    assert_eq!(now.message_ref, first.message_ref);
    assert_eq!(now.updates, 1);
    assert_eq!(rig.cursor(&refund()).await, head(&rig).await);
}

// ----- alerts keep their lines ------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn a_takeover_and_the_agent_back_from_it_are_lines_at_once() {
    let surface = cards();
    let rig = start(agents_hub().await, &surface).await;
    let lines = surface.texts().len();
    let alice = agent_path("alice");
    rig.append(presence_of(&alice, PresenceState::Disconnected, 0))
        .await;
    rig.append(presence_of(&alice, PresenceState::Absent, 1))
        .await;
    pass(&rig, DEBOUNCE).await;
    assert_eq!(surface.texts().len(), lines, "the card alone");
    assert!(
        board(&surface).now.markdown.contains("**缺席 · 1**"),
        "{}",
        board(&surface).now.markdown
    );

    rig.append(presence_of(&alice, PresenceState::TakenOver, 2))
        .await;
    rig.settle().await;
    assert_eq!(
        surface.texts()[lines..].to_vec(),
        vec!["[senator::claude] 由 Speaker 接管"],
        "before any debounce"
    );
    pass(&rig, DEBOUNCE).await;
    let text = board(&surface).now.markdown;
    assert!(
        text.contains("**缺席 · 1**\n- [senator::claude] · 由 Speaker 接管"),
        "{text}"
    );

    rig.append(presence_of(&alice, PresenceState::Online, 3))
        .await;
    let mut reassigned = PresencePayload::of(
        &presence_of(&agent_path("bob"), PresenceState::Reassigned, 4)
            .into_event(Seq(1), chrono::Utc::now()),
    )
    .expect("payload");
    reassigned.new_owner = Some(agent_path("pm"));
    rig.append(senate_core::presence_event(refund(), &reassigned))
        .await;
    rig.settle().await;
    assert_eq!(
        surface.texts()[lines..].to_vec(),
        vec![
            "[senator::claude] 由 Speaker 接管",
            "[senator::claude] 在线",
            "[senator::copilot] 的工作已交给 [senator::aider]",
        ]
    );
    pass(&rig, DEBOUNCE).await;
    let text = board(&surface).now.markdown;
    assert!(
        text.starts_with("**在线 · 1**\n- [senator::claude]\n"),
        "{text}"
    );
    assert!(
        text.contains("- [senator::copilot] · 已交给 [senator::aider]"),
        "{text}"
    );
    assert_eq!(surface.texts().len(), lines + 3, "and no line more");
}

// ----- surfaces without cards -------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn without_cards_a_burst_is_one_line() {
    let surface = FakeSurface::new();
    let hub = agents_hub().await;
    let rig = start(hub.clone(), &surface).await;
    let lines = surface.texts().len();
    all(&rig, &SEATS[..3], PresenceState::Disconnected, 0).await;
    all(&rig, &SEATS[3..5], PresenceState::Absent, 10).await;
    rig.settle().await;
    assert_eq!(
        rig.cursor(&refund()).await,
        head(&rig).await,
        "the committee does not wait for it"
    );
    assert_eq!(surface.texts().len(), lines);
    pass(&rig, DEBOUNCE).await;
    assert_eq!(
        surface.texts()[lines..].to_vec(),
        vec![
            "席位在场变化：[senator::claude] 失联；[senator::copilot] 失联；\
             [senator::aider] 失联；[senator::codex] 缺席（租约过期）；\
             [senator::cline] 缺席（租约过期）"
        ]
    );
    assert_eq!(
        surface.posts().last().expect("the line").target,
        PostTarget::NewRoot {
            group_id: AGENTS.into()
        }
    );
    assert_eq!(stored(&hub), None, "nothing to keep without a card");

    // Remembered: the next burst is a line without asking for a card.
    let asked = board_calls(&surface).len();
    assert_eq!(asked, 1);
    all(&rig, &SEATS[..2], PresenceState::Online, 20).await;
    pass(&rig, DEBOUNCE).await;
    assert_eq!(
        surface.texts()[lines + 1..].to_vec(),
        vec!["席位在场变化：[senator::claude] 在线；[senator::copilot] 在线"]
    );
    assert_eq!(board_calls(&surface).len(), asked);
}

#[tokio::test(start_paused = true)]
async fn a_card_that_can_no_longer_be_updated_falls_back_to_lines() {
    let surface = cards();
    let rig = start(agents_hub().await, &surface).await;
    let lines = surface.texts().len();
    let alice = agent_path("alice");
    rig.append(presence_of(&alice, PresenceState::Online, 0))
        .await;
    pass(&rig, DEBOUNCE).await;
    let first = board(&surface);

    surface.fail_next_card_update(SurfaceError::Unsupported("no card updates".into()));
    rig.append(presence_of(&alice, PresenceState::Disconnected, 1))
        .await;
    pass(&rig, DEBOUNCE).await;
    assert_eq!(
        surface.texts()[lines..].to_vec(),
        vec!["[senator::claude] 失联"],
        "one transition is its own line"
    );
    assert_eq!(board(&surface), first, "the card stays as it was");
    assert_eq!(rig.cursor(&refund()).await, head(&rig).await);
}

/// A surface that is down delays the card, never the committee.
#[tokio::test(start_paused = true)]
async fn an_unreachable_surface_delays_the_card_alone() {
    let surface = cards();
    let rig = start(agents_hub().await, &surface).await;
    surface.fail_next_card_post(SurfaceError::Unavailable("gateway down".into()));
    rig.append(presence_of(&agent_path("alice"), PresenceState::Online, 0))
        .await;
    pass(&rig, DEBOUNCE).await;
    assert!(boards(&surface).is_empty());
    assert_eq!(rig.cursor(&refund()).await, head(&rig).await);
    pass(&rig, RETRY).await;
    assert_eq!(board(&surface).updates, 0);
    assert_eq!(surface.conflicts(), 0);
}
