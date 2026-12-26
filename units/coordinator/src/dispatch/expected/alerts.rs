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

pub(super) fn jobs(report: &Value, open: &mut BTreeSet<Alert>) {
    for row in report["jobs"].as_array().into_iter().flatten() {
        let schedule = row["schedule"].as_str().unwrap().to_owned();
        let repo = row["repo"].as_str().unwrap().to_owned();
        // Report a known cause once instead of also reporting its symptoms.
        let cause = if let Some(problem) = row["problem"].as_str() {
            problem
        } else if row["missing_tick"] == true {
            open.insert(Alert::MissingTick { schedule });
            continue;
        } else if let Some(state @ ("never_started" | "failed" | "overdue")) = row["state"].as_str()
        {
            state
        } else {
            continue;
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
}

#[derive(Default, Serialize, Deserialize)]
struct Ledger {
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
            if let Some(m) = hub.fetch(id).await? {
                ensure!(
                    m.env.kind == "evt.coordinator.alert"
                        && m.env.sender == hub.identity()
                        && m.body == *body,
                    "alert id reused"
                );
            } else {
                hub.publish(Draft::new("evt.coordinator.alert", body.clone()).id(id))
                    .await?;
            }
        }
        self.pending.clear();
        Ok(hub.doc_update(KEY, json!(self), rev).await?)
    }
}

pub(super) async fn reconcile(hub: &dyn Hub, current: BTreeSet<Alert>) -> Result<()> {
    let (mut ledger, old) = match hub.doc_get(KEY).await? {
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
    };
    let mut before: BTreeMap<_, _> = std::mem::take(&mut ledger.open).into_iter().collect();
    for cause in current {
        let opening = before.remove(&cause).unwrap_or_else(|| {
            let id = format!("alert-{}", hgl_ai_kit::hub::new_id());
            ledger.change(&cause, &id, false);
            id
        });
        ledger.open.push((cause, opening));
    }
    for (cause, id) in before {
        ledger.change(&cause, &id, true);
    }
    if ledger.pending.is_empty() {
        return Ok(());
    }
    let rev = match old {
        Some(rev) => hub.doc_update(KEY, json!(ledger), rev).await?,
        None => hub.doc_create(KEY, json!(ledger)).await?,
    };
    ledger.flush(hub, rev).await?;
    Ok(())
}
