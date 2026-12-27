//! One durable opening per cause. Save both the open set and its outgoing
//! changes before publishing anything. A lost acknowledgement reuses the ID.
use super::*;

const KEY: &str = "doc.coordinator.alerts";

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "cause", rename_all = "snake_case")]
pub(super) enum Alert {
    Pause,
    Capacity {
        #[serde(skip_serializing_if = "Option::is_none")]
        repo: Option<String>,
    },
    OwnerQuestion {
        question: String,
    },
    Progress {
        repo: String,
        issue: u64,
    },
    MissingTick {
        schedule: String,
    },
    Schedule {
        schedule: String,
    },
    #[serde(untagged)]
    Job {
        cause: String,
        repo: String,
        schedule: String,
    },
}

pub(super) type Causes = BTreeSet<Alert>;
pub(super) type Idle = BTreeMap<String, i64>;

impl Alert {
    /// The one alert for all rows of a schedule.
    pub(super) fn shared(&self) -> bool {
        matches!(self, Self::MissingTick { .. } | Self::Schedule { .. })
    }

    fn queue(&self) -> bool {
        matches!(
            self,
            Self::Capacity { .. } | Self::OwnerQuestion { .. } | Self::Progress { .. }
        )
    }
}

#[derive(Serialize, Deserialize)]
struct Opening(Alert, String);

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Ledger {
    /// Each expected row, by schedule and repository.
    #[serde(default)]
    pub(super) rows: BTreeMap<String, late::State>,
    /// Since when each queued task waits with no worker and no cause.
    #[serde(default)]
    pub(super) idle: Idle,
    open: Vec<Opening>,
    pending: Vec<(String, Value)>,
}

impl Ledger {
    fn change(&mut self, alert: &Alert, opening: &str, recovered: bool) {
        let mut body = json!(alert);
        body["opening"] = json!(opening);
        body["state"] = json!(if recovered { "recovered" } else { "open" });
        let id = if recovered {
            format!("{opening}-over")
        } else {
            opening.into()
        };
        self.pending.push((id, body));
    }

    async fn flush(&mut self, hub: &dyn Hub, rev: Revision) -> Result<Revision> {
        for (id, body) in &self.pending {
            let draft = Draft::new("evt.coordinator.alert", body.clone()).id(id);
            if routing::published(hub, &draft, None).await?.is_none() {
                hub.publish(draft).await?;
            }
        }
        self.pending.clear();
        crate::evidence::save(hub, KEY, Some(rev), json!(self)).await
    }
}

pub(super) async fn load(hub: &dyn Hub) -> Result<(Ledger, Option<Revision>)> {
    Ok(match crate::evidence::recover::<Ledger>(hub, KEY).await? {
        Some((mut ledger, revision)) => {
            let rev = if ledger.pending.is_empty() {
                revision
            } else {
                ledger.flush(hub, revision).await?
            };
            (ledger, Some(rev))
        }
        None => (Ledger::default(), None),
    })
}

impl Ledger {
    pub(super) fn is_open(&self, alert: &Alert) -> bool {
        self.open.iter().any(|Opening(a, _)| a == alert)
    }

    /// What the last good reading of the queue left open.
    pub(super) fn queue(&self) -> Causes {
        let open = self.open.iter().map(|Opening(a, _)| a);
        open.filter(|a| a.queue()).cloned().collect()
    }

    /// Open what is new and close what is gone.
    fn update(&mut self, current: Causes) {
        let mut before: BTreeMap<_, _> = std::mem::take(&mut self.open)
            .into_iter()
            .map(|Opening(cause, id)| (cause, id))
            .collect();
        for cause in current {
            let opening = before.remove(&cause).unwrap_or_else(|| {
                let id = format!("alert-{}", hgl_ai_kit::hub::new_id());
                self.change(&cause, &id, false);
                id
            });
            self.open.push(Opening(cause, opening));
        }
        for (cause, id) in before {
            self.change(&cause, &id, true);
        }
    }

    /// Save the rows with the alerts they led to, then publish.
    pub(super) async fn reconcile(
        mut self,
        hub: &dyn Hub,
        old: Option<Revision>,
        (rows, idle): (BTreeMap<String, late::State>, Idle),
        current: Causes,
    ) -> Result<()> {
        self.update(current);
        if self.pending.is_empty() && self.rows == rows && self.idle == idle {
            return Ok(());
        }
        (self.rows, self.idle) = (rows, idle);
        let rev = crate::evidence::save(hub, KEY, old, json!(self)).await?;
        if !self.pending.is_empty() {
            self.flush(hub, rev).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[tokio::test]
async fn a_large_backlog_saves_all_alerts_before_publishing() {
    use hgl_ai_kit::hub::{memory::MemoryHub, nats::MAX_DOC_BYTES};
    let (memory, _) = MemoryHub::scripted();
    let hub = memory.connect("coordinator");
    let mut ledger = Ledger::default();
    for slot in 0..100 {
        let mut causes = Causes::new();
        if slot % 2 == 0 {
            for repo in 0..100 {
                causes.insert(Alert::Job {
                    cause: "failed".into(),
                    repo: format!("repo-{repo}"),
                    schedule: "daily".into(),
                });
            }
        }
        ledger.update(causes);
    }
    memory.cut("evt.coordinator.alert", 0);
    assert!(
        ledger
            .reconcile(&hub, None, Default::default(), Causes::new())
            .await
            .is_err()
    );
    let saved = hub.doc_get(KEY).await.unwrap().unwrap().value;
    assert!(serde_json::to_vec(&saved).unwrap().len() <= MAX_DOC_BYTES);
    let journal: Ledger = crate::evidence::decode(&hub, saved).await.unwrap();
    assert_eq!(journal.pending.len(), 10_000);
    let (restarted, _) = load(&hub).await.unwrap();
    assert!(restarted.pending.is_empty());
    assert_eq!(memory.stored().len(), 10_000);
}
