//! A persisted operation from 0.41.0, written before starting the new server.
use senate_core::{
    Address, Event, EventId, ExecutionAuthMode, ExecutionAuthPayload, Kind, NewEvent, meta,
    secretary_work::SecretaryGrant,
};
use senate_log::{LogError, LogStore};
use serde_json::json;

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
                meta::DELEGATION_BUDGET,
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
