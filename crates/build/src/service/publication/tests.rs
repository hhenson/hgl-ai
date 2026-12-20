//! Interrupt after a committed write but before its reply. Restart with
//! only the fake hub, broker state and the frozen delivery.
use super::*;
use crate::admit::{
    self, Hub as _, Outcome,
    tests::{Fake, job, run, summary},
};
use futures::FutureExt;
use std::cell::RefCell;
use std::collections::BTreeMap;
use store::StoreError;

#[derive(serde::Serialize, serde::Deserialize)]
struct Records {
    pending: bool,
    run: Summary,
    backup: Option<Summary>,
    verdict: Option<Summary>,
    completion: Option<Summary>,
    receipts: BTreeMap<String, Summary>,
}

struct DeliveryStore {
    job: BuildJob,
    hub: Fake,
    key: Option<String>,
    records: RefCell<Records>,
    writes: RefCell<Vec<&'static str>>,
    interrupt: Option<&'static str>,
    invalid_reply: bool,
}

impl DeliveryStore {
    async fn written(&self, step: &'static str) {
        self.writes.borrow_mut().push(step);
        if self.interrupt == Some(step) {
            std::future::pending::<()>().await;
        }
    }

    async fn attempt(&self, out: JobOutcome) -> bool {
        let cancel = Cancel::default();
        deliver(
            self,
            &out,
            &StopBudget::new(&cancel),
            &cancel,
            async |status| {
                if let Settlement::Lost(why) = status {
                    assert_eq!(why, &format!("receipt for {} failed", self.job.reply_to));
                    self.writes.borrow_mut().push("loss");
                }
            },
            || self.writes.borrow_mut().push("forget"),
            |lost| async move {
                assert_eq!(lost, self.invalid_reply);
                if self.interrupt == Some("forget") {
                    std::future::pending::<()>().await;
                }
                assert!(std::mem::take(&mut self.records.borrow_mut().pending));
                self.written(if lost { "term" } else { "ack" }).await;
                true
            },
            || async { panic!("unexpected NAK") },
        )
        .await
    }

    fn message_id(&self, to: &Seat) -> String {
        store::ReceiptGeneration::Delivery(self.sequence()).message_id(to)
    }

    fn check(&self, expected: &Summary, committed: &[&str]) {
        let r = self.records.borrow();
        assert_eq!(r.pending, !committed.contains(&"ack"));
        assert_eq!(
            r.backup.as_ref(),
            (!committed.contains(&"retire")).then_some(expected)
        );
        assert_eq!(
            r.completion.as_ref(),
            committed.contains(&"completion").then_some(expected)
        );
        assert_eq!(
            r.verdict.as_ref(),
            committed.contains(&"verdict").then_some(expected)
        );
        if let Some(key) = &self.key {
            assert_eq!(
                self.hub.record(key).unwrap().ended.as_deref(),
                committed.contains(&"admission").then_some(expected)
            );
        }
        if committed.contains(&"run") {
            assert_eq!(&r.run, expected);
        } else {
            assert_eq!(r.run.status, BuildStatus::Running);
            assert_eq!(store::finishing(&r.run), committed.contains(&"seal"));
        }
        let mut receipts = BTreeMap::new();
        for (step, to) in [
            ("reply", &self.job.reply_to),
            ("notify", self.job.notify.as_ref().unwrap()),
        ] {
            if committed.contains(&step) {
                receipts.insert(self.message_id(to), expected.clone());
            }
        }
        assert_eq!(r.receipts, receipts);
    }
}

impl Publisher for DeliveryStore {
    fn job(&self) -> &BuildJob {
        &self.job
    }
    fn sequence(&self) -> u64 {
        7
    }
    fn save(&self, _: &Summary) -> (bool, Option<String>) {
        // Local writes fail throughout. The hub owns the only result.
        (false, self.key.clone())
    }
    fn can_sleep(&self) -> bool {
        true
    }
    async fn completion(&self) -> Result<Option<Summary>, StoreError> {
        Ok(self.records.borrow().completion.clone())
    }
    async fn backup(&self) -> Result<Option<Summary>, StoreError> {
        Ok(self.records.borrow().backup.clone())
    }
    async fn retained(&self, to: &Seat) -> Result<Option<Summary>, StoreError> {
        if self.invalid_reply && *to == self.job.reply_to {
            return Err(StoreError::Other("not this builder's signature".into()));
        }
        Ok(self
            .records
            .borrow()
            .receipts
            .get(&self.message_id(to))
            .cloned())
    }
    async fn stage(&self, s: &Summary) -> Result<(), StoreError> {
        self.records.borrow_mut().backup = Some(s.clone());
        self.written("backup").await;
        Ok(())
    }
    async fn awake(&self) -> bool {
        true
    }
    async fn seal(&self, _: &Summary, saved: bool) -> Result<Option<Summary>, StoreError> {
        assert!(saved);
        self.records.borrow_mut().run.reason = Some("publishing build result".into());
        self.written("seal").await;
        Ok(None)
    }
    async fn conclude(&self, key: &str, s: &Summary) -> Result<(), StoreError> {
        if self.interrupt == Some("admission-error") {
            self.writes.borrow_mut().push("admission-error");
            return Err(hgl_ai_bus::BusError::Nats("admission unavailable".into()).into());
        }
        admit::conclude(&mut self.hub.clone(), key, s).await?;
        self.written("admission").await;
        Ok(())
    }
    async fn verdict(&self, s: &Summary) -> Result<bool, StoreError> {
        self.records.borrow_mut().verdict = Some(s.clone());
        self.written("verdict").await;
        Ok(true)
    }
    async fn run(&self, s: &Summary) -> Result<bool, StoreError> {
        self.bind_completion(s).await?;
        self.records.borrow_mut().run = s.clone();
        self.written("run").await;
        Ok(true)
    }
    async fn bind_completion(&self, s: &Summary) -> Result<Option<Summary>, StoreError> {
        let summary = self
            .records
            .borrow_mut()
            .completion
            .get_or_insert_with(|| s.clone())
            .clone();
        self.written("completion").await;
        Ok(Some(summary))
    }
    async fn send(&self, to: &Seat, s: &Summary, relay: bool) -> Result<bool, StoreError> {
        if relay {
            assert_eq!(self.records.borrow().receipts.len(), 1);
        }
        assert!(
            self.records
                .borrow_mut()
                .receipts
                .insert(self.message_id(to), s.clone())
                .is_none()
        );
        self.written(if relay {
            "relay"
        } else if *to == self.job.reply_to {
            "reply"
        } else {
            "notify"
        })
        .await;
        Ok(true)
    }
    async fn retire(&self) -> Result<(), StoreError> {
        self.records.borrow_mut().backup = None;
        self.written("retire").await;
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn replay_after_each_publication_and_ack_boundary() {
    for decision in ["admission", "verdict"] {
        let order = [
            "backup",
            "seal",
            decision,
            "completion",
            "run",
            "reply",
            "notify",
            "retire",
            "forget",
            "ack",
        ];
        // Drop the publisher during its retry backoff too. No completion
        // or terminal run can precede a successful admission retry.
        let failed = ["backup", "seal", "admission-error"];
        let cuts = order
            .iter()
            .enumerate()
            .map(|(i, &step)| (step, &order[..=i]))
            .chain((decision == "admission").then_some(("admission-error", failed.as_slice())))
            // Crash after the reply, then restart under a different signing key.
            .chain([("invalid-reply", &order[..6])]);
        for (step, prefix) in cuts {
            let mut hub = Fake::new();
            let mut job = job("a");
            job.notify = Some(Seat::new("w1").unwrap());
            let key = if decision == "admission" {
                let Outcome::Run(Some(key)) = run(&mut hub, "a", "lab1", &job).await else {
                    panic!()
                };
                Some(key)
            } else {
                job.verdict = Some("gate".into());
                None
            };
            let now = hub.now();
            // Only drive two publishes. A restart after any write must
            // recover both drives and send exactly one receipt per recipient.
            let mut first = summary("a", "lab1", BuildStatus::Running, now);
            first.attempt = Some(1);
            first.steps.push(hgl_ai_proto::build::StepSummary::new(
                "check",
                StepStatus::Stopped,
            ));
            let mut result = summary("a", "lab1", BuildStatus::Pass, now);
            driver::next_attempt(&mut result, &first, &hgl_ai_proto::utc_stamp(now));
            result.steps.push(hgl_ai_proto::build::StepSummary::new(
                "check",
                StepStatus::Pass,
            ));
            let expected = crate::summary::bounded(&result);
            let store = DeliveryStore {
                job,
                hub,
                key,
                records: RefCell::new(Records {
                    pending: true,
                    run: summary("a", "lab1", BuildStatus::Running, now),
                    backup: None,
                    verdict: None,
                    completion: None,
                    receipts: BTreeMap::new(),
                }),
                writes: RefCell::default(),
                interrupt: Some(if step == "invalid-reply" {
                    "reply"
                } else {
                    step
                }),
                invalid_reply: false,
            };
            let out = JobOutcome::Publish(Box::new(expected.clone()));
            assert!(store.attempt(out).now_or_never().is_none(), "{step}");
            assert_eq!(*store.writes.borrow(), *prefix);
            let bytes = serde_json::to_vec(&store.records.into_inner()).unwrap();
            let fresh = DeliveryStore {
                records: RefCell::new(serde_json::from_slice(&bytes).unwrap()),
                writes: RefCell::default(),
                interrupt: None,
                invalid_reply: step == "invalid-reply",
                ..store
            };
            fresh.check(&expected, prefix);
            if fresh.records.borrow().pending {
                let previous = fresh.records.borrow().run.clone();
                let out = resume(&fresh, Some(&previous), 1, true)
                    .await
                    .expect("must not execute again");
                assert!(fresh.attempt(out).await, "{step}");
                if fresh.invalid_reply {
                    // Use the verified completion for the notification. Never
                    // relay the rejected reply or suppress the loss diagnostic.
                    assert_eq!(
                        *fresh.writes.borrow(),
                        ["notify", "retire", "loss", "forget", "term"]
                    );
                    fresh.check(&expected, &order);
                    continue;
                }
                // Once the run committed, only missing receipts and
                // settlement may replay. A receipt authorizes a relay only.
                let sends: &[&str] = match step {
                    "run" => &["reply", "notify"],
                    "reply" => &["relay"],
                    "notify" | "retire" | "forget" => &[],
                    _ => &order[..7],
                };
                assert_eq!(
                    *fresh.writes.borrow(),
                    [sends, &["retire", "forget", "ack"]].concat()
                );
            }
            fresh.check(&expected, &order);
        }
    }
}
