//! Standing person-authorized routes between existing committee logs.
use crate::{Address, CommitteeId, Kind, Locale};
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JointScope {
    #[default]
    Execute,
    Discuss,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JointParticipants {
    #[default]
    Chairs,
    #[serde(rename = "all", alias = "all_members")]
    AllMembers,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JointStatus {
    Active,
    Expired,
    Dissolved,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct JointMandate {
    pub name: CommitteeId,
    pub committees: Vec<CommitteeId>,
    #[serde(default)]
    pub participants: JointParticipants,
    #[serde(default)]
    pub scope: JointScope,
    #[serde(default = "default_ttl")]
    pub ttl_secs: Option<u64>,
}

pub const fn default_ttl() -> Option<u64> {
    Some(7 * 86400)
}

impl JointMandate {
    pub fn validate(
        &self,
        now: DateTime<Utc>,
        locale: Locale,
    ) -> Result<Option<DateTime<Utc>>, &'static str> {
        let unique: BTreeSet<_> = self.committees.iter().collect();
        if unique.len() < 2 || unique.len() != self.committees.len() {
            return Err(locale.pick(
                "至少需要两个不同的委员会，且不能重复。",
                "Specify at least two distinct committees without duplicates.",
            ));
        }
        self.ttl_secs
            .map(|secs| {
                i64::try_from(secs)
                    .ok()
                    .filter(|s| *s > 0)
                    .and_then(TimeDelta::try_seconds)
                    .and_then(|ttl| now.checked_add_signed(ttl))
                    .ok_or(locale.pick(
                        "有效期必须为可表示的正时长。",
                        "TTL must be a positive representable duration.",
                    ))
            })
            .transpose()
    }

    pub fn command(&self) -> String {
        let committees = self
            .committees
            .iter()
            .map(CommitteeId::as_str)
            .collect::<Vec<_>>()
            .join(",");
        let ttl = self
            .ttl_secs
            .map_or_else(|| "--no-expiry".to_owned(), |s| format!("--ttl {s}s"));
        let participants = match self.participants {
            JointParticipants::Chairs => "chairs",
            JointParticipants::AllMembers => "all",
        };
        let scope = match self.scope {
            JointScope::Execute => "execute",
            JointScope::Discuss => "discuss",
        };
        format!(
            "senate committee joint open {} --committees {committees} --scope {scope} --participants {participants} {ttl}",
            self.name
        )
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct JointCommittee {
    #[serde(flatten)]
    pub mandate: JointMandate,
    pub authorized_by: Address,
    pub created_at: DateTime<Utc>,
    pub expires_at: Option<DateTime<Utc>>,
    pub dissolved_at: Option<DateTime<Utc>>,
}

/// Server-stamped authority on the source receipt and destination delivery.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct JointProvenance {
    pub name: CommitteeId,
    pub authorized_by: Address,
}
impl JointProvenance {
    pub fn of(event: &crate::Event) -> Option<Self> {
        Some(Self {
            name: event.meta.get(crate::meta::JOINT)?.as_str()?.parse().ok()?,
            authorized_by: event
                .meta
                .get(crate::meta::JOINT_AUTHORIZER)?
                .as_str()?
                .parse()
                .ok()?,
        })
    }
    pub fn badge(&self, locale: Locale) -> String {
        let who = self.authorized_by.in_text();
        let name = &self.name;
        locale.pick(
            format!("由 {who} 通过 joint:{name} 授权"),
            format!("authorized by {who} via joint:{name}"),
        )
    }
}

/// Snapshot for CLI and API readers. The server computes status at read time.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct JointInfo {
    #[serde(flatten)]
    pub joint: JointCommittee,
    pub status: JointStatus,
}

impl JointCommittee {
    pub fn info(self, now: DateTime<Utc>) -> JointInfo {
        JointInfo {
            status: self.status(now),
            joint: self,
        }
    }

    pub fn status(&self, now: DateTime<Utc>) -> JointStatus {
        if self.dissolved_at.is_some() {
            JointStatus::Dissolved
        } else if self.expires_at.is_some_and(|time| time <= now) {
            JointStatus::Expired
        } else {
            JointStatus::Active
        }
    }

    pub fn covers(
        &self,
        from: &CommitteeId,
        to: &CommitteeId,
        kind: &Kind,
        now: DateTime<Utc>,
    ) -> bool {
        self.status(now) == JointStatus::Active
            && from != to
            && self.mandate.committees.contains(from)
            && self.mandate.committees.contains(to)
            && (matches!(kind, Kind::Question | Kind::Note)
                || (*kind == Kind::Request && self.mandate.scope == JointScope::Execute))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ttl_boundary_dissolution_and_scope_are_independent() {
        let now = Utc::now();
        let mandate: JointMandate =
            serde_json::from_value(json!({"name":"audit","committees":["a","b"]}))
                .expect("valid mandate");
        let mut joint = JointCommittee {
            authorized_by: Address::Speaker,
            created_at: now,
            dissolved_at: None,
            expires_at: mandate.validate(now, Locale::En).expect("valid duration"),
            mandate,
        };
        let a = joint.mandate.committees[0].clone();
        let b = joint.mandate.committees[1].clone();
        let deadline = now + TimeDelta::days(7);
        assert!(joint.covers(
            &a,
            &b,
            &Kind::Request,
            deadline - TimeDelta::microseconds(1)
        ));
        assert!(!joint.covers(&a, &b, &Kind::Request, deadline));
        joint.expires_at = None;
        assert!(joint.covers(&b, &a, &Kind::Request, deadline));
        assert!(!joint.covers(&a, &a, &Kind::Request, now));
        assert!(!joint.covers(&a, &b, &Kind::Decision, now));
        joint.mandate.scope = JointScope::Discuss;
        assert!(!joint.covers(&a, &b, &Kind::Request, now));
        assert!(joint.covers(&a, &b, &Kind::Question, now));
        joint.dissolved_at = Some(now);
        assert!(!joint.covers(&a, &b, &Kind::Question, now));
        for secs in [0, u64::MAX] {
            joint.mandate.ttl_secs = Some(secs);
            assert!(joint.mandate.validate(now, Locale::Zh).is_err());
        }
    }
}
