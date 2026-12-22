//! Gateway-specific idempotency keys alongside the shared event identities.
use crate::surface::Card;
use sha2::{Digest, Sha256};
pub use sins::derived_ids::*;

/// 16 hex digits of the SHA-256 of `card`'s JSON.
pub fn card_hash(card: &Card) -> String {
    let bytes = serde_json::to_vec(card).unwrap_or_default();
    hex::encode(Sha256::digest(&bytes))[..16].to_owned()
}

#[test]
fn card_hash_preserves_the_gateway_wire_digest() {
    let card = Card {
        title: "iOS".into(),
        state: crate::StatusState::Processing,
        markdown: "ready".into(),
        steps: Vec::new(),
        links: Vec::new(),
    };
    assert_eq!(card_hash(&card), "74800eb0fc5d12ce");
}

/// Stable across retries. Keep the destination and payload in the append
/// receipt so changing either conflicts. Qualify principals by actor kind.
pub fn operation_event_id(
    senate: &str,
    epoch: &str,
    principal: &str,
    session: Option<&str>,
    source: &crate::CommitteeId,
    operation: &str,
    key: &str,
) -> crate::EventId {
    let scope = serde_json::to_string(&(senate, epoch, principal, session, source, operation, key))
        .expect("operation scope consists of strings");
    derived_event_id(&["senate-operation-v1", &scope])
}

#[test]
fn keyed_work_scope_and_boundaries() {
    let c = crate::CommitteeId::new("source").expect("valid committee");
    let other = crate::CommitteeId::new("other").expect("valid committee");
    let base = operation_event_id("one", "e", "a", None, &c, "work", "k");
    assert_eq!(
        base,
        operation_event_id("one", "e", "a", None, &c, "work", "k")
    );
    for different in [
        operation_event_id("two", "e", "a", None, &c, "work", "k"),
        operation_event_id("one", "e2", "a", None, &c, "work", "k"),
        operation_event_id("one", "e", "b", None, &c, "work", "k"),
        operation_event_id("one", "e", "a", Some("s"), &c, "work", "k"),
        operation_event_id("one", "e", "a", None, &other, "work", "k"),
        operation_event_id("one", "e", "a", None, &c, "handover", "k"),
        operation_event_id("one", "e", "a", None, &c, "work", "k2"),
    ] {
        assert_ne!(base, different);
    }
}

/// Shared limit for caller-supplied operation keys. Count Unicode scalar
/// values, not UTF-8 bytes. Never trim or normalize a key before hashing it.
pub fn valid_operation_key(key: &str) -> bool {
    key.chars().take(129).count() <= 128
        && !key.trim().is_empty()
        && !key.chars().any(char::is_control)
}

#[test]
fn operation_key_limits() {
    assert!(valid_operation_key("a"));
    assert!(valid_operation_key(&"界".repeat(128)));
    for bad in ["", " ", "a\n", "\u{7f}", "a\u{85}", &"界".repeat(129)] {
        assert!(!valid_operation_key(bad));
    }
}
