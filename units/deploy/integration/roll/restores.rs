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
async fn a_health_command_that_answers_after_the_deadline_does_not_save_the_roll() {
    for (seconds, installed) in [(299, MAIN), (400, OLD)] {
        let (f, running) = memory().await;
        f.seed_builder().await;
        let p = f.tick().await;
        // The command alone may take longer than the roll.
        let limits = "command_health_seconds = 600\nhealth_seconds = 300";
        limits::write_limits(&f, limits);
        let mut local = Fake::new(false);
        local.answer = Some(Default::default());
        let [asked, answers] = local.answer.as_ref().unwrap();
        let (done, ()) = tokio::join!(
            async {
                tokio::join!(f.apply(&p, &local), async {
                    if installed == OLD {
                        f.answer("rules", "req.rules.set", json!({"changed":1}))
                            .await;
                    }
                })
                .0
            },
            async {
                asked.notified().await;
                tokio::time::advance(std::time::Duration::from_secs(seconds)).await;
                answers.notify_one();
            }
        );
        done.unwrap();
        let unit = f.report().await["units"]["builder"].clone();
        assert_eq!(unit["installed"], installed, "{seconds}");
        if installed == OLD {
            assert_eq!(unit["failed"][MAIN], "daemon verification failed");
        }
        running.stop().await.unwrap();
    }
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
