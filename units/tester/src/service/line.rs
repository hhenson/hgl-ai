//! What a run waits for before it starts, as its own record states it. The
//! runs of one tester stand in one line, and each one writes only its own
//! place there. A run that waits for the result of another is not in the
//! line: it needs no place.
use super::*;
use crate::{config::Builder, driver::figures};
use hgl_ai_kit::{
    contract::Open,
    fleet::{Asked, Class, Takes},
};

const PLACE_WAIT: &str = "place_wait";

/// How the reason starts where the run waits for another one, whose id follows.
pub(super) const WAITS_FOR_RUN: &str = "waits for test run ";

#[derive(Clone, Copy, PartialEq)]
pub(super) enum At {
    /// Every place of this host is taken.
    Place,
    Runs,
    /// It runs in a reserved place, which only short runs get.
    Short,
}

/// How many runs may run at a time.
#[derive(Clone, Copy, Default, PartialEq)]
pub(super) struct Limits {
    slots: u32,
    /// Extra places for short runs.
    short_slots: u32,
    short_minutes: u32,
    short_wait_seconds: u32,
}

impl Limits {
    /// By the host file alone, until the figures are followed.
    pub(super) fn of_file(cfg: &Builder) -> Self {
        Self {
            slots: cfg.slots.unwrap_or(cfg.concurrency.max(1)),
            short_slots: cfg.short_slots.unwrap_or(figures::SHORT_SLOTS),
            short_minutes: cfg.short_minutes.unwrap_or(figures::SHORT_MINUTES),
            short_wait_seconds: cfg
                .short_wait_seconds
                .unwrap_or(figures::SHORT_WAIT_SECONDS),
        }
    }

    /// By the figures in force, as `Lane::step_figures` reports them.
    pub(super) fn of_figures(figures: &Value) -> Option<Self> {
        let of = |name: &str| figures[name].as_u64().map(|n| n as u32);
        Some(Self {
            slots: of("slots")?,
            short_slots: of("short_slots")?,
            short_minutes: of("short_minutes")?,
            short_wait_seconds: of("short_wait_seconds").unwrap_or(figures::SHORT_WAIT_SECONDS),
        })
    }
}

/// How long such a run usually takes here.
#[derive(Clone, Copy, PartialEq)]
enum Usual {
    /// It is being looked up.
    Pending,
    /// Nothing tells. The run counts as long.
    Unknown,
    Known(u64),
}

struct Entry {
    id: String,
    gate: bool,
    repo: String,
    at: At,
    usual: Usual,
    checking_recipe: bool,
    /// A fixed main, which stands behind every gate, Ready and other run.
    last: bool,
    /// Not known of a run that an earlier tester has. Such a one does not wait.
    ask: Option<offer::Ask>,
}

impl Entry {
    fn class(&self) -> u8 {
        match (self.gate, self.last) {
            (true, _) => 0,
            (false, false) => 1,
            (false, true) => 2,
        }
    }
}

/// Entries keep arrival order within each class.
#[derive(Default)]
pub(super) struct Line {
    entries: Vec<Entry>,
    limits: Limits,
    pub(super) draining: bool,
    pub(super) returned: BTreeSet<String>,
    pub(super) starts: u64,
    /// Those that an earlier tester still has.
    held: BTreeSet<String>,
    /// Nothing counts the memory of two testers: no run starts beside a held one.
    pub(super) apart: bool,
    /// What a dead tester left could not be seen, or may still run: no run starts.
    pub(super) fenced: bool,
}

impl Line {
    pub(super) fn with(limits: Limits) -> Self {
        Self {
            limits,
            ..Self::default()
        }
    }

    /// Ordinary places. Extra short places are counted separately.
    pub(super) fn limit(&self) -> u64 {
        self.limits.slots.into()
    }

    /// Whether the extra places count too, one run at a time is all that this host has.
    pub(super) fn one_at_a_time(&self) -> bool {
        self.limits.slots.saturating_add(self.limits.short_slots) <= 1
    }

    /// Whether the runs of an earlier tester keep every place here.
    pub(super) fn held_back(&self) -> bool {
        self.apart && !self.held.is_empty()
    }

    /// Count the run `id` that an earlier tester still has. Which kind of place it has is
    /// not known here: the ordinary ones fill first ([`Line::seat_held`]).
    pub(super) fn hold(&mut self, id: &str, repo: &str, gate: bool) {
        self.insert(Entry {
            id: id.to_owned(),
            gate,
            repo: repo.to_owned(),
            at: At::Short,
            usual: Usual::Unknown,
            checking_recipe: false,
            // It waits for no place, so it yields to none.
            last: false,
            ask: None,
        });
        self.held.insert(id.to_owned());
        self.seat_held();
    }

    /// A held run in an extra place can be a long one. So it gets each ordinary place that
    /// is free, before any run that waits.
    fn seat_held(&mut self) {
        let free = (self.limits.slots as usize).saturating_sub(self.count(At::Runs));
        let short = |e: &&mut Entry| e.at == At::Short && self.held.contains(&e.id);
        for entry in self.entries.iter_mut().filter(short).take(free) {
            entry.at = At::Runs;
        }
    }

    pub(super) fn resize(&mut self, limits: Limits) -> bool {
        let changed = std::mem::replace(&mut self.limits, limits) != limits;
        self.seat_held();
        changed
    }

    fn count(&self, at: At) -> usize {
        self.entries.iter().filter(|e| e.at == at).count()
    }

    /// Runs in ordinary places, and those that wait.
    pub(super) fn counts(&self) -> (usize, usize) {
        (self.count(At::Runs), self.count(At::Place))
    }

    fn ids(&self, which: impl Fn(At) -> bool) -> Vec<&str> {
        let those = self.entries.iter().filter(|e| which(e.at));
        those.map(|e| e.id.as_str()).collect()
    }

    /// Every run that runs, in whichever place.
    pub(super) fn running(&self) -> Vec<&str> {
        self.ids(|at| at != At::Place)
    }

    pub(super) fn running_short(&self) -> Vec<&str> {
        self.ids(|at| at == At::Short)
    }

    /// Whether a reserved place may be for this run. While its time is looked up it may
    /// be, so that those behind it do not pass it by a faster answer.
    fn may_be_short(&self, entry: &Entry) -> bool {
        let most = u64::from(self.limits.short_minutes) * 60_000;
        match entry.usual {
            Usual::Pending => true,
            Usual::Unknown => false,
            Usual::Known(ms) => ms <= most,
        }
    }

    fn free_place(&self) -> Option<At> {
        if self.count(At::Runs) < self.limits.slots as usize {
            Some(At::Runs)
        } else if self.count(At::Short) < self.limits.short_slots as usize {
            Some(At::Short)
        } else {
            None
        }
    }

    pub(super) fn waiting_can_use_free_place(&self) -> bool {
        match self.free_place() {
            Some(At::Runs) => self.next(At::Runs).is_some() || !self.returned.is_empty(),
            Some(At::Short) => !self.draining && self.next(At::Short).is_some(),
            _ => false,
        }
    }

    // Builder's Held::order uses the same repository gate policy.
    // hgl-ai#6952 brings both implementations together.
    fn running_gates(&self) -> HashMap<&str, usize> {
        let mut running = HashMap::new();
        for entry in self.entries.iter().filter(|e| e.gate && e.at != At::Place) {
            *running.entry(entry.repo.as_str()).or_default() += 1;
        }
        running
    }

    fn priority(entry: &Entry, running: &HashMap<&str, usize>) -> (u8, usize) {
        let load = if entry.gate {
            running.get(entry.repo.as_str()).copied().unwrap_or(0)
        } else {
            0
        };
        (entry.class(), load)
    }

    /// The runs that wait for a place and for nothing else, with their index in the line.
    fn eligible(&self) -> impl Iterator<Item = (usize, &Entry)> {
        // A Ready whose recipe is still read has its place before a fixed main already.
        let checking = self.entries.iter().any(|e| e.checking_recipe);
        self.entries
            .iter()
            .enumerate()
            .filter(move |(_, e)| e.at == At::Place && !e.checking_recipe && !(e.last && checking))
    }

    fn next(&self, at: At) -> Option<usize> {
        let running = self.running_gates();
        self.eligible()
            .filter(|(_, e)| at == At::Runs || self.may_be_short(e))
            .min_by_key(|(_, e)| Self::priority(e, &running))
            .filter(|(_, e)| at == At::Runs || e.usual != Usual::Pending)
            .map(|(index, _)| index)
    }

    /// Pick the highest-priority eligible run, using line order for ties.
    fn take(&mut self, id: &str) -> bool {
        if self.draining || self.fenced || self.held_back() {
            return false;
        }
        let Some(at) = self.free_place() else {
            return false;
        };
        let Some(index) = self.next(at) else {
            return false;
        };
        let next = &mut self.entries[index];
        if next.id != id {
            return false;
        }
        next.at = at;
        true
    }

    /// The lookup for a run in the line has ended. Whether that changes anything.
    fn learn(&mut self, id: &str, usual: Usual) -> bool {
        let Some(own) = self.entries.iter_mut().find(|e| e.id == id) else {
            return false;
        };
        std::mem::replace(&mut own.usual, usual) != usual
    }

    #[cfg(test)]
    pub(super) fn note_test_duration(&mut self, id: &str, ms: u64) {
        assert!(self.learn(id, Usual::Known(ms)));
    }

    fn insert(&mut self, entry: Entry) {
        // Keep arrival order within each class. A promoted leader joins the other gates.
        let at = self.entries.partition_point(|e| e.class() <= entry.class());
        self.entries.insert(at, entry);
    }

    fn promote(&mut self, id: &str) -> bool {
        let Some(i) = self.entries.iter().position(|e| e.id == id && !e.gate) else {
            return false;
        };
        let mut leader = self.entries.remove(i);
        leader.gate = true;
        self.insert(leader);
        true
    }

    pub(super) fn leave(&mut self, id: &str) {
        self.entries.retain(|e| e.id != id);
        self.held.remove(id);
        self.seat_held();
    }

    /// What this host offers now. Extra places for short runs are not counted, as in `used`
    /// of the resource row. A run that waits for more than a place is not listed.
    pub(super) fn offer(&self) -> offer::Work {
        let running = self.running_gates();
        let mut waiting: Vec<_> = self.eligible().map(|(_, e)| e).collect();
        // Stable, so those alike keep their order in the line.
        waiting.sort_by_key(|e| Self::priority(e, &running));
        let all = waiting.len() + self.returned.len();
        let waiting: Vec<_> = waiting
            .into_iter()
            .filter_map(|e| {
                let ask = e.ask?;
                // A leader that a gate waits for goes as a gate.
                let class = if e.gate { Class::Gate } else { ask.class };
                Some(Asked {
                    id: e.id.clone(),
                    class: Open::Known(class),
                    // No record of a run or a build tells it.
                    priority: false,
                    repo: offer::repo(&e.repo),
                    asked_at: ask.at,
                })
            })
            .take(offer::MOST)
            .collect();
        let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
        offer::Work {
            takes: self.takes(),
            places: self.limits.slots,
            used: count(self.count(At::Runs)),
            running_gates: running
                .iter()
                .filter_map(|(repo, n)| Some((offer::repo(repo)?, count(*n))))
                .collect(),
            waiting_more: count(all - waiting.len()),
            waiting,
        }
    }

    /// Whether a run that comes now can start here once a place is free ([`Line::take`]).
    fn takes(&self) -> Takes {
        let why = if self.draining {
            "drain: the tester is stopping and starts no run"
        } else if self.fenced {
            "stopped: a command of an earlier run may still run"
        } else if self.held_back() {
            "handover: an earlier tester still runs its tests"
        } else {
            return Takes::Yes;
        };
        Takes::No { why: why.into() }
    }

    /// The position of a run that waits for an ordinary place, from 1, and why.
    pub(super) fn of(&self, id: &str, host: &str, places: usize) -> Option<(usize, String)> {
        let (index, own) = self.entries.iter().enumerate().find(|(_, e)| e.id == id)?;
        match own.at {
            At::Runs | At::Short => None,
            At::Place => {
                let runs = if places == 1 { "run" } else { "runs" };
                let why = if own.checking_recipe {
                    "waits for the packed test recipe".into()
                } else {
                    format!("waits for a free place: {host} has {places} test {runs} at a time")
                };
                let running = self.running_gates();
                let own_rank = (Self::priority(own, &running), index);
                let ahead = self
                    .entries
                    .iter()
                    .enumerate()
                    .filter(|(i, e)| {
                        e.at == At::Place
                            && !e.checking_recipe
                            && (Self::priority(e, &running), *i) < own_rank
                    })
                    .count();
                Some((ahead + 1, why))
            }
        }
    }
}

/// A run in the line, until it is dropped.
pub(super) struct Turn {
    // Holding a place does not mean the run has left the durable queue.
    pub(super) queued: bool,
    pool: Option<Arc<crate::driver::admission::Host>>,
    line: Arc<tokio::sync::watch::Sender<Line>>,
    id: String,
}

impl Turn {
    pub(super) fn recipe_checked(&self) {
        self.line.send_modify(|line| {
            if let Some(entry) = line.entries.iter_mut().find(|e| e.id == self.id) {
                entry.checking_recipe = false;
            }
        });
    }

    // A finding has no durable run to return on drain and no short-run estimate.
    pub(super) fn ordinary_only(&mut self) {
        self.queued = false;
        self.line.send_modify(|line| {
            line.learn(&self.id, Usual::Unknown);
        });
    }

    // The entry holds its place until Drop, even if the live limit falls below usage.
    pub(super) async fn acquire(&self, cancel: &Cancel) -> Result<()> {
        let mut changes = self.line.subscribe();
        loop {
            ensure!(!cancel.is_cancelled(), "ended");
            changes.mark_unchanged();
            if self.line.send_if_modified(|line| line.take(&self.id)) {
                return Ok(());
            }
            tokio::select! {
                _ = cancelled(cancel) => bail!("ended"),
                changed = changes.changed() => changed?,
            }
        }
    }
}

impl Turn {
    /// Wait again, where it stood before.
    #[cfg(unix)]
    pub(super) fn give_back(&self) {
        self.line.send_modify(|line| {
            if let Some(entry) = line.entries.iter_mut().find(|e| e.id == self.id) {
                entry.at = At::Place;
            }
        });
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        self.line.send_modify(|line| {
            if line.draining && self.queued {
                line.returned.insert(self.id.clone());
            }
            line.leave(&self.id);
        });
        if let Some(pool) = &self.pool {
            pool.forget_gate(&self.id);
        }
    }
}

/// The outcome of `work`. `aside` runs beside it, and is dropped at its end.
pub(super) async fn beside<T>(work: impl Future<Output = T>, aside: impl Future<Output = ()>) -> T {
    tokio::pin!(work);
    tokio::select! {
        biased;
        done = &mut work => return done,
        _ = aside => {}
    }
    work.await
}

/// A run that starts or ends waits for nothing.
pub(super) fn clear(r: &mut Value) {
    if let Some(r) = r.as_object_mut() {
        r.remove("waiting_jobs");
        r.remove("held_jobs");
        r.remove("admission");
        r.remove("fetching");
        r.remove("queue_position");
        r.remove("reason");
    }
}

pub(super) fn clear_finished(r: &mut Value) {
    clear(r);
    r.as_object_mut().unwrap().remove(PLACE_WAIT);
}

/// Leave a saved warning visible while the next owner rebuilds the line.
pub(super) fn clear_for_requeue(r: &mut Value) {
    clear(r);
    if let Some(warning) = r[PLACE_WAIT]["warning"].as_str() {
        r["reason"] = warning.to_owned().into();
    }
}

fn set_wait_status(r: &mut Value, at: Option<usize>, why: &str) {
    let reason = match r[PLACE_WAIT]["warning"].as_str() {
        Some(warning) => format!("{why}. {warning}"),
        None => why.to_owned(),
    };
    clear(r);
    if let Some(at) = at {
        r["queue_position"] = at.into();
    }
    r["reason"] = reason.into();
}

/// Write what a queued run waits for, once.
pub(super) async fn state(
    h: &dyn Hub,
    id: &str,
    claim: (&str, usize),
    at: Option<usize>,
    why: &str,
) -> Result<()> {
    amend(h, id, |r| {
        ensure!(rescue::claim(r) == claim, "claim changed");
        ensure!(r["status"] == "queued", "ended");
        set_wait_status(r, at, why);
        Ok(true)
    })
    .await
    .map(drop)
}

impl Worker {
    pub(super) fn promote(&self, id: &str) {
        self.line.send_if_modified(|line| {
            if !line.promote(id) {
                return false;
            }
            if let Some(pool) = self.lane.pool() {
                pool.promote(id);
            }
            true
        });
    }

    #[cfg(test)]
    pub(super) fn enter(&self, id: &str) -> Turn {
        self.enter_run(id, "", false)
    }

    #[cfg(test)]
    pub(super) fn enter_run(&self, id: &str, repo: &str, gate: bool) -> Turn {
        let class = if gate { Class::Gate } else { Class::Other };
        let at = hgl_ai_kit::Time::UNIX_EPOCH;
        self.enter_run_checking(id, repo, gate, false, false, offer::Ask { class, at })
    }

    pub(super) fn enter_run_checking(
        &self,
        id: &str,
        repo: &str,
        gate: bool,
        checking_recipe: bool,
        last: bool,
        ask: offer::Ask,
    ) -> Turn {
        let id = id.to_owned();
        let entry = Entry {
            id: id.clone(),
            gate,
            repo: repo.to_owned(),
            at: At::Place,
            usual: Usual::Pending,
            checking_recipe,
            last,
            ask: Some(ask),
        };
        self.line.send_modify(|line| line.insert(entry));
        Turn {
            queued: true,
            pool: self.lane.pool().cloned(),
            line: self.line.clone(),
            id,
        }
    }

    /// `acquire`, and until then the record states what the run waits for, and
    /// its usual time is looked up. A hub that is away holds up neither the
    /// run nor those behind it.
    pub(super) async fn wait_for_place(
        &self,
        h: &dyn Hub,
        r: &Value,
        b: &Value,
        turn: &Turn,
        cancel: &Cancel,
        checked: Option<&lane::PackedRecipe>,
    ) -> Result<()> {
        let aside = async {
            tokio::join!(
                self.keep_stated(h, &turn.id),
                self.learn_usual(h, r, b, checked)
            );
        };
        let clock = h.clock();
        beside(self.take_place(clock.as_ref(), turn, cancel), aside).await
    }

    /// Tell the line how long the run `r` of the build `b` usually takes here. Those
    /// behind it wait for that, so all of the lookup has one deadline: it ends as
    /// unknown also while the hub is away.
    pub(super) async fn learn_usual(
        &self,
        h: &dyn Hub,
        r: &Value,
        b: &Value,
        checked: Option<&lane::PackedRecipe>,
    ) {
        let id = r["id"].as_str().unwrap_or_default();
        let clock = h.clock();
        let end = clock.now() + self.lane.artifact_wait();
        let found = self.usual(h, id, r, b, end, checked).await;
        let usual = match found {
            Ok(ms) => ms.map_or(Usual::Unknown, Usual::Known),
            Err(e) => {
                tracing::warn!(%id, %e, "usual length not known, the run counts as long");
                Usual::Unknown
            }
        };
        self.line.send_if_modified(|line| line.learn(id, usual));
    }

    /// By the passes of the same tests with the recipe that the build has. Without
    /// any such pass, the builder is not asked for that recipe.
    async fn usual(
        &self,
        h: &dyn Hub,
        id: &str,
        r: &Value,
        b: &Value,
        end: chrono::DateTime<chrono::Utc>,
        checked: Option<&lane::PackedRecipe>,
    ) -> Result<Option<u64>> {
        let clock = h.clock();
        let current = async {
            let runs = retry_unreachable(h, id, || self.history(h)).await?;
            let recipe = if progress::comparable_passes(r, runs.values().map(|d| &d.value), false)
                .is_empty()
            {
                None
            } else if let Some(recipe) = checked {
                Some((recipe.recipe.clone(), recipe.revision))
            } else {
                Some(self.lane.timing_recipe(h, r, b).await?)
            };
            Ok::<_, anyhow::Error>((runs, recipe))
        };
        let (runs, recipe) = tokio::select! {
            biased;
            found = current => found?,
            () = clock.until(end) => bail!("not looked up in time"),
        };
        let Some((recipe, revision)) = recipe else {
            return Ok(None);
        };
        let values = || runs.values().map(|d| &d.value);
        let exact = progress::passes(r, values());
        if let Some(ms) = progress::median_ms(&exact, Some(revision)) {
            return Ok(Some(ms));
        }
        let steps = lane::timing_steps(&recipe, r, b)?;
        // Compare independently so a silent archive cannot hide a readable one.
        let mut groups: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for pass in progress::comparable_passes(r, values(), false) {
            if let (Some(rev), Some(build), Some(ms)) = (
                pass["recipe_rev"].as_u64(),
                pass["build"].as_str(),
                pass["wall_ms"].as_u64(),
            ) {
                let scope = (rev, pass["purpose"].as_str(), pass["test_plan"].to_string());
                groups.entry(scope).or_default().push((build, pass, ms));
            }
        }
        const PARALLEL_READS: usize = 8;
        let attempts = groups
            .values()
            .map(Vec::len)
            .sum::<usize>()
            .div_ceil(PARALLEL_READS);
        let slice = (end - clock.now()) / i32::try_from(attempts.max(1)).unwrap_or(i32::MAX);
        let clock = clock.as_ref();
        let mut reads = Vec::new();
        for ((rev, _, _), passes) in groups {
            reads.push(self.historical_times(h, clock, (end, slice), (rev, steps), passes));
        }
        let mut historical = futures::stream::iter(reads).buffer_unordered(PARALLEL_READS);
        let mut times = Vec::new();
        loop {
            tokio::select! {
                biased;
                found = historical.next() => match found {
                    Some(found) => times.extend(found),
                    None => break,
                },
                () = clock.until(end) => break,
            }
        }
        times.sort_unstable();
        Ok(times.get(times.len() / 2).copied())
    }

    async fn historical_times(
        &self,
        h: &dyn Hub,
        clock: &dyn hgl_ai_kit::Clock,
        (end, slice): (chrono::DateTime<chrono::Utc>, chrono::Duration),
        (rev, steps): (u64, u64),
        passes: Vec<(&str, &Value, u64)>,
    ) -> Vec<u64> {
        let mut tried = BTreeSet::new();
        for &(build, pass, _) in &passes {
            if !tried.insert(build) {
                continue;
            }
            let old = async {
                let build = self.lane.build(h, build).await?;
                let (recipe, actual) = self.lane.timing_recipe(h, pass, &build).await?;
                ensure!(actual == rev, "previous packed recipe changed");
                lane::timing_steps(&recipe, pass, &build)
            };
            let found = tokio::select! {
                biased;
                found = old => found.ok(),
                () = clock.until((clock.now() + slice).min(end)) => None,
            };
            if let Some(prior) = found {
                return if steps == prior {
                    passes.into_iter().map(|(_, _, ms)| ms).collect()
                } else {
                    Vec::new()
                };
            }
        }
        Vec::new()
    }

    pub(super) async fn keep_stated(&self, h: &dyn Hub, id: &str) {
        let mut line = self.line.subscribe();
        let mut stated = None;
        let clock = h.clock();
        let entered = clock.now();
        let Ok(saved) = retry_unreachable(h, id, || get(h, id)).await else {
            return;
        };
        let started = saved.value[PLACE_WAIT]["since"]
            .as_str()
            .and_then(hgl_ai_kit::clock::parse_stamp)
            .unwrap_or(entered);
        let mut full_warning = saved.value[PLACE_WAIT]["warning"]
            .as_str()
            .map(str::to_owned);
        let deadline = |line: &Line| {
            (line.limits.short_wait_seconds > 0
                && line.limits.short_slots > 0
                && line.free_place().is_none()
                && line
                    .entries
                    .iter()
                    .any(|e| e.id == id && e.at == At::Place && e.gate))
            .then(|| started + chrono::Duration::seconds(line.limits.short_wait_seconds.into()))
        };
        loop {
            line.mark_unchanged();
            let until = {
                let current = line.borrow();
                let until = if full_warning.is_none() {
                    deadline(&current)
                } else {
                    None
                };
                if until.is_some_and(|end| clock.now() >= end) {
                    full_warning = Some(format!(
                        "extra short places are full, occupied by {}",
                        current.running_short().join(", ")
                    ));
                }
                until.filter(|_| full_warning.is_none())
            };
            let now = || {
                let current = line.borrow();
                current
                    .of(id, &self.lane.cfg.host, current.limits.slots as usize)
                    .map(|(at, why)| (at, why, full_warning.clone()))
            };
            if now() != stated {
                let write = || async {
                    let said = now();
                    if let Some((at, why, warning)) = &said {
                        amend(h, id, |r| {
                            ensure!(rescue::claim(r) == self.claim(), "claim changed");
                            ensure!(r["status"] == "queued", "ended");
                            let before = r.clone();
                            if r[PLACE_WAIT]["since"].is_null() {
                                r[PLACE_WAIT]["since"] = utc_stamp(started).into();
                            }
                            if r[PLACE_WAIT]["warning"].is_null()
                                && let Some(warning) = warning
                            {
                                r[PLACE_WAIT]["warning"] = warning.clone().into();
                            }
                            set_wait_status(r, Some(*at), why);
                            Ok(*r != before)
                        })
                        .await?;
                    }
                    Ok(said)
                };
                match retry_unreachable(h, id, write).await {
                    Ok(said) => stated = said,
                    Err(e) => tracing::warn!(%id, %e, "could not state what the run waits for"),
                }
            }
            let changed = tokio::select! {
                changed = line.changed() => changed,
                () = async {
                    match until {
                        Some(end) => clock.until(end).await,
                        None => std::future::pending().await,
                    }
                } => Ok(()),
            };
            if changed.is_err() {
                return;
            }
        }
    }
}

#[cfg(test)]
fn line(slots: u32) -> Line {
    Line::with(Limits {
        slots,
        ..Limits::default()
    })
}

#[test]
fn queue_times_with_and_without_the_task_lock() {
    // One task on one host, in arrival order. The old task permit had to
    // be acquired before joining the host line and lasted until completion.
    fn waits(slots: u32, trace: &[(u64, u64)], task_lock: bool) -> Vec<u64> {
        let mut line = self::line(slots);
        let mut ends = HashMap::<String, u64>::new();
        let mut next_start = 0;
        let mut waits = Vec::new();
        for (n, &(arrival, duration)) in trace.iter().enumerate() {
            let id = n.to_string();
            let mut start = arrival.max(next_start);
            line.insert(Entry {
                id: id.clone(),
                gate: false,
                repo: String::new(),
                at: At::Place,
                usual: Usual::Unknown,
                checking_recipe: false,
                last: false,
                ask: None,
            });
            loop {
                ends.retain(|_, end| *end > start);
                let active = |e: &Entry| e.id == id || ends.contains_key(&e.id);
                line.entries.retain(active);
                if line.take(&id) {
                    break;
                }
                start = *ends.values().min().unwrap();
            }
            waits.push(start - arrival);
            let end = start + duration;
            ends.insert(id, end);
            // FIFO permits simultaneous starts, but once a completion has
            // freed places the next arrival cannot use them in the past.
            next_start = if task_lock { end } else { start };
        }
        waits
    }

    // Staggered arrivals, a short run freeing the second place, then a gap.
    let trace = [(0, 10), (2, 3), (3, 1), (20, 4)];
    assert_eq!(waits(2, &trace, true), [0, 8, 10, 0]);
    assert_eq!(waits(2, &trace, false), [0, 0, 2, 0]);
    assert_eq!(waits(1, &trace, true), waits(1, &trace, false));

    // Synthetic replay: thirteen distinct units arrive together and each
    // occupies a place for one tick. Compare at identical host capacity.
    let trace = [(0, 1); 13];
    for (slots, total) in [(1, 78), (2, 36), (13, 0)] {
        let before = waits(slots, &trace, true);
        let after = waits(slots, &trace, false);
        for (n, (&old, &new)) in before.iter().zip(&after).enumerate() {
            assert_eq!(old, n as u64);
            assert_eq!(new, n as u64 / u64::from(slots));
        }
        assert_eq!(before.iter().sum::<u64>(), 78);
        assert_eq!(after.iter().sum::<u64>(), total);
    }
}

#[test]
fn each_run_that_waits_has_its_own_position_and_reason() {
    let mut line = self::line(1);
    for id in ["a", "b", "c"] {
        line.insert(Entry {
            id: id.into(),
            gate: false,
            repo: String::new(),
            at: At::Place,
            usual: Usual::Unknown,
            checking_recipe: false,
            last: false,
            ask: None,
        });
    }
    assert!(line.take("a"));
    let of = |line: &Line, id: &str| line.of(id, "test-a", 1);
    let place = "waits for a free place: test-a has 1 test run at a time";
    assert_eq!(of(&line, "a"), None);
    assert_eq!(of(&line, "b"), Some((1, place.into())));
    assert_eq!(of(&line, "c"), Some((2, place.into())));
    line.leave("a");
    assert!(!line.take("c"));
    assert!(line.take("b"));
    assert_eq!(of(&line, "c"), Some((1, place.into())));
    let two = line.of("c", "test-a", 2).unwrap().1;
    assert!(two.ends_with("test-a has 2 test runs at a time"), "{two}");
}

#[test]
fn a_promoted_gate_cannot_take_a_place_released_during_drain() {
    let mut line = self::line(1);
    for id in ["active", "waiting"] {
        line.insert(Entry {
            id: id.into(),
            gate: false,
            repo: String::new(),
            at: At::Place,
            usual: Usual::Unknown,
            checking_recipe: false,
            last: false,
            ask: None,
        });
        if id == "active" {
            assert!(line.take(id));
        }
    }
    line.draining = true;
    assert!(line.promote("waiting"));
    line.leave("active");
    assert!(!line.take("waiting"));
    assert_eq!(line.counts(), (0, 1));
}

#[test]
fn gates_and_promoted_leaders_take_free_places_in_order() {
    let mut line = self::line(1);
    for id in ["used", "ordinary", "gate", "leader", "other", "second"] {
        line.insert(Entry {
            id: id.into(),
            gate: matches!(id, "gate" | "second"),
            repo: String::new(),
            at: At::Place,
            usual: Usual::Unknown,
            checking_recipe: false,
            last: false,
            ask: None,
        });
        if id == "used" {
            assert!(line.take(id));
        }
    }
    assert!(line.promote("leader"));
    assert!(!line.promote("leader"));
    assert!(!line.take("gate"));
    assert_eq!(line.of("used", "test-a", 1), None);
    let order = ["gate", "second", "leader", "ordinary", "other"];
    for (i, id) in order.iter().enumerate() {
        assert_eq!(line.of(id, "test-a", 1).unwrap().0, i + 1);
    }
    line.leave("used");
    for id in order {
        assert!(line.take(id));
        line.leave(id);
    }
}

#[test]
fn promoting_a_running_leader_keeps_its_place() {
    let mut line = self::line(2);
    for id in ["leader", "ordinary", "gate"] {
        line.insert(Entry {
            id: id.into(),
            gate: id == "gate",
            repo: String::new(),
            at: At::Place,
            usual: Usual::Unknown,
            checking_recipe: false,
            last: false,
            ask: None,
        });
        if id == "leader" {
            assert!(line.take(id));
        }
    }
    assert!(line.promote("leader"));
    assert_eq!(line.counts(), (1, 2));
    assert!(!line.take("ordinary"));
    assert!(line.take("gate"));
    assert!(!line.take("ordinary"));
    line.leave("leader");
    assert!(line.take("ordinary"));
}

#[cfg(test)]
fn short_line(short_slots: u32, runs: &[(&str, bool, Option<u64>)]) -> Line {
    let mut line = Line::with(Limits {
        slots: 1,
        short_slots,
        short_minutes: 6,
        ..Limits::default()
    });
    for &(id, gate, usual_ms) in runs {
        line.insert(Entry {
            id: id.into(),
            gate,
            repo: String::new(),
            at: At::Place,
            usual: usual_ms.map_or(Usual::Unknown, Usual::Known),
            checking_recipe: false,
            last: false,
            ask: None,
        });
    }
    line
}

#[test]
fn a_landing_check_takes_the_extra_place_before_an_older_short_run() {
    let minute = Some(60_000);
    let mut line = short_line(1, &[("long", false, None)]);
    assert!(line.take("long"));
    for (id, gate, usual_ms) in [
        ("older", false, minute),
        ("newer", false, minute),
        ("long-gate", true, Some(6 * 60_000 + 1)),
        ("gate", true, Some(6 * 60_000)),
    ] {
        line.insert(Entry {
            id: id.into(),
            gate,
            repo: String::new(),
            at: At::Place,
            usual: usual_ms.map_or(Usual::Unknown, Usual::Known),
            checking_recipe: false,
            last: false,
            ask: None,
        });
    }
    for id in ["long-gate", "older", "newer"] {
        assert!(!line.take(id), "{id}");
    }
    assert!(line.take("gate"));
    assert!(!line.take("older"));
    assert_eq!(line.running(), ["gate", "long"]);
    assert_eq!(line.running_short(), ["gate"]);
    assert_eq!(line.counts(), (1, 3));
    line.leave("gate");
    assert!(!line.take("newer"));
    assert!(line.take("older"));
    // The ordinary place still goes to the first in the line, short or not.
    line.leave("long");
    assert!(!line.take("newer"));
    assert!(line.take("long-gate"));
}

#[test]
fn a_gate_in_an_extra_place_counts_toward_its_repository() {
    let mut line = short_line(1, &[("long", false, None)]);
    assert!(line.take("long"));
    for (id, repo) in [("active", "first"), ("older", "first"), ("later", "second")] {
        line.insert(Entry {
            id: id.into(),
            gate: true,
            repo: repo.into(),
            at: At::Place,
            usual: Usual::Known(60_000),
            checking_recipe: false,
            last: false,
            ask: None,
        });
        if id == "active" {
            assert!(line.take(id));
        }
    }
    assert_eq!(line.running_short(), ["active"]);
    line.leave("long");
    assert!(!line.take("older"));
    assert!(line.take("later"));
}

#[test]
fn a_free_ordinary_place_is_used_before_an_extra_one() {
    let minute = Some(60_000);
    let mut line = short_line(1, &[("a", false, minute), ("b", false, minute)]);
    assert!(!line.take("b"));
    assert!(line.take("a"));
    assert!(line.running_short().is_empty());
    assert!(line.take("b"));
    assert_eq!(line.running_short(), ["b"]);
    // The extra place holds up nothing in the ordinary one.
    line.leave("a");
    line.insert(Entry {
        id: "c".into(),
        gate: false,
        repo: String::new(),
        at: At::Place,
        usual: Usual::Unknown,
        checking_recipe: false,
        last: false,
        ask: None,
    });
    assert!(line.take("c"));
    line.draining = true;
    line.leave("b");
    line.insert(Entry {
        id: "d".into(),
        gate: false,
        repo: String::new(),
        at: At::Place,
        usual: Usual::Known(60_000),
        checking_recipe: false,
        last: false,
        ask: None,
    });
    assert!(!line.take("d"));
}

#[test]
fn no_run_passes_one_whose_usual_time_is_looked_up() {
    let mut line = short_line(1, &[("long", false, None), ("newer", false, Some(60_000))]);
    assert!(line.take("long"));
    for (id, gate) in [("gate", true), ("other-gate", true)] {
        line.insert(Entry {
            id: id.into(),
            gate,
            repo: String::new(),
            at: At::Place,
            usual: Usual::Pending,
            checking_recipe: false,
            last: false,
            ask: None,
        });
    }
    // The answer for the second comes first.
    assert!(line.learn("other-gate", Usual::Known(60_000)));
    for id in ["gate", "other-gate", "newer"] {
        assert!(!line.take(id), "{id}");
    }
    assert!(line.learn("gate", Usual::Unknown));
    assert!(!line.learn("gate", Usual::Unknown));
    assert!(!line.take("gate"));
    assert!(!line.take("newer"));
    assert!(line.take("other-gate"));
    // An ordinary place needs no such answer.
    line.insert(Entry {
        id: "last".into(),
        gate: true,
        repo: String::new(),
        at: At::Place,
        usual: Usual::Pending,
        checking_recipe: false,
        last: false,
        ask: None,
    });
    line.leave("gate");
    line.leave("long");
    assert!(line.take("last"));
}

#[test]
fn a_fixed_main_stands_behind_all_other_runs_and_a_ready_whose_recipe_is_read() {
    let mut line = self::line(1);
    for (id, checking_recipe) in [
        ("main", false),
        ("ordinary", false),
        ("ready", true),
        ("gate", false),
        ("next-main", false),
    ] {
        line.insert(Entry {
            id: id.into(),
            gate: id == "gate",
            repo: String::new(),
            at: At::Place,
            usual: Usual::Unknown,
            checking_recipe,
            last: id.ends_with("main"),
            ask: None,
        });
    }
    assert_eq!(line.of("main", "test-a", 1).unwrap().0, 3);
    for id in ["gate", "ordinary"] {
        assert!(!line.take("main"));
        assert!(line.take(id));
        line.leave(id);
    }
    assert!(!line.take("main"));
    line.entries[0].checking_recipe = false;
    for id in ["ready", "main", "next-main"] {
        assert!(line.take(id), "{id}");
        line.leave(id);
    }
}

/// Which kind of place such a run has is not known. The one that is left when a short one
/// ends can be long.
#[test]
fn a_held_run_moves_to_the_ordinary_place_that_another_one_leaves() {
    let mut line = short_line(1, &[("long", false, None), ("short", false, Some(1))]);
    line.hold("a-short", "", false);
    line.hold("b-long", "", false);
    assert_eq!(line.running_short(), ["b-long"]);
    line.leave("a-short");
    assert!(line.running_short().is_empty());
    assert!(!line.take("long") && line.take("short"));
    line.leave("b-long");
    assert!(line.take("long"));
}

#[test]
fn without_a_pool_no_run_starts_beside_a_held_one_whatever_the_places() {
    let mut line = line(1);
    line.apart = true;
    line.hold("held", "", false);
    line.insert(Entry {
        id: "next".into(),
        gate: false,
        repo: String::new(),
        at: At::Place,
        usual: Usual::Unknown,
        checking_recipe: false,
        last: false,
        ask: None,
    });
    line.resize(Limits {
        slots: 3,
        ..Limits::default()
    });
    assert!(!line.take("next"));
    line.leave("held");
    assert!(line.take("next"));
}
