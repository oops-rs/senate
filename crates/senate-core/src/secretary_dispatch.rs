//! Deterministic secretary availability and candidate selection.
//!
//! A secretary appointment is an organizational delegation on a principal or
//! on the Speaker's desk ([`crate::Office`], [`crate::Roster::secretaries_of`]).
//! How a secretary executes — as the optional built-in model session, a hosted
//! native harness (`codex`, `claude`, `agy`), a managed ACP worker, an
//! external A2A secretary, or custom application code — is separate from its
//! logical appointment.
//!
//! Candidate selection is pure and deterministic:
//!
//! 1. Filter to currently valid, authorized appointments that satisfy any
//!    required [`SecretaryCapability`].
//! 2. Distinguish physical liveness ([`SecretaryAvailability::Online`],
//!    [`SecretaryAvailability::Running`], [`SecretaryAvailability::Idle`])
//!    from demand-wakeable hibernation
//!    ([`SecretaryAvailability::Hibernated`] with `wakeable: true`,
//!    [`SecretaryAvailability::Waking`]) and non-recoverable absence
//!    ([`SecretaryAvailability::Offline`],
//!    [`SecretaryAvailability::ExplicitlyStopped`],
//!    [`SecretaryAvailability::Failed`], or `Hibernated { wakeable: false }`).
//! 3. Under [`DispatchUrgency::Ordered`], preserve strict appointment priority
//!    for any logically available candidate (returning
//!    [`DispatchDecision::WakeAndAssign`] when the highest-priority available
//!    secretary is wakeably hibernated, while immediately skipping past
//!    `Failed`, `ExplicitlyStopped`, `Offline`, and non-wakeable seats).
//! 4. Under [`DispatchUrgency::Immediate`], prefer the highest-priority
//!    immediately ready candidate first and fall back to the highest-priority
//!    wakeable candidate when none is already live.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::SenatorName;

/// Physical and logical availability of an appointed secretary runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SecretaryAvailability {
    /// Connected with an active stream/session, exact turn state unspecified.
    Online,
    /// Connected and currently executing a turn.
    Running,
    /// Connected and idle, ready to accept a push or claim immediately.
    Idle,
    /// Terminal/process released into hibernation; `wakeable` records whether
    /// current policy and recovery state permit an automatic demand wake.
    Hibernated { wakeable: bool },
    /// Single-flight wake is currently in progress.
    Waking,
    /// No active connection or wakeable sleeping session.
    Offline,
    /// Explicitly paused or stopped by an operator; never auto-woken.
    ExplicitlyStopped,
    /// Previous wake or runtime launch failed; skipped until recovered.
    Failed,
}

impl SecretaryAvailability {
    /// Whether the runtime is already live and does not need a cold wake.
    pub fn is_immediately_ready(self) -> bool {
        matches!(self, Self::Online | Self::Running | Self::Idle)
    }

    /// Whether the candidate can accept work now or after an automatic wake.
    pub fn is_logically_available(self) -> bool {
        matches!(
            self,
            Self::Online
                | Self::Running
                | Self::Idle
                | Self::Waking
                | Self::Hibernated { wakeable: true }
        )
    }

    /// Whether assigning work to this candidate requires triggering a wake.
    pub fn needs_wake(self) -> bool {
        matches!(self, Self::Hibernated { wakeable: true })
    }

    /// Whether a local bridge should keep its logical seat stream open so the
    /// server treats this candidate as reachable on demand.
    ///
    /// Returns `false` for `Failed`, `ExplicitlyStopped`, `Offline`, and
    /// `Hibernated { wakeable: false }`, preventing a non-recoverable sleeping
    /// secretary from blocking failover to later candidates.
    pub fn maintains_logical_presence(self) -> bool {
        self.is_logically_available()
    }
}

/// Capabilities an appointed secretary runtime may advertise or hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecretaryCapability {
    /// Handle items addressed to `Address::Speaker` on the Speaker's desk.
    Desk,
    /// Answer questions on behalf of an away principal from checkpoints.
    AwayCover,
    /// Perform semantic triage on unruled root messages.
    SemanticTriage,
    /// Draft structured committee memory digests and points.
    MemoryDigest,
    /// Draft concise committee brief-top summaries.
    BriefTop,
    /// Evaluate cross-committee forwarding requests (`meta::INTENDED`).
    Crossing,
    /// Participate in a person's private `secretary_work` team.
    PersonalTeam,
}

/// How candidate ordering trades strict appointment order against cold wake latency.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatchUrgency {
    /// Strict appointment order: wake a higher-priority wakeable hibernated
    /// secretary rather than skipping its turn, while failing over immediately
    /// past `Failed`, `ExplicitlyStopped`, `Offline`, or non-wakeable seats.
    Ordered,
    /// Urgent dispatch: prefer the first immediately ready candidate in order,
    /// falling back to the first wakeable hibernated candidate if none is live.
    Immediate,
}

/// One candidate in a principal's or Speaker desk's secretary chain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretaryCandidate {
    pub senator: SenatorName,
    pub availability: SecretaryAvailability,
    #[serde(default)]
    pub capabilities: BTreeSet<SecretaryCapability>,
    pub authorized: bool,
}

impl SecretaryCandidate {
    /// Construct an authorized candidate holding `capabilities`.
    pub fn new(
        senator: SenatorName,
        availability: SecretaryAvailability,
        capabilities: impl IntoIterator<Item = SecretaryCapability>,
    ) -> Self {
        Self {
            senator,
            availability,
            capabilities: capabilities.into_iter().collect(),
            authorized: true,
        }
    }

    fn eligible(&self, required: Option<SecretaryCapability>) -> bool {
        self.authorized && required.is_none_or(|cap| self.capabilities.contains(&cap))
    }
}

/// Deterministic outcome of [`select_secretary_candidate`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum DispatchDecision {
    /// Dispatch directly to a live (or already-waking) candidate at `index`.
    Assign { senator: SenatorName, index: usize },
    /// Trigger single-flight wake and assign to a wakeable hibernated candidate at `index`.
    WakeAndAssign { senator: SenatorName, index: usize },
    /// No appointed candidate is authorized, capable, and logically available.
    NoCandidate,
}

impl DispatchDecision {
    /// The selected secretary's name, whether already live or needing a wake.
    pub fn senator(&self) -> Option<&SenatorName> {
        match self {
            Self::Assign { senator, .. } | Self::WakeAndAssign { senator, .. } => Some(senator),
            Self::NoCandidate => None,
        }
    }

    /// Whether the selected secretary needs a wake trigger.
    pub fn requires_wake(&self) -> bool {
        matches!(self, Self::WakeAndAssign { .. })
    }
}

/// Select the secretary candidate to handle work according to appointment
/// order, capability, current authorization, availability, and `urgency`.
pub fn select_secretary_candidate(
    candidates: &[SecretaryCandidate],
    required: Option<SecretaryCapability>,
    urgency: DispatchUrgency,
) -> DispatchDecision {
    if urgency == DispatchUrgency::Immediate
        && let Some((index, cand)) = candidates
            .iter()
            .enumerate()
            .find(|(_, c)| c.eligible(required) && c.availability.is_immediately_ready())
    {
        return DispatchDecision::Assign {
            senator: cand.senator.clone(),
            index,
        };
    }

    for (index, cand) in candidates.iter().enumerate() {
        if !cand.eligible(required) || !cand.availability.is_logically_available() {
            continue;
        }
        return if cand.availability.needs_wake() {
            DispatchDecision::WakeAndAssign {
                senator: cand.senator.clone(),
                index,
            }
        } else {
            DispatchDecision::Assign {
                senator: cand.senator.clone(),
                index,
            }
        };
    }

    DispatchDecision::NoCandidate
}

/// Where one worker `me` stands in `desk` order given each worker's availability.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeskTurnSelection {
    /// `me` is the first logically available worker in `desk`.
    Acting,
    /// Earlier worker `SenatorName` is logically available ahead of `me`.
    Waiting(SenatorName),
    /// `me` is not appointed on `desk`.
    Off,
}

/// Evaluate `me`'s turn in `desk` (`Office::desk`) using unified logical availability.
pub fn select_desk_turn(
    desk: &[SenatorName],
    me: &SenatorName,
    mut availability: impl FnMut(&SenatorName) -> SecretaryAvailability,
) -> DeskTurnSelection {
    if !desk.contains(me) {
        return DeskTurnSelection::Off;
    }
    for worker in desk {
        if worker == me {
            return DeskTurnSelection::Acting;
        }
        if availability(worker).is_logically_available() {
            return DeskTurnSelection::Waiting(worker.clone());
        }
    }
    DeskTurnSelection::Off
}

/// Select the first external agent secretary covering an away principal.
///
/// Mirrors Senate's away-cover chain: stops when reaching `stop_at` (for
/// example the built-in session, which runs its own timer after earlier
/// agents) or a non-agent entry, and returns the first logically available
/// agent secretary before that boundary.
pub fn select_away_cover_secretary(
    secretaries: &[SenatorName],
    stop_at: Option<&SenatorName>,
    mut is_agent: impl FnMut(&SenatorName) -> bool,
    mut availability: impl FnMut(&SenatorName) -> SecretaryAvailability,
) -> Option<SenatorName> {
    for secretary in secretaries {
        if stop_at == Some(secretary) || !is_agent(secretary) {
            return None;
        }
        if availability(secretary).is_logically_available() {
            return Some(secretary.clone());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(s: &str) -> SenatorName {
        s.parse().expect("valid senator name")
    }

    fn cand(
        s: &str,
        availability: SecretaryAvailability,
        caps: &[SecretaryCapability],
    ) -> SecretaryCandidate {
        SecretaryCandidate::new(name(s), availability, caps.iter().copied())
    }

    #[test]
    fn ordered_selection_preserves_priority_for_wakeable_hibernated_secretary() {
        let candidates = vec![
            cand(
                "codex-first",
                SecretaryAvailability::Hibernated { wakeable: true },
                &[SecretaryCapability::Desk],
            ),
            cand(
                "claude-second",
                SecretaryAvailability::Idle,
                &[SecretaryCapability::Desk],
            ),
        ];

        assert_eq!(
            select_secretary_candidate(
                &candidates,
                Some(SecretaryCapability::Desk),
                DispatchUrgency::Ordered,
            ),
            DispatchDecision::WakeAndAssign {
                senator: name("codex-first"),
                index: 0,
            }
        );
        // Urgent mode prefers the live second candidate without revoking the first.
        assert_eq!(
            select_secretary_candidate(
                &candidates,
                Some(SecretaryCapability::Desk),
                DispatchUrgency::Immediate,
            ),
            DispatchDecision::Assign {
                senator: name("claude-second"),
                index: 1,
            }
        );
    }

    #[test]
    fn failed_stopped_offline_and_unwakeable_candidates_fail_over_immediately() {
        for unavailable in [
            SecretaryAvailability::Failed,
            SecretaryAvailability::ExplicitlyStopped,
            SecretaryAvailability::Offline,
            SecretaryAvailability::Hibernated { wakeable: false },
        ] {
            assert!(!unavailable.maintains_logical_presence());
            let candidates = vec![
                cand("codex-first", unavailable, &[SecretaryCapability::Desk]),
                cand(
                    "claude-second",
                    SecretaryAvailability::Hibernated { wakeable: true },
                    &[SecretaryCapability::Desk],
                ),
            ];
            assert_eq!(
                select_secretary_candidate(
                    &candidates,
                    Some(SecretaryCapability::Desk),
                    DispatchUrgency::Ordered,
                ),
                DispatchDecision::WakeAndAssign {
                    senator: name("claude-second"),
                    index: 1,
                }
            );
        }
    }

    #[test]
    fn capability_and_authorization_filter_before_assignment() {
        let mut unauthorized = cand(
            "codex-revoked",
            SecretaryAvailability::Idle,
            &[SecretaryCapability::MemoryDigest],
        );
        unauthorized.authorized = false;
        let desk_only = cand(
            "claude-desk",
            SecretaryAvailability::Idle,
            &[SecretaryCapability::Desk],
        );
        let digest_worker = cand(
            "agy-digest",
            SecretaryAvailability::Running,
            &[SecretaryCapability::MemoryDigest],
        );
        let candidates = vec![unauthorized, desk_only, digest_worker];

        assert_eq!(
            select_secretary_candidate(
                &candidates,
                Some(SecretaryCapability::MemoryDigest),
                DispatchUrgency::Ordered,
            ),
            DispatchDecision::Assign {
                senator: name("agy-digest"),
                index: 2,
            }
        );
    }

    #[test]
    fn desk_turn_and_away_cover_share_availability_semantics() {
        let first = name("codex-desk");
        let second = name("secretary");
        let desk = vec![first.clone(), second.clone()];

        assert_eq!(
            select_desk_turn(&desk, &second, |w| {
                if w == &first {
                    SecretaryAvailability::Hibernated { wakeable: true }
                } else {
                    SecretaryAvailability::Online
                }
            }),
            DeskTurnSelection::Waiting(first.clone())
        );

        assert_eq!(
            select_desk_turn(&desk, &second, |w| {
                if w == &first {
                    SecretaryAvailability::Failed
                } else {
                    SecretaryAvailability::Online
                }
            }),
            DeskTurnSelection::Acting
        );

        assert_eq!(
            select_away_cover_secretary(
                &desk,
                Some(&second),
                |_| true,
                |w| {
                    if w == &first {
                        SecretaryAvailability::Failed
                    } else {
                        SecretaryAvailability::Online
                    }
                }
            ),
            None
        );
    }
}
