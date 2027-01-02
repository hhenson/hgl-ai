//! Each operation has its own budget. Unrelated traffic cannot mask a stuck call.
use super::*;
use tokio::time::Instant;

#[derive(Clone, Copy)]
pub(super) struct Recovery {
    first: Duration,
    cap: Duration,
    pub limit: Duration,
    pub serial_wait: Duration,
    pub progress: Duration,
}

impl Recovery {
    pub fn read(file: Option<PathBuf>) -> Self {
        // Each key is a literal at its reader, where the settings inventory finds it.
        let seconds = |mut setting: Every| {
            if let Some(why) = setting.reread() {
                tracing::warn!(%why, "hub recovery");
            }
            Duration::from_secs(setting.secs)
        };
        // Stay well within the layout's one-day duplicate window.
        let limit = seconds(Every::new(file.clone(), "hub_away", 60, 3600));
        let cap = seconds(Every::new(file.clone(), "hub_retry_max", 8, 60)).min(limit / 2);
        let first = seconds(Every::new(file.clone(), "hub_retry", 1, 60)).min(cap);
        // Applied only with strict creation. A legacy durable keeps its wait.
        let most = ACK_WAIT.as_secs();
        let serial_wait = seconds(Every::new(file.clone(), "serial_ack_wait", most, most));
        let progress = seconds(Every::new(file, "serial_progress", 5, 100)).min(serial_wait / 3);
        Self {
            first,
            cap,
            limit,
            serial_wait,
            progress,
        }
    }

    /// Only a strict create may use a short wait. On conflict the normal
    /// create/update path always offers the legacy wait, even on a retry.
    pub fn serial(self, config: &pull::Config) -> Option<pull::Config> {
        if config.max_ack_pending != 1 || self.serial_wait == ACK_WAIT {
            return None;
        }
        let mut short = config.clone();
        short.ack_wait = self.serial_wait;
        Some(short)
    }

    pub fn begin(self) -> Backoff {
        Backoff {
            start: Instant::now(),
            pause: self.first,
            settings: self,
            retried: false,
            through: 0,
        }
    }

    pub async fn run<T, F: Future<Output = Result<T>>>(
        self,
        url: &str,
        what: &str,
        mut call: impl FnMut() -> F,
    ) -> Result<T> {
        let mut backoff = self.begin();
        loop {
            match backoff.attempt(url, what, call()).await {
                Err(e @ HubError::Unreachable { .. }) => backoff.wait(what, e).await?,
                result => {
                    backoff.answered(what);
                    return result;
                }
            }
        }
    }
}

pub(super) struct Backoff {
    start: Instant,
    pause: Duration,
    settings: Recovery,
    retried: bool,
    through: u64,
}

impl Backoff {
    pub fn deadline(&self) -> Instant {
        self.start + self.settings.limit
    }

    // Split the first window around the retry pause. After a failure,
    // including a reopen, only the unspent part of the deadline remains.
    pub fn pull_window(&self) -> Duration {
        if self.retried {
            self.deadline().saturating_duration_since(Instant::now())
        } else {
            self.settings.limit.saturating_sub(self.pause) / 2
        }
    }

    pub fn expired(&self, url: &str, what: &str) -> HubError {
        let elapsed = self.start.elapsed();
        tracing::error!(what, ?elapsed, "hub unanswered, giving up");
        HubError::Unreachable {
            url: url.to_owned(),
            reason: format!("{what}: no answer within {elapsed:?}"),
        }
    }

    pub async fn attempt<T>(
        &mut self,
        url: &str,
        what: &str,
        call: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        if !self.retried {
            self.start = Instant::now();
        }
        if Instant::now() >= self.deadline() {
            return Err(self.expired(url, what));
        }
        tokio::time::timeout_at(self.deadline(), call)
            .await
            .map_err(|_| self.expired(url, what))?
    }

    // A reopened reader may have to repeat every batch before the failed
    // one. Bound each replay independently and charge only failed replays
    // to the outstanding outage. None is the open, never a replayed batch.
    pub async fn scan_attempt<T>(
        &mut self,
        url: &str,
        what: &str,
        after: Option<u64>,
        call: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        if !self.retried || after.is_none_or(|seq| seq >= self.through) {
            return self.attempt(url, what, call).await;
        }
        let started = Instant::now();
        let result = self.settings.begin().attempt(url, what, call).await;
        if result.is_ok() {
            self.start += started.elapsed();
        }
        result
    }

    pub fn progressed(&mut self, what: &str, through: u64) {
        if through > self.through {
            self.answered(what);
            self.through = through;
        }
    }

    pub fn answered(&mut self, what: &str) {
        if self.retried {
            tracing::info!(what, elapsed = ?self.start.elapsed(), "hub answered after retry");
        }
        *self = self.settings.begin();
    }

    pub async fn wait(&mut self, what: &str, error: HubError) -> Result<()> {
        let HubError::Unreachable { reason, .. } = &error else {
            return Err(error);
        };
        self.retried = true;
        let elapsed = self.start.elapsed();
        let pause = self.pause.min(self.settings.limit.saturating_sub(elapsed));
        if !pause.is_zero() {
            tracing::warn!(what, %reason, ?elapsed, ?pause, "hub unanswered, waiting to retry");
            tokio::time::sleep(pause).await;
        }
        if self.start.elapsed() >= self.settings.limit {
            tracing::error!(what, %reason, elapsed = ?self.start.elapsed(), "hub unanswered, giving up");
            return Err(error);
        }
        self.pause = (self.pause * 2).min(self.settings.cap);
        Ok(())
    }
}

/// Owned only by the delivery. Dropping or superseding it stops renewals.
pub(super) struct Renewal(tokio::task::JoinHandle<()>);

impl Renewal {
    pub fn start<F>(every: Duration, mut extend: impl FnMut() -> F + Send + 'static) -> Self
    where
        F: Future<Output = Result<()>> + Send,
    {
        let first = Instant::now() + every;
        Self(tokio::spawn(async move {
            let mut ticks = tokio::time::interval_at(first, every);
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticks.tick().await;
                if let Err(e) = extend().await {
                    tracing::warn!(%e, ?every, "extending delivery failed, retrying next tick");
                }
            }
        }))
    }

    pub fn stop(&self) {
        self.0.abort();
    }
}

impl Drop for Renewal {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Poll once at the call site so issuing a pull keeps its ordering with
/// subsequent hub calls. After that the runtime drives that one answer,
/// including its conversion to a renewable delivery. No read ahead.
pub(super) fn driven<T: Send + 'static>(input: BoxStream<'static, T>) -> BoxStream<'static, T> {
    futures::stream::unfold(input, |mut input| async move {
        if let std::task::Poll::Ready(item) = futures::poll!(input.next()) {
            return item.map(|item| (item, input));
        }
        let slot = Arc::new(Mutex::new(Some(Slot { input, item: None })));
        let worker = slot.clone();
        let mut task = tokio::spawn(std::future::poll_fn(move |cx| {
            let mut locked = worker.lock().unwrap();
            if let Some(slot) = locked.as_mut() {
                slot.item = std::task::ready!(slot.input.poll_next_unpin(cx));
            }
            std::task::Poll::Ready(())
        }));
        let pending = Pending {
            slot,
            task: task.abort_handle(),
        };
        (&mut task).await.expect("driving a hub pull");
        let Slot { input, item } = pending.slot.lock().unwrap().take().unwrap();
        item.map(|item| (item, input))
    })
    .boxed()
}

struct Slot<T> {
    input: BoxStream<'static, T>,
    item: Option<T>,
}

struct Pending<T> {
    slot: Arc<Mutex<Option<Slot<T>>>>,
    task: tokio::task::AbortHandle,
}

impl<T> Drop for Pending<T> {
    fn drop(&mut self) {
        // Drop in the reader's task. Its Returns scope must see both an
        // outstanding pull and a received but as yet unread delivery.
        self.task.abort();
        drop(self.slot.lock().unwrap().take());
    }
}

pub(super) fn serial_deliveries<T, U, F, Fut>(
    input: BoxStream<'static, Result<T>>,
    policy: Recovery,
    progress: impl Fn(&T) -> F + Send + 'static,
    deliver: impl Fn(T, Renewal) -> Result<U> + Send + 'static,
) -> BoxStream<'static, Result<U>>
where
    T: Send + 'static,
    U: Send + 'static,
    F: FnMut() -> Fut + Send + 'static,
    Fut: Future<Output = Result<()>> + Send,
{
    driven(
        input
            .map(move |result| {
                result.and_then(|msg| {
                    let renewal = Renewal::start(policy.progress, progress(&msg));
                    deliver(msg, renewal)
                })
            })
            .boxed(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::ready;
    use tokio::time::advance;

    #[test]
    fn settings_bound_the_pauses_and_leave_room_for_progress() {
        let dir = crate::testing::hub_process::OwnedDir::new("kit-recovery").unwrap();
        let file = dir.path().join("host.toml");
        std::fs::write(
            &file,
            r#"[kit]
hub_retry = "2s"
hub_retry_max = "10s"
hub_away = "12s"
serial_ack_wait = "9s"
serial_progress = "8s"
"#,
        )
        .unwrap();
        let r = Recovery::read(Some(file));
        assert_eq!(
            [r.first, r.cap, r.limit, r.serial_wait, r.progress].map(|d| d.as_secs()),
            [2, 6, 12, 9, 3]
        );
    }

    #[test]
    fn recovery_settings_are_inventoried_as_literal_every_readers() {
        let keys = [
            "hub_away",
            "hub_retry",
            "hub_retry_max",
            "serial_ack_wait",
            "serial_progress",
        ];
        let rows: BTreeSet<&str> = include_str!("../../../settings.tsv")
            .lines()
            .filter_map(|line| {
                let cols: Vec<_> = line.split('\t').collect();
                (cols.len() == 7 && cols[0] == "kit" && cols[6] == "kit/hub/nats/recovery:Every")
                    .then_some(cols[1])
            })
            .collect();
        let source = include_str!("recovery.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        let literal_keys: BTreeSet<&str> = source
            .split("Every::new(")
            .skip(1)
            .filter_map(|call| {
                call.split(',')
                    .nth(1)
                    .map(str::trim)
                    .and_then(|arg| arg.strip_prefix('"')?.strip_suffix('"'))
            })
            .collect();
        for key in keys {
            assert!(rows.contains(key), "{key} missing from kit/settings.tsv");
            assert!(
                literal_keys.contains(key),
                "{key} is not passed as a literal to Every::new in recovery.rs"
            );
        }
    }

    fn unanswered() -> HubError {
        HubError::Unreachable {
            url: "hub".into(),
            reason: "answer lost".into(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_lost_publish_answer_retries_the_same_id() {
        let start = Instant::now();
        let mut stored = BTreeSet::new();
        let mut calls = 0;
        let result = Recovery::read(None)
            .run("hub", "publishing", || {
                calls += 1;
                let new = stored.insert("one");
                ready(if calls == 1 {
                    Err(unanswered())
                } else {
                    Ok(!new)
                })
            })
            .await;
        assert_eq!(result, Ok(true));
        assert_eq!((calls, stored.len()), (2, 1));
        assert_eq!(start.elapsed(), Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn a_lost_update_answer_cannot_advance_the_revision_twice() {
        let mut revision = 7;
        let conflict = HubError::Conflict {
            key: "doc.u.k".into(),
            expected: 7,
        };
        let result: Result<()> = Recovery::read(None)
            .run("hub", "updating", || {
                ready(if revision == 7 {
                    revision += 1;
                    Err(unanswered())
                } else {
                    Err(conflict.clone())
                })
            })
            .await;
        assert_eq!(result, Err(conflict));
        assert_eq!(revision, 8);
    }

    #[tokio::test(start_paused = true)]
    async fn an_absent_hub_exhausts_the_budget_with_capped_pauses() {
        let policy = Recovery {
            limit: Duration::from_secs(12),
            cap: Duration::from_secs(4),
            ..Recovery::read(None)
        };
        let start = Instant::now();
        let mut calls = Vec::new();
        let result: Result<()> = policy
            .run("hub", "reading", || {
                calls.push(start.elapsed().as_secs());
                ready(Err(unanswered()))
            })
            .await;
        assert_eq!(result, Err(unanswered()));
        assert_eq!(calls, [0, 1, 3, 7, 11]);
        assert_eq!(start.elapsed(), policy.limit);
    }

    #[tokio::test(start_paused = true)]
    async fn a_retry_still_waiting_for_an_answer_ends_at_the_limit() {
        let policy = Recovery::read(None);
        let start = Instant::now();
        let mut calls = 0;
        let result: Result<()> = policy
            .run("hub", "reading", || {
                calls += 1;
                let first = calls == 1;
                async move {
                    if first {
                        Err(unanswered())
                    } else {
                        std::future::pending().await
                    }
                }
            })
            .await;
        assert_eq!(calls, 2);
        assert!(matches!(result, Err(HubError::Unreachable { .. })));
        assert_eq!(start.elapsed(), policy.limit);
    }

    #[tokio::test(start_paused = true)]
    async fn a_pending_first_call_is_bounded() {
        let policy = Recovery::read(None);
        let start = Instant::now();
        let result: Result<()> = policy.run("hub", "first", std::future::pending).await;
        assert!(matches!(result, Err(HubError::Unreachable { .. })));
        assert_eq!(start.elapsed(), policy.limit);
    }

    #[tokio::test(start_paused = true)]
    async fn successful_batches_do_not_spend_the_next_outage_budget() {
        let policy = Recovery::read(None);
        let mut b = policy.begin();
        for _ in 0..3 {
            advance(policy.limit / 2).await;
            b.answered("batch");
        }
        let failed = b
            .attempt("hub", "batch", ready(Err::<(), _>(unanswered())))
            .await;
        b.wait("batch", failed.unwrap_err()).await.unwrap();
        b.attempt("hub", "batch", ready(Ok(()))).await.unwrap();
    }

    // One durable, one message. A waiting reader can receive it only on
    // publication or when the previous delivery expires.
    #[derive(Default)]
    struct Broker {
        wait: Option<Duration>,
        pending: std::collections::VecDeque<tokio::sync::oneshot::Sender<u64>>,
        expires: Option<Instant>,
        delivered: u64,
    }

    impl Broker {
        fn pull(&mut self) -> tokio::sync::oneshot::Receiver<u64> {
            let (send, recv) = tokio::sync::oneshot::channel();
            self.pending.push_back(send);
            recv
        }

        fn dispatch(&mut self) {
            let now = Instant::now();
            if self.expires.is_some_and(|end| now < end) {
                return;
            }
            if let Some(next) = self.pending.pop_front() {
                self.delivered += 1;
                self.expires = Some(now + self.wait.unwrap());
                next.send(self.delivered).unwrap();
            }
        }

        fn progress(&mut self, number: u64) {
            self.dispatch();
            assert_eq!(self.delivered, number);
            self.expires = Some(Instant::now() + self.wait.unwrap());
        }

        fn open(&mut self, legacy_arrives: bool) {
            let config = pull::Config {
                max_ack_pending: 1,
                ack_wait: ACK_WAIT,
                ..Default::default()
            };
            let strict = short_wait().serial(&config).and_then(|short| {
                if legacy_arrives {
                    self.wait = Some(ACK_WAIT);
                    self.dispatch();
                }
                // Strict creation never updates an existing different config.
                match self.wait {
                    Some(wait) if wait != short.ack_wait => None,
                    _ => Some(short),
                }
            });
            self.wait = Some(strict.unwrap_or(config).ack_wait);
        }
    }

    fn short_wait() -> Recovery {
        Recovery {
            serial_wait: Duration::from_secs(15),
            ..Recovery::read(None)
        }
    }

    #[tokio::test(start_paused = true)]
    async fn replaying_a_prefix_does_not_hide_a_missing_second_batch() {
        let policy = Recovery {
            limit: Duration::from_secs(7),
            ..Recovery::read(None)
        };
        let mut scan = policy.begin();
        let start = Instant::now();
        for elapsed in [0, 1, 3] {
            scan.scan_attempt("hub", "listing", Some(0), ready(Ok(())))
                .await
                .unwrap();
            scan.progressed("listing", 256);
            assert_eq!(start.elapsed().as_secs(), elapsed);
            let error = scan
                .scan_attempt(
                    "hub",
                    "listing",
                    Some(256),
                    ready(Err::<(), _>(unanswered())),
                )
                .await
                .unwrap_err();
            assert_eq!(scan.wait("listing", error).await.is_err(), elapsed == 3);
        }
        assert_eq!(start.elapsed(), policy.limit);
    }

    #[tokio::test(start_paused = true)]
    async fn silence_through_reopen_ends_at_the_missing_batch_deadline() {
        let policy = Recovery {
            limit: Duration::from_secs(7),
            ..Recovery::read(None)
        };
        let mut scan = policy.begin();
        scan.scan_attempt("hub", "listing", Some(0), ready(Ok(())))
            .await
            .unwrap();
        scan.progressed("listing", 256);
        let start = Instant::now();
        let error = scan
            .scan_attempt("hub", "listing", Some(256), async {
                advance(Duration::from_secs(5)).await;
                Err::<(), _>(unanswered())
            })
            .await
            .unwrap_err();
        scan.wait("listing", error).await.unwrap();
        let reopen = policy.run("hub", "opening", || ready(Err::<(), _>(unanswered())));
        let result = scan.scan_attempt("hub", "listing", None, reopen).await;
        assert!(matches!(result, Err(HubError::Unreachable { .. })));
        assert_eq!(start.elapsed(), policy.limit);
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_successful_replay_leaves_time_to_retry_the_missing_batch() {
        let mut scan = Recovery {
            limit: Duration::from_secs(7),
            ..Recovery::read(None)
        }
        .begin();
        let batch = || async {
            advance(Duration::from_millis(600)).await;
            Ok(())
        };
        for replay in [false, true] {
            for after in [0, 256] {
                scan.scan_attempt("hub", "listing", Some(after), batch())
                    .await
                    .unwrap();
                scan.progressed("listing", after + 256);
            }
            if !replay {
                let error = scan
                    .scan_attempt("hub", "listing", Some(512), async {
                        advance(Duration::from_secs(5)).await;
                        Err::<(), _>(unanswered())
                    })
                    .await
                    .unwrap_err();
                scan.wait("listing", error).await.unwrap();
            }
        }
        assert_eq!(scan.deadline() - Instant::now(), Duration::from_secs(1));
        scan.scan_attempt("hub", "listing", Some(512), batch())
            .await
            .unwrap();
        scan.progressed("listing", 768);
        assert!(!scan.retried);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_caller_renews_until_its_holder_dies() {
        let mut hub = Broker::default();
        hub.open(false);
        let first = hub.pull();
        let second = hub.pull();
        let (progress, mut ticks) = tokio::sync::mpsc::unbounded_channel();
        let input = futures::stream::once(async { Ok(first.await.unwrap()) }).boxed();
        let mut reader = serial_deliveries(
            input,
            short_wait(),
            move |&number| {
                let sent = progress.clone();
                move || {
                    sent.send(number).unwrap();
                    ready(Ok(()))
                }
            },
            |number, renewal| Ok((number, renewal)),
        );
        assert!(futures::poll!(reader.next()).is_pending());
        hub.dispatch();
        // Another handler wins the select. Nobody polls this reader.
        for _ in 0..65 {
            hub.progress(ticks.recv().await.unwrap());
        }
        let (number, holder) = reader.next().await.unwrap().unwrap();
        assert_eq!(number, 1);
        assert_eq!(hub.pending.len(), 1);
        drop((reader, holder));
        assert_eq!(ticks.recv().await, None);
        advance(Duration::from_secs(15)).await;
        hub.dispatch();
        assert_eq!(second.await.unwrap(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn an_old_reader_can_win_during_creation_or_retry() {
        let mut hub = Broker::default();
        let old = hub.pull();
        hub.open(true);
        assert_eq!(old.await.unwrap(), 1);
        let second = hub.pull();
        hub.open(false);
        advance(Duration::from_secs(45)).await;
        hub.dispatch();
        assert_eq!(hub.delivered, 1);
        advance(Duration::from_secs(255)).await;
        hub.dispatch();
        assert_eq!(second.await.unwrap(), 2);
    }
}
