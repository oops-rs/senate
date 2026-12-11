//! What the Speaker says in a person's one-to-one chat about an approval
//! that waits on them alone. None of it is ever posted into a group.

use senate_core::{Address, CommitteeId, Locale, Seq};

use super::one_line;

/// The private prompt for a task thread parked on the person.
pub(crate) fn direct_task_prompt(
    l: Locale,
    committee: &CommitteeId,
    root: Seq,
    title: &str,
    reason: &str,
) -> String {
    match l {
        Locale::Zh => format!(
            "委员会 {committee} 的任务 #{root}「{}」在等你本人：{}。\n回复本条「好」交给你的 agent，回复「不」拒绝；也可以在 Senate.app 里处理。",
            one_line(title),
            one_line(reason),
        ),
        Locale::En => format!(
            "Task #{root} \"{}\" in committee {committee} needs you in person: {}.\nReply \"yes\" to this message to hand it to your agent, or \"no\" to decline; or handle it in Senate.app.",
            one_line(title),
            one_line(reason),
        ),
    }
}

/// The private prompt for a task thread that a child Senate's office parked
/// on the person: their yes goes back to the child, to no agent here.
pub(crate) fn direct_child_prompt(
    l: Locale,
    committee: &CommitteeId,
    root: Seq,
    title: &str,
    reason: &str,
    child: &Address,
) -> String {
    let child = child.in_text();
    match l {
        Locale::Zh => format!(
            "委员会 {committee} 的任务 #{root}「{}」在等你本人，{child} 问：{}。\n回复本条「好」批准并让它继续，回复「不」拒绝；也可以在 Senate.app 里处理。",
            one_line(title),
            one_line(reason),
        ),
        Locale::En => format!(
            "Task #{root} \"{}\" in committee {committee} needs you in person; {child} asks: {}.\nReply \"yes\" to this message to approve it and let it go on, or \"no\" to decline; or handle it in Senate.app.",
            one_line(title),
            one_line(reason),
        ),
    }
}

/// The person's go-ahead as it stands in the thread, for the child Senate
/// that asked.
pub(crate) fn child_approved(l: Locale) -> String {
    l.pick("已批准，请继续。", "Approved. Go ahead.").to_owned()
}

/// The reason on the status of a thread a person approved for a child
/// Senate.
pub(crate) fn child_approved_reason(l: Locale, who: &Address, child: &Address) -> String {
    match l {
        Locale::Zh => format!("{} 已批准，{} 继续", who.in_text(), child.in_text()),
        Locale::En => format!("approved by {}; {} goes on", who.in_text(), child.in_text()),
    }
}

/// The private acknowledgement of an approval that went back to a child
/// Senate.
pub(crate) fn direct_child_approved(l: Locale, child: &Address) -> String {
    match l {
        Locale::Zh => format!("已批准，已告知 {}。", child.in_text()),
        Locale::En => format!("Approved; {} has been told.", child.in_text()),
    }
}

/// The private copy of a restated action that waits on the person's yes.
pub(crate) fn direct_action_prompt(l: Locale, committee: &CommitteeId, restated: &str) -> String {
    match l {
        Locale::Zh => format!(
            "委员会 {committee} 在等你确认：\n{restated}\n回复本条「好」确认，回复「不」取消。"
        ),
        Locale::En => format!(
            "Committee {committee} waits on your confirmation:\n{restated}\nReply \"yes\" to this message to confirm, or \"no\" to cancel."
        ),
    }
}

/// A confirmed action that was acknowledged where it was asked.
pub(crate) fn direct_confirmed(l: Locale) -> String {
    l.pick(
        "已确认，结果已在原话题回复。",
        "Confirmed; the result is in its thread.",
    )
    .to_owned()
}

pub(crate) fn direct_declined(l: Locale) -> String {
    l.pick("已拒绝，任务已关闭。", "Declined; the task is closed.")
        .to_owned()
}

pub(crate) fn direct_decline_reason(l: Locale, who: &Address) -> String {
    match l {
        Locale::Zh => format!("{} 在私聊中拒绝了", who.in_text()),
        Locale::En => format!("declined by {} in a direct message", who.in_text()),
    }
}

pub(crate) fn direct_already_handled(l: Locale) -> String {
    l.pick(
        "这条已经处理过了，无需再操作。",
        "This was already handled; nothing more to do.",
    )
    .to_owned()
}

pub(crate) fn direct_opposite(l: Locale) -> String {
    l.pick(
        "这条已经按另一个决定处理了，你的回复没有改变它。",
        "This was already decided the other way; your reply changed nothing.",
    )
    .to_owned()
}

pub(crate) fn direct_expired(l: Locale) -> String {
    l.pick(
        "这条确认已过期，请在 Senate.app 或原话题里处理。",
        "This confirmation has expired; handle it in Senate.app or its thread.",
    )
    .to_owned()
}

pub(crate) fn direct_no_longer_waiting(l: Locale) -> String {
    l.pick(
        "这条已经不在等你了（已有人处理、已变更或已归档），你的回复没有生效。",
        "This no longer waits on you (someone handled it, it changed, or it was archived); your reply did nothing.",
    )
    .to_owned()
}

pub(crate) fn direct_not_yours(l: Locale) -> String {
    l.pick(
        "这条确认只能由它在等的人回复。",
        "Only the person this confirmation waits on can answer it.",
    )
    .to_owned()
}

pub(crate) fn direct_choose_agent(l: Locale) -> String {
    l.pick(
        "你有多个 agent（或没有 agent），私聊里没法确定交给谁；请在原话题里说「交给我的 <agent>」，或在 Senate.app 里处理。",
        "You run several agents (or none), so a direct reply cannot tell which one; say \"hand it to my <agent>\" in its thread, or handle it in Senate.app.",
    )
    .to_owned()
}

pub(crate) fn direct_help(l: Locale) -> String {
    l.pick(
        "请回复「好」确认，或「不」拒绝。",
        "Reply \"yes\" to confirm or \"no\" to decline.",
    )
    .to_owned()
}

pub(crate) fn direct_interrupted(l: Locale) -> String {
    l.pick(
        "你的确认在 Speaker 重启时中断了，原请求已失效；请重新发起。",
        "Your confirmation was interrupted by a Speaker restart and the request is gone; please ask again.",
    )
    .to_owned()
}
