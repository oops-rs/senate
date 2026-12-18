use chrono::{Duration, Utc};
use serde_json::json;

use super::*;
use crate::continuity::{CheckpointFiles, PresencePayload, presence_event};
use crate::event::{BindingPayload, GroupRole, NewEvent};
use sins::{
    CommitteeId, Event, Kind,
    brief::DECISION_NOTE_CHARS,
    continuity::{CheckpointPayload, CheckpointTrigger},
    event::BindingAction,
    meta,
};

fn assert_senate_vocabulary(text: &str) {
    let lower = text.to_lowercase();
    for prefix in ["user:", "agent:"] {
        assert!(!lower.contains(prefix), "{prefix:?} in {text:?}");
    }
}

fn c() -> CommitteeId {
    CommitteeId::new("refund-v2").unwrap()
}

fn addr(s: &str) -> Address {
    s.parse().unwrap()
}

struct Log(Vec<Event>);

impl Log {
    fn push(&mut self, e: NewEvent) -> Seq {
        self.push_at(e, Utc::now())
    }
    fn push_at(&mut self, e: NewEvent, ts: DateTime<Utc>) -> Seq {
        let seq = Seq(self.0.len() as u64 + 1);
        self.0.push(e.into_event(seq, ts));
        seq
    }
}

fn ev(kind: Kind, from: &str, body: &str) -> NewEvent {
    NewEvent::new(c(), kind, addr(from), body)
}

fn bind(action: BindingAction, group: &str) -> NewEvent {
    ev(Kind::Binding, "speaker", "").with_binding(&BindingPayload {
        action,
        platform: "chat".into(),
        group_id: group.into(),
        group_name: Some(format!("{group} 群")),
        role: GroupRole::People,
    })
}

#[test]
fn decisions_questions_groups_and_top() {
    let mut log = Log(Vec::new());
    log.push(bind(BindingAction::Bind, "backend"));
    log.push(bind(BindingAction::Bind, "product"));
    let d1 =
        log.push(ev(Kind::Decision, "speaker", "退款上限 14 天").on_behalf_of(addr("senator::pm")));
    let q = log.push(
        ev(Kind::Question, "senator::claude", "用哪个 header？").to(addr("senator::copilot")),
    );
    let q2 =
        log.push(ev(Kind::Question, "senator::copilot", "重试几次？").to(addr("senator::claude")));
    log.push(ev(Kind::Answer, "senator::copilot", "Idempotency-Key").in_thread(q));
    let d2 = log.push(
        ev(Kind::Decision, "senator::pm", "退款上限 30 天")
            .with_meta(meta::SUPERSEDES, json!(d1.0)),
    );
    log.push(bind(BindingAction::Unbind, "backend"));
    let top = log
        .push(ev(Kind::Note, "speaker", "1. 上限 30 天").with_meta(meta::BRIEF_TOP, json!(true)));
    // A note from anyone else with the flag is not the top.
    log.push(ev(Kind::Note, "senator::copilot", "fake").with_meta(meta::BRIEF_TOP, json!(true)));

    let brief = Brief::from_events(c(), &log.0);
    assert_eq!(brief.head, Seq(10));
    assert_eq!(brief.decisions.len(), 1);
    assert_eq!(brief.decisions[0].seq, d2);
    assert_eq!(brief.decisions[0].by, addr("senator::pm"));
    assert_eq!(
        brief
            .open_questions
            .iter()
            .map(|q| q.seq)
            .collect::<Vec<_>>(),
        [q2]
    );
    assert_eq!(brief.groups.len(), 1);
    assert_eq!(brief.groups[0].group_id, "product");
    assert_eq!(brief.top.as_ref().map(|t| t.seq), Some(top));
    assert_eq!(brief.participants[0].address, addr("senator::copilot"));

    for locale in Locale::ALL {
        let md = brief.to_markdown(locale, DEFAULT_MARKDOWN_CHARS);
        assert!(md.contains("退款上限 30 天"));
        assert!(!md.contains("退款上限 14 天"));
        assert!(md.contains("1. 上限 30 天"));
        assert!(md.contains("重试几次"));
    }
}

#[test]
fn markdown_respects_its_bound_and_keeps_newest_decisions() {
    let mut log = Log(Vec::new());
    for i in 0..30 {
        log.push(ev(
            Kind::Decision,
            "senator::pm",
            &format!("decision {i} {}", "x".repeat(80)),
        ));
    }
    let brief = Brief::from_events(c(), &log.0);
    for (locale, omitted) in [
        (Locale::En, "older decisions omitted"),
        (Locale::Zh, "条决定已省略"),
    ] {
        let md = brief.to_markdown(locale, 1_000);
        assert!(md.chars().count() <= 1_001);
        assert!(md.contains("decision 29"));
        assert!(!md.contains("decision 0 "));
        assert!(md.contains(omitted), "{md}");
    }
}

fn checkpoint_payload() -> CheckpointPayload {
    CheckpointPayload {
        branch: "senate/refund-v2/alice".into(),
        commit: "a41f9c2deadbeef".into(),
        pushed: false,
        remote_url: None,
        files: CheckpointFiles::default(),
        session_transcript: false,
        trigger: CheckpointTrigger::Handoff,
    }
}

/// A log that fills every section of the brief.
fn full_log(now: DateTime<Utc>) -> Log {
    let mut log = Log(Vec::new());
    log.push_at(
        ev(Kind::Checkpoint, "senator::claude", "幂等键做完了")
            .with_meta(meta::CHECKPOINT, checkpoint_payload().value()),
        now - Duration::minutes(3),
    );
    let since = "2026-11-16T09:00:00Z".parse().unwrap();
    log.push(presence_event(
        c(),
        &PresencePayload {
            dir: None,
            branch: None,
            hosted: None,
            paused: false,
            agent: "copilot".parse().unwrap(),
            state: PresenceState::Disconnected,
            since,
            since_seq: Seq(1),
            previous: Some(PresenceState::Online),
            last_seen: None,
            cursor: Some(Seq(0)),
            lag: Some(14),
            new_owner: None,
        },
    ));
    log.push(bind(BindingAction::Bind, "backend"));
    log.push_at(
        ev(Kind::Decision, "speaker", "cap is 30 days").on_behalf_of(addr("senator::pm")),
        "2026-11-15T08:00:00Z".parse().unwrap(),
    );
    log.push(
        ev(Kind::Question, "senator::copilot", "how many\nretries?")
            .to(addr("senator::claude"))
            .to(addr("senator::alice")),
    );
    log.push(ev(Kind::Chat, "guest::chat/u_8f3a", "when does it ship?"));
    log.push(ev(Kind::Note, "speaker", "1. ship it").with_meta(meta::BRIEF_TOP, json!(true)));
    log
}

/// No committee had a decision event, so every brief said "None
/// recorded yet." while its agents' checkpoints held what was decided.
#[test]
fn with_no_decision_recorded_the_brief_shows_what_agents_noted_as_decided() {
    let now = Utc::now();
    let cp = |from: &str, decisions: Option<&str>| {
        let mut payload = checkpoint_payload();
        payload.files.decisions = decisions.map(str::to_owned);
        ev(Kind::Checkpoint, from, "progress").with_meta(meta::CHECKPOINT, payload.value())
    };
    let mut log = Log(Vec::new());
    let ago = |minutes| now - Duration::minutes(minutes);
    log.push_at(
        cp("senator::main", Some("- merge order: perf first")),
        ago(50),
    );
    log.push_at(cp("senator::docs", Some("- old note")), ago(40));
    log.push_at(cp("senator::perf", Some(&"x".repeat(2_000))), ago(30));
    log.push_at(
        cp(
            "senator::app",
            Some("- ship the town behind a flag\n\n- no push"),
        ),
        ago(20),
    );
    log.push_at(cp("senator::quiet", None), ago(10));
    // Its latest checkpoint has no notes: the earlier ones are not shown.
    log.push_at(cp("senator::docs", Some("  \n")), ago(5));
    let third = log.push_at(
        cp("senator::main", Some("- release waits for Wendell")),
        ago(3),
    );

    let brief = Brief::from_events(c(), &log.0);
    let agents: Vec<String> = brief
        .decision_notes
        .iter()
        .map(|n| n.agent.to_string())
        .collect();
    assert_eq!(
        agents,
        ["main", "app", "perf"],
        "newest first, three at most"
    );
    assert_eq!(brief.decision_notes[0].seq, third);
    assert_eq!(
        brief.decision_notes[2].notes.chars().count(),
        DECISION_NOTE_CHARS + 1,
        "cut, with its mark"
    );
    let en = brief.to_markdown_at(Locale::En, DEFAULT_MARKDOWN_CHARS, now);
    assert!(
        en.contains(
            "\n## Decisions\n\nNone recorded yet.\n\
             \nWhat agents noted as decided in their latest checkpoints (their own DECISIONS \
             notes, confirmed by no one):\n\
             \n- [senator::main] · seq 7 · 3 min ago:\n  - release waits for Wendell\n\
             - [senator::app] · seq 4 · 20 min ago:\n  - ship the town behind a flag\n  - no push\n"
        ),
        "{en}"
    );
    assert!(
        !en.contains("merge order"),
        "an agent's latest notes only: {en}"
    );
    assert!(!en.contains("old note"), "{en}");
    let zh = brief.to_markdown_at(Locale::Zh, DEFAULT_MARKDOWN_CHARS, now);
    assert!(zh.contains("未经任何人确认"), "{zh}");
    assert_senate_vocabulary(&en);
    assert_senate_vocabulary(&zh);
    // With no room they go before anything else does.
    let tight = brief.to_markdown_at(Locale::En, 120, now);
    assert!(tight.contains("None recorded yet."), "{tight}");
    assert!(!tight.contains("noted as decided"), "{tight}");

    // A decision in the log is the committee's own: the notes step back.
    log.push(ev(Kind::Decision, "senator::pm", "cap is 30 days"));
    let brief = Brief::from_events(c(), &log.0);
    assert!(brief.decision_notes.is_empty());
    let en = brief.to_markdown_at(Locale::En, DEFAULT_MARKDOWN_CHARS, now);
    assert!(!en.contains("noted as decided"), "{en}");
    assert!(en.contains("cap is 30 days"), "{en}");
}

fn checkpoint_with_decisions(agent: &str, body: &str, decisions: &str) -> NewEvent {
    let mut payload = checkpoint_payload();
    payload.files.decisions = Some(decisions.into());
    ev(Kind::Checkpoint, agent, body).with_meta(meta::CHECKPOINT, payload.value())
}

#[test]
fn the_brief_counts_copied_chair_decisions_once_before_applying_the_limit() {
    let mut log = Log(Vec::new());
    log.push(checkpoint_with_decisions(
        "senator::reviewer",
        "Integration review is in progress",
        "# Decisions\n- Keep the existing release gate",
    ));
    let released = "- v0.16.0 / v0.16.1 / v0.16.2 released on main";
    for agent in ["agy-first", "agy-second", "agy-third"] {
        log.push(
            ev(Kind::Note, "committee", "chair handover").with_meta(
                meta::CHAIR,
                crate::chair::ChairPayload {
                    senator: agent.parse().unwrap(),
                }
                .value(),
            ),
        );
        log.push(checkpoint_with_decisions(
            &format!("senator::{agent}"),
            "Release handover",
            &format!("# Decisions from {agent}\n{released}\n  - Verified release tags"),
        ));
    }

    let brief = Brief::from_events(c(), &log.0);
    assert_eq!(
        brief
            .decision_notes
            .iter()
            .map(|n| n.seq)
            .collect::<Vec<_>>(),
        [Seq(7), Seq(1)]
    );
    for locale in Locale::ALL {
        let md = brief.to_markdown(locale, DEFAULT_MARKDOWN_CHARS);
        assert_eq!(md.matches(released).count(), 1, "{md}");
        assert_eq!(md.matches("Release handover").count(), 1, "{md}");
        assert!(md.contains("Keep the existing release gate"), "{md}");
        assert!(md.contains("Integration review is in progress"), "{md}");
    }
}

#[test]
fn the_brief_is_written_in_chinese() {
    let now = Utc::now();
    let brief = Brief::from_events(c(), &full_log(now).0);
    let md = brief.to_markdown_at(Locale::Zh, DEFAULT_MARKDOWN_CHARS, now);
    assert_eq!(
        md,
        "# 简报：refund-v2（截至 seq 7）\n\
         \n## 当前最关键的三件事（seq 7）\n\n1. ship it\n\
         \n## 已绑定的群\n\n- backend 群（chat:backend）\n\
         \n## 决定\n\n- seq 4 · 2026-11-15 · [senator::pm]：cap is 30 days\n\
         \n## 待回答的问题\n\n- seq 5 · [senator::copilot] → [senator::claude]、[senator::alice]：how many retries?\n\
         \n## 最近检查点\n\n- [senator::claude] 最近检查点 · senate/refund-v2/alice@a41f9c2，未推送 · 3 分钟前 · seq 1：幂等键做完了\n\
         \n## 在场\n\n- [senator::copilot] 失联（自 2026-11-16 09:00 UTC 起） · 在 refund-v2 上落后 14 条事件\n\
         \n## 最近活跃\n\n[guest::chat/u_8f3a]（seq 6）、[senator::copilot]（seq 5）、[senator::claude]（seq 1）\n"
    );
    assert_senate_vocabulary(&md);
}

#[test]
fn what_we_know_and_the_latest_digest_show_in_the_brief() {
    use crate::memory::{DigestPayload, DigestPoint, DigestTrigger, MemoryPayload};
    let mut log = Log(Vec::new());
    log.push(ev(Kind::Chat, "senator::ana", "let's ship on Monday"));
    log.push(ev(Kind::Chat, "senator::ben", "agreed, Monday"));
    let point = |body: &str, refs: Vec<Seq>, supersedes: Vec<Seq>| {
        ev(Kind::Note, "speaker", body).with_meta(
            meta::MEMORY,
            MemoryPayload::Point {
                refs,
                supersedes,
                digest: None,
            }
            .to_value(),
        )
    };
    let old = log.push(point("Release on Friday", vec![Seq(1)], vec![]));
    log.push(point("Release on Monday", vec![Seq(1), Seq(2)], vec![old]));
    log.push(
        ev(Kind::Note, "speaker", "- Release moved to Monday").with_meta(
            meta::DIGEST,
            DigestPayload {
                trigger: DigestTrigger::Quiet,
                from: Seq(1),
                through: Seq(2),
                points: vec![DigestPoint {
                    text: "Release moved to Monday".into(),
                    refs: vec![Seq(1), Seq(2)],
                }],
            }
            .to_value(),
        ),
    );
    let brief = Brief::from_events(c(), &log.0);
    assert_eq!(brief.memory.len(), 1, "the superseded point is gone");
    let en = brief.to_markdown(Locale::En, DEFAULT_MARKDOWN_CHARS);
    assert!(en.contains(
        "\n## Latest discussion (seq 5, through seq 2)\n\n- Release moved to Monday (from seq 1, 2)\n"
    ));
    assert!(en.contains("\n## What we know\n\n- seq 4 · Release on Monday (from seq 1, 2)\n"));
    let zh = brief.to_markdown(Locale::Zh, DEFAULT_MARKDOWN_CHARS);
    assert!(zh.contains(
        "\n## 近况（seq 5，截至 seq 2）\n\n- Release moved to Monday（出自 seq 1, 2）\n"
    ));
    assert!(zh.contains("\n## 我们知道的\n\n- seq 4 · Release on Monday（出自 seq 1, 2）\n"));
    assert_senate_vocabulary(&en);
    assert_senate_vocabulary(&zh);
}

#[test]
fn the_brief_is_written_in_english() {
    let now = Utc::now();
    let brief = Brief::from_events(c(), &full_log(now).0);
    let md = brief.to_markdown_at(Locale::En, DEFAULT_MARKDOWN_CHARS, now);
    assert_eq!(
        md,
        "# Brief: refund-v2 (through seq 7)\n\
         \n## Top of mind (seq 7)\n\n1. ship it\n\
         \n## Bound groups\n\n- backend 群 (chat:backend)\n\
         \n## Decisions\n\n- seq 4 · 2026-11-15 · [senator::pm]: cap is 30 days\n\
         \n## Open questions\n\n- seq 5 · [senator::copilot] → [senator::claude], [senator::alice]: how many retries?\n\
         \n## Latest checkpoints\n\n- [senator::claude] latest checkpoint · senate/refund-v2/alice@a41f9c2, not pushed · 3 min ago · seq 1: 幂等键做完了\n\
         \n## Presence\n\n- [senator::copilot] disconnected since 2026-11-16 09:00 UTC · 14 events behind on refund-v2\n\
         \n## Recently active\n\n[guest::chat/u_8f3a] (seq 6), [senator::copilot] (seq 5), [senator::claude] (seq 1)\n"
    );
    assert_senate_vocabulary(&md);
}

#[test]
fn an_empty_brief_says_so_in_each_language() {
    let brief = Brief::from_events(c(), &[]);
    assert_eq!(
        brief.to_markdown(Locale::Zh, DEFAULT_MARKDOWN_CHARS),
        "# 简报：refund-v2（截至 seq 0）\n\n## 决定\n\n尚无记录。\n"
    );
    assert_eq!(
        brief.to_markdown(Locale::En, DEFAULT_MARKDOWN_CHARS),
        "# Brief: refund-v2 (through seq 0)\n\n## Decisions\n\nNone recorded yet.\n"
    );
}

#[test]
fn ages_are_written_in_each_language() {
    let now = Utc::now();
    let ago = |secs: i64, locale| age(now, now - Duration::seconds(secs), locale);
    assert_eq!(ago(5, Locale::Zh), "刚刚");
    assert_eq!(ago(5, Locale::En), "just now");
    assert_eq!(ago(7_300, Locale::Zh), "2 小时前");
    assert_eq!(ago(7_300, Locale::En), "2 h ago");
    assert_eq!(ago(4 * 86_400, Locale::Zh), "4 天前");
    assert_eq!(ago(4 * 86_400, Locale::En), "4 d ago");
}
