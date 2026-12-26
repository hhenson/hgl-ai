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

pub(super) fn job(row: &Value, open: &mut BTreeSet<Alert>) {
    let schedule = row["schedule"].as_str().unwrap().to_owned();
    let repo = row["repo"].as_str().unwrap().to_owned();
    // A schedule can be missing ticks independently of job faults.
    if row["missing_tick"] == true && row["problem"] != "schedule" {
        open.insert(Alert::MissingTick {
            schedule: schedule.clone(),
        });
    }
    let cause = if let Some(problem) = row["problem"].as_str() {
        problem
    } else if row["missing_tick"] == true {
        return;
    } else if let Some(state @ ("never_started" | "failed" | "overdue")) = row["state"].as_str() {
        state
    } else {
        return;
    };
    open.insert(if cause == "schedule" {
        Alert::Schedule { schedule }
    } else {
        Alert::Job {
            cause: cause.into(),
            repo,
            schedule,
        }
    });
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Ledger {
    #[serde(default)]
    pub(super) checked: BTreeMap<String, slots::Cursor>,
    open: Vec<(Alert, String)>,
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
        Ok(hub.doc_update(KEY, json!(self), rev).await?)
    }
}

pub(super) async fn load(hub: &dyn Hub) -> Result<(Ledger, Option<Revision>)> {
    Ok(match hub.doc_get(KEY).await? {
        Some(d) => {
            let mut ledger: Ledger = serde_json::from_value(d.value)?;
            let rev = if ledger.pending.is_empty() {
                d.revision
            } else {
                ledger.flush(hub, d.revision).await?
            };
            (ledger, Some(rev))
        }
        None => (Ledger::default(), None),
    })
}

impl Ledger {
    fn update(&mut self, current: BTreeSet<Alert>) {
        let mut before: BTreeMap<_, _> = std::mem::take(&mut self.open).into_iter().collect();
        for cause in current {
            let opening = before.remove(&cause).unwrap_or_else(|| {
                let id = format!("alert-{}", hgl_ai_kit::hub::new_id());
                self.change(&cause, &id, false);
                id
            });
            self.open.push((cause, opening));
        }
        for (cause, id) in before {
            self.change(&cause, &id, true);
        }
    }

    pub(super) async fn reconcile(
        mut self,
        hub: &dyn Hub,
        old: Option<Revision>,
        history: slots::History,
        current: BTreeSet<Alert>,
    ) -> Result<()> {
        // Replay each deadline in order. Only the jobs in that observation
        // can close earlier causes. Other jobs and queue alerts stand.
        for rows in history.past.into_values() {
            let mut then: BTreeSet<_> = self.open.iter().map(|(a, _)| a.clone()).collect();
            then.retain(|cause| {
                !rows.iter().any(|r| match cause {
                    Alert::Job { repo, schedule, .. } => {
                        r["repo"] == *repo && r["schedule"] == *schedule
                    }
                    Alert::MissingTick { schedule } | Alert::Schedule { schedule } => {
                        r["schedule"] == *schedule
                    }
                    _ => false,
                })
            });
            for r in rows {
                job(&r, &mut then);
            }
            self.update(then);
        }
        self.update(current);
        if self.pending.is_empty() && self.checked == history.checked {
            return Ok(());
        }
        // Advance cursors in the same CAS as the outbox. A crash cannot
        // acknowledge a slot whose alert has not yet been recorded.
        self.checked = history.checked;
        let rev = match old {
            Some(rev) => hub.doc_update(KEY, json!(self), rev).await?,
            None => hub.doc_create(KEY, json!(self)).await?,
        };
        if !self.pending.is_empty() {
            self.flush(hub, rev).await?;
        }
        Ok(())
    }
}
