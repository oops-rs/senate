//! Crash cuts at the external handoff, with only the host's durable state
//! surviving a SQLite reopen. Neither experimental ordering ships.
use super::*;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Order {
    Current,
    Offered,
    AckFirst,
}

async fn crash_cut(order: Order, transport_took: bool, restart: bool) {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite:{}", dir.path().join("cut.db").display());
    let agents = [path(SECRETARY)];
    let (reply, key, sent) = {
        let rig = open(sins::storage::connect(&url).await.unwrap(), on()).await;
        rig.prepare().await;
        let grant = line("alpha", 2, 0);
        rig.desk.issue(batch([grant.clone()])).await.unwrap();
        let root = rig
            .desk
            .dispatch(&agents[0], intent(&grant, "review"), Arc::new(Allow))
            .await
            .unwrap();
        rig.change(&root, Kind::Answer, None).await;
        let reply = rig.desk.replies(&agents).await.unwrap().remove(0);
        let sent = rig.desk.dispatched().await.unwrap();
        let key = format!("test:offered:{}:{}", reply.committee, reply.seq);
        let delivery = rig
            .desk
            .claim_reply(&reply, Some(&at("office")))
            .await
            .unwrap()
            .unwrap();
        if order == Order::Offered {
            assert!(
                rig.store
                    .insert_registry(&key, serde_json::json!(true))
                    .await
                    .unwrap()
            );
        }
        if order == Order::AckFirst {
            delivery.acknowledge().await.unwrap();
        } else if transport_took {
            // Review 04513f86: reject the insert before it takes effect.
            rig.store.refuse_ack.store(true, Ordering::SeqCst);
            assert!(delivery.acknowledge().await.is_err());
            if !restart {
                // The live desk must retry only its write, never the handoff.
                assert!(rig.desk.replies(&agents).await.unwrap().is_empty());
                assert!(rig.desk.claim_reply(&reply, None).await.unwrap().is_none());
            }
        } else {
            drop(delivery);
        }
        // Same durable bytes at both cuts. Only the external recipient
        // knows whether the old process reached the handoff.
        rig.running.shutdown().await.unwrap();
        rig.store.inner.close().await.unwrap();
        (reply, key, sent)
    };
    let rig = open(
        sins::storage::connect(&url).await.unwrap(),
        PersonalPolicy::default(),
    )
    .await;
    let pending = rig.desk.replies(&agents).await.unwrap();
    let label = if rig.store.registry_value(&key).await.unwrap().is_some() {
        "may be a repeat"
    } else {
        "ordinary"
    };
    let total = usize::from(transport_took) + pending.len();
    println!(
        "{order:?} first_took={transport_took} restart_before_repair={restart} after_restart={} total={total} label={label}",
        pending.len()
    );
    if order == Order::AckFirst || !restart {
        assert!(pending.is_empty());
        assert_eq!(total, usize::from(transport_took));
    } else {
        assert_eq!(pending, std::slice::from_ref(&reply));
        assert_eq!(label == "may be a repeat", order == Order::Offered);
        assert_eq!(total, if transport_took { 2 } else { 1 });
        rig.desk
            .claim_reply(&reply, None)
            .await
            .unwrap()
            .unwrap()
            .acknowledge()
            .await
            .unwrap();
        assert!(rig.desk.replies(&agents).await.unwrap().is_empty());
    }
    assert_eq!(sent.len(), 1);
    assert_eq!(rig.desk.dispatched().await.unwrap(), sent);
    let receipt = rig.desk.receipts().await.unwrap().remove(0);
    assert_eq!((receipt.bound, receipt.submitted), (1, 1));
    assert_eq!(rig.roots(&reply.committee).await.len(), 1);
}

#[tokio::test]
async fn failed_ack_with_live_desk_repairs_without_replay_even_after_later_restart() {
    crash_cut(Order::Current, true, false).await;
}

#[tokio::test]
async fn crash_before_handoff_loses_nothing() {
    crash_cut(Order::Current, false, true).await;
}

#[tokio::test]
async fn review_failed_ack_then_restart_replays_pointer_without_second_dispatch() {
    crash_cut(Order::Current, true, true).await;
}

#[tokio::test]
async fn offered_warns_even_when_transport_never_took_it() {
    crash_cut(Order::Offered, false, true).await;
    crash_cut(Order::Offered, true, true).await;
}

#[tokio::test]
async fn acknowledging_before_handoff_can_lose_the_only_copy() {
    crash_cut(Order::AckFirst, false, true).await;
    crash_cut(Order::AckFirst, true, true).await;
}

#[tokio::test]
async fn first_disabled_poll_discovers_history_once() {
    let rig = open(Arc::new(MemoryStore::new()), PersonalPolicy::default()).await;
    let agents = [path(SECRETARY)];
    let before = rig.store.reads.load(Ordering::SeqCst);
    for _ in 0..10 {
        assert!(rig.desk.replies(&agents).await.unwrap().is_empty());
        assert_eq!(rig.store.reads.load(Ordering::SeqCst) - before, 1);
    }
}
