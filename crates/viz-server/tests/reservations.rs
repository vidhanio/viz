//! Reservation queue ordering against the live workspace owner.

use std::{collections::BTreeMap, time::Duration};

use viz_server::test_util::Sim;

/// A waiting caller is served only once the holder releases, a failing caller
/// is refused meanwhile, and a waiter that gave up does not keep the path from
/// the next one.
#[tokio::test]
async fn waiters_take_over_in_order_once_the_holder_releases() {
    let dir = tempfile::tempdir().expect("temp dir");
    let sim = Sim::open(dir.path(), BTreeMap::new()).await;
    let path = dir.path().join("reserved");
    let held = sim
        .try_reserve(&path)
        .await
        .expect("the first reservation is granted");

    assert!(
        sim.try_reserve(&path)
            .await
            .expect_err("a held path is busy")
            .is_busy()
    );
    let abandoned = tokio::time::timeout(Duration::from_millis(20), sim.reserve(&path)).await;
    assert!(abandoned.is_err(), "a waiter is not served while held");

    let waiting = tokio::spawn({
        let sim = sim.clone();
        let path = path.clone();
        async move { sim.reserve(&path).await }
    });
    tokio::task::yield_now().await;
    assert!(!waiting.is_finished());
    drop(held);
    let next = waiting
        .await
        .expect("the waiter joins")
        .expect("the waiter is served after release");
    assert!(
        sim.try_reserve(&path)
            .await
            .expect_err("a held path is busy")
            .is_busy()
    );
    drop(next);
    sim.try_reserve(&path)
        .await
        .expect("a released path is free");
    sim.shutdown().await;
}
