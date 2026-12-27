//! Reconcile expired slots before advancing a job's cursor. The public
//! report shows the latest observation. The alert journal also records
//! failures and recoveries between observations.
use super::*;

#[derive(Clone, Copy, PartialEq)]
enum Scan {
    All,
    Ticks,
    // The last slot in the currently open missing-tick alert, if any.
    Isolated(Option<Time>),
}

// A missing deadline continues the previous outage only if no tick
// or suspension intervened. Retry a boundary we could not read.
#[derive(Clone, Copy, PartialEq)]
enum Gap {
    Clear,
    // An unread slot before the first known miss in this run.
    Unseen,
    Missing,
    Unresolved,
}

impl Gap {
    fn has_miss(self) -> bool {
        matches!(self, Self::Missing | Self::Unresolved)
    }
}

#[derive(Default, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Cursor {
    through: Option<u64>,
    // While a pass is unreadable, tick deadlines can advance on their own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ticks_through: Option<u64>,
    // The last expired slot can still receive its first tick.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    awaiting_tick: Option<u64>,
    // A tick seen during grace settles earlier deadlines even if its
    // document is temporarily unreadable on the next check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    current_tick: Option<u64>,
    // Terminal passes already reported while their deadlines were still ahead.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    reported: BTreeSet<u64>,
    // Expired slots still lacking a tick, compressed across sparse scans.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    absent: Vec<(u64, u64)>,
    // Gaps reported independently while older ticks were unreadable.
    // They do not advance either cursor past the unread history.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    isolated_gaps: BTreeSet<u64>,
    // An isolated deadline can have been missed under a shorter grace
    // than the one in effect when the ordered scan finally reaches it.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    prior_misses: BTreeSet<u64>,
    // First slot and grace in seconds for each run of checked deadlines.
    // A tick that met this job's deadline may miss another job's.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    checked_grace: Vec<(u64, u64)>,
    started: bool,
    #[serde(default)]
    suspended: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    suspended_at: Option<Time>,
    // Inclusive slot ranges. A suspension can start and end while several
    // earlier slots are still inside grace.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pauses: Vec<(u64, u64)>,
    #[serde(default)]
    skipped: Option<u64>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    running: BTreeSet<u64>,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Scope {
    Tick,
    Pass,
    Both,
}

#[derive(Clone)]
pub(super) struct Observation {
    pub(super) row: Value,
    pub(super) scope: Scope,
}

// Replay a synthetic deadline before the observation that ended it.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Phase {
    Deadline,
    Observed,
}

// Slot numbers are local to a job. Only an absolute due time identifies
// the same tick across repositories with different starts or periods.
struct Timeline {
    first: Time,
    period: u64,
    cursor: Cursor,
    enabled: bool,
}

fn slot_index(first: Time, period: u64, due: Time) -> Option<u64> {
    let delta = u64::try_from((due - first).num_seconds()).ok()?;
    delta.is_multiple_of(period).then_some(delta / period)
}

impl Timeline {
    fn expected(&self, i: u64, due: Time, now: Time) -> bool {
        if self.cursor.skips(i) {
            return false;
        }
        // A disable first seen on this check starts at now. It cannot
        // withdraw coverage from a slot that was already due.
        if self.cursor.suspended {
            return self.cursor.suspended_at.is_some_and(|at| due < at);
        }
        self.enabled || due < now
    }
}

#[derive(Default)]
pub(super) struct History {
    schedules: BTreeMap<String, BTreeMap<String, Timeline>>,
    covered: BTreeMap<Time, BTreeSet<String>>,
    pub(super) open_ticks: BTreeMap<String, Time>,
    pub(super) checked: BTreeMap<String, Cursor>,
    pub(super) past: BTreeMap<(Time, Phase), Vec<Observation>>,
    pub(super) unreadable: BTreeSet<(String, String)>,
    pub(super) unreadable_ticks: BTreeSet<String>,
}

impl History {
    pub(super) fn new(ledger: &alerts::Ledger) -> Self {
        let mut history = Self {
            open_ticks: ledger.open_ticks(),
            ..Self::default()
        };
        for (key, cursor) in &ledger.checked {
            // Earlier cursors included grace, which changes the deadline
            // but does not give a slot a new identity.
            let mut fields = serde_json::from_str::<Vec<Value>>(key).unwrap_or_default();
            if fields.len() == 7 {
                fields.pop();
            }
            if let [_, schedule, _, _, first, period] = fields.as_slice()
                && let (Some(schedule), Some(first), Some(period)) =
                    (schedule.as_str(), stamp(first), period.as_u64())
            {
                history
                    .schedules
                    .entry(schedule.to_owned())
                    .or_default()
                    .insert(
                        Value::Array(fields).to_string(),
                        Timeline {
                            first,
                            period: period.max(1),
                            cursor: cursor.clone(),
                            enabled: false,
                        },
                    );
            }
        }
        history
    }

    fn matching<'a>(
        &'a self,
        schedule: &str,
        due: Time,
    ) -> impl Iterator<Item = (&'a Timeline, u64)> {
        self.schedules
            .get(schedule)
            .into_iter()
            .flat_map(|jobs| jobs.values())
            .filter_map(move |job| slot_index(job.first, job.period, due).map(|i| (job, i)))
    }

    // A backfill can stop before a peer's first checked deadline, or
    // straddle a checked tick on a different cadence. Only the next
    // schedule observation can join or end this miss.
    fn next_checked(&self, schedule: &str, due: Time) -> Option<Time> {
        self.schedules
            .get(schedule)?
            .values()
            .filter_map(|job| {
                let i = u64::try_from((due - job.first).num_seconds())
                    .map_or(0, |n| n / job.period + 1);
                job.cursor
                    .checked(i)
                    .then(|| job.first + Duration::seconds((i * job.period) as i64))
            })
            .min()
    }

    // Journaled misses have no key in the tick listing. Sample the
    // endpoints of checked ranges as well as isolated misses so a new
    // repository can join an outage that started on another timeline.
    fn missed_slots(&self, schedule: &str, first: Time, period: u64) -> BTreeSet<u64> {
        self.schedules
            .get(schedule)
            .into_iter()
            .flat_map(|jobs| jobs.values())
            .flat_map(|job| {
                job.cursor
                    .isolated_gaps
                    .iter()
                    .copied()
                    .chain(job.cursor.absent.iter().flat_map(|&(a, b)| [a, b]))
                    .filter(|&i| !job.cursor.skips(i))
                    .map(|i| job.first + Duration::seconds((i * job.period) as i64))
            })
            .filter_map(|due| slot_index(first, period, due))
            .collect()
    }

    fn replay(&mut self, due: Time, row: Value, scope: Scope) {
        self.past
            .entry((due, Phase::Observed))
            .or_default()
            .push(Observation { row, scope });
    }

    fn recover_tick(&mut self, due: Time, row: &Value) {
        let mut recovery = row.clone();
        recovery["due"] = json!(utc_stamp(due));
        self.replay(due, recovery, Scope::Tick);
    }

    fn covered(&mut self, schedule: &str, due: Time) {
        self.covered
            .entry(due)
            .or_default()
            .insert(schedule.to_owned());
        // A previously late tick covers the deadline, then recovers it
        // at Observed. A backward walk must cross the recovery first.
        self.past.entry((due, Phase::Deadline)).or_default();
    }

    // Walk both ways from journaled misses after merging all repositories.
    // A backfill extends the same outage until a real tick or suspension
    // intervenes. Pass evidence always belongs to its own job.
    pub(super) fn join_gaps(&mut self) {
        if self.covered.is_empty() {
            return;
        }
        let mut covered = BTreeSet::new();
        for (&(due, phase), rows) in &mut self.past {
            Self::join(&mut covered, self.covered.get(&due), phase, rows);
        }
        covered.clear();
        for (&(due, phase), rows) in self.past.iter_mut().rev() {
            Self::join(&mut covered, self.covered.get(&due), phase, rows);
        }
    }

    fn join(
        covered: &mut BTreeSet<String>,
        journaled: Option<&BTreeSet<String>>,
        phase: Phase,
        rows: &mut Vec<Observation>,
    ) {
        if phase == Phase::Deadline
            && let Some(schedules) = journaled
        {
            covered.extend(schedules.iter().cloned());
        }
        rows.retain_mut(|observation| {
            if observation.scope == Scope::Pass {
                return true;
            }
            let schedule = observation.row["schedule"].as_str().unwrap();
            if observation.row["missing_tick"] == false {
                if phase == Phase::Observed {
                    covered.remove(schedule);
                }
            } else if covered.contains(schedule) {
                if observation.scope == Scope::Tick {
                    return false;
                }
                observation.scope = Scope::Pass;
            }
            true
        });
    }

    fn record(
        &mut self,
        due: Time,
        grace: u64,
        tick: Option<Time>,
        tick_checked: bool,
        observation: Observation,
    ) {
        // Both records can be present by the first check after a deadline.
        let late = |at: Time| (at - due).num_seconds() > grace as i64;
        let missed = tick.is_some_and(late);
        if missed && !tick_checked
            || !missed && stamp(&observation.row["ended_at"]).is_some_and(late)
        {
            let mut deadline = observation.clone();
            deadline.row["missing_tick"] = json!(missed);
            deadline.row["state"] = json!("overdue");
            self.past
                .entry((due, Phase::Deadline))
                .or_default()
                .push(deadline);
        }
        self.replay(due, observation.row, observation.scope);
    }
}

impl Job {
    async fn tick_dates(&self, hub: &dyn Hub) -> Result<Vec<Time>> {
        let prefix = format!("{}.", observed(&self.schedule)?);
        Ok(hub
            .doc_keys(&prefix)
            .await?
            .into_iter()
            .filter_map(|key| key.strip_prefix(&prefix).and_then(parse_stamp))
            .collect())
    }

    // Sample both sides of a tick even when it belongs to another
    // repository on a staggered cadence. A long silence stays sparse.
    fn outstanding(&self, first: Time, start: u64, end: u64, dates: &[Time]) -> BTreeSet<u64> {
        let mut slots = BTreeSet::from([start, end]);
        for &due in dates {
            let Ok(delta) = u64::try_from((due - first).num_seconds()) else {
                continue;
            };
            let index = delta / self.every_seconds.max(1);
            if (start..=end).contains(&index) {
                slots.insert(index);
                if index < end {
                    slots.insert(index + 1);
                }
            }
        }
        slots
    }

    fn cursor_key(&self) -> String {
        json!([
            self.repo,
            self.schedule,
            self.source,
            self.unit,
            self.first_due,
            self.every_seconds
        ])
        .to_string()
    }

    pub(super) fn prepare(&self, history: &mut History, now: Time) {
        if self.enabled
            && let Some(first) = parse_stamp(&self.first_due)
        {
            let period = self.every_seconds.max(1);
            let job = history
                .schedules
                .entry(self.schedule.clone())
                .or_default()
                .entry(self.cursor_key())
                .or_insert_with(|| Timeline {
                    first,
                    period,
                    cursor: Cursor::default(),
                    enabled: true,
                });
            job.enabled = true;
            job.cursor.resume(first, now, period);
        }
    }

    pub(super) async fn status(
        &self,
        hub: &dyn Hub,
        doc: &Value,
        rules: &Rules,
        duplicate: bool,
        now: Time,
        mut history: Option<&mut History>,
    ) -> Result<Value> {
        let key = self.cursor_key();
        let mut row = json!({"repo":self.repo,"schedule":self.schedule,"due":self.first_due,"state":"off","missing_tick":false});
        let previous = history
            .as_ref()
            .and_then(|h| h.schedules.get(&self.schedule)?.get(&key));
        let was_configured = previous.is_some();
        let mut before = previous.map(|job| job.cursor.clone()).unwrap_or_default();
        if !duplicate && !self.enabled {
            if let Some(h) = history {
                if !before.suspended {
                    before.suspended = true;
                    // A job first seen disabled has no known enabled period.
                    before.suspended_at = was_configured.then_some(now);
                }
                h.checked.insert(key, before);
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
            // A later disable must only skip slots due after that change.
            if let Some(h) = history {
                h.checked.insert(key, before);
            }
            row["state"] = json!("not_due");
            return Ok(row);
        }
        // Stage each scan from the last durable cursor. If pass evidence
        // fails, still check tick deadlines. If even an older tick is
        // unreadable, reconcile readable ticks without consuming history.
        let open = history
            .as_ref()
            .and_then(|h| h.open_ticks.get(&self.schedule))
            .copied();
        for scan in [Scan::All, Scan::Ticks, Scan::Isolated(open)] {
            let mut cursor = before.clone();
            let mut staged = History::default();
            let recording = history.as_deref().map(|h| (scan, &mut staged, h));
            match self
                .inspect(hub, row.clone(), first, now, &mut cursor, recording)
                .await
            {
                Ok(report) => {
                    if let Some(h) = history {
                        h.checked.insert(key, cursor);
                        h.unreadable_ticks.extend(staged.unreadable_ticks);
                        for (due, schedules) in staged.covered {
                            h.covered.entry(due).or_default().extend(schedules);
                        }
                        for (slot, rows) in staged.past {
                            h.past.entry(slot).or_default().extend(rows);
                        }
                    }
                    return Ok(report);
                }
                Err(e) if e.is::<HubError>() => {
                    if scan == Scan::All {
                        row["problem"] = json!("evidence");
                        if let Some(h) = &mut history {
                            h.unreadable
                                .insert((self.repo.clone(), self.schedule.clone()));
                        }
                    } else if history.is_none() {
                        break;
                    }
                }
                Err(e) => return Err(e),
            }
        }
        if let Some(h) = history {
            h.checked.insert(key, before);
            h.unreadable_ticks.insert(self.schedule.clone());
        }
        row["state"] = json!("overdue");
        Ok(row)
    }

    async fn inspect(
        &self,
        hub: &dyn Hub,
        row: Value,
        first: Time,
        now: Time,
        cursor: &mut Cursor,
        mut recording: Option<(Scan, &mut History, &History)>,
    ) -> Result<Value> {
        let elapsed = (now - first).num_seconds() as u64;
        let period = self.every_seconds.max(1);
        let slot = |index: u64| first + Duration::seconds((index * period) as i64);
        let current = elapsed / period;
        let expired = elapsed
            .checked_sub(self.grace_seconds)
            .map(|n| n / period)
            .max(cursor.through)
            .max(cursor.ticks_through)
            .max(cursor.isolated_gaps.last().copied());
        let mut latest = None;
        let mut dates = None;
        let isolated = matches!(recording, Some((Scan::Isolated(_), ..)));
        if let Some((scan, ref mut history, previous)) = recording {
            let ticks_only = scan != Scan::All;
            // A deadline can pass while the worker is still running. Its
            // eventual failure is separate evidence, even if a newer pass
            // already succeeded. Never replay the deadline itself.
            let running = if ticks_only {
                BTreeSet::new()
            } else {
                std::mem::take(&mut cursor.running)
            };
            // A delayed delivery can fill any hole, including one behind
            // a newer expired gap. Reuse the sparse listing and follow
            // only passes whose immutable tick key has appeared.
            if !ticks_only
                && cursor
                    .absent
                    .first()
                    .is_some_and(|&(i, _)| Some(i) != cursor.awaiting_tick)
            {
                let observed = self.tick_dates(hub).await?;
                for &due in &observed {
                    if let Some(i) = slot_index(first, period, due)
                        && Some(i) != cursor.awaiting_tick
                        && cursor.received(i)
                        && !cursor.skips(i)
                    {
                        // Unlike a previously running pass, this one has
                        // never had its deadline reported.
                        let (mut pass, _) = self.at(hub, row.clone(), due, now, true).await?;
                        cursor.observe(&mut pass);
                        if pass["ended_at"].is_null() {
                            cursor.running.insert(i);
                        }
                        history.replay(due, pass, Scope::Pass);
                    }
                }
                dates = Some(observed);
            }
            for i in running {
                let due = slot(i);
                let (result, _) = self.at(hub, row.clone(), due, now, true).await?;
                cursor.started |= result["started_at"].is_string();
                if result["ended_at"].is_null() {
                    cursor.running.insert(i);
                } else {
                    history.replay(due, result, Scope::Pass);
                }
            }
            let checked = if ticks_only {
                cursor.ticks_through.max(cursor.through)
            } else {
                cursor.through
            };
            if let Some(end) = expired.filter(|end| Some(*end) > checked) {
                let start = checked.map_or(0, |n| n + 1);
                // A readable tick between two gaps separates the openings,
                // even if the previous gap itself cannot yet be read.
                let mut listed = true;
                if end - start >= 2 && dates.is_none() {
                    match self.tick_dates(hub).await {
                        Err(e) if isolated && e.is::<HubError>() => listed = false,
                        result => dates = Some(result?),
                    }
                }
                let mut slots =
                    self.outstanding(first, start, end, dates.as_deref().unwrap_or_default());
                let missed_slots = previous.missed_slots(&self.schedule, first, period);
                slots.extend(missed_slots.range(start..=end));
                // Sample both sides of the resume even in a long gap
                // with no tick keys or when the listing failed.
                for &(_, last) in &cursor.pauses {
                    if (start..end).contains(&last) {
                        slots.extend([last, last + 1]);
                    }
                }
                // The previous deadline was checked, but a late tick may
                // have brought a pass that neither scan has seen yet.
                if cursor.awaiting_tick == checked {
                    slots.extend(checked);
                }
                let mut gap = Gap::Clear;
                let mut deferred = false;
                let mut next = start;
                for i in slots {
                    if deferred && i != end {
                        continue;
                    }
                    // Without a listing, two sampled misses can hide a
                    // recovery between them. Don't advance the first alert
                    // to the second slot until that interval is readable.
                    if !listed && i > next && gap.has_miss() {
                        gap = Gap::Unresolved;
                    }
                    if scan == Scan::All && i > next {
                        cursor.wait_for(next, i - 1);
                    }
                    next = i + 1;
                    let due = slot(i);
                    if cursor.skips(i) {
                        if previous
                            .matching(&self.schedule, due)
                            .any(|(job, j)| job.expected(j, due, now))
                        {
                            // Another job covered this slot but may now be
                            // disabled. Only its tick can end the outage.
                            let Some(tick) = self.peer_tick(hub, due, isolated).await? else {
                                gap = Gap::Unresolved;
                                continue;
                            };
                            if stamp(&tick["due"]) == Some(due) {
                                history.recover_tick(due, &row);
                                gap = Gap::Clear;
                            }
                            continue;
                        }
                        // A sparse scan can discover both outages together.
                        // Replay the intervening suspension as a recovery.
                        if gap == Gap::Unseen {
                            deferred = true;
                        } else if gap != Gap::Clear {
                            history.recover_tick(due, &row);
                        }
                        gap = Gap::Clear;
                        continue;
                    }
                    let journaled = missed_slots.contains(&i);
                    if journaled {
                        history.covered(&self.schedule, due);
                    }
                    let (mut past, tick) = match self.at(hub, row.clone(), due, now, true).await {
                        Err(e) if isolated && e.is::<HubError>() => {
                            // The alert may already have closed against a
                            // newer tick. The cursor still knows which slot
                            // was missing and which tick broke the outage.
                            if cursor.current_tick == Some(i) {
                                history.recover_tick(due, &row);
                                gap = Gap::Clear;
                            } else if gap.has_miss()
                                || cursor.awaiting_tick == Some(i)
                                || journaled
                                || scan == Scan::Isolated(Some(due))
                            {
                                gap = Gap::Unresolved;
                            } else {
                                gap = Gap::Unseen;
                            }
                            if i == end {
                                // A readable current tick can still supersede
                                // this report during grace.
                                let mut unknown = row.clone();
                                unknown["due"] = json!(utc_stamp(due));
                                unknown["state"] = json!("overdue");
                                latest = Some(unknown);
                                gap = Gap::Unresolved;
                            }
                            continue;
                        }
                        result => result?,
                    };
                    let revisiting = Some(i) == checked;
                    let missed_before = previous
                        .matching(&self.schedule, due)
                        .any(|(job, j)| job.cursor.missed(j, due, tick));
                    let known =
                        revisiting || Some(i) <= cursor.ticks_through || journaled || missed_before;
                    if missed_before || known && tick.is_none() {
                        history.covered(&self.schedule, due);
                    }
                    if !known
                        && tick.is_none()
                        && let Some(next_due) = previous.next_checked(&self.schedule, due)
                        && (next_due > slot(end) || slot_index(first, period, next_due).is_none())
                    {
                        // Only the peer's tick belongs in this replay. Its
                        // deadline must never advance our pass cursor.
                        if let Some(peer) = self.peer_tick(hub, next_due, isolated).await? {
                            if previous
                                .matching(&self.schedule, next_due)
                                .any(|(job, j)| job.cursor.missed(j, next_due, stamp(&peer["at"])))
                            {
                                history.covered(&self.schedule, next_due);
                            }
                            if stamp(&peer["due"]) == Some(next_due) {
                                history.recover_tick(next_due, &row);
                            }
                        } else {
                            gap = Gap::Unresolved;
                        }
                    }
                    if isolated && !revisiting {
                        cursor.observe(&mut past);
                        let missed = tick
                            .is_none_or(|at| (at - due).num_seconds() > self.grace_seconds as i64);
                        // Keep the report current, but don't journal a new
                        // opening ahead of a possible earlier outage. An
                        // unseen slot can share the next miss only until
                        // a timely tick or suspension separates them.
                        deferred |= gap == Gap::Unresolved && missed && !known
                            || gap == Gap::Unseen && !missed;
                        // If only the start of an older run is readable,
                        // don't consume it before finding out whether a
                        // tick separates it from the open miss.
                        if let Scan::Isolated(Some(open)) = scan {
                            deferred |= due < open && tick.is_none() && !known;
                        }
                        if deferred {
                            if i == end {
                                gap = if tick.is_some() {
                                    Gap::Clear
                                } else {
                                    Gap::Unresolved
                                };
                                latest = Some(past);
                            }
                            continue;
                        }
                        if missed {
                            cursor.isolated_gaps.insert(i);
                        }
                    } else {
                        if scan == Scan::All && !revisiting && tick.is_none() {
                            cursor.wait_for(i, i);
                        }
                        cursor.track(i, tick, &mut past);
                    }
                    if i == end {
                        latest = Some(past.clone());
                    }
                    if tick.is_some() {
                        gap = Gap::Clear;
                    } else if gap == Gap::Unresolved {
                        continue;
                    } else {
                        gap = Gap::Missing;
                    }
                    // A known gap with no tick has no new tick evidence.
                    // Only a pass scan catching up can have work left here.
                    let scope = if known && tick.is_none() {
                        if ticks_only || revisiting {
                            continue;
                        }
                        Scope::Pass
                    } else if ticks_only || cursor.reported.contains(&i) {
                        Scope::Tick
                    } else {
                        Scope::Both
                    };
                    history.record(
                        due,
                        self.grace_seconds,
                        tick,
                        known,
                        Observation { row: past, scope },
                    );
                }
                if gap == Gap::Unresolved {
                    history.unreadable_ticks.insert(self.schedule.clone());
                }
                cursor.advance(scan, end, self.grace_seconds);
            }
        }
        // Continue checking the last expired slot for recovery until a new
        // automatic tick arrives. Grace alone never closes an alarm.
        let fallback = expired.filter(|&i| !cursor.skips(i));
        if cursor.skips(current) {
            let mut idle = row;
            idle["due"] = json!(utc_stamp(slot(current)));
            idle["state"] = json!("not_due");
            return Ok(idle);
        }
        if fallback != Some(current) {
            // Start with the newest slot. A blank row still in grace
            // cannot supersede an earlier failure or recovery. Search
            // the sparse listing on cold checks with overlapping grace.
            let start = expired.map_or(0, |i| i + 1);
            let mut next = Some(current);
            while let Some(candidate) = next {
                match self.at(hub, row.clone(), slot(candidate), now, false).await {
                    Err(e)
                        if isolated
                            && e.is::<HubError>()
                            && cursor.current_tick == Some(candidate) =>
                    {
                        let mut known = row;
                        known["due"] = json!(utc_stamp(slot(candidate)));
                        known["state"] = json!("overdue");
                        return Ok(known);
                    }
                    Err(e) if isolated && fallback.is_some() && e.is::<HubError>() => (),
                    result => {
                        let (mut present, tick) = result?;
                        if tick.is_some() {
                            cursor.in_grace(candidate, &present);
                            if let Some((_, history, _)) = recording {
                                history.unreadable_ticks.remove(&self.schedule);
                            }
                            cursor.observe(&mut present);
                            return Ok(present);
                        }
                        if candidate == current && fallback.is_none() {
                            latest = Some(present);
                        }
                    }
                }
                next = if candidate == current && start < current {
                    self.earlier_in_grace(hub, cursor, first, start..current, dates.take())
                        .await?
                } else {
                    None
                };
            }
        }
        if let Some(latest) = latest {
            return Ok(latest);
        }
        let index = fallback.unwrap_or(current);
        let (mut latest, tick) = self.at(hub, row, slot(index), now, true).await?;
        cursor.track(index, tick, &mut latest);
        Ok(latest)
    }

    async fn earlier_in_grace(
        &self,
        hub: &dyn Hub,
        cursor: &Cursor,
        first: Time,
        range: std::ops::Range<u64>,
        dates: Option<Vec<Time>>,
    ) -> Result<Option<u64>> {
        let prior = cursor.current_tick.filter(|i| range.contains(i));
        let last = range.end - 1;
        if prior == Some(last) || range.start == last {
            return Ok((!cursor.skips(last)).then_some(last));
        }
        let observed = match dates {
            Some(dates) => dates,
            None => self.tick_dates(hub).await?,
        };
        let newest = observed
            .into_iter()
            .filter_map(|due| slot_index(first, self.every_seconds.max(1), due))
            .filter(|&i| range.contains(&i) && !cursor.skips(i))
            .max();
        Ok(prior.max(newest))
    }

    // A denied peer read leaves an unknown boundary on the final scan.
    // Keep checking independent slots without committing past the fault.
    async fn peer_tick(&self, hub: &dyn Hub, due: Time, isolated: bool) -> Result<Option<Value>> {
        match self.tick(hub, due).await {
            Err(e) if isolated && e.is::<HubError>() => Ok(None),
            result => result.map(Some),
        }
    }

    async fn tick(&self, hub: &dyn Hub, due: Time) -> Result<Value> {
        let key = format!("{}.{}", observed(&self.schedule)?, utc_stamp(due));
        read(hub, &key).await
    }

    async fn at(
        &self,
        hub: &dyn Hub,
        mut row: Value,
        due: Time,
        now: Time,
        late: bool,
    ) -> Result<(Value, Option<Time>)> {
        let tick = self.tick(hub, due).await?;
        row["due"] = json!(utc_stamp(due));
        let seen = stamp(&tick["due"]) == Some(due);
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
    fn checked(&self, i: u64) -> bool {
        Some(i) <= self.through.max(self.ticks_through) && !self.skips(i)
    }

    fn missed(&self, i: u64, due: Time, tick: Option<Time>) -> bool {
        if !self.checked(i) {
            return false;
        }
        if self.prior_misses.contains(&i) {
            return true;
        }
        let Some(at) = tick else { return true };
        // Retain the old deduplication rule for cursors without grace history.
        let runs = self.checked_grace.partition_point(|&(first, _)| first <= i);
        self.checked_grace[..runs]
            .last()
            .is_none_or(|&(_, grace)| (at - due).num_seconds() > grace as i64)
    }

    fn advance(&mut self, scan: Scan, end: u64, grace: u64) {
        let checked = self.through.max(self.ticks_through);
        match scan {
            Scan::Isolated(_) => return,
            Scan::Ticks => self.ticks_through = Some(end),
            Scan::All => {
                self.reported.retain(|&i| i > end);
                self.through = Some(end);
                self.ticks_through = None;
            }
        }
        if Some(end) > checked
            && self
                .checked_grace
                .last()
                .is_none_or(|&(_, prior)| prior != grace)
        {
            self.checked_grace
                .push((checked.map_or(0, |last| last + 1), grace));
        }
        self.prior_misses.extend(self.isolated_gaps.range(..=end));
        self.isolated_gaps.retain(|&i| i > end);
    }

    fn resume(&mut self, first: Time, now: Time, period: u64) {
        if !std::mem::take(&mut self.suspended) {
            return;
        }
        // Older journals only knew the job was off. Preserve their policy
        // of skipping the unchecked slots up to the resume.
        let at = self.suspended_at.take().unwrap_or(first);
        let index = |t: Time| {
            let i = (t - first).num_seconds().max(0) as u64 / period;
            i + u64::from(first + Duration::seconds((i * period) as i64) < t)
        };
        let start = index(at).max(self.through.map_or(0, |i| i + 1));
        let after = index(now);
        if start < after {
            // Keep the skipped slots for later backfills by other jobs.
            match self.pauses.last_mut() {
                Some((_, last)) if *last + 1 >= start => *last = after - 1,
                _ => self.pauses.push((start, after - 1)),
            }
        }
    }

    fn skips(&self, i: u64) -> bool {
        self.skipped.is_some_and(|last| i <= last)
            || self.pauses.iter().any(|&(a, b)| (a..=b).contains(&i))
    }

    fn in_grace(&mut self, i: u64, row: &Value) {
        self.current_tick = Some(i);
        if row["ended_at"].is_string() {
            self.reported.insert(i);
        }
    }

    fn wait_for(&mut self, first: u64, last: u64) {
        match self.absent.last_mut() {
            Some((_, end)) if *end + 1 == first => *end = last,
            _ => self.absent.push((first, last)),
        }
    }

    fn received(&mut self, i: u64) -> bool {
        let n = self.absent.partition_point(|&(_, end)| end < i);
        let Some(&(first, last)) = self.absent.get(n) else {
            return false;
        };
        if i < first {
            return false;
        }
        self.absent.remove(n);
        if i < last {
            self.absent.insert(n, (i + 1, last));
        }
        if first < i {
            self.absent.insert(n, (first, i - 1));
        }
        true
    }

    fn track(&mut self, i: u64, tick: Option<Time>, row: &mut Value) {
        // Only a newly arrived tick behind the pass cursor needs a retry
        // on read failure. A settled pass must stay out of running.
        let retry = row["problem"] == "evidence"
            && self.awaiting_tick == Some(i)
            && Some(i) <= self.through;
        if tick.is_some() && row["ended_at"].is_null() && (row["problem"].is_null() || retry) {
            self.running.insert(i);
        }
        if tick.is_some() {
            self.received(i);
        }
        self.awaiting_tick = tick.is_none().then_some(i);
        self.observe(row);
    }

    fn observe(&mut self, row: &mut Value) {
        if row["started_at"].is_string() {
            self.started = true;
        } else if self.started && row["state"] == "never_started" {
            row["state"] = json!("overdue");
        }
    }
}
