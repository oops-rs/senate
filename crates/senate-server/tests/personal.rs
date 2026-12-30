//! What earlier versions left with the local person's desk.
#[path = "support/common.rs"]
mod common;
use common::*;
use senate_core::{EventId, personal::PersonalDesk};
use senate_log::{LogStore, MemoryStore};
use senate_server::{Server, ServerConfig};
use serde_json::json;
use std::sync::Arc;

#[tokio::test]
async fn an_old_result_is_told_only_to_where_the_goal_came_from()
-> Result<(), Box<dyn std::error::Error>> {
    let store = Arc::new(MemoryStore::new());
    let mut r = roster();
    r.speaker = Some(path("alice").into());
    r.agents = vec![seated("codex-secretary", "alice")];
    let running = Server::builder(ServerConfig::new(r, tokens()), store.clone())
        .local_person(name("alice"))
        .managed_owner(name("alice"))
        .start()
        .await?;
    let desk = running
        .local_bridge
        .as_ref()
        .and_then(|b| b.personal())
        .ok_or("missing desk")?;
    let mut source = senate_core::handover::HandoverSource {
        machine: "laptop".into(),
        name: "editor".into(),
    };
    let scope = serde_json::to_value((store.epoch().await?, name("alice"), &source, "ticket"))?;
    let op = senate_core::derived_ids::derived_event_id(&["handover", &scope.to_string()]);
    let record = json!({
        "operation": op,
        "batch": EventId::new(),
        "handover": {
            "source": source,
            "goal": "private",
            "secretary": path("codex-secretary"),
            "key": "ticket",
            "digest": "digest",
        },
        "accepting": false,
        "statuses": [],
    });
    let key = format!("senate-personal:v1:handover:{op}");
    assert!(store.insert_registry(&key, record).await?);
    let result = desk
        .handover_result(source.clone(), "ticket".into())
        .await?;
    assert_eq!(result.receipt.operation, op);
    assert!(!serde_json::to_string(&result)?.contains("private"));
    source.machine = "other".into();
    assert!(desk.handover_result(source, "ticket".into()).await.is_err());
    running.shutdown().await?;
    Ok(())
}
