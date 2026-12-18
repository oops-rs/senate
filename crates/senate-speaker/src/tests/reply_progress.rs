//! Progress under a message while the Speaker works on it in natural
//! language: started before the model is asked, relabelled when the message
//! is routed to a seat, closed by the reply itself (no finish after it), and
//! finished unfinished when no reply comes (model down, a stall, the Speaker
//! stopping). Never for simulated chat, a fixed command, or a surface that
//! cannot show it.

use senate_core::hub::FixtureBackend as _;

use std::time::Duration;

use senate_core::{Locale, SurfaceError};

use super::hub::MemoryHub;
use super::rig::{
    GROUP, Rig, STRANGER, agent_path, bind_event, config_in, mention, name, refund, unbound,
};
use super::surface::{Caps, FakeSurface, PLATFORM, ProgressCall};
use crate::{AgentTurn, BrainError, Intent, RelayKind, ScriptedBrain, SpeakerMode, render};

const ASK: &str = "m_ask";
const REPLY: &str = "Here is your answer.";

async fn rig_with(mode: SpeakerMode, locale: Locale, caps: Caps) -> Rig {
    let hub = MemoryHub::new();
    hub.append(bind_event(&refund(), GROUP))
        .await
        .expect("bind");
    hub.connect(&refund(), &agent_path("alice"));
    let mut config = config_in(locale);
    config.mode = mode;
    Rig::start_config(hub, FakeSurface::with(caps), ScriptedBrain::new(), config).await
}

async fn rig(mode: SpeakerMode, locale: Locale) -> Rig {
    rig_with(
        mode,
        locale,
        Caps {
            progress: true,
            ..Caps::default()
        },
    )
    .await
}

fn script(rig: &Rig, mode: SpeakerMode, intent: Intent) {
    match mode {
        SpeakerMode::Intent => {
            rig.brain.interprets(Ok(intent));
        }
        SpeakerMode::Agent => {
            let turn = match intent {
                Intent::None { reply } => AgentTurn::say(reply),
                intent => AgentTurn::act("", vec![intent]),
            };
            rig.brain.converses(Ok(turn));
        }
    }
}

fn fail(rig: &Rig, mode: SpeakerMode, error: BrainError) {
    match mode {
        SpeakerMode::Intent => {
            rig.brain.interprets(Err(error));
        }
        SpeakerMode::Agent => {
            rig.brain.converses(Err(error));
        }
    }
}

fn start(label: &str) -> impl Fn(&ProgressCall) -> bool + '_ {
    move |call| matches!(call, ProgressCall::Start { message_ref, label: l, .. } if message_ref == ASK && l == label)
}

/// Let progress sent without waiting (a stall, the Speaker stopping) land.
async fn until(rig_surface: &FakeSurface, what: impl Fn(&[ProgressCall]) -> bool) {
    for _ in 0..400 {
        if what(&rig_surface.progress()) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("progress never got there: {:#?}", rig_surface.progress());
}

#[tokio::test]
async fn a_reply_closes_progress_and_no_finish_follows_in_both_modes() {
    for mode in [SpeakerMode::Intent, SpeakerMode::Agent] {
        let rig = rig(mode, Locale::En).await;
        script(
            &rig,
            mode,
            Intent::None {
                reply: REPLY.into(),
            },
        );
        rig.append(mention("pm", "Can you explain this?", ASK))
            .await;
        rig.settle().await;

        let progress = rig.surface.progress();
        assert_eq!(progress.len(), 1, "{mode:?}: {progress:#?}");
        assert!(
            start("Understanding and triaging…")(&progress[0]),
            "{mode:?}"
        );
        assert_eq!(rig.surface.timeline(ASK), ["start", "reply"], "{mode:?}");
        let posts = rig.surface.posts();
        assert_eq!(posts.len(), 1, "{mode:?}");
        assert_eq!(posts[0].markdown, REPLY);
        // Its own operation id, never one a reply could carry.
        assert_ne!(posts[0].operation_id, progress[0].operation_id());
        assert_eq!(rig.surface.conflicts(), 0);
        rig.stop().await;
    }
}

#[tokio::test]
async fn a_relay_keeps_progress_open_until_the_senators_answer_closes_it() {
    for mode in [SpeakerMode::Intent, SpeakerMode::Agent] {
        let rig = rig(mode, Locale::En).await;
        script(
            &rig,
            mode,
            Intent::Relay {
                targets: vec!["alice".into()],
                kind: RelayKind::Question,
                body: "Is the refund limit 30 days?".into(),
            },
        );
        rig.append(mention("pm", "Ask alice's agent about the limit", ASK))
            .await;
        rig.settle().await;

        let progress = rig.surface.progress();
        assert_eq!(progress.len(), 2, "{mode:?}: {progress:#?}");
        assert!(
            start("Understanding and triaging…")(&progress[0]),
            "{mode:?}"
        );
        match &progress[1] {
            ProgressCall::Update {
                message_ref,
                label,
                step_id,
                ..
            } => {
                assert_eq!(message_ref, ASK);
                assert!(label.starts_with("Routed to "), "{label}");
                assert!(label.contains("claude"), "names the seat: {label}");
                assert!(label.ends_with(", waiting for reply…"), "{label}");
                assert_eq!(step_id.as_deref(), Some("routed"));
            }
            other => panic!("{mode:?}: not the routed step: {other:?}"),
        }
        // With active progress open, no separate relay acknowledgement reply
        // is posted (it would close the native CoT card early), while the
        // mirror link on the relay event is still recorded.
        assert_eq!(rig.surface.timeline(ASK), ["start", "update"], "{mode:?}");
        assert!(rig.surface.posts().is_empty(), "{mode:?}");

        let relay = rig
            .hub
            .read(&refund(), senate_core::Seq::ZERO, 100)
            .await
            .expect("read log")
            .into_iter()
            .find(|e| e.kind == senate_core::Kind::Question)
            .expect("relayed question");
        let mirrors = rig
            .hub
            .mirrors_of_seq(&refund(), relay.seq, "chat")
            .await
            .expect("mirror lookup");
        assert!(
            mirrors
                .iter()
                .any(|m| m.platform == "chat" && m.target == GROUP && m.message_ref == ASK),
            "{mode:?}: relay mirror link missing: {mirrors:#?}"
        );

        // When the senator answers, that reply lands under ASK and closes it.
        rig.append(
            senate_core::NewEvent::new(
                refund(),
                senate_core::Kind::Answer,
                senate_core::Address::senator(&agent_path("alice")),
                "Yes, 30 days.",
            )
            .in_thread(relay.seq),
        )
        .await;
        rig.settle().await;
        assert_eq!(
            rig.surface.timeline(ASK),
            ["start", "update", "reply"],
            "{mode:?}"
        );
        assert_eq!(rig.surface.posts().len(), 1, "{mode:?}");
        assert!(
            rig.surface.posts()[0].markdown.contains("Yes, 30 days."),
            "{mode:?}: {:?}",
            rig.surface.posts()
        );
        rig.stop().await;
    }
}

#[tokio::test]
async fn a_relay_on_an_unsupported_surface_still_posts_the_acknowledgement() {
    let rig = rig_with(SpeakerMode::Intent, Locale::En, Caps::default()).await;
    script(
        &rig,
        SpeakerMode::Intent,
        Intent::Relay {
            targets: vec!["alice".into()],
            kind: RelayKind::Question,
            body: "Is the refund limit 30 days?".into(),
        },
    );
    rig.append(mention("pm", "Ask alice's agent about the limit", ASK))
        .await;
    rig.settle().await;

    assert!(rig.surface.progress().is_empty());
    assert_eq!(rig.surface.posts().len(), 1);
    assert!(
        rig.surface.posts()[0].markdown.contains("Passed to"),
        "{:?}",
        rig.surface.posts()
    );
    rig.stop().await;
}

#[tokio::test]
async fn a_split_relay_skips_the_acknowledgement_while_progress_is_open() {
    let hub = MemoryHub::new();
    hub.append(bind_event(&refund(), GROUP))
        .await
        .expect("bind");
    hub.connect(&refund(), &agent_path("alice"));
    hub.add_child("bob-desk", "bob");
    hub.declare_seats(
        "bob-desk",
        &refund(),
        &[("codex", senate_core::PresenceState::Online)],
    );
    let mut config = config_in(Locale::En);
    config.mode = SpeakerMode::Intent;
    let rig = Rig::start_config(
        hub,
        FakeSurface::with(Caps {
            progress: true,
            ..Caps::default()
        }),
        ScriptedBrain::new(),
        config,
    )
    .await;
    script(
        &rig,
        SpeakerMode::Intent,
        Intent::Relay {
            targets: vec!["alice".into(), "bob-desk::codex".into()],
            kind: RelayKind::Question,
            body: "Check both services".into(),
        },
    );
    rig.append(mention("pm", "Have alice and bob check both services", ASK))
        .await;
    rig.settle().await;

    assert_eq!(rig.surface.timeline(ASK), ["start", "update"]);
    assert!(rig.surface.posts().is_empty());
    let relays: Vec<_> = rig
        .hub
        .read(&refund(), senate_core::Seq::ZERO, 100)
        .await
        .expect("read log")
        .into_iter()
        .filter(|e| e.kind == senate_core::Kind::Question)
        .collect();
    assert_eq!(relays.len(), 2);
    for relay in &relays {
        let mirrors = rig
            .hub
            .mirrors_of_seq(&refund(), relay.seq, "chat")
            .await
            .expect("mirror lookup");
        assert!(
            mirrors
                .iter()
                .any(|m| m.platform == "chat" && m.target == GROUP && m.message_ref == ASK),
            "split relay mirror link missing: {mirrors:#?}"
        );
    }
    rig.stop().await;
}

#[tokio::test]
async fn a_parked_needs_human_relay_still_posts_the_chat_acknowledgement() {
    let rig = rig(SpeakerMode::Intent, Locale::En).await;
    rig.brain
        .judges(senate_core::TriageVerdict::NeedsHuman, "requires human");
    script(
        &rig,
        SpeakerMode::Intent,
        Intent::Relay {
            targets: vec!["alice".into()],
            kind: RelayKind::Question,
            body: "Can we promise Friday delivery?".into(),
        },
    );
    rig.append(mention(
        "pm",
        "Ask alice if we can promise Friday delivery",
        ASK,
    ))
    .await;
    rig.settle().await;

    assert_eq!(
        rig.surface.timeline(ASK),
        ["start", "update", "reply", "reply"]
    );
    assert_eq!(rig.surface.posts().len(), 2);
    rig.stop().await;
}

#[tokio::test]
async fn routed_progress_is_in_the_committees_language() {
    let rig = rig(SpeakerMode::Intent, Locale::Zh).await;
    script(
        &rig,
        SpeakerMode::Intent,
        Intent::Relay {
            targets: vec!["alice".into()],
            kind: RelayKind::Question,
            body: "退款上限是 30 天吗？".into(),
        },
    );
    rig.append(mention("pm", "问一下 alice 的 agent 退款上限", ASK))
        .await;
    rig.settle().await;
    let progress = rig.surface.progress();
    assert!(start("正在理解与分诊…")(&progress[0]), "{progress:#?}");
    let ProgressCall::Update { label, .. } = &progress[1] else {
        panic!("{progress:#?}");
    };
    assert!(label.starts_with("已转交 "), "{label}");
    assert!(label.ends_with("，等待回复…"), "{label}");
    rig.stop().await;
}

#[tokio::test]
async fn a_model_failure_finishes_progress_unfinished_before_the_reply() {
    for mode in [SpeakerMode::Intent, SpeakerMode::Agent] {
        let rig = rig(mode, Locale::En).await;
        fail(
            &rig,
            mode,
            BrainError::Unavailable("private model error".into()),
        );
        rig.append(mention("pm", "Can you explain this?", ASK))
            .await;
        rig.settle().await;

        let progress = rig.surface.progress();
        assert_eq!(progress.len(), 2, "{mode:?}: {progress:#?}");
        assert_eq!(
            progress[1],
            ProgressCall::Finish {
                message_ref: ASK.into(),
                text: render::progress_model_down(Locale::En).into(),
                completed: false,
                operation_id: progress[1].operation_id().into(),
            },
            "{mode:?}"
        );
        assert!(!progress[1].operation_id().contains("private"));
        assert_eq!(
            rig.surface.timeline(ASK),
            ["start", "finish", "reply"],
            "{mode:?}"
        );
        rig.stop().await;
    }
}

#[tokio::test]
async fn a_turn_with_nothing_to_say_finishes_progress_as_done() {
    let rig = rig(SpeakerMode::Intent, Locale::En).await;
    script(
        &rig,
        SpeakerMode::Intent,
        Intent::None {
            reply: String::new(),
        },
    );
    rig.append(mention("pm", "ok", ASK)).await;
    rig.settle().await;
    let progress = rig.surface.progress();
    assert_eq!(progress.len(), 2, "{progress:#?}");
    assert!(matches!(
        &progress[1],
        ProgressCall::Finish { text, completed: true, .. } if text == "Done."
    ));
    assert!(rig.surface.posts().is_empty());
    rig.stop().await;
}

#[tokio::test]
async fn a_stall_finishes_progress_unfinished_and_the_retry_still_replies() {
    let rig = rig(SpeakerMode::Intent, Locale::En).await;
    script(
        &rig,
        SpeakerMode::Intent,
        Intent::None {
            reply: REPLY.into(),
        },
    );
    rig.surface
        .fail_next(SurfaceError::Unavailable("gateway restarting".into()));
    rig.append(mention("pm", "Can you explain this?", ASK))
        .await;
    rig.settle().await;
    until(&rig.surface, |p| p.len() == 2).await;
    assert!(matches!(
        &rig.surface.progress()[1],
        ProgressCall::Finish { completed: false, text, .. }
            if text == render::progress_retrying(Locale::En)
    ));

    // The retry acts on the decision already taken: the reply, and no
    // second progress.
    for _ in 0..400 {
        if !rig.surface.posts().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    rig.settle().await;
    assert_eq!(rig.surface.texts(), [REPLY]);
    assert_eq!(rig.surface.timeline(ASK), ["start", "finish", "reply"]);
    assert_eq!(rig.brain.utterances().len(), 1, "asked once");
    rig.stop().await;
}

#[tokio::test]
async fn the_speaker_stopping_finishes_open_progress() {
    let rig = rig(SpeakerMode::Agent, Locale::En).await;
    rig.brain
        .converses_after(Duration::from_secs(3600), Ok(AgentTurn::say(REPLY)));
    rig.append(mention("pm", "Can you explain this?", ASK))
        .await;
    until(&rig.surface, |p| p.len() == 1).await;
    let surface = rig.surface.clone();
    rig.stop().await;
    until(&surface, |p| p.len() == 2).await;
    assert!(matches!(
        &surface.progress()[1],
        ProgressCall::Finish { completed: false, text, .. }
            if text == render::progress_stopped(Locale::En)
    ));
    assert!(surface.posts().is_empty());
}

#[tokio::test]
async fn a_surface_without_progress_still_gets_the_reply() {
    for mode in [SpeakerMode::Intent, SpeakerMode::Agent] {
        let rig = rig_with(mode, Locale::En, Caps::default()).await;
        for ask in ["m_one", "m_two"] {
            script(
                &rig,
                mode,
                Intent::None {
                    reply: REPLY.into(),
                },
            );
            rig.append(mention("pm", "Can you explain this?", ask))
                .await;
            rig.settle().await;
        }
        assert!(rig.surface.progress().is_empty());
        assert_eq!(rig.surface.texts(), [REPLY, REPLY], "{mode:?}");
        rig.stop().await;
    }
}

#[tokio::test]
async fn simulated_chat_and_fixed_commands_get_no_progress() {
    for mode in [SpeakerMode::Intent, SpeakerMode::Agent] {
        let rig = rig(mode, Locale::En).await;
        script(
            &rig,
            mode,
            Intent::None {
                reply: REPLY.into(),
            },
        );
        let mut simulated = mention("pm", "Can you explain this?", "m_sim");
        simulated.source.as_mut().expect("source").simulated = true;
        rig.append(simulated).await;
        rig.settle().await;
        rig.append(mention("pm", "/status", "m_fixed")).await;
        rig.settle().await;
        assert!(
            rig.surface.progress().is_empty(),
            "{mode:?}: {:#?}",
            rig.surface.progress()
        );
        rig.stop().await;
    }
}

#[tokio::test]
async fn group_chat_roster_filters_by_group_members_and_keeps_committee_seats() {
    let rig = rig(SpeakerMode::Intent, Locale::En).await;
    // Default test roster has alice (u_alice), bob (u_bob), pm (u_pm).
    // Only pm and alice are members of GROUP; bob is NOT in GROUP.
    rig.surface.set_group_members(GROUP, &["u_pm", "u_alice"]);
    script(
        &rig,
        SpeakerMode::Intent,
        Intent::None {
            reply: REPLY.into(),
        },
    );
    rig.append(mention("pm", "Who are the senators here?", ASK))
        .await;
    rig.settle().await;

    let utterances = rig.brain.utterances();
    assert_eq!(utterances.len(), 1);
    let handles: Vec<&str> = utterances[0]
        .roster
        .principals()
        .iter()
        .map(|p| p.handle.as_str())
        .collect();
    assert!(handles.contains(&"alice"), "{handles:?}");
    assert!(handles.contains(&"pm"), "{handles:?}");
    assert!(!handles.contains(&"bob"), "non-member leaked: {handles:?}");
    // Committee seats remain untouched.
    assert!(
        utterances[0]
            .seats
            .iter()
            .any(|s| s.target == agent_path("alice").to_string()),
        "{:?}",
        utterances[0].seats
    );
    rig.stop().await;
}

#[tokio::test]
async fn group_chat_roster_falls_back_to_committee_participants_when_group_members_unsupported() {
    let rig = rig(SpeakerMode::Intent, Locale::En).await;
    // group_members is not configured on FakeSurface -> Unsupported.
    // pm speaks in GROUP, alice has a connected seat on refund-v2, bob has neither.
    script(
        &rig,
        SpeakerMode::Intent,
        Intent::None {
            reply: REPLY.into(),
        },
    );
    rig.append(mention("pm", "Who are the senators here?", ASK))
        .await;
    rig.settle().await;

    let utterances = rig.brain.utterances();
    assert_eq!(utterances.len(), 1);
    let handles: Vec<&str> = utterances[0]
        .roster
        .principals()
        .iter()
        .map(|p| p.handle.as_str())
        .collect();
    assert!(handles.contains(&"pm"), "{handles:?}");
    assert!(handles.contains(&"alice"), "{handles:?}");
    assert!(
        !handles.contains(&"bob"),
        "non-participant leaked: {handles:?}"
    );
    assert!(
        utterances[0]
            .seats
            .iter()
            .any(|s| s.target == agent_path("alice").to_string()),
        "{:?}",
        utterances[0].seats
    );
    rig.stop().await;
}

// ---- External tools: the turn's context and its progress ---------------

#[tokio::test]
async fn an_external_tool_reports_steps_under_the_message_before_the_reply() {
    let rig = rig(SpeakerMode::Agent, Locale::En).await;
    rig.brain.converses_reporting(
        Duration::ZERO,
        vec![
            ("dial", "Calling @ios/ibot…"),
            ("dial", "Waiting for @ios/ibot…"),
        ],
        Ok(AgentTurn::say(REPLY)),
    );
    rig.append(mention("pm", "Ask the iOS bot for the build", ASK))
        .await;
    rig.settle().await;

    let progress = rig.surface.progress();
    assert_eq!(progress.len(), 3, "{progress:#?}");
    assert!(start("Understanding and triaging…")(&progress[0]));
    let updates: Vec<(Option<&str>, &str)> = progress[1..]
        .iter()
        .map(|call| match call {
            ProgressCall::Update {
                message_ref,
                label,
                step_id,
                ..
            } => {
                assert_eq!(message_ref, ASK);
                (step_id.as_deref(), label.as_str())
            }
            other => panic!("an update, not {other:?}"),
        })
        .collect();
    assert_eq!(
        updates,
        [
            (Some("dial"), "Calling @ios/ibot…"),
            (Some("dial"), "Waiting for @ios/ibot…"),
        ]
    );
    // In order, and all before the reply that closes the progress.
    assert_eq!(
        rig.surface.timeline(ASK),
        ["start", "update", "update", "reply"]
    );
    assert_eq!(rig.surface.duplicates(), 0, "one operation id per report");

    // A context kept past the turn (a background watcher's) reports nothing.
    let conversations = rig.brain.conversations();
    conversations[0]
        .tool_context
        .report_progress("dial", "Late");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(rig.surface.progress().len(), 3);
    rig.stop().await;
}

#[tokio::test]
async fn the_tool_context_is_who_said_it_from_the_roster_never_the_model() {
    let rig = rig(SpeakerMode::Agent, Locale::En).await;
    rig.brain.converses(Ok(AgentTurn::say(REPLY)));
    rig.brain.converses(Ok(AgentTurn::say(REPLY)));
    rig.append(mention("pm", "Ask the iOS bot", ASK)).await;
    rig.settle().await;
    rig.append(mention(STRANGER, "Ask the iOS bot too", "m_guest"))
        .await;
    rig.settle().await;

    let conversations = rig.brain.conversations();
    assert_eq!(conversations.len(), 2);
    let person = &conversations[0].tool_context;
    assert_eq!(person.committee, Some(refund()));
    assert_eq!(person.group_id.as_deref(), Some(GROUP));
    assert_eq!(person.message_ref.as_deref(), Some(ASK));
    assert_eq!(person.principal_handle, Some(name("pm")));
    assert_eq!(person.platform.as_deref(), Some(PLATFORM));
    assert_eq!(person.platform_user_id.as_deref(), Some("u_pm"));
    assert!(!person.is_guest);
    assert_eq!(person.locale, Locale::En);
    assert!(person.progress.is_live());

    let stranger = &conversations[1].tool_context;
    assert_eq!(stranger.message_ref.as_deref(), Some("m_guest"));
    assert_eq!(stranger.principal_handle, None);
    assert_eq!(stranger.platform_user_id.as_deref(), Some(STRANGER));
    assert!(stranger.is_guest);
    rig.stop().await;
}

#[tokio::test]
async fn the_tool_context_of_an_unbound_mention_has_no_progress() {
    let rig = rig(SpeakerMode::Agent, Locale::En).await;
    rig.brain.converses_reporting(
        Duration::ZERO,
        vec![("dial", "Calling…")],
        Ok(AgentTurn::say(REPLY)),
    );
    rig.mention_unbound(unbound("alice", "Ask the iOS bot", "m_unbound"))
        .await;
    rig.settle().await;

    let conversations = rig.brain.conversations();
    assert_eq!(conversations.len(), 1);
    let ctx = &conversations[0].tool_context;
    assert_eq!(ctx.committee, None);
    assert_eq!(ctx.group_id.as_deref(), Some("random"));
    assert_eq!(ctx.message_ref.as_deref(), Some("m_unbound"));
    assert_eq!(ctx.principal_handle, Some(name("alice")));
    assert_eq!(ctx.platform_user_id.as_deref(), Some("u_alice"));
    assert!(!ctx.is_guest);
    assert!(!ctx.progress.is_live());
    assert!(rig.surface.progress().is_empty());
    rig.stop().await;
}

#[tokio::test]
async fn a_simulated_sender_is_a_guest_to_external_tools() {
    let rig = rig(SpeakerMode::Agent, Locale::En).await;
    rig.brain.converses(Ok(AgentTurn::say(REPLY)));
    let mut said = mention("pm", "Ask the iOS bot", ASK);
    if let Some(source) = said.source.as_mut() {
        source.simulated = true;
    }
    rig.append(said).await;
    rig.settle().await;

    let conversations = rig.brain.conversations();
    let ctx = &conversations[0].tool_context;
    assert_eq!(ctx.principal_handle, None);
    assert_eq!(ctx.platform_user_id, None);
    assert!(ctx.is_guest);
    rig.stop().await;
}
