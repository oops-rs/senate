//! Replies to a restated action, in a group, in an unbound group, under an
//! agent's plan, in a one-to-one chat and under an agent's proposal: a yes
//! or a no may address the Speaker (`@Speaker 对`), and anything that is
//! neither runs nothing, cancels nothing and is asked again.
#![allow(clippy::unwrap_used)]

use senate_core::hub::FixtureBackend as _;

use std::sync::Arc;

use senate_core::{
    BindingAction, Event, Kind, Locale, NewEvent, PROPOSAL_DECISION, Seq, UnboundMention, meta,
};
use serde_json::json;

use super::hub::MemoryHub;
use super::rig::{
    GROUP, Rig, agent, assert_senate_vocabulary, bind_event, config, config_in, in_thread, mention,
    refund, unbound, user,
};
use super::surface::{FakeSurface, Post};
use crate::{AgentTurn, Intent, ScriptedBrain, SpeakerMode, render, syntax};

const REPROMPT: &str = "请单独回复「对」确认，或回复「取消」放弃。";
const CANCELLED: &str = "好的，已取消。";

async fn bound_hub() -> Arc<MemoryHub> {
    let hub = MemoryHub::new();
    hub.append(bind_event(&refund(), GROUP)).await.unwrap();
    hub
}

/// A bound group where pm asked to unbind and the Speaker restated it.
/// Returns the rig, the ask's seq and the restatement.
async fn unbind_restated(locale: Locale) -> (Rig, Seq, Post) {
    let rig = Rig::start_config(
        bound_hub().await,
        FakeSurface::new(),
        ScriptedBrain::new(),
        config_in(locale),
    )
    .await;
    rig.brain.interprets(Ok(Intent::Unbind));
    let ask = rig
        .append(mention("pm", "这个群不用了，解绑吧", "m_h1"))
        .await;
    rig.settle().await;
    let restated = rig.surface.posts()[0].clone();
    assert_eq!(
        restated.markdown,
        render::confirm_action(locale, &render::describe_unbind(locale, &refund()))
    );
    (rig, ask.seq, restated)
}

/// pm says `text` in the restatement's thread.
async fn reply(rig: &Rig, root: Seq, restated: &Post, text: &str, message_ref: &str) {
    rig.append(in_thread(
        "pm",
        text,
        message_ref,
        root,
        restated.thread_ref.clone(),
        &restated.message_ref,
    ))
    .await;
    rig.settle().await;
}

fn unbound_group(rig: &Rig) -> bool {
    rig.hub
        .events(&refund())
        .last()
        .and_then(Event::binding)
        .is_some_and(|b| b.action == BindingAction::Unbind)
}

fn last_text(rig: &Rig) -> Option<String> {
    rig.surface.texts().last().cloned()
}

#[tokio::test]
async fn a_yes_that_mentions_the_speaker_confirms_in_a_group() {
    for yes in [
        "@Speaker 对",
        "对 @Speaker",
        "@speaker 好的",
        "@Speaker yes",
    ] {
        let (rig, root, restated) = unbind_restated(Locale::Zh).await;
        reply(&rig, root, &restated, yes, "m_h2").await;
        assert!(unbound_group(&rig), "{yes}");
        assert_eq!(
            last_text(&rig),
            Some(render::unbound(Locale::Zh, &refund())),
            "{yes}"
        );
        assert_eq!(rig.surface.posts().len(), 2, "{yes}");
        rig.stop().await;
    }
}

#[tokio::test]
async fn a_no_that_mentions_the_speaker_cancels_and_clears_in_a_group() {
    for no in ["@Speaker 取消", "不用了 @Speaker", "cancel"] {
        let (rig, root, restated) = unbind_restated(Locale::Zh).await;
        reply(&rig, root, &restated, no, "m_h2").await;
        assert_eq!(last_text(&rig).as_deref(), Some(CANCELLED), "{no}");
        assert!(!unbound_group(&rig), "{no}");
        // Nothing waits any more: a yes there now confirms nothing.
        reply(&rig, root, &restated, "对", "m_h3").await;
        assert!(!unbound_group(&rig), "{no}");
        rig.stop().await;
    }
}

#[tokio::test]
async fn a_reply_that_is_neither_keeps_the_action_waiting_and_a_plain_yes_then_runs_it() {
    for unclear in [
        "对 @Speaker 看看",
        "对，但是先别发",
        "对吗？",
        "等等，先不要",
        // Not a mention of the Speaker, so not a bare yes either.
        "foo@speaker 对",
    ] {
        for yes in ["对", "@Speaker 对"] {
            let (rig, root, restated) = unbind_restated(Locale::Zh).await;
            let before = rig.hub.events(&refund()).len();
            reply(&rig, root, &restated, unclear, "m_h2").await;
            assert_eq!(last_text(&rig).as_deref(), Some(REPROMPT), "{unclear}");
            assert!(!unbound_group(&rig), "{unclear}");
            assert_eq!(
                rig.hub.events(&refund()).len(),
                before + 1,
                "only the reply itself: {unclear}"
            );
            assert!(
                rig.brain.utterances().len() <= 1,
                "asking again needs no model: {unclear}"
            );

            reply(&rig, root, &restated, yes, "m_h3").await;
            assert!(unbound_group(&rig), "{unclear} then {yes}");
            assert_eq!(
                last_text(&rig),
                Some(render::unbound(Locale::Zh, &refund())),
                "{unclear} then {yes}"
            );
            for text in rig.surface.texts() {
                assert_senate_vocabulary(&text);
            }
            rig.stop().await;
        }
    }
}

#[tokio::test]
async fn a_reply_that_is_neither_can_still_be_cancelled_and_is_asked_again_each_time() {
    let (rig, root, restated) = unbind_restated(Locale::Zh).await;
    reply(&rig, root, &restated, "对吗？", "m_h2").await;
    reply(&rig, root, &restated, "对，但是先别发", "m_h3").await;
    let texts = rig.surface.texts();
    assert_eq!(texts.len(), 3, "{texts:#?}");
    assert_eq!(texts[1], REPROMPT);
    assert_eq!(texts[2], REPROMPT);
    reply(&rig, root, &restated, "@Speaker 取消", "m_h4").await;
    assert_eq!(last_text(&rig).as_deref(), Some(CANCELLED));
    reply(&rig, root, &restated, "对", "m_h5").await;
    assert!(!unbound_group(&rig));
    rig.stop().await;
}

#[tokio::test]
async fn in_english_a_reply_that_is_neither_is_asked_again() {
    let (rig, root, restated) = unbind_restated(Locale::En).await;
    reply(&rig, root, &restated, "yes but wait", "m_h2").await;
    assert_eq!(
        last_text(&rig).as_deref(),
        Some("Reply \"yes\" on its own to confirm, or \"cancel\" to drop it.")
    );
    assert_eq!(
        last_text(&rig),
        Some(syntax::confirmation_reprompt(Locale::En))
    );
    assert!(!unbound_group(&rig));
    reply(&rig, root, &restated, "@Speaker, yes", "m_h3").await;
    assert!(unbound_group(&rig));
    assert_eq!(
        last_text(&rig),
        Some(render::unbound(Locale::En, &refund()))
    );
    rig.stop().await;
}

// ----- a group bound to no committee --------------------------------------------------------

/// pm asked to bind an unbound group and the Speaker restated it. Returns
/// the rig, the ask and the restatement.
async fn bind_restated() -> (Rig, UnboundMention, Post) {
    let rig = Rig::start(MemoryHub::new()).await;
    rig.brain.interprets(Ok(Intent::Bind {
        committee: "refund-v2".into(),
    }));
    let ask = unbound("pm", "把这个群绑定到 refund-v2", "m_m1");
    rig.mention_unbound(ask.clone()).await;
    let restated = rig.surface.posts()[0].clone();
    assert_eq!(
        restated.markdown,
        "我理解为：把本群绑定到委员会 refund-v2。回复「对」确认"
    );
    (rig, ask, restated)
}

/// pm says `text` in the restatement's thread, mentioning the Speaker.
async fn reply_unbound(
    rig: &Rig,
    ask: &UnboundMention,
    restated: &Post,
    text: &str,
    message_ref: &str,
) {
    rig.mention_unbound(UnboundMention {
        message_ref: message_ref.into(),
        thread_ref: restated.thread_ref.clone(),
        thread_root_message_ref: Some(ask.message_ref.clone()),
        text: text.into(),
        ..ask.clone()
    })
    .await;
}

fn bound_group(rig: &Rig) -> bool {
    rig.hub
        .events(&refund())
        .iter()
        .filter_map(Event::binding)
        .any(|b| b.action == BindingAction::Bind && b.group_id == "random")
}

#[tokio::test]
async fn a_yes_that_mentions_the_speaker_confirms_in_an_unbound_group() {
    for yes in [
        "@Speaker 对",
        "对 @Speaker",
        "@speaker 好的",
        "@Speaker yes",
    ] {
        let (rig, ask, restated) = bind_restated().await;
        reply_unbound(&rig, &ask, &restated, yes, "m_m2").await;
        assert!(bound_group(&rig), "{yes}");
        assert_eq!(
            rig.surface.texts().get(1).map(String::as_str),
            Some("已绑定到委员会 refund-v2。"),
            "{yes}"
        );
        assert_eq!(rig.brain.utterances().len(), 1, "{yes}");
        rig.stop().await;
    }
}

#[tokio::test]
async fn a_no_that_mentions_the_speaker_cancels_in_an_unbound_group() {
    for no in ["@Speaker 取消", "不用了 @Speaker", "cancel"] {
        let (rig, ask, restated) = bind_restated().await;
        reply_unbound(&rig, &ask, &restated, no, "m_m2").await;
        assert_eq!(last_text(&rig).as_deref(), Some(CANCELLED), "{no}");
        assert!(!bound_group(&rig), "{no}");
        assert!(rig.hub.committees().await.unwrap().is_empty(), "{no}");
        rig.stop().await;
    }
}

#[tokio::test]
async fn a_reply_that_is_neither_keeps_an_unbound_groups_action_waiting() {
    for unclear in ["对 @Speaker 看看", "对，但是先别发", "@Speaker 对吗？"] {
        let (rig, ask, restated) = bind_restated().await;
        reply_unbound(&rig, &ask, &restated, unclear, "m_m2").await;
        assert_eq!(last_text(&rig).as_deref(), Some(REPROMPT), "{unclear}");
        assert!(rig.hub.committees().await.unwrap().is_empty(), "{unclear}");
        assert_eq!(
            rig.brain.utterances().len(),
            1,
            "asking again needs no model: {unclear}"
        );

        reply_unbound(&rig, &ask, &restated, "@Speaker 对", "m_m3").await;
        assert!(bound_group(&rig), "{unclear}");
        assert!(
            rig.surface
                .texts()
                .iter()
                .any(|t| t == "已绑定到委员会 refund-v2。"),
            "{unclear}"
        );
        rig.stop().await;
    }
}

// ----- an agent's plan ----------------------------------------------------------------------

#[tokio::test]
async fn a_plan_waits_through_a_reply_that_is_neither_and_runs_on_a_yes_to_the_speaker() {
    let hub = bound_hub().await;
    let mut config = config();
    config.mode = SpeakerMode::Agent;
    let rig = Rig::start_config(hub, FakeSurface::new(), ScriptedBrain::new(), config).await;
    rig.brain.converses(Ok(AgentTurn::act(
        "",
        vec![Intent::Decide {
            body: "退款上限 30 天".into(),
            supersedes: None,
        }],
    )));
    let root = rig.append(mention("pm", "记录", "plan")).await;
    rig.settle().await;
    let plan = rig.surface.posts().pop().unwrap();
    let decided = |rig: &Rig| {
        rig.hub
            .events(&refund())
            .iter()
            .any(|e| e.kind == Kind::Decision)
    };

    reply(&rig, root.seq, &plan, "对 @Speaker 看看", "m_p2").await;
    assert_eq!(last_text(&rig).as_deref(), Some(REPROMPT));
    assert!(!decided(&rig));
    assert_eq!(
        rig.brain.conversations().len(),
        1,
        "the plan is not put to the model again"
    );

    reply(&rig, root.seq, &plan, "@Speaker 对", "m_p3").await;
    assert!(decided(&rig));
    rig.stop().await;
}

// ----- one-to-one ---------------------------------------------------------------------------

#[tokio::test]
async fn a_private_yes_or_no_may_mention_the_speaker_too() {
    for (answer, decides) in [("@Speaker 好", true), ("不用了 @Speaker", false)] {
        let surface = FakeSurface::new();
        surface.set_direct(true);
        let rig =
            Rig::start_config(bound_hub().await, surface, ScriptedBrain::new(), config()).await;
        rig.brain.interprets(Ok(Intent::Decide {
            body: "退款上限 30 天".into(),
            supersedes: None,
        }));
        rig.append(mention("pm", "记一下：退款上限 30 天", "m_h1"))
            .await;
        rig.settle().await;
        let prompt = rig.surface.directs()[0].message_ref.clone();

        // Neither: asked again, privately, and nothing changes.
        rig.reply_direct("pm", &prompt, "@Speaker 让我想想", "dm_p1")
            .await;
        assert_eq!(
            rig.surface.directs().last().map(|d| d.markdown.clone()),
            Some("请回复「好」确认，或「不」拒绝。".into()),
            "{answer}"
        );

        rig.reply_direct("pm", &prompt, answer, "dm_p2").await;
        let recorded = rig
            .hub
            .events(&refund())
            .iter()
            .filter(|e| e.kind == Kind::Decision)
            .count();
        assert_eq!(recorded, usize::from(decides), "{answer}");
        assert_ne!(
            rig.surface.directs().last().map(|d| d.markdown.clone()),
            Some("请回复「好」确认，或「不」拒绝。".into()),
            "{answer}"
        );
        rig.stop().await;
    }
}

// ----- an agent's proposal ------------------------------------------------------------------

#[tokio::test]
async fn a_yes_to_a_proposal_may_mention_the_speaker() {
    let rig = Rig::start(bound_hub().await).await;
    let proposed = rig
        .append(
            NewEvent::new(refund(), Kind::Note, agent("alice"), "重试最多 3 次")
                .with_meta(meta::PROPOSAL, json!(PROPOSAL_DECISION)),
        )
        .await;
    rig.settle().await;
    let root = rig.surface.posts()[0].clone();
    let decisions = |rig: &Rig| {
        rig.hub
            .events(&refund())
            .into_iter()
            .filter(|e| e.kind == Kind::Decision)
            .collect::<Vec<_>>()
    };
    let say = |text: &'static str, message_ref: &'static str| {
        in_thread(
            "bob",
            text,
            message_ref,
            proposed.seq,
            root.thread_ref.clone(),
            &root.message_ref,
        )
        .to(agent("alice"))
    };

    // A question about it is ordinary chat, as before.
    rig.append(say("@Speaker 是吗？", "m_t1")).await;
    rig.settle().await;
    assert!(decisions(&rig).is_empty());

    rig.append(say("@Speaker 是", "m_t2")).await;
    rig.settle().await;
    let recorded = decisions(&rig);
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].thread, Some(proposed.seq));
    assert_eq!(recorded[0].on_behalf_of, Some(user("bob")));
    rig.stop().await;
}
