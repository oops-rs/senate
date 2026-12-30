//! A persisted operation from 0.41.0, written before starting the new server.
use senate_core::{
    Address, CommitteeId, Event, EventId, ExecutionAuthMode, ExecutionAuthPayload, Kind, Name,
    NewEvent, SenatorName, meta,
};
use senate_log::{LogError, LogStore};
use serde_json::json;

/// A personal grant as 0.41.0 recorded it.
#[derive(serde::Serialize)]
pub struct SecretaryGrant {
    id: EventId,
    principal: Name,
    secretary: SenatorName,
    committee: CommitteeId,
    chair: SenatorName,
    expires_at: chrono::DateTime<chrono::Utc>,
    max_requests: u8,
    max_children: u8,
}

pub fn grant(
    principal: &Name,
    secretary: &SenatorName,
    committee: &CommitteeId,
    chair: &SenatorName,
) -> SecretaryGrant {
    SecretaryGrant {
        id: EventId::new(),
        principal: principal.clone(),
        secretary: secretary.clone(),
        committee: committee.clone(),
        chair: chair.clone(),
        expires_at: chrono::Utc::now() + chrono::TimeDelta::hours(1),
        max_requests: 1,
        max_children: 1,
    }
}

pub async fn seed(
    store: &dyn LogStore,
    grant: &SecretaryGrant,
    item: &EventId,
) -> Result<Event, LogError> {
    let operation = EventId::new();
    let batch = EventId::new();
    let auth = ExecutionAuthPayload {
        authorized_by: grant.principal.clone(),
        mode: ExecutionAuthMode::PersonalSecretary {
            secretary: grant.secretary.clone(),
            grant_id: grant.id.clone(),
            slot: 0,
        },
        note: None,
        target_event_id: None,
    };
    let root = store
        .append(
            NewEvent::new(
                grant.committee.clone(),
                Kind::Request,
                Address::senator(&grant.secretary),
                "review",
            )
            .to(Address::senator(&grant.chair))
            .with_meta(meta::EXECUTION_AUTH, auth.value())
            .with_meta(
                "delegation_budget",
                json!({"limit":grant.max_children,"expires_at":grant.expires_at}),
            ),
        )
        .await?
        .event;
    for (key, value) in [
        (
            format!("batch:{batch}"),
            json!({"id":batch,"lines":[grant],"confirmed_at":chrono::Utc::now(),"seen":{}}),
        ),
        (
            format!("line:{}", grant.id),
            json!({"batch":batch,"since":0,"line":{"state":"issued"}}),
        ),
        (
            format!("operation:{operation}"),
            json!({"operation":operation,"actor":grant.secretary,"item":item,"grant":grant.id,"slot":0}),
        ),
        (format!("slot:{}:0", grant.id), json!(operation)),
        (
            format!("root:{}:0", grant.id),
            json!({"seq":root.seq,"event":root.id}),
        ),
    ] {
        assert!(
            store
                .insert_registry(&format!("senate-personal:v1:{key}"), value)
                .await?
        );
    }
    Ok(root)
}
