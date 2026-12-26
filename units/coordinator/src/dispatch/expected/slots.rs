//! Reconcile expired slots before advancing a job's cursor. The public
//! report shows the latest observation. The alert journal also records
//! failures and recoveries between observations.
use super::*;

#[derive(Default, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Cursor {
    through: Option<u64>,
    started: bool,
    #[serde(default)]
    suspended: bool,
    #[serde(default)]
    skipped: Option<u64>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    running: BTreeSet<u64>,
}

#[derive(Default)]
pub(super) struct History {
    previous: BTreeMap<String, Cursor>,
    pub(super) checked: BTreeMap<String, Cursor>,
    pub(super) past: BTreeMap<(Time, bool), Vec<Value>>,
}

impl History {
    pub(super) fn new(ledger: &alerts::Ledger) -> Self {
        Self {
            previous: ledger
                .checked
                .iter()
                .map(|(key, cursor)| {
                    // Earlier cursors included grace, which changes the deadline
                    // but does not give a slot a new identity.
                    let mut fields = serde_json::from_str::<Vec<Value>>(key).unwrap_or_default();
                    let key = if fields.len() == 7 {
                        fields.pop();
                        Value::Array(fields).to_string()
                    } else {
                        key.clone()
                    };
                    (key, cursor.clone())
                })
                .collect(),
            checked: BTreeMap::new(),
            past: BTreeMap::new(),
        }
    }

    fn record(&mut self, due: Time, grace: u64, tick: Option<Time>, row: &Value) {
        // Both records can be present by the first check after a deadline.
        let late = |at: Time| (at - due).num_seconds() > grace as i64;
        let missed = tick.is_some_and(late);
        if missed || stamp(&row["ended_at"]).is_some_and(late) {
            let mut deadline = row.clone();
            deadline["missing_tick"] = json!(missed);
            deadline["state"] = json!("overdue");
            self.past.entry((due, false)).or_default().push(deadline);
        }
        self.past.entry((due, true)).or_default().push(row.clone());
    }
}

impl Job {
    // For a long outage read one representative of each uninterrupted gap.
    // Work is proportional to observed ticks even with a one-second period.
    async fn outstanding(
        &self,
        hub: &dyn Hub,
        first: Time,
        start: u64,
        end: u64,
    ) -> Result<BTreeSet<u64>> {
        if end.saturating_sub(start) < 2 {
            return Ok((start..=end).collect());
        }
        let mut slots = BTreeSet::from([start, end]);
        let prefix = format!("{}.", observed(&self.schedule)?);
        for key in hub.doc_keys(&prefix).await? {
            let Some(due) = key.strip_prefix(&prefix).and_then(parse_stamp) else {
                continue;
            };
            let Ok(delta) = u64::try_from((due - first).num_seconds()) else {
                continue;
            };
            let index = delta / self.every_seconds;
            if delta.is_multiple_of(self.every_seconds) && (start..=end).contains(&index) {
                slots.insert(index);
                if index < end {
                    slots.insert(index + 1);
                }
            }
        }
        Ok(slots)
    }

    pub(super) async fn status(
        &self,
        hub: &dyn Hub,
        doc: &Value,
        rules: &Rules,
        duplicate: bool,
        now: Time,
        history: Option<&mut History>,
    ) -> Result<Value> {
        let key = json!([
            self.repo,
            self.schedule,
            self.source,
            self.unit,
            self.first_due,
            self.every_seconds
        ])
        .to_string();
        let mut row = json!({"repo":self.repo,"schedule":self.schedule,"due":self.first_due,"state":"off","missing_tick":false});
        let before = history
            .as_ref()
            .and_then(|h| h.previous.get(&key))
            .cloned()
            .unwrap_or_default();
        let mut cursor = before.clone();
        if !duplicate && !self.enabled {
            if let Some(h) = history {
                cursor.suspended = true;
                h.checked.insert(key, cursor);
            }
            return Ok(row);
        }
        let problem = if duplicate {
            Some("rule")
        } else {
            self.problem(doc, rules)
        };
        if let Some(p) = problem {
            row["problem"] = json!(p);
        }
        let Some(first) = parse_stamp(&self.first_due) else {
            row["problem"] = json!("rule");
            row["state"] = json!("never_started");
            return Ok(row);
        };
        if now < first {
            row["state"] = json!("not_due");
            return Ok(row);
        }
        // Stage this job alone. If its evidence cannot be read, publish a
        // warning and retry from its old cursor without losing other jobs.
        let mut staged = history.as_ref().map(|_| History::default());
        let result = self
            .inspect(hub, row.clone(), first, now, &mut cursor, staged.as_mut())
            .await;
        let result = match result {
            Ok(result) => result,
            Err(e) if e.is::<HubError>() => {
                cursor = before;
                staged = None;
                row["state"] = json!("overdue");
                row["problem"] = json!("evidence");
                row
            }
            Err(e) => return Err(e),
        };
        if let Some(h) = history {
            h.checked.insert(key, cursor);
            if let Some(staged) = staged {
                for (slot, rows) in staged.past {
                    h.past.entry(slot).or_default().extend(rows);
                }
            }
        }
        Ok(result)
    }

    async fn inspect(
        &self,
        hub: &dyn Hub,
        row: Value,
        first: Time,
        now: Time,
        cursor: &mut Cursor,
        history: Option<&mut History>,
    ) -> Result<Value> {
        let elapsed = (now - first).num_seconds() as u64;
        let period = self.every_seconds.max(1);
        let slot = |index: u64| first + Duration::seconds((index * period) as i64);
        let current = elapsed / period;
        let expired = elapsed.checked_sub(self.grace_seconds).map(|n| n / period);
        if cursor.suspended {
            cursor.suspended = false;
            let before_resume = elapsed.checked_sub(1).map(|n| n / period);
            if before_resume > cursor.through {
                cursor.through = before_resume;
                cursor.skipped = before_resume;
            }
        }
        let mut latest = None;
        if let Some(history) = history {
            // A deadline can pass while the worker is still running. Its
            // eventual failure is separate evidence, even if a newer pass
            // already succeeded. Never replay the deadline itself.
            for i in std::mem::take(&mut cursor.running) {
                let due = slot(i);
                let (result, _) = self.at(hub, row.clone(), due, now).await?;
                cursor.started |= result["started_at"].is_string();
                if result["ended_at"].is_null() {
                    cursor.running.insert(i);
                } else {
                    history.past.entry((due, true)).or_default().push(result);
                }
            }
            if let Some(end) = expired {
                let start = cursor.through.map_or(0, |n| n + 1);
                for i in self.outstanding(hub, first, start, end).await? {
                    let due = slot(i);
                    let (mut past, tick) = self.at(hub, row.clone(), due, now).await?;
                    cursor.observe(&mut past);
                    // A tick may have no start yet when its grace expires.
                    if tick.is_some() && past["ended_at"].is_null() && past["problem"].is_null() {
                        cursor.running.insert(i);
                    }
                    history.record(due, self.grace_seconds, tick, &past);
                    cursor.through = Some(i);
                    latest = Some(past);
                }
            }
        }
        // Continue checking the last expired slot for recovery until a new
        // automatic tick arrives. Grace alone never closes an alarm.
        let skipped = |i| cursor.skipped.is_some_and(|last| i <= last);
        if skipped(current) {
            let mut idle = row;
            idle["due"] = json!(utc_stamp(slot(current)));
            idle["state"] = json!("not_due");
            return Ok(idle);
        }
        if expired != Some(current) {
            let (mut present, tick) = self.at(hub, row.clone(), slot(current), now).await?;
            if tick.is_some() || expired.is_none_or(skipped) {
                cursor.observe(&mut present);
                return Ok(present);
            }
        }
        if let Some(latest) = latest {
            return Ok(latest);
        }
        let (mut latest, _) = self
            .at(hub, row, slot(expired.unwrap_or(current)), now)
            .await?;
        cursor.observe(&mut latest);
        Ok(latest)
    }

    async fn at(
        &self,
        hub: &dyn Hub,
        mut row: Value,
        due: Time,
        now: Time,
    ) -> Result<(Value, Option<Time>)> {
        let key = format!("{}.{}", observed(&self.schedule)?, utc_stamp(due));
        let tick = read(hub, &key).await?;
        row["due"] = json!(utc_stamp(due));
        let seen = stamp(&tick["due"]) == Some(due);
        let late = (now - due).num_seconds() as u64 >= self.grace_seconds;
        row["missing_tick"] = json!(!seen && late);
        let pass = if seen && row["problem"].is_null() {
            match self.pass(hub, &tick).await {
                Ok(pass) => pass,
                // Unavailable evidence can be read again. Never commit
                // the cursor past a transient hub failure.
                Err(e) if e.is::<HubError>() => return Err(e),
                Err(_) => {
                    row["problem"] = json!("evidence");
                    Value::Null
                }
            }
        } else {
            Value::Null
        };
        if let Some(started) = stamp(&pass["started_at"])
            .filter(|at| *at >= due && *at <= now && Some(*at) >= stamp(&tick["at"]))
        {
            row["started_at"] = pass["started_at"].clone();
            if let Some(end) = stamp(&pass["ended_at"]).filter(|at| *at >= started && *at <= now) {
                row["ended_at"] = json!(utc_stamp(end));
                if let Some(count) = pass["count"].as_u64() {
                    row["count"] = json!(count);
                } else {
                    row["problem"] = json!("evidence");
                }
                row["state"] = match pass["result"].as_str() {
                    Some("passed") if row["count"].is_u64() => json!("completed"),
                    Some("failed") => json!("failed"),
                    _ => {
                        row["problem"] = json!("evidence");
                        json!("overdue")
                    }
                };
            } else if !pass["ended_at"].is_null() {
                row["problem"] = json!("evidence");
                row["state"] = json!("overdue");
            } else {
                row["state"] = if late {
                    json!("overdue")
                } else {
                    json!("running")
                };
            }
        } else {
            if !pass.is_null() {
                row["problem"] = json!("evidence");
            }
            row["state"] = if !late && row["problem"].is_null() {
                json!("not_due")
            } else {
                json!("never_started")
            };
        }
        Ok((row, stamp(&tick["at"])))
    }
}

impl Cursor {
    fn observe(&mut self, row: &mut Value) {
        if row["started_at"].is_string() {
            self.started = true;
        } else if self.started && row["state"] == "never_started" {
            row["state"] = json!("overdue");
        }
    }
}
