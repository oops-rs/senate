#![cfg(feature = "http")]
use senate_core::{Name, Principal, RosterConfig};
use senate_log::MemoryStore;
use senate_server::{Administration, Server, ServerConfig};
use std::sync::Arc;
fn config() -> ServerConfig {
    ServerConfig::new(
        RosterConfig {
            principals: vec![Principal::new(Name::new("alice").expect("fixture handle"))],
            ..Default::default()
        },
        vec![],
    )
}
#[tokio::test]
async fn ordinary_listener_has_no_admin_and_host_must_opt_in()
-> Result<(), Box<dyn std::error::Error>> {
    let normal = Server::start(config(), Arc::new(MemoryStore::new())).await?;
    assert!(normal.admin().is_none());
    normal.shutdown().await?;
    let server = Server::builder(config(), Arc::new(MemoryStore::new()))
        .with_administration(Administration::Services)
        .start()
        .await?;
    let admin = server.admin().ok_or("missing service grant")?.clone();
    assert!(admin.restrict(Administration::Governance).is_err());
    assert!(admin.set_principals(vec![]).await.is_err());
    assert!(admin.epoch().await.is_ok());
    server.shutdown().await?;
    assert!(admin.epoch().await.is_err());
    Ok(())
}
