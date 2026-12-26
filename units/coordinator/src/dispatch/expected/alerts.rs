//! One durable opening per cause. Save both the open set and its outgoing
//! changes before publishing anything. A lost acknowledgement reuses the ID.
use super::*;
use slots::{Phase, Scope};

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

pub(super) type Causes = BTreeMap<Alert, Option<Time>>;

pub(super) fn job(row: &Value, open: &mut Causes) {
    observe(row, open, Scope::Both);
}

fn observe(row: &Value, open: &mut Causes, scope: Scope) {
    let due = stamp(&row["due"]);
    let schedule = row["schedule"].as_str().unwrap().to_owned();
    let repo = row["repo"].as_str().unwrap().to_owned();
    // A schedule can be missing ticks independently of job faults.
    if scope != Scope::Pass && row["missing_tick"] == true && row["problem"] != "schedule" {
        open.insert(
            Alert::MissingTick {
                schedule: schedule.clone(),
            },
            due,
        );
    }
    if scope == Scope::Tick {
        return;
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
    open.insert(
        if cause == "schedule" {
            Alert::Schedule { schedule }
        } else {
            Alert::Job {
                cause: cause.into(),
                repo,
                schedule,
            }
        },
        due,
    );
}

// A later observation can keep the same opening. Remember its latest
// slot so a late completion cannot close a more recent gap.
#[derive(Serialize, Deserialize)]
struct Opening(Alert, String, #[serde(default)] Option<Time>);

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Ledger {
    #[serde(default)]
    pub(super) checked: BTreeMap<String, slots::Cursor>,
    open: Vec<Opening>,
    pending: Vec<(String, Value)>,
}

impl Ledger {
    pub(super) fn open_ticks(&self) -> BTreeMap<String, Time> {
        self.open
            .iter()
            .filter_map(|opening| match opening {
                Opening(Alert::MissingTick { schedule }, _, Some(due)) => {
                    Some((schedule.clone(), *due))
                }
                _ => None,
            })
            .collect()
    }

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
    fn start(&mut self, cause: &Alert) -> String {
        let id = format!("alert-{}", hgl_ai_kit::hub::new_id());
        self.change(cause, &id, false);
        id
    }

    fn update(&mut self, current: Causes, split: &BTreeSet<Alert>) -> bool {
        let mut changed = false;
        let mut before: BTreeMap<_, _> = std::mem::take(&mut self.open)
            .into_iter()
            .map(|Opening(cause, id, due)| (cause, (id, due)))
            .collect();
        for (cause, due) in current {
            let (opening, previous) = match before.remove(&cause) {
                Some((id, at)) if split.contains(&cause) => {
                    // Keep the newer miss at its own date under a fresh ID.
                    self.change(&cause, &id, true);
                    (self.start(&cause), at)
                }
                Some(existing) => existing,
                None => (self.start(&cause), None),
            };
            changed |= due > previous;
            self.open.push(Opening(cause, opening, due.max(previous)));
        }
        for (cause, (id, _)) in before {
            self.change(&cause, &id, true);
        }
        changed
    }

    pub(super) async fn reconcile(
        mut self,
        hub: &dyn Hub,
        old: Option<Revision>,
        mut history: slots::History,
        mut current: Causes,
    ) -> Result<()> {
        // Replay each deadline in order. Only the jobs in that observation
        // can close earlier causes. Other jobs and queue alerts stand.
        history.join_gaps();
        let mut advanced = false;
        let mut earlier_misses = BTreeSet::new();
        for ((due, phase), rows) in history.past {
            let mut then: Causes = self
                .open
                .iter()
                .map(|Opening(a, _, at)| (a.clone(), *at))
                .collect();
            then.retain(|cause, at| {
                *at > Some(due)
                    || !rows.iter().any(|observation| match cause {
                        Alert::Job { repo, schedule, .. } => {
                            observation.scope != Scope::Tick
                                && observation.row["repo"] == *repo
                                && observation.row["schedule"] == *schedule
                        }
                        Alert::MissingTick { schedule } | Alert::Schedule { schedule } => {
                            observation.scope != Scope::Pass
                                && observation.row["schedule"] == *schedule
                        }
                        _ => false,
                    })
            });
            let mut split = BTreeSet::new();
            for observation in rows {
                let row = &observation.row;
                observe(row, &mut then, observation.scope);
                // A recovery before the open slot splits the outage only
                // if this replay found a new miss. The run can start and
                // end on different slots, or on one late tick.
                let schedule = row["schedule"].as_str().unwrap();
                if observation.scope != Scope::Pass
                    && row["problem"] != "schedule"
                    && history.open_ticks.get(schedule).is_some_and(|at| due < *at)
                {
                    if row["missing_tick"] == true {
                        earlier_misses.insert(schedule.to_owned());
                    } else if phase == Phase::Observed && earlier_misses.remove(schedule) {
                        split.insert(Alert::MissingTick {
                            schedule: schedule.to_owned(),
                        });
                    }
                }
            }
            advanced |= self.update(then, &split);
        }
        // A read failure is an additional cause, never proof of recovery.
        // Schedule evidence can still be available when a pass is not.
        // The report may show a later missed deadline. Until the gap is
        // resolved, keep the journal's opening (or its recovery) intact.
        for schedule in &history.unreadable_ticks {
            current.remove(&Alert::MissingTick {
                schedule: schedule.clone(),
            });
        }
        for Opening(cause, _, at) in &self.open {
            let unknown = match cause {
                Alert::Job { repo, schedule, .. } => history
                    .unreadable
                    .contains(&(repo.clone(), schedule.clone())),
                Alert::MissingTick { schedule } | Alert::Schedule { schedule } => {
                    history.unreadable_ticks.contains(schedule)
                }
                _ => false,
            };
            if unknown {
                current.entry(cause.clone()).or_insert(*at);
            }
        }
        advanced |= self.update(current, &BTreeSet::new());
        if !advanced && self.pending.is_empty() && self.checked == history.checked {
            return Ok(());
        }
        // Advance cursors in the same CAS as the outbox. A crash cannot
        // acknowledge a slot whose alert has not yet been recorded.
        self.checked = history.checked;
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
    let history = slots::History::new(&ledger);
    for slot in 0..100 {
        let mut causes = Causes::new();
        if slot % 2 == 0 {
            for repo in 0..100 {
                causes.insert(
                    Alert::Job {
                        cause: "failed".into(),
                        repo: format!("repo-{repo}"),
                        schedule: "daily".into(),
                    },
                    None,
                );
            }
        }
        ledger.update(causes, &BTreeSet::new());
    }
    memory.cut("evt.coordinator.alert", 0);
    assert!(
        ledger
            .reconcile(&hub, None, history, Causes::new())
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
