#[cfg(all(test, feature = "integration"))]
mod tests {
    use super::*;
    use crate::{cut::Cut, examples::Examples};
    use hgl_ai_kit::testing::player::Player;
    use std::path::{Path, PathBuf};

    const PROGRESS: &str = "evt.tester.progress";

    /// A run with three events of progress that were not sent yet.
    struct Run {
        p: Player,
        hub: Arc<Cut>,
        over: tokio::sync::watch::Sender<bool>,
        dir: tempfile::TempDir,
    }

    fn host_file(dir: &Path, wait: u32) -> PathBuf {
        let path = dir.join("host.toml");
        let text = format!("[tester]\nhost='test-a'\nroot={dir:?}\nprogress_wait_seconds={wait}\n");
        std::fs::write(&path, text).unwrap();
        path
    }

    impl Run {
        fn new(wait: u32, over: bool) -> (Self, impl Future<Output = ()>) {
            let e = Examples::new();
            let p = Player::new(&e.roots()).unwrap();
            let (good, _) = p.contracts.examples("doc.tester.run.v2").unwrap();
            let run = good.into_iter().next().unwrap().value;
            let hub = Cut::new(p.connect("tester"));
            let (send, queued) = watch::channel(Changes::default());
            for left in (0..3).rev() {
                let suite = Some("unit".into());
                let (passed, failed) = (0, 0);
                let change = Change {
                    passed,
                    failed,
                    left,
                    suite,
                };
                enqueue(&send, change, true);
            }
            drop(send);
            let (over, stop) = tokio::sync::watch::channel(over);
            let dir = tempfile::tempdir().unwrap();
            let path = host_file(dir.path(), wait);
            let mut cfg: lane::Settings = hgl_ai_kit::settings::load_from(&path, "tester").unwrap();
            cfg.host_file = Some(path);
            let lane = Arc::new(Lane::new(cfg).unwrap());
            let telling = tell(hub.clone(), run, queued, stop, lane);
            (Self { p, hub, over, dir }, telling)
        }
        fn sent(&self) -> usize {
            let stored = self.p.hub.stored();
            let sent = stored.iter().filter_map(|m| m.decode().ok());
            sent.filter(|m| m.env.kind == PROGRESS).count()
        }
    }

    #[tokio::test]
    async fn progress_left_at_the_end_is_sent_unless_the_hub_refuses_it() {
        let (run, telling) = Run::new(0, true);
        telling.await;
        assert_eq!(run.sent(), 3);
        // One attempt each, and none after the first that fails.
        let (run, telling) = Run::new(5, true);
        run.p.hub.cut(PROGRESS, 0);
        telling.await;
        assert_eq!(run.sent(), 0);
    }

    #[tokio::test]
    async fn a_hub_that_never_answers_holds_an_ended_run_for_the_set_wait() {
        let (run, telling) = Run::new(5, true);
        run.hub.stall_publish(PROGRESS);
        tokio::pin!(telling);
        tokio::select! {
            biased;
            _ = &mut telling => panic!("dropped before its wait"),
            _ = run.hub.publish_stalled.notified() => {}
        }
        run.p.clock.advance(chrono::Duration::seconds(4));
        assert!(futures::poll!(&mut telling).is_pending());
        run.p.clock.advance(chrono::Duration::seconds(1));
        telling.await;
        assert_eq!(run.sent(), 0);
    }

    #[tokio::test]
    async fn the_wait_is_the_one_in_force_when_the_program_ends() {
        let (run, telling) = Run::new(600, false);
        run.hub.stall_publish(PROGRESS);
        tokio::pin!(telling);
        assert!(futures::poll!(&mut telling).is_pending());
        host_file(run.dir.path(), 5);
        run.over.send_replace(true);
        assert!(futures::poll!(&mut telling).is_pending());
        run.p.clock.advance(chrono::Duration::seconds(5));
        assert!(futures::poll!(&mut telling).is_ready());
        assert_eq!(run.sent(), 0);
    }
}
