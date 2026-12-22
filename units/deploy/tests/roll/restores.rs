//! The helper refuses to put the service back after a roll-back.
use super::*;

async fn unit(f: &Fleet) -> Value {
    f.report().await["units"]["builder"].clone()
}

#[tokio::test(start_paused = true)]
async fn a_service_that_is_put_back_late_ends_the_roll_back() {
    let (f, running) = memory().await;
    f.seed().await;
    let p = f.tick().await;
    let local = Fake::new(true);
    *local.unsettled.lock().unwrap() = 2;
    for _ in 0..2 {
        f.apply(&p, &local).await.unwrap();
        assert_eq!(unit(&f).await["state"], "rolling_back");
    }
    let ((), _) = tokio::join!(
        async { f.apply(&p, &local).await.unwrap() },
        f.answer("rules", "req.rules.set", json!({"changed":1}))
    );
    let unit = unit(&f).await;
    assert_eq!(unit["state"], "idle");
    assert_eq!(unit["build"], BASE);
    assert_eq!(unit["prior_build"], BUILD);
    assert_eq!(unit["failed"][MAIN], "daemon verification failed");
    assert_eq!(
        *local.calls.lock().unwrap(),
        ["check", "install", "health", "rollback", "health"]
    );
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_service_that_cannot_be_put_back_stops_with_a_reason() {
    let (f, running) = memory().await;
    f.seed().await;
    let p = f.tick().await;
    let local = Fake::new(true);
    *local.unsettled.lock().unwrap() = usize::MAX;
    f.apply(&p, &local).await.unwrap();
    assert_eq!(unit(&f).await["state"], "rolling_back");
    let clock = &f.memory.as_ref().unwrap().1;
    clock.advance(chrono::Duration::seconds(300));
    // The agent never ends with an error, so nothing starts it again.
    for _ in 0..3 {
        f.apply(&p, &local).await.unwrap();
        let unit = unit(&f).await;
        assert_eq!(unit["state"], "broken");
        assert_eq!(unit["installed"], OLD);
        let why = "cannot restore the service on the previous version";
        assert_eq!(unit["reason"], why);
    }
    let left = usize::MAX - *local.unsettled.lock().unwrap();
    assert_eq!(left, 2, "asked once more at the limit");
    assert!(f.tick().await.blocked.unwrap().contains("broken"));
    running.stop().await.unwrap();
}
