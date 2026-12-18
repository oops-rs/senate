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
