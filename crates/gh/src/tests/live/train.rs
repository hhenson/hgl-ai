use super::*;
use crate::train;

/// A second reader cannot overwrite a decision made from the same revision, even if it
/// later obtains the lock. A crashed writer's recorded intent remains visible on restart.
#[tokio::test]
async fn train_state_survives_restart_and_rejects_stale_writers() {
    let Some(h) = hub() else { return };
    let (a, b) = (bus(&h).await, bus(&h).await);
    let lock = LandLock::acquire(&a, "alpha", "one", Duration::ZERO)
        .await
        .unwrap();
    let mut first = train::read(&a, "alpha").await.unwrap();
    let mut stale = train::read(&b, "alpha").await.unwrap();
    first.train.pending = Some(train::Pending {
        op: train::Operation::Merge,
        pr: 7,
        from: "a".repeat(40),
        to: "b".repeat(40),
    });
    train::write(&a, "alpha", &lock, &mut first).await.unwrap();
    assert!(matches!(
        LandLock::acquire(&b, "alpha", "two", Duration::ZERO).await,
        Err(Error::Locked(_))
    ));
    lock.release().await;
    let lock = LandLock::acquire(&b, "alpha", "two", Duration::ZERO)
        .await
        .unwrap();
    assert!(train::write(&b, "alpha", &lock, &mut stale).await.is_err());
    let resumed = train::read(&b, "alpha").await.unwrap();
    assert_eq!(resumed.train.pending, first.train.pending);
    lock.release().await;
}

#[tokio::test]
async fn dropping_a_car_marks_only_following_cars_and_refuses_pending() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let lock = LandLock::acquire(&b, "alpha", "setup", Duration::ZERO)
        .await
        .unwrap();
    let mut snapshot = train::read(&b, "alpha").await.unwrap();
    for pr in 1..=3 {
        snapshot.train.cars.push(train::Car {
            pr,
            own: "a".repeat(40),
            head: "b".repeat(40),
            ready_at: "20261129T000000Z".into(),
            ahead: None,
            merge: None,
            asked: None,
            review_asked: None,
            rebuild: false,
        });
    }
    snapshot.train.pending = Some(train::Pending {
        op: train::Operation::Reset,
        pr: 2,
        from: "b".repeat(40),
        to: "a".repeat(40),
    });
    train::write(&b, "alpha", &lock, &mut snapshot)
        .await
        .unwrap();
    lock.release().await;
    assert!(train::drop_car(&b, "alpha", 2, false).await.is_err());
    let lock = LandLock::acquire(&b, "alpha", "setup", Duration::ZERO)
        .await
        .unwrap();
    let mut snapshot = train::read(&b, "alpha").await.unwrap();
    snapshot.train.pending = None;
    train::write(&b, "alpha", &lock, &mut snapshot)
        .await
        .unwrap();
    lock.release().await;
    assert!(train::drop_car(&b, "alpha", 2, true).await.unwrap());
    assert_eq!(train::read(&b, "alpha").await.unwrap().train.cars.len(), 3);
    assert!(train::drop_car(&b, "alpha", 2, false).await.unwrap());
    let saved = train::read(&b, "alpha").await.unwrap().train;
    assert_eq!(
        saved
            .cars
            .iter()
            .map(|c| (c.pr, c.rebuild))
            .collect::<Vec<_>>(),
        [(1, false), (3, true)]
    );
    assert_eq!(saved.left[0].pr, 2);
}
