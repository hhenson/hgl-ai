//! Drop the publisher after the selected write, before its reply. Only the
//! fake hub and the delivery survive. Resume with fresh publication state.
use super::*;
use crate::admit::{
    self, Hub as _, Outcome,
    tests::{Fake, job, run, summary},
};
use futures::FutureExt;
use std::cell::RefCell;
use std::collections::BTreeMap;
use store::StoreError;

struct DeliveryStore {
    job: BuildJob,
    hub: Fake,
    key: Option<String>,
    writes: RefCell<Vec<&'static str>>,
    receipts: RefCell<BTreeMap<String, Summary>>,
    interrupt: Option<&'static str>,
}

impl DeliveryStore {
    async fn written(&self, step: &'static str) {
        self.writes.borrow_mut().push(step);
        if self.interrupt == Some(step) {
            std::future::pending::<()>().await;
        }
    }

    async fn attempt(&self, result: &Summary) -> bool {
        let cancel = Cancel::default();
        let budget = StopBudget::new(&cancel);
        let status = publish(self, result, self.key.as_deref(), false, true, &cancel).await;
        let status = retire(self, &budget, status).await;
        assert!(matches!(status, Settlement::Ack));
        settle(
            true,
            || self.writes.borrow_mut().push("forget"),
            || async {
                if self.interrupt == Some("forget") {
                    std::future::pending::<()>().await;
                }
                self.written("ack").await;
                true
            },
            || async { unreachable!() },
        )
        .await
    }
}

impl Publisher for DeliveryStore {
    fn job(&self) -> &BuildJob {
        &self.job
    }
    async fn stage(&self, _: &Summary) -> Result<(), StoreError> {
        self.written("backup").await;
        Ok(())
    }
    async fn awake(&self) -> bool {
        true
    }
    async fn seal(&self, _: &Summary, saved: bool) -> Result<Option<Summary>, StoreError> {
        assert!(saved);
        self.written("seal").await;
        Ok(None)
    }
    async fn conclude(&self, key: &str, s: &Summary) -> Result<(), StoreError> {
        admit::conclude(&mut self.hub.clone(), key, s).await?;
        self.written("admission").await;
        Ok(())
    }
    async fn verdict(&self, _: &Summary) -> Result<bool, StoreError> {
        self.written("verdict").await;
        Ok(true)
    }
    async fn run(&self, _: &Summary) -> Result<bool, StoreError> {
        self.written("run").await;
        Ok(true)
    }
    async fn send(&self, to: &Seat, s: &Summary) -> Result<bool, StoreError> {
        let id = store::ReceiptGeneration::Delivery(7).message_id(to);
        if let Some(previous) = self.receipts.borrow_mut().insert(id, s.clone()) {
            assert_eq!(previous, *s);
        }
        self.written(if *to == self.job.reply_to {
            "reply"
        } else {
            "notify"
        })
        .await;
        Ok(true)
    }
    async fn retire(&self) -> Result<(), StoreError> {
        self.written("retire").await;
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn replay_after_each_publication_and_ack_boundary() {
    for decision in ["admission", "verdict"] {
        let order = [
            "backup", "seal", decision, "run", "reply", "notify", "retire", "forget", "ack",
        ];
        for (index, &step) in order.iter().enumerate() {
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
            let result = summary("a", "lab1", BuildStatus::Pass, hub.now());
            let mut store = DeliveryStore {
                job,
                hub,
                key,
                writes: RefCell::default(),
                receipts: RefCell::default(),
                interrupt: Some(step),
            };
            assert!(store.attempt(&result).now_or_never().is_none(), "{step}");
            assert_eq!(*store.writes.borrow(), order[..=index]);
            store.interrupt = None;
            store.writes.borrow_mut().clear();
            assert!(store.attempt(&result).await);
            assert_eq!(*store.writes.borrow(), order);
            assert_eq!(store.receipts.borrow().len(), 2);
            if let Some(key) = &store.key {
                assert!(store.hub.record(key).unwrap().ended.is_some());
            }
        }
    }
}
