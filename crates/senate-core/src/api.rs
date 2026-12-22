//! Senate transport URLs and the shared wire contracts.
use crate::{CommitteeId, Name, SenatorName, Seq};
pub use sins::api::*;

/// Current SINS state and the chair's explicit refusal, when recorded.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HandoffView {
    #[serde(flatten)]
    pub info: HandoffInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listing: Option<HandoffListing>,
}

/// Listing metadata also covers receipts outside the ordinary task board.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HandoffListing {
    pub standalone: bool,
    pub direction: HandoffDirection,
    pub peer: Option<CommitteeId>,
    pub from: SenatorName,
    pub title: String,
    pub settled: Option<chrono::DateTime<chrono::Utc>>,
}
impl std::ops::Deref for HandoffView {
    type Target = HandoffInfo;
    fn deref(&self) -> &Self::Target {
        &self.info
    }
}

/// Ordinary tasks and the waiting or recently decided requests visible alongside them.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct InboxPage {
    pub threads: Vec<crate::ThreadSummary>,
    pub handoffs: Vec<(Seq, HandoffView)>,
}

/// Set by the node relay. Presence can only restrict a request.
pub const NODE_RELAY_HEADER: &str = "x-senate-node-relay";

pub fn events_path(committee: &CommitteeId) -> String {
    format!("/v1/committees/{committee}/events")
}

pub fn stream_path(committee: &CommitteeId) -> String {
    format!("/v1/committees/{committee}/stream")
}

pub fn cursor_path(committee: &CommitteeId, name: &str) -> String {
    format!("/v1/committees/{committee}/cursors/{name}")
}

pub fn heartbeat_path(committee: &CommitteeId) -> String {
    format!("/v1/committees/{committee}/heartbeat")
}

pub fn search_path(committee: &CommitteeId) -> String {
    format!("/v1/committees/{committee}/search")
}

pub fn memory_path(committee: &CommitteeId) -> String {
    format!("/v1/committees/{committee}/memory")
}

pub fn brief_path(committee: &CommitteeId) -> String {
    format!("/v1/committees/{committee}/brief")
}

pub fn threads_path(committee: &CommitteeId) -> String {
    format!("/v1/committees/{committee}/threads")
}

/// `GET .../batch-context`: what a bridge re-checks a batch dispatch
/// against just before it delivers it ([`crate::BatchContext`]).
pub fn batch_context_path(committee: &CommitteeId) -> String {
    format!("/v1/committees/{committee}/batch-context")
}

/// Validate a queued delegation against the committee writer at handover.
pub fn delegation_path(committee: &CommitteeId, seq: Seq) -> String {
    format!("/v1/committees/{committee}/delegation?seq={seq}")
}

/// `GET .../seat-grants`: folded seat grants on a committee
/// ([`crate::seat_grant::SeatGrantsPage`]).
pub fn seat_grants_path(committee: &CommitteeId) -> String {
    format!("/v1/committees/{committee}/seat-grants")
}

pub fn presence_path(committee: &CommitteeId) -> String {
    format!("/v1/committees/{committee}/presence")
}

/// Takes the agent as [`CheckpointQuery`].
pub fn latest_checkpoint_path(committee: &CommitteeId) -> String {
    format!("/v1/committees/{committee}/checkpoints/latest")
}

pub fn docket_path(committee: &CommitteeId) -> String {
    format!("/v1/committees/{committee}/docket")
}

pub fn chair_path(committee: &CommitteeId) -> String {
    format!("/v1/committees/{committee}/chair")
}

pub fn committee_seat_path(committee: &CommitteeId) -> String {
    format!("/v1/committees/{committee}/seat")
}

pub fn committee_archive_path(committee: &CommitteeId) -> String {
    format!("/v1/committees/{committee}/archive")
}

pub fn committee_visibility_path(committee: &CommitteeId) -> String {
    format!("/v1/committees/{committee}/visibility")
}

pub fn committee_seat_policy_path(committee: &CommitteeId) -> String {
    format!("/v1/committees/{committee}/seat-policy")
}

/// `GET`/`PUT /v1/committees/{committee}/bot-seats`: a committee's external
/// bot seats ([`crate::ExternalBotSeat`]).
pub fn external_bot_seats_path(committee: &CommitteeId) -> String {
    format!("/v1/committees/{committee}/bot-seats")
}

pub fn secretaries_of_path(senator: &SenatorName) -> String {
    format!("{SECRETARIES_PATH}/{senator}")
}

pub fn secretary_session_path(principal: &SenatorName) -> String {
    format!("/v1/secretary-teams/{principal}/session")
}

pub fn child_path(name: &Name) -> String {
    format!("{CHILDREN_PATH}/{name}")
}

pub fn child_seats_path(name: &Name) -> String {
    format!("{CHILDREN_PATH}/{name}/seats")
}

/// The `/v1/me` response header that names the principal's kind, which
/// the body omits for a person. Senates up to v0.38.0 know team and
/// service principals but name no kind for any of them.
pub const PERSON_KIND_HEADER: &str = "x-senate-person-kind";

/// The principal kind a [`PERSON_KIND_HEADER`] value names. `None` where
/// the Senate names none: the kind is then unknown, not a person
/// ([`Me::person_kind`] still reads a person, for routing).
pub fn stated_person_kind(header: &str) -> Option<crate::PrincipalKind> {
    serde_json::from_value(serde_json::Value::String(header.trim().to_owned())).ok()
}

/// The [`PERSON_KIND_HEADER`] value for `kind`.
pub fn person_kind_header(kind: crate::PrincipalKind) -> String {
    match serde_json::to_value(kind) {
        Ok(serde_json::Value::String(name)) => name,
        _ => String::new(),
    }
}

#[test]
fn the_person_kind_header_round_trips() {
    use crate::PrincipalKind::{Person, Service, Team};
    for kind in [Person, Team, Service] {
        assert_eq!(stated_person_kind(&person_kind_header(kind)), Some(kind));
    }
    assert_eq!(person_kind_header(Service), "service");
    assert_eq!(stated_person_kind(""), None);
    assert_eq!(stated_person_kind("robot"), None);
}

#[test]
fn routes_preserve_the_wire_paths() -> Result<(), Box<dyn std::error::Error>> {
    let c = CommitteeId::new("refund-v2")?;
    for (actual, suffix) in [
        (events_path(&c), "events"),
        (stream_path(&c), "stream"),
        (cursor_path(&c, CURSOR_DELIVERED), "cursors/delivered"),
        (heartbeat_path(&c), "heartbeat"),
        (search_path(&c), "search"),
        (memory_path(&c), "memory"),
        (brief_path(&c), "brief"),
        (threads_path(&c), "threads"),
        (batch_context_path(&c), "batch-context"),
        (delegation_path(&c, Seq(9)), "delegation?seq=9"),
        (seat_grants_path(&c), "seat-grants"),
        (presence_path(&c), "presence"),
        (latest_checkpoint_path(&c), "checkpoints/latest"),
        (docket_path(&c), "docket"),
        (chair_path(&c), "chair"),
        (committee_seat_path(&c), "seat"),
        (committee_archive_path(&c), "archive"),
        (committee_visibility_path(&c), "visibility"),
        (committee_seat_policy_path(&c), "seat-policy"),
        (external_bot_seats_path(&c), "bot-seats"),
    ] {
        assert_eq!(actual, format!("/v1/committees/refund-v2/{suffix}"));
    }
    let senator: SenatorName = "alice".parse()?;
    assert_eq!(secretaries_of_path(&senator), "/v1/secretaries/alice");
    assert_eq!(
        secretary_session_path(&senator),
        "/v1/secretary-teams/alice/session"
    );
    let child = Name::new("team")?;
    assert_eq!(child_path(&child), "/v1/children/team");
    assert_eq!(child_seats_path(&child), "/v1/children/team/seats");
    Ok(())
}
