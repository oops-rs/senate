//! # Branches
//!
//! Branch names are `<prefix>/<committee>/<person>` for a developer's own
//! branch, and `<prefix>/<committee>/speaker-<run>` for the branch a run
//! pushes. The prefix is `senate` unless a deployment sets another.
//! [`BranchNaming`] holds the prefix, [`DEFAULT_BRANCH_PREFIX`] by default,
//! and is the only place these names are put together.

use serde::{Deserialize, Serialize};
pub use sins::work::*;
use sins::{CommitteeId, Name};

/// The first segment of a branch name unless a deployment says otherwise.
pub const DEFAULT_BRANCH_PREFIX: &str = "senate";

/// What a run's branch is called after the committee: `speaker-<run>`.
const SPEAKER_BRANCH_STEM: &str = "speaker-";

/// How branches are named: `<prefix>/<committee>/<who>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct BranchNaming {
    prefix: String,
}

impl Default for BranchNaming {
    fn default() -> Self {
        Self::new(DEFAULT_BRANCH_PREFIX)
    }
}

impl BranchNaming {
    /// `prefix` may itself hold slashes (`team/feature`); slashes at its
    /// ends are dropped. An empty prefix names branches `<committee>/<who>`.
    pub fn new(prefix: &str) -> Self {
        Self {
            prefix: prefix.trim_matches('/').to_string(),
        }
    }

    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    fn committee_dir(&self, committee: &CommitteeId) -> String {
        if self.prefix.is_empty() {
            format!("{committee}/")
        } else {
            format!("{}/{committee}/", self.prefix)
        }
    }

    /// A developer's own branch on a committee:
    /// `senate/<committee>/<person>`. It is the person's, whichever of
    /// their agents works on it.
    pub fn developer(&self, committee: &CommitteeId, person: &Name) -> String {
        format!("{}{person}", self.committee_dir(committee))
    }

    /// The branch a work run creates and pushes:
    /// `senate/<committee>/speaker-<run_id>`.
    pub fn speaker(&self, committee: &CommitteeId, run_id: u64) -> String {
        format!(
            "{}{SPEAKER_BRANCH_STEM}{run_id}",
            self.committee_dir(committee)
        )
    }

    /// Is `branch` a work run's branch on `committee`?
    pub fn is_speaker(&self, committee: &CommitteeId, branch: &str) -> bool {
        branch
            .strip_prefix(&self.committee_dir(committee))
            .and_then(|rest| rest.strip_prefix(SPEAKER_BRANCH_STEM))
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn c() -> CommitteeId {
        CommitteeId::new("refund-v2").unwrap()
    }

    #[test]
    fn branches_keep_the_developer_convention_behind_one_prefix() {
        let branches = BranchNaming::default();
        assert_eq!(branches.prefix(), DEFAULT_BRANCH_PREFIX);
        let alice = Name::new("alice").unwrap();
        assert_eq!(branches.developer(&c(), &alice), "senate/refund-v2/alice");
        assert_eq!(branches.speaker(&c(), 7), "senate/refund-v2/speaker-7");

        assert!(branches.is_speaker(&c(), "senate/refund-v2/speaker-12"));
        for not in [
            "senate/refund-v2/alice",
            "senate/refund-v2/speaker-",
            "senate/refund-v2/speaker-1x",
            "senate/other/speaker-1",
            "senate/refund-v2/speaker-1/alice",
            "senate/refund-v2/chair-1",
            "refund-v2/speaker-1",
        ] {
            assert!(!branches.is_speaker(&c(), not), "{not}");
        }
    }

    #[test]
    fn the_branch_prefix_is_a_parameter() {
        let team = BranchNaming::new("/team/topic/");
        assert_eq!(team.prefix(), "team/topic");
        assert_eq!(team.speaker(&c(), 3), "team/topic/refund-v2/speaker-3");
        assert!(team.is_speaker(&c(), "team/topic/refund-v2/speaker-3"));
        assert!(!team.is_speaker(&c(), "senate/refund-v2/speaker-3"));

        let bare = BranchNaming::new("");
        assert_eq!(bare.speaker(&c(), 3), "refund-v2/speaker-3");
        assert!(bare.is_speaker(&c(), "refund-v2/speaker-3"));

        let from_config: BranchNaming = serde_json::from_value("wip".into()).unwrap();
        assert_eq!(from_config, BranchNaming::new("wip"));
    }
}
