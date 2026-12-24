//! One approval for a whole task between committees.
//!
//! The person forwards one desk item "for its task": that opens a standing
//! mandate between the asker's committee and the destination, named after
//! the item (`task-191-ibot`), and delivers the item. What the two send each
//! other afterwards goes there directly. The mandate ends when the item's
//! thread is closed, or when nothing was said under it for [`QUIET`].
//!
//! A chair can ask for one ahead of its first request ([`PROPOSAL`]). The
//! person approves that the same way.

use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use senate_core::joint::{
    GOAL_CHARS, JointInfo, JointMandate, JointParticipants, JointScope, JointStatus,
};
use senate_core::{Handoff, HandoffBasis, StatusPayload, StatusState};

use super::*;

const PREFIX: &str = "task-";
/// On a chair's question to the Speaker: the committees it asks to work with
/// directly for one task. It grants nothing until the person approves it.
pub(super) const PROPOSAL: &str = "task_joint_with";
/// A task nobody closed keeps its mandate no longer than this after the last
/// word under it.
const QUIET: chrono::Duration = chrono::Duration::days(7);
/// How much of the committee's name the mandate's name keeps.
const NAME_CHARS: usize = 40;

/// The mandate's name for the task rooted at `seq` on `committee`. The same
/// item always gives the same name, so a retry finds what it opened.
fn name(committee: &CommitteeId, seq: Seq) -> Result<CommitteeId, IpcError> {
    let short: String = committee.as_str().chars().take(NAME_CHARS).collect();
    format!("{PREFIX}{}-{}", seq.0, short.trim_end_matches('-'))
        .parse()
        .map_err(IpcError::internal)
}

/// The task a mandate was opened for: its committee is the first member, its
/// thread is in the name. `None` for a mandate the person opened otherwise.
fn task(mandate: &JointMandate) -> Option<(CommitteeId, Seq)> {
    let committee = mandate.committees.first()?;
    let seq = mandate.name.as_str().strip_prefix(PREFIX)?;
    let seq = Seq(seq.split_once('-')?.0.parse().ok()?);
    (name(committee, seq).ok()? == mandate.name).then(|| (committee.clone(), seq))
}

/// The committees a chair asks to work with, when `item` is such a question.
/// Its own committee is not among them.
pub(super) fn proposed(item: &Event) -> Option<Vec<CommitteeId>> {
    if item.kind != Kind::Question || item.thread.is_some() {
        return None;
    }
    let with: Vec<CommitteeId> = serde_json::from_value(item.meta.get(PROPOSAL)?.clone()).ok()?;
    (!with.is_empty() && !with.contains(&item.committee)).then_some(with)
}

/// What the asker's log says of one task mandate, read up to `read`. Every
/// message that crosses under it leaves a copy or a receipt there.
#[derive(Debug, Clone)]
pub(super) struct Progress {
    read: Seq,
    closed: bool,
    last: DateTime<Utc>,
    threads: BTreeSet<Seq>,
}

impl Progress {
    fn new(root: Seq, opened: DateTime<Utc>) -> Self {
        Self {
            read: Seq(root.0.saturating_sub(1)),
            closed: false,
            last: opened,
            threads: BTreeSet::from([root]),
        }
    }

    fn observe(&mut self, event: &Event, root: Seq, mandate: &CommitteeId) {
        let under = Handoff::of(event)
            .is_some_and(|h| matches!(&h.basis, HandoffBasis::Joint { name } if name == mandate))
            || senate_core::joint::JointProvenance::of(event).is_some_and(|p| &p.name == mandate);
        let thread = event.thread.unwrap_or(event.seq);
        if under {
            self.threads.insert(thread);
        }
        if !self.threads.contains(&thread) {
            return;
        }
        self.last = self.last.max(event.ts);
        if thread == root
            && let Some(status) = StatusPayload::of(event)
        {
            self.closed = status.state == StatusState::Archived;
        }
    }

    fn over(&self, now: DateTime<Utc>) -> bool {
        self.closed || now - self.last > QUIET
    }
}

impl Shared {
    /// Open the mandate for `item`'s task with `targets`. Opening it again
    /// for the same item finds the one already open.
    pub(super) async fn open_task_joint(
        &self,
        item: &Event,
        targets: &[CommitteeId],
    ) -> Result<CommitteeId, IpcError> {
        let summary: String = senate_core::task::summarize_line(&item.body)
            .chars()
            .filter(|c| !c.is_control())
            .take(GOAL_CHARS)
            .collect();
        let mandate = JointMandate {
            name: name(&item.committee, item.seq)?,
            committees: std::iter::once(&item.committee)
                .chain(targets)
                .cloned()
                .collect(),
            participants: JointParticipants::AllMembers,
            scope: JointScope::Execute,
            ttl_secs: None,
            goal: Some(summary).filter(|s| !s.trim().is_empty()),
        };
        let refused = match self.api.open_joint(&mandate).await {
            Ok(_) => return Ok(mandate.name),
            Err(error) => error,
        };
        let open = self.api.joints().await.map_err(server_error)?;
        if open.iter().any(|j| {
            j.status == JointStatus::Active
                && j.joint.mandate.name == mandate.name
                && j.joint.mandate.committees == mandate.committees
        }) {
            return Ok(mandate.name);
        }
        Err(server_error(refused))
    }

    /// End the task mandates whose task is closed or went quiet.
    pub(super) async fn end_task_joints(&self, now: DateTime<Utc>) -> Result<(), IpcError> {
        let open: Vec<(JointInfo, (CommitteeId, Seq))> = self
            .api
            .joints()
            .await
            .map_err(server_error)?
            .into_iter()
            .filter(|j| j.status == JointStatus::Active)
            .filter_map(|j| task(&j.joint.mandate).map(|t| (j, t)))
            .collect();
        let mut known = self.task_joints.lock().await;
        known.retain(|name, _| open.iter().any(|(j, _)| &j.joint.mandate.name == name));
        for (info, (committee, root)) in open {
            let name = &info.joint.mandate.name;
            let progress = known
                .entry(name.clone())
                .or_insert_with(|| Progress::new(root, info.joint.created_at));
            loop {
                let page = self
                    .api
                    .events(&committee, progress.read, Some(senate_core::api::MAX_PAGE))
                    .await
                    .map_err(server_error)?;
                let Some(last) = page.events.iter().filter_map(client::seq_of).max() else {
                    break;
                };
                for value in page.events {
                    if let Decoded::Event(event) = client::decode_event(value) {
                        progress.observe(&event, root, name);
                    }
                }
                progress.read = last;
                if !page.has_more {
                    break;
                }
            }
            if progress.over(now) {
                let why = if progress.closed {
                    self.locale.pick("任务已结束。", "The task was closed.")
                } else {
                    self.locale.pick(
                        "连续 7 天没有往来。",
                        "Nothing was said under it for 7 days.",
                    )
                };
                self.api
                    .dissolve_joint(name, Some(why))
                    .await
                    .map_err(server_error)?;
                tracing::info!(joint = %name, closed = progress.closed, "ended a task's mandate");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mandates_name_leads_back_to_its_task_and_no_other_does() {
        let long: CommitteeId = "a".repeat(60).parse().unwrap();
        for committee in [
            "ibot".parse().unwrap(),
            "feishu-botd".parse().unwrap(),
            long,
        ] {
            let mandate = JointMandate {
                name: name(&committee, Seq(191)).unwrap(),
                committees: vec![committee.clone(), "web".parse().unwrap()],
                participants: Default::default(),
                scope: Default::default(),
                ttl_secs: None,
                goal: None,
            };
            assert_eq!(task(&mandate), Some((committee, Seq(191))));
        }
        for other in ["work", "task-force", "task-12-web"] {
            let mandate = JointMandate {
                name: other.parse().unwrap(),
                committees: vec!["ibot".parse().unwrap(), "web".parse().unwrap()],
                participants: Default::default(),
                scope: Default::default(),
                ttl_secs: None,
                goal: None,
            };
            assert_eq!(task(&mandate), None, "{other}");
        }
    }
}
