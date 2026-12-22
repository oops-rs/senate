//! An attributed question. It carries no execution authority.
use crate::{CommitteeId, EventId, SenatorName, Seq};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const ROOT: &str = "senate_handover";
pub const STATUS: &str = "senate_handover_status";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoverSource {
    pub machine: String,
    pub session: SenatorName,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Goal {
    pub secretary: SenatorName,
    pub key: String,
    pub goal: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Handover {
    pub source: HandoverSource,
    pub secretary: SenatorName,
    pub key: String,
    pub digest: String,
}

impl Handover {
    pub fn new(source: HandoverSource, goal: &Goal) -> Self {
        let bytes = serde_json::to_vec(&("senate.handover.v1", &source, goal)).expect("strings");
        Self {
            source,
            secretary: goal.secretary.clone(),
            key: goal.key.clone(),
            digest: hex::encode(Sha256::digest(bytes)),
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Creation {
    Created,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoverReceipt {
    pub committee: CommitteeId,
    pub thread: Seq,
    pub event: EventId,
    pub digest: String,
    pub state: Creation,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Review {
    pub committee: CommitteeId,
    pub thread: Seq,
    pub digest: String,
    pub action: Decision,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Decision {
    Accept,
    Report {
        id: EventId,
        progress: Progress,
        text: String,
    },
    Refuse {
        reason: String,
    },
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewReceipt {
    pub item: Option<EventId>,
    pub answer: Seq,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Progress {
    Progress,
    Blocked,
    Answered,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum HandoverState {
    Delivered,
    Accepted,
    Refused,
    Dispatched { committee: CommitteeId, thread: Seq },
    Ended,
    Report { progress: Progress },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoverStatus {
    pub root: EventId,
    #[serde(flatten)]
    pub state: HandoverState,
}

/// A previous daemon may reject the new request during decoding. Never
/// translate it into an ordinary question or retry it without the same key.
pub fn describe_error(error: impl std::fmt::Display) -> String {
    let detail = error.to_string();
    if detail.contains("unknown variant")
        || detail.contains("unknown field `sources`")
        || detail.contains("the request did not read")
        || detail.contains("not served for a compute node")
    {
        "Handover not supported by this peer / 对端不支持交办".into()
    } else {
        format!(
            "{detail}. If unknown, look up the original operation by repeating the same key and inputs / 结果未知时请使用原键和内容核对"
        )
    }
}

#[test]
fn handover_old_local_and_node_decoders_refuse_without_falling_back() {
    for refusal in [
        "unreadable request: unknown variant `handover`",
        "unknown field `sources`",
        "the request did not read",
        "this request is not served for a compute node",
    ] {
        assert!(describe_error(refusal).contains("not supported"));
    }
    assert!(describe_error("connection closed").contains("look up"));
}
