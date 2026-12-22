//! Pre-upgrade registry records remain readable and revocable.
#[path = "support/common.rs"]
mod common;
use chrono::{TimeDelta, Utc};
use common::*;
use senate_core::{
    EventId,
    personal::{PersonalDesk, Standing},
    secretary_work::SecretaryGrant,
};
use senate_log::{LogStore, MemoryStore};
use senate_server::{Server, ServerConfig};
use serde_json::json;
use std::sync::Arc;

#[tokio::test]
async fn legacy_grant_can_be_listed_and_revoked() -> Result<(), Box<dyn std::error::Error>> {
    let store = Arc::new(MemoryStore::new());
    let batch = EventId::new();
    let g = SecretaryGrant {
        id: EventId::new(),
        principal: name("alice"),
        secretary: path("codex-secretary"),
        committee: committee(),
        chair: path("lead"),
        expires_at: Utc::now() + TimeDelta::hours(1),
        max_requests: 2,
        max_children: 3,
    };
    let key = format!("personal-grants:{}", g.secretary);
    for (k, v) in [
        (format!("personal-id:{}", g.id), json!(g.secretary)),
        (key.clone(), json!([g])),
        (
            format!("senate-personal:v1:batch:{batch}"),
            json!({"id":batch,"lines":[g],"confirmed_at":Utc::now(),"seen":{}}),
        ),
        (
            format!("senate-personal:v1:line:{}", g.id),
            json!({"batch":batch,"since":0,"line":{"state":"issued"}}),
        ),
    ] {
        assert!(store.insert_registry(&k, v).await?);
    }
    let mut r = roster();
    r.speaker = Some(path("alice").into());
    r.agents = ["codex-secretary", "lead"]
        .map(|a| seated(a, "alice"))
        .into();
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
    assert_eq!(desk.receipts().await?[0].grant, g);
    assert_eq!(desk.revoke(&g.id).await?.standing, Standing::Revoked);
    assert_eq!(desk.receipts().await?[0].standing, Standing::Revoked);
    assert_eq!(store.registry_value(&key).await?, None);
    // An old result remains private to its original source even after revocation.
    let mut source = senate_core::handover::HandoverSource {
        machine: "laptop".into(),
        name: "editor".into(),
    };
    let scope = serde_json::to_value((store.epoch().await?, name("alice"), &source, "ticket"))?;
    let op = senate_core::derived_ids::derived_event_id(&["handover", &scope.to_string()]);
    store.insert_registry(&format!("senate-personal:v1:handover:{op}"),json!({"operation":op,"batch":batch,"handover":{"source":source,"goal":"private","secretary":g.secretary,"key":"ticket","digest":"digest"},"accepting":false,"statuses":[]})).await?;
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

#[path = "support/legacy_work.rs"]
mod legacy_work;

#[tokio::test]
async fn interrupted_legacy_revoke_republishes_once() -> Result<(), Box<dyn std::error::Error>> {
    let store = Arc::new(MemoryStore::new());
    let grant = SecretaryGrant {
        id: EventId::new(),
        principal: name("alice"),
        secretary: path("codex-secretary"),
        committee: committee(),
        chair: path("lead"),
        expires_at: Utc::now() + TimeDelta::hours(1),
        max_requests: 1,
        max_children: 1,
    };
    let root = legacy_work::seed(store.as_ref(), &grant, &EventId::new()).await?;
    // The grant has already been removed, but the per-root notice has not been published.
    let key = format!("senate-personal:v1:line:{}", grant.id);
    let mut line = store.registry_value(&key).await?.unwrap();
    line["line"] = json!({"state":"revoking"});
    store.put_registry(&key, Some(line)).await?;
    for _ in 0..2 {
        let mut r = roster();
        r.speaker = Some(path("alice").into());
        r.agents = ["codex-secretary", "lead"]
            .map(|a| seated(a, "alice"))
            .into();
        let running = Server::builder(ServerConfig::new(r, tokens()), store.clone())
            .with_administration(senate_server::Administration::ServicesAndGovernance)
            .local_person(name("alice"))
            .managed_owner(name("alice"))
            .start()
            .await?;
        let desk = running
            .local_bridge
            .as_ref()
            .and_then(|b| b.personal())
            .ok_or("missing desk")?;
        assert_eq!(desk.revoke(&grant.id).await?.standing, Standing::Revoked);
        let events = running
            .admin()
            .unwrap()
            .thread(&committee(), root.seq)
            .await?;
        assert_eq!(
            events
                .iter()
                .filter(
                    |e| e.meta.get(senate_core::meta::DELEGATION_REVOKED) == Some(&json!(root.id))
                )
                .count(),
            1
        );
        running.shutdown().await?;
    }
    Ok(())
}
