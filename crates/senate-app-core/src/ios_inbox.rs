//! Inbox API used by the iOS client until it adopts the unified model.

use std::collections::HashSet;
use std::time::SystemTime;

use crate::state::{
    AppState, ApprovalRequest, CommissionThread, DocketEntry, DocketSenate, HostedSession,
    InboxThread, count,
};

/// Top-level category of a unified Inbox item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum InboxCategory {
    Approvals,
    Threads,
    Commissions,
}

/// Filter pills for the unified Inbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum InboxFilter {
    All,
    Approvals,
    Threads,
    Commissions,
}

/// Typed payload for an item in [`InboxFeed`].
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum InboxItemPayload {
    Prompt {
        session: HostedSession,
    },
    Approval {
        approval: ApprovalRequest,
    },
    DeskThread {
        thread: InboxThread,
    },
    Docket {
        senate_title: String,
        entry: DocketEntry,
    },
    WaitingThread {
        thread: InboxThread,
    },
    Commission {
        commission: CommissionThread,
    },
}

/// One item in the canonical unified Inbox feed.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct InboxItem {
    /// Stable unique identifier (`prompt:...`, `approval:...`, `desk:...`,
    /// `docket:...`, `thread:...`, `commission:...`).
    pub id: String,
    pub category: InboxCategory,
    /// True when the underlying thread also appears in Waiting / Speaker Desk
    /// (always `false` in `InboxFeed.items`, may be `true` in `InboxFeed.commissions`).
    pub in_waiting: bool,
    pub payload: InboxItemPayload,
}

/// Invariant badge/pill counts for the unified Inbox across filters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, uniffi::Record)]
pub struct InboxCounts {
    /// Total items in the deduplicated `All` view
    /// (`approvals + threads + deduplicated_commissions`).
    pub all: u32,
    /// Total items in `Approvals` (prompts + Codex approvals + desk threads + docket items).
    pub approvals: u32,
    /// Total items in `Threads` (waiting threads for the person, excluding desk threads).
    pub threads: u32,
    /// Total items in `Commissions` (all active/unread commissions, before `All` deduplication).
    pub commissions: u32,
    /// Commissions kept in the `All` view after deduplicating threads in Waiting/Desk.
    pub deduplicated_commissions: u32,
    /// Sidebar/app badge count: `approvals + threads + deduplicated actionable commissions`
    /// (excluding `in_progress`).
    pub actionable_badge: u32,
    /// Background agent threads (`!for_person`), excluded from `all` and `threads`.
    pub working: u32,
}

/// Canonical prioritized, deduplicated unified Inbox projection.
#[derive(Debug, Clone, PartialEq, Eq, Default, uniffi::Record)]
pub struct InboxFeed {
    /// Prioritized, deduplicated items for `All`:
    /// Prompts -> Codex Approvals -> Desk Threads -> Speaker Docket -> Waiting Threads -> Deduplicated Commissions.
    pub items: Vec<InboxItem>,
    /// All commissions (including those also in Waiting/Desk) for the `Commissions` filter.
    pub commissions: Vec<InboxItem>,
    /// Background agent work (`!for_person`).
    pub working: Vec<InboxThread>,
    /// Invariant counts across all filters.
    pub counts: InboxCounts,
}

impl InboxFeed {
    /// Items to render for `filter`.
    pub fn filtered(&self, filter: InboxFilter) -> Vec<InboxItem> {
        match filter {
            InboxFilter::All => self.items.clone(),
            InboxFilter::Approvals => self
                .items
                .iter()
                .filter(|item| item.category == InboxCategory::Approvals)
                .cloned()
                .collect(),
            InboxFilter::Threads => self
                .items
                .iter()
                .filter(|item| item.category == InboxCategory::Threads)
                .cloned()
                .collect(),
            InboxFilter::Commissions => self.commissions.clone(),
        }
    }
}

/// Build the canonical prioritized, deduplicated [`InboxFeed`].
pub fn build_inbox_feed(
    sessions: &[HostedSession],
    approvals: &[ApprovalRequest],
    inbox: &[InboxThread],
    docket: &[DocketSenate],
    commissions: &[CommissionThread],
    agent_filter: Option<&str>,
    query: Option<&str>,
) -> InboxFeed {
    let agent = agent_filter.map(str::trim).filter(|s| !s.is_empty());
    let q = query.map(str::trim).unwrap_or("");
    let q_lower = (!q.is_empty()).then(|| q.to_lowercase());

    let contains = |haystack: &str| -> bool {
        q_lower
            .as_ref()
            .is_none_or(|ql| haystack.to_lowercase().contains(ql))
    };

    let mut prompts: Vec<&HostedSession> = sessions
        .iter()
        .filter(|s| {
            s.prompt_since.is_some()
                && [
                    s.display_name.as_str(),
                    s.mention.as_str(),
                    s.committee.as_deref().unwrap_or(""),
                    s.prompt_tool.as_deref().unwrap_or(""),
                    s.runtime.as_str(),
                ]
                .into_iter()
                .any(contains)
        })
        .collect();
    prompts.sort_by(|a, b| {
        a.prompt_since
            .unwrap_or(SystemTime::UNIX_EPOCH)
            .cmp(&b.prompt_since.unwrap_or(SystemTime::UNIX_EPOCH))
            .then_with(|| a.session_id.cmp(&b.session_id))
    });

    let mut sorted_approvals: Vec<&ApprovalRequest> = approvals
        .iter()
        .filter(|a| {
            [
                a.summary.as_str(),
                a.command.as_deref().unwrap_or(""),
                a.cwd.as_deref().unwrap_or(""),
                a.reason.as_deref().unwrap_or(""),
                a.thread.as_str(),
            ]
            .into_iter()
            .any(contains)
        })
        .collect();
    sorted_approvals.sort_by(|a, b| {
        a.received_at
            .cmp(&b.received_at)
            .then_with(|| a.id.cmp(&b.id))
    });

    let matches_agent = |t: &InboxThread| -> bool {
        agent.is_none_or(|af| t.for_agents.iter().any(|a| a == af) || t.escalated)
    };
    let matches_thread_query = |t: &InboxThread| -> bool {
        if q_lower.is_none() {
            return true;
        }
        let root_str = t.root.to_string();
        [
            t.title.as_str(),
            t.committee.as_str(),
            t.from.as_str(),
            t.news_line.as_deref().unwrap_or(""),
            root_str.as_str(),
        ]
        .into_iter()
        .any(contains)
    };

    let mut desk_threads: Vec<&InboxThread> = inbox
        .iter()
        .filter(|t| t.for_person && t.to_decide && matches_agent(t) && matches_thread_query(t))
        .collect();
    desk_threads.sort_by(|a, b| {
        a.since
            .cmp(&b.since)
            .then_with(|| a.committee.cmp(&b.committee))
            .then_with(|| a.root.cmp(&b.root))
    });

    let mut docket_items: Vec<(&str, &DocketEntry)> = docket
        .iter()
        .flat_map(|senate| {
            senate.committees.iter().flat_map(move |committee| {
                committee
                    .items
                    .iter()
                    .map(move |entry| (senate.title.as_str(), entry))
            })
        })
        .filter(|(_, d)| {
            if q_lower.is_none() {
                return true;
            }
            let seq_str = d.seq.to_string();
            [
                d.body.as_str(),
                d.why.as_str(),
                d.committee.as_str(),
                d.by.as_str(),
                seq_str.as_str(),
            ]
            .into_iter()
            .any(contains)
        })
        .collect();
    docket_items.sort_by(|(_, a), (_, b)| {
        a.since
            .cmp(&b.since)
            .then_with(|| a.committee.cmp(&b.committee))
            .then_with(|| a.seq.cmp(&b.seq))
    });

    let mut waiting_threads: Vec<&InboxThread> = inbox
        .iter()
        .filter(|t| t.for_person && !t.to_decide && matches_agent(t) && matches_thread_query(t))
        .collect();
    waiting_threads.sort_by(|a, b| {
        a.since
            .cmp(&b.since)
            .then_with(|| a.committee.cmp(&b.committee))
            .then_with(|| a.root.cmp(&b.root))
    });

    let mut working: Vec<InboxThread> = inbox
        .iter()
        .filter(|t| !t.for_person && matches_agent(t) && matches_thread_query(t))
        .cloned()
        .collect();
    working.sort_by(|a, b| {
        a.since
            .cmp(&b.since)
            .then_with(|| a.committee.cmp(&b.committee))
            .then_with(|| a.root.cmp(&b.root))
    });

    let waiting_keys: HashSet<(&str, u64)> = desk_threads
        .iter()
        .chain(waiting_threads.iter())
        .map(|t| (t.committee.as_str(), t.root))
        .collect();

    let mut filtered_commissions: Vec<&CommissionThread> = commissions
        .iter()
        .filter(|c| {
            let Some(ql) = &q_lower else {
                return true;
            };
            c.title.to_lowercase().contains(ql)
                || c.committee.to_lowercase().contains(ql)
                || c.phase
                    .as_deref()
                    .is_some_and(|v| v.to_lowercase().contains(ql))
                || c.next_owner
                    .as_deref()
                    .is_some_and(|v| v.to_lowercase().contains(ql))
                || c.summary_line
                    .as_deref()
                    .is_some_and(|v| v.to_lowercase().contains(ql))
                || c.origin_label
                    .as_deref()
                    .is_some_and(|v| v.to_lowercase().contains(ql))
                || c.owner
                    .as_deref()
                    .is_some_and(|v| v.to_lowercase().contains(ql))
                || c.artifacts.iter().any(|a| {
                    a.label.to_lowercase().contains(ql) || a.value.to_lowercase().contains(ql)
                })
                || c.root.to_string() == q
        })
        .collect();
    filtered_commissions.sort_by_key(|c| {
        (
            commission_bucket_rank(&c.bucket),
            std::cmp::Reverse(c.updated),
            c.committee.clone(),
            c.root,
        )
    });

    let mut items = Vec::with_capacity(
        prompts.len()
            + sorted_approvals.len()
            + desk_threads.len()
            + docket_items.len()
            + waiting_threads.len()
            + filtered_commissions.len(),
    );

    for session in &prompts {
        items.push(InboxItem {
            id: format!("prompt:{}", session.session_id),
            category: InboxCategory::Approvals,
            in_waiting: false,
            payload: InboxItemPayload::Prompt {
                session: (*session).clone(),
            },
        });
    }
    for approval in &sorted_approvals {
        items.push(InboxItem {
            id: format!("approval:{}", approval.id),
            category: InboxCategory::Approvals,
            in_waiting: false,
            payload: InboxItemPayload::Approval {
                approval: (*approval).clone(),
            },
        });
    }
    for thread in &desk_threads {
        items.push(InboxItem {
            id: format!("desk:{}:{}", thread.committee, thread.root),
            category: InboxCategory::Approvals,
            in_waiting: false,
            payload: InboxItemPayload::DeskThread {
                thread: (*thread).clone(),
            },
        });
    }
    for (senate_title, entry) in &docket_items {
        items.push(InboxItem {
            id: format!("docket:{}:{}", entry.committee, entry.seq),
            category: InboxCategory::Approvals,
            in_waiting: false,
            payload: InboxItemPayload::Docket {
                senate_title: (*senate_title).to_string(),
                entry: (*entry).clone(),
            },
        });
    }
    for thread in &waiting_threads {
        items.push(InboxItem {
            id: format!("thread:{}:{}", thread.committee, thread.root),
            category: InboxCategory::Threads,
            in_waiting: false,
            payload: InboxItemPayload::WaitingThread {
                thread: (*thread).clone(),
            },
        });
    }

    let mut all_commissions = Vec::with_capacity(filtered_commissions.len());
    let mut deduplicated_commissions_count = 0usize;
    let mut deduplicated_actionable_count = 0usize;

    for commission in filtered_commissions {
        let in_waiting = waiting_keys.contains(&(commission.committee.as_str(), commission.root));
        let item = InboxItem {
            id: format!("commission:{}:{}", commission.committee, commission.root),
            category: InboxCategory::Commissions,
            in_waiting,
            payload: InboxItemPayload::Commission {
                commission: commission.clone(),
            },
        };
        if !in_waiting {
            deduplicated_commissions_count += 1;
            if commission.bucket != "in_progress" {
                deduplicated_actionable_count += 1;
            }
            items.push(InboxItem {
                id: item.id.clone(),
                category: InboxCategory::Commissions,
                in_waiting: false,
                payload: item.payload.clone(),
            });
        }
        all_commissions.push(item);
    }

    let approvals_count =
        prompts.len() + sorted_approvals.len() + desk_threads.len() + docket_items.len();
    let threads_count = waiting_threads.len();
    let all_count = approvals_count + threads_count + deduplicated_commissions_count;
    let actionable_badge = approvals_count + threads_count + deduplicated_actionable_count;

    InboxFeed {
        items,
        counts: InboxCounts {
            all: count(all_count),
            approvals: count(approvals_count),
            threads: count(threads_count),
            commissions: count(all_commissions.len()),
            deduplicated_commissions: count(deduplicated_commissions_count),
            actionable_badge: count(actionable_badge),
            working: count(working.len()),
        },
        commissions: all_commissions,
        working,
    }
}

fn commission_bucket_rank(bucket: &str) -> u8 {
    match bucket {
        "blocked" => 0,
        "pending_acceptance" => 1,
        "completed_unread" => 2,
        "in_progress" => 3,
        _ => 4,
    }
}

impl AppState {
    pub(crate) fn project_inbox(&self, agent: Option<&str>, query: Option<&str>) -> InboxFeed {
        if !self.online {
            return InboxFeed::default();
        }
        build_inbox_feed(
            &self.sessions,
            &self.approvals,
            &self.inbox,
            &self.docket,
            &self.commissions,
            agent,
            query,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::inbox_fixtures::*;

    #[test]
    fn inbox_feed_orders_priorities_deduplicates_commissions_and_keeps_invariant_counts() {
        let sessions = vec![prompt_session("p2", 200), prompt_session("p1", 100)];
        let approvals = vec![approval("a2", 250), approval("a1", 150)];
        let inbox = vec![
            thread_item("payments", 10, 300, true, false, &["claude"]),
            thread_item("payments", 11, 180, true, true, &["codex"]),
            thread_item("payments", 12, 50, false, false, &["claude"]),
        ];
        let docket_list = vec![docket("payments", 40, 220)];
        let commissions = vec![
            // Overlaps with waiting thread payments#10 -> deduplicated in All, shown in Commissions filter.
            commission("payments", 10, 10, "pending_acceptance"),
            // Distinct actionable commission -> shown in both All and Commissions, counted in actionable_badge.
            commission("refund-v2", 25, 28, "completed_unread"),
            // Distinct in_progress commission -> shown in All and Commissions, excluded from actionable_badge.
            commission("docs", 30, 15, "in_progress"),
        ];

        let feed = build_inbox_feed(
            &sessions,
            &approvals,
            &inbox,
            &docket_list,
            &commissions,
            None,
            None,
        );

        let ids: Vec<&str> = feed.items.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "prompt:p1",
                "prompt:p2",
                "approval:a1",
                "approval:a2",
                "desk:payments:11",
                "docket:payments:40",
                "thread:payments:10",
                "commission:refund-v2:25",
                "commission:docs:30",
            ]
        );

        assert_eq!(feed.counts.approvals, 6);
        assert_eq!(feed.counts.threads, 1);
        assert_eq!(feed.counts.commissions, 3);
        assert_eq!(feed.counts.deduplicated_commissions, 2);
        assert_eq!(feed.counts.all, 9);
        assert_eq!(feed.counts.actionable_badge, 8);
        assert_eq!(feed.counts.working, 1);
        assert_eq!(
            feed.working.iter().map(|t| t.root).collect::<Vec<_>>(),
            vec![12]
        );

        // Filter projections keep counts invariant and Commissions view exposes all 3 commissions.
        assert_eq!(
            feed.filtered(InboxFilter::All).len(),
            feed.counts.all as usize
        );
        assert_eq!(
            feed.filtered(InboxFilter::Approvals).len(),
            feed.counts.approvals as usize
        );
        assert_eq!(
            feed.filtered(InboxFilter::Threads).len(),
            feed.counts.threads as usize
        );
        let comm_filtered = feed.filtered(InboxFilter::Commissions);
        assert_eq!(comm_filtered.len(), feed.counts.commissions as usize);
        assert_eq!(
            comm_filtered
                .iter()
                .map(|i| (i.id.as_str(), i.in_waiting))
                .collect::<Vec<_>>(),
            vec![
                ("commission:payments:10", true),
                ("commission:refund-v2:25", false),
                ("commission:docs:30", false),
            ]
        );
    }

    #[test]
    fn inbox_feed_applies_agent_and_search_filters_consistently() {
        let sessions = vec![prompt_session("lead", 100)];
        let approvals = vec![approval("a1", 150)];
        let inbox = vec![
            thread_item("payments", 10, 200, true, false, &["claude"]),
            thread_item("payments", 11, 210, true, false, &["codex"]),
            thread_item("payments", 12, 220, true, true, &["codex"]),
        ];
        let commissions = vec![
            commission("payments", 10, 10, "pending_acceptance"),
            commission("refund-v2", 25, 28, "completed_unread"),
        ];

        // Agent filter narrows non-escalated threads; escalated desk thread stays visible;
        // commissions deduplicate against the filtered waiting set.
        let by_codex = build_inbox_feed(
            &sessions,
            &approvals,
            &inbox,
            &[],
            &commissions,
            Some("codex"),
            None,
        );
        assert_eq!(by_codex.counts.threads, 1);
        assert_eq!(by_codex.counts.approvals, 3); // 1 prompt + 1 approval + 1 escalated desk thread
        assert_eq!(by_codex.counts.deduplicated_commissions, 2);

        // Search query filters across all categories uniformly.
        let by_query = build_inbox_feed(
            &sessions,
            &approvals,
            &inbox,
            &[],
            &commissions,
            None,
            Some("refund-v2"),
        );
        assert_eq!(
            by_query
                .items
                .iter()
                .map(|i| i.id.as_str())
                .collect::<Vec<_>>(),
            vec!["commission:refund-v2:25"]
        );
        assert_eq!(by_query.counts.all, 1);
        assert_eq!(by_query.counts.commissions, 1);
    }
}
