//! The figures of the step admission rules, changed while the tester runs (hgl-ai#3191).
//! The owner's channels and the operator set one with
//! `hgl-ai rules set tester.<figure>.<host> VALUE --reason TEXT`. Only the tester that has
//! the work follows the document. A standby may also mark its presence.
use super::*;
use crate::driver::figures;
use hgl_ai_kit::{Revisions, hub::nats::HISTORY};
use std::cmp::Ordering as Order;

const RULES: &str = "doc.rules.rules";
/// By host: the figures in force, and what was refused.
pub(crate) const IN_FORCE: &str = "doc.tester.resources.";

pub(crate) use hgl_ai_kit::hub::one_minute_load as load;

/// How often the step pool is looked at for the row and the alarm.
const MEMORY_EVERY: std::time::Duration = std::time::Duration::from_secs(60);

struct Following {
    line: Arc<tokio::sync::watch::Sender<line::Line>>,
    lane: Arc<Lane>,
    /// The set in force: its figures and its pool, with when and by which revision of the
    /// rules document it came, and what that document `set` for this host.
    good: Value,
    refused: Value,
    unknown: Vec<String>,
    written: Option<Value>,
    /// The document that is applied. The hub's revisions start again when it is built anew,
    /// so they only compare within one watch.
    taken: Option<Doc>,
    /// When the hub made the bucket that is watched.
    bucket: Option<hgl_ai_kit::Time>,
    /// A value that the watch gave, until it is known whether it counts.
    held: Option<Doc>,
    /// The hub did not say so far what is there now.
    unsure: bool,
    /// Whether this tester still writes the row (`Worker::hand_over`).
    reports: Arc<tokio::sync::Mutex<bool>>,
}

impl Worker {
    /// Take the figures that the rules document has now, then each change to them, until
    /// the shutdown. It returns once the first ones are in force: until the hub gives the
    /// document, and with a bad one the last good set, no step may start. A hub that does
    /// not answer later leaves the figures as they are.
    pub(crate) async fn follow_figures(&self, h: Bus) {
        let lane = self.lane.clone();
        let mut file = lane.step_figure_changes();
        let mut following = Following::new(self);
        let mut watch = following.open(h.as_ref()).await;
        while following.good.is_null() {
            if let Err(error) = &watch {
                tracing::warn!(%error, "no test starts before the step figures are read, retrying");
            }
            following.pause(h.as_ref()).await;
            watch = following.open(h.as_ref()).await;
        }
        // The first step finds the weight set.
        #[cfg(unix)]
        weigh(&self.lane).await;
        self.lane.open_pool();
        // A change of the host file reaches the waiting steps also while the hub is away.
        let wake = async move {
            while file.changed().await.is_ok() {
                lane.wake_steps();
            }
        };
        #[cfg(unix)]
        let weight = follow_weight(self.lane.clone(), h.clone());
        #[cfg(not(unix))]
        let weight = async {};
        let refresh = refresh_progress_rate(self.lane.clone());
        let memory = follow_memory(self.lane.clone());
        let repair = repair_pool(self.lane.clone());
        let offers = offer::Offers::new(self).follow(h.clone());
        let task = tokio::spawn(async move {
            tokio::join!(
                wake,
                weight,
                refresh,
                memory,
                repair,
                offers,
                following.run(h, watch)
            );
        });
        if let Some(former) = self.figures.lock().unwrap().replace(task) {
            former.abort();
        }
    }
}

/// Detect host-file edits even while the driver and publisher have no work.
async fn refresh_progress_rate(lane: Arc<Lane>) {
    if lane.cfg.host_file.is_none() {
        return;
    }
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        let lane = lane.clone();
        let _ = tokio::task::spawn_blocking(move || lane.figures()).await;
    }
}

/// Keep the row's `memory` and its alarm current, also while no step starts or ends.
async fn follow_memory(lane: Arc<Lane>) {
    if lane.pool().is_none() {
        return;
    }
    loop {
        tokio::time::sleep(MEMORY_EVERY).await;
        look_at_memory(&lane).await;
    }
}

async fn look_at_memory(lane: &Arc<Lane>) {
    let lane = lane.clone();
    let _ = tokio::task::spawn_blocking(move || lane.look_at_memory()).await;
}

/// Write the step pool's record again after a failed write, also once the work is handed
/// over: the steps of every other tester on the host wait while it is torn (hgl-ai#8360).
async fn repair_pool(lane: Arc<Lane>) {
    let Some(pool) = lane.pool() else {
        return;
    };
    let mut failing = false;
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        let pool = pool.clone();
        // The pool's ledger is on disk.
        match tokio::task::spawn_blocking(move || pool.repair()).await {
            Ok(Ok(())) => failing = false,
            Ok(Err(error)) => {
                if !std::mem::replace(&mut failing, true) {
                    tracing::warn!(%error, "cannot repair the step pool's record, retrying");
                }
            }
            Err(error) => tracing::error!(%error, "the repair of the step pool's record failed"),
        }
    }
}

/// Give the slice of the steps its weight, if they have one.
#[cfg(unix)]
async fn weigh(lane: &Arc<Lane>) {
    if lane.has_slice() {
        let lane = lane.clone();
        let _ = tokio::task::spawn_blocking(move || lane.weigh()).await;
    }
}

/// Keep the weight of the steps' slice at the effective value, also while long steps run
/// and nothing else reads the file. A failed try is made again.
#[cfg(unix)]
async fn follow_weight(lane: Arc<Lane>, h: Bus) {
    if !lane.has_slice() {
        return;
    }
    let mut weight = lane.cpu_weight_changes();
    loop {
        let wait = lane.figures().rules_retry_seconds;
        let clock = h.clock();
        let until = clock.now() + chrono::Duration::seconds(wait.into());
        tokio::select! {
            Ok(()) = weight.changed() => {}
            () = clock.until(until) => {}
        }
        weigh(&lane).await;
    }
}

/// How a watch goes on from a document that was read after it began.
enum Begins {
    /// With what was written or deleted after that document.
    After(Revisions),
    /// The document was deleted since.
    Deleted(Revisions),
}

/// Pass by what the watch still holds from before the document `at`. That one, or what came
/// after it, is sure to follow.
async fn align(h: &dyn Hub, mut changes: Revisions, at: &Doc) -> Result<Begins> {
    loop {
        let Some(doc) = changes.next().await else {
            bail!("the watch of {RULES} ended");
        };
        let doc = doc?;
        if !doc.is_deleted() {
            match doc.revision.cmp(&at.revision) {
                Order::Less => continue,
                Order::Equal => return Ok(Begins::After(changes)),
                // The hub keeps few revisions, and `at` is no longer one of them.
                Order::Greater => {
                    let next = futures::stream::once(futures::future::ready(Ok(doc)));
                    return Ok(Begins::After(next.chain(changes).boxed()));
                }
            }
        }
        // A deletion has no revision, but the time of the hub, as the document has.
        match doc.created.cmp(&at.created) {
            Order::Less => {}
            Order::Greater => return Ok(Begins::Deleted(changes)),
            Order::Equal => {
                if took_away(h, at).await? {
                    return Ok(Begins::Deleted(changes));
                }
            }
        }
    }
}

/// Whether a deletion of the same time as `at` came after it. That one takes `at` away, but
/// so do [`HISTORY`] later writes of the document, which then are all there. With that many
/// it counts as the older one: the hub gave `at` as the newest, and its clock does not stand
/// still between a write, a read and a deletion.
async fn took_away(h: &dyn Hub, at: &Doc) -> Result<bool> {
    if h.doc_get_at(RULES, at.revision).await?.is_some() {
        return Ok(false);
    }
    let (mut later, mut seen) = (0, at.revision.0);
    // Up to the newest one, as writes of other documents may never end. Each pass goes on
    // after the last and counts at least one, so there are no more than `HISTORY`.
    while let Some(newest) = h.doc_get(RULES).await? {
        if newest.revision.0 <= seen {
            return Ok(true);
        }
        // From the newest back: a write meanwhile moves the oldest one out.
        later += 1;
        for revision in (seen + 1..newest.revision.0).rev() {
            if later >= HISTORY {
                break;
            }
            if h.doc_get_at(RULES, Revision(revision)).await?.is_some() {
                later += 1;
            }
        }
        if later >= HISTORY {
            return Ok(false);
        }
        seen = newest.revision.0;
    }
    // It is deleted now, whatever came before.
    Ok(true)
}

impl Following {
    fn new(worker: &Worker) -> Self {
        Self {
            line: worker.line.clone(),
            lane: worker.lane.clone(),
            good: Value::Null,
            refused: Value::Null,
            unknown: Vec::new(),
            written: None,
            taken: None,
            bucket: None,
            held: None,
            unsure: false,
            reports: worker.reports.clone(),
        }
    }

    async fn run(mut self, h: Bus, mut watch: Result<Revisions>) {
        loop {
            let error = match watch {
                Ok(watch) => self.follow(h.as_ref(), watch).await,
                Err(error) => error,
            };
            tracing::warn!(%error, "following the step figures needs retry");
            self.pause(h.as_ref()).await;
            watch = self.open(h.as_ref()).await;
        }
    }

    /// Watch the document and take it as it is now. The watch is there first: one that
    /// begins without a document may begin after a first one that is written meanwhile.
    async fn open(&mut self, h: &dyn Hub) -> Result<Revisions> {
        let mut bucket = h.stream_state(RULES).await.ok();
        let changes = h.doc_watch(RULES).await;
        let now = h.doc_get(RULES).await?;
        let (changes, now): (Result<Revisions>, _) = match (changes, now) {
            (Ok(changes), Some(at)) => match align(h, changes, &at).await {
                Ok(Begins::After(changes)) => (Ok(changes), Some(at)),
                Ok(Begins::Deleted(changes)) => (Ok(changes), None),
                Err(error) => (Err(error), Some(at)),
            },
            (changes, now) => (changes.map_err(Into::into), now),
        };
        if bucket.is_none() {
            bucket = h.stream_state(RULES).await.ok();
        }
        // Whether the value held is of this bucket: revisions do not tell. Read after the
        // document, which then is of it too.
        let same = match &self.held {
            None => false,
            Some(held) => {
                let made = h.stream_state(RULES).await?.created;
                match made.cmp(&held.created) {
                    Order::Less => true,
                    Order::Equal => self.bucket == Some(made),
                    Order::Greater => false,
                }
            }
        };
        self.take(h, now.as_ref()).await?;
        // What the former watch gave last still counts before a bad set. Whether it was
        // deleted in between, that watch can no longer tell.
        let held = self.held.take().filter(|_| same);
        if let (Some(held), Some(now)) = (held, &now)
            && !self.refused.is_null()
            && now.revision > held.revision
        {
            self.take(h, Some(&held)).await?;
            self.take(h, Some(now)).await?;
        }
        (self.taken, self.bucket, self.unsure) = (now, bucket.map(|b| b.created), false);
        changes
    }

    /// Take each change until the watch ends, which is why it returns. A write of the row
    /// that failed is tried again meanwhile, and stops no change.
    async fn follow(&mut self, h: &dyn Hub, mut changes: Revisions) -> anyhow::Error {
        let mut file = self.lane.step_figure_changes();
        let mut line = self.line.subscribe();
        let mut memory = self.lane.memory();
        // The file may have changed since the document was taken.
        self.reread(h).await;
        loop {
            tokio::select! {
                doc = changes.next() => {
                    let doc = match doc {
                        Some(Ok(doc)) => doc,
                        Some(Err(error)) => return error.into(),
                        None => return anyhow::anyhow!("the watch of {RULES} ended"),
                    };
                    if let Err(error) = self.change(h, doc).await {
                        return error;
                    }
                }
                Ok(()) = line.changed() => self.show(h).await,
                Ok(()) = memory.changed() => self.show(h).await,
                Ok(()) = file.changed() => self.reread(h).await,
                () = self.pause(h), if self.owes() || self.unsure => {
                    if self.unsure && let Err(error) = self.look(h).await {
                        return error;
                    }
                    self.show(h).await;
                }
            }
        }
    }

    /// The next change of a watch, in the order of the writes. Where there was no document at
    /// first, the watch may still hold one that was deleted by then.
    async fn change(&mut self, h: &dyn Hub, doc: Doc) -> Result<()> {
        if doc.is_deleted() {
            (self.held, self.unsure) = (None, false);
            return match self.taken {
                Some(_) => self.count(h, doc).await,
                None => Ok(()),
            };
        }
        if (self.taken.as_ref()).is_some_and(|at| doc.revision <= at.revision) {
            return Ok(());
        }
        // The one held was not deleted, so a good set before a bad one is the last good.
        if let Some(held) = self.held.take() {
            self.count(h, held).await?;
        }
        self.held = Some(doc);
        self.look(h).await
    }

    /// Whether the value held counts. Where the document is newer, the next change tells.
    async fn look(&mut self, h: &dyn Hub) -> Result<()> {
        let now = match h.doc_get(RULES).await {
            Ok(now) => now.map(|d| d.revision),
            Err(error) => {
                tracing::warn!(%error, "a change of the step figures waits for the hub");
                self.unsure = true;
                return Ok(());
            }
        };
        self.unsure = false;
        let Some(held) = self.held.take() else {
            return Ok(());
        };
        match now {
            // Its deletion follows.
            None => Ok(()),
            Some(now) if now > held.revision => {
                self.held = Some(held);
                Ok(())
            }
            Some(_) => self.count(h, held).await,
        }
    }

    async fn count(&mut self, h: &dyn Hub, doc: Doc) -> Result<()> {
        self.take(h, Some(&doc)).await?;
        self.taken = Some(doc).filter(|d| !d.is_deleted());
        Ok(())
    }

    async fn pause(&self, h: &dyn Hub) {
        let wait = self.lane.figures().rules_retry_seconds;
        let clock = h.clock();
        let until = clock.now() + chrono::Duration::seconds(wait.into());
        clock.until(until).await;
    }

    async fn take(&mut self, h: &dyn Hub, doc: Option<&Doc>) -> Result<()> {
        let doc = doc.filter(|d| !d.is_deleted());
        let revision = json!(doc.map(|d| d.revision.0));
        let section = match doc.map(|d| &d.value) {
            Some(Value::Object(rules)) => rules.get("tester"),
            other => other,
        };
        let applied = figures::of_host(section, &self.lane.cfg.host).and_then(|(set, unknown)| {
            self.lane.set_step_figures(set.clone())?;
            Ok((set, unknown))
        });
        let refresh = match applied {
            Ok((set, unknown)) => {
                (self.refused, self.unknown) = (Value::Null, unknown);
                self.adopt(h, set, revision)
            }
            Err(error) => {
                let refresh = if self.good.is_null() {
                    self.restore(h).await?
                } else {
                    false
                };
                if self.refused["error"] != error {
                    tracing::warn!(
                        %revision,
                        "step figures refused, the last good set stays: {error}"
                    );
                }
                self.refused = json!({"rules_revision":revision,"error":error});
                self.unknown.clear();
                refresh
            }
        };
        // The first look is by the figures in force, and a change of them refreshes its
        // advice. An idle pool writes no second one.
        if refresh {
            look_at_memory(&self.lane).await;
        }
        self.show(h).await;
        Ok(())
    }

    /// After a start with a bad set in the rules: what a former start had in force by them
    /// goes over the host file's figures as they are now, if this host can have it.
    async fn restore(&mut self, h: &dyn Hub) -> Result<bool> {
        let row = h.doc_get(&self.name()).await?;
        let last = row.map(|mut d| d.value["in_force"].take());
        let (mut set, mut revision) = (json!({}), Value::Null);
        if let Some(mut last) = last.filter(|last| last["set"].is_object()) {
            match self.lane.set_step_figures(last["set"].clone()) {
                Ok(()) => (set, revision) = (last["set"].take(), last["rules_revision"].take()),
                Err(error) => tracing::warn!("the last good step figures: {error}"),
            }
        }
        Ok(self.adopt(h, set, revision))
    }

    /// Take down what is in force now, which `set` of the document's `revision` is part of.
    /// Another change of the document leaves it as it was. Whether the effective figures changed.
    fn adopt(&mut self, h: &dyn Hub, set: Value, revision: Value) -> bool {
        let (figures, pool_bytes) = self.lane.step_figures();
        if let Some(limits) = line::Limits::of_figures(&figures) {
            self.line.send_if_modified(|line| line.resize(limits));
        }
        let before = &self.good;
        let refresh = before["figures"] != figures;
        if !refresh && before["set"] == set {
            return false;
        }
        for (name, value) in figures.as_object().into_iter().flatten() {
            let was = &before["figures"][name];
            if !was.is_null() && was != value {
                tracing::info!(%revision, "{name}: {was} -> {value}");
            }
        }
        self.good = json!({"figures":figures,"pool_bytes":pool_bytes,
            "since":utc_stamp(h.clock().now()),"rules_revision":revision,"set":set});
        refresh
    }

    /// The host file changed.
    async fn reread(&mut self, h: &dyn Hub) {
        let (set, revision) = (&self.good["set"], &self.good["rules_revision"]);
        let (set, revision) = (set.clone(), revision.clone());
        if self.adopt(h, set, revision) {
            look_at_memory(&self.lane).await;
        }
        self.show(h).await;
    }

    fn name(&self) -> String {
        format!("{IN_FORCE}{}", self.lane.cfg.host)
    }

    fn row(&self) -> Value {
        let line = self.line.borrow();
        let (used, waiting) = line.counts();
        let waiting = waiting + line.returned.len();
        let mut row = json!({
            "used":used, "waiting":waiting, "host":self.lane.cfg.host,
            "in_force":self.good, "refused":self.refused, "unknown":self.unknown,
            "slot_pid":std::process::id(), "running":line.running(),
            "running_short":line.running_short(),
            "draining":line.draining, "step_starts":line.starts,
            "queue_stall_seconds":self.good["figures"]["queue_stall_seconds"],
        });
        let memory = self.lane.memory().borrow().clone();
        if !memory.is_null() {
            row["memory"] = memory;
        }
        if line.waiting_can_use_free_place() && !line.held_back() {
            row["idle_since"] = self
                .written
                .as_ref()
                .filter(|last| last["step_starts"] == line.starts)
                .map(|last| last["idle_since"].clone())
                .unwrap_or_default();
        }
        row
    }

    /// Whether the row still has to be written.
    fn owes(&self) -> bool {
        self.written.as_ref() != Some(&self.row())
    }

    /// Write the row when it changed, so other changes to the rules write nothing.
    async fn show(&mut self, h: &dyn Hub) {
        if !self.owes() {
            return;
        }
        let mut row = self.row();
        if row.get("idle_since").is_some_and(Value::is_null) {
            row["idle_since"] = utc_stamp(h.clock().now()).into();
        }
        let reports = self.reports.clone().lock_owned().await;
        if !*reports {
            // The next tester's row is there now, with the runs of this one.
            self.written = Some(row);
            return;
        }
        match replace(h, &self.name(), &row).await {
            Ok(()) => self.written = Some(row),
            Err(error) => tracing::warn!(%error, "showing the step figures needs retry"),
        }
    }
}

// A crashed standby cannot clear its marker. Refresh it while waiting for
// the work, independently of changes to the holder's resource counts.
const REFRESH: i64 = 10;

pub(crate) async fn waiting(h: &dyn Hub, lane: &Lane) {
    let clock = h.clock();
    loop {
        if let Err(e) = standby(h, lane, true).await {
            tracing::warn!(%e, "could not report standby");
        }
        let next = clock.now() + chrono::Duration::seconds(REFRESH);
        clock.until(next).await;
    }
}

pub(crate) async fn standby(h: &dyn Hub, lane: &Lane, waiting: bool) -> Result<()> {
    // A legacy holder replaces the entire resource row on every change.
    // Keep the lease in a separate document owned by the standby.
    let name = format!("doc.tester.standby.{}", lane.cfg.host);
    let pid = std::process::id();
    if !waiting {
        while let Some(d) = h.doc_get(&name).await? {
            if d.value["standby_pid"] != pid {
                break;
            }
            match h.doc_delete(&name, d.revision).await {
                Err(HubError::Conflict { .. }) => continue,
                result => return result.map_err(Into::into),
            }
        }
        return Ok(());
    }
    let holder = format!("{IN_FORCE}{}", lane.cfg.host);
    let Some(d) = h.doc_get(&holder).await? else {
        return Ok(());
    };
    let mut lease = json!({"standby_pid":pid,"slot_pid":d.value["slot_pid"],
        "beside":lane.beside()});
    if !lease["slot_pid"].is_number() {
        let live = lane.live.others()?;
        let mut running = Vec::new();
        for id in live.runs.keys() {
            if let Some(r) = h.doc_get(&key(id)).await?
                && r.value["status"] == "running"
            {
                running.push(id);
            }
        }
        lease["holder_pid"] = json!(live.outgoing().map(|(pid, _)| pid));
        lease["holder_runs"] = json!(running);
    }
    let until = h.clock().now() + chrono::Duration::seconds(3 * REFRESH);
    lease["standby_until"] = utc_stamp(until).into();
    replace(h, &name, &lease).await
}

/// Wait until a standby of this host states that it can work beside the runs of `lane`. This
/// only tells when it is of use to let the work go. Whoever gets it looks for itself.
pub(crate) async fn successor(h: &dyn Hub, lane: &Lane) {
    let name = format!("doc.tester.standby.{}", lane.cfg.host);
    let follow = async || -> Result<()> {
        let mut leases = h.doc_watch(&name).await?;
        while let Some(lease) = leases.next().await {
            let lease = lease?.value;
            if present(h, &lease) && lease["beside"] == *lane.beside() {
                return Ok(());
            }
        }
        bail!("the watch ended")
    };
    while let Err(error) = follow().await {
        tracing::warn!(%error, "cannot see whether another tester waits, retrying");
        let clock = h.clock();
        let wait = lane.figures().rules_retry_seconds;
        clock
            .until(clock.now() + chrono::Duration::seconds(wait.into()))
            .await;
    }
}

fn present(h: &dyn Hub, row: &Value) -> bool {
    row["standby_pid"].is_number()
        && row["standby_until"]
            .as_str()
            .and_then(hgl_ai_kit::clock::parse_stamp)
            .is_some_and(|until| until > h.clock().now())
}

pub(crate) async fn handover(h: &dyn Hub, row: &mut Value) -> Option<String> {
    let host = row["host"].as_str()?;
    let name = format!("doc.tester.standby.{host}");
    let mut lease = h.doc_get(&name).await.ok()??.value;
    if !present(h, &lease) || lease["slot_pid"] != row["slot_pid"] {
        return None;
    }
    row["standby_pid"] = lease["standby_pid"].take();
    row["standby_until"] = lease["standby_until"].take();
    if !row["slot_pid"].is_number() && lease["holder_pid"].is_number() {
        row["slot_pid"] = lease["holder_pid"].take();
        row["running"] = lease["holder_runs"].take();
    }
    let pid = row["slot_pid"].as_u64()?;
    let runs = row["running"]
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>();
    let left = if runs.is_empty() {
        "none".into()
    } else {
        runs.join(", ")
    };
    Some(format!(
        "waits for the other slot to end (pid {pid}, runs {left})"
    ))
}

async fn replace(h: &dyn Hub, name: &str, v: &Value) -> Result<()> {
    loop {
        let wrote = match h.doc_get(name).await? {
            Some(d) => h.doc_update(name, v.clone(), d.revision).await,
            None => h.doc_create(name, v.clone()).await,
        };
        match wrote {
            Ok(_) => return Ok(()),
            Err(HubError::Conflict { .. }) => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::stream;
    use hgl_ai_kit::{
        Clock, ScriptedClock, Time,
        hub::memory::{MemoryClient, MemoryHub},
    };
    use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

    const ROW: &str = "doc.tester.resources.test-a";

    /// A scripted clock that tells how long each wait is, once it is armed.
    struct Waits {
        clock: ScriptedClock,
        armed: tokio::sync::mpsc::UnboundedSender<chrono::Duration>,
    }

    #[async_trait]
    impl Clock for Waits {
        fn now(&self) -> Time {
            self.clock.now()
        }
        async fn until(&self, time: Time) {
            let _ = self.armed.send(time - self.clock.now());
            self.clock.until(time).await;
        }
    }

    /// A hub with the rules unit on it, and a tester's host file.
    struct Site {
        memory: MemoryHub,
        clock: ScriptedClock,
        waits: UnboundedReceiver<chrono::Duration>,
        rules: MemoryClient,
        h: Bus,
        dir: tempfile::TempDir,
    }

    impl Site {
        fn new() -> Self {
            let clock = ScriptedClock::at_epoch();
            let (armed, waits) = unbounded_channel();
            let memory = MemoryHub::new(Arc::new(Waits {
                clock: clock.clone(),
                armed,
            }));
            let site = Self {
                rules: memory.connect("rules"),
                h: Arc::new(memory.connect("tester")),
                dir: tempfile::tempdir().unwrap(),
                memory,
                clock,
                waits,
            };
            site.file("");
            site
        }

        fn file(&self, resources: &str) {
            self.whole_file(&format!("step_reserve_gib=0\n{resources}"));
        }

        fn whole_file(&self, resources: &str) {
            self.write_file("", resources);
        }

        fn write_file(&self, figures: &str, resources: &str) {
            let dir = self.dir.path();
            let text = format!(
                "[tester]\nhost='test-a'\nroot={dir:?}\nrules_retry_seconds=60\n{figures}\n\
                 [tester.resources]\nconcurrency=1\n{resources}\n"
            );
            std::fs::write(dir.join("host.toml"), text).unwrap();
        }

        fn start(&self) -> Worker {
            Worker::new(self.lane())
        }

        fn lane(&self) -> Lane {
            let path = self.dir.path().join("host.toml");
            let mut cfg: crate::lane::Settings =
                hgl_ai_kit::settings::load_from(&path, "tester").unwrap();
            cfg.host_file = Some(path);
            Lane::with_processors(cfg, crate::cap::Method::Rlimit, 16).unwrap()
        }

        async fn set(&self, tester: Value) -> u64 {
            let value = json!({"tester":tester,"builder":{"step_jobs":"not read"}});
            match self.rules.doc_get(RULES).await.unwrap() {
                Some(d) => self.rules.doc_update(RULES, value, d.revision).await,
                None => self.rules.doc_create(RULES, value).await,
            }
            .unwrap()
            .0
        }

        async fn row(&self) -> Value {
            self.h.doc_get(ROW).await.unwrap().unwrap().value
        }
    }

    #[tokio::test(start_paused = true)]
    async fn live_slots_wake_the_line_and_drain_excess_without_revoking_places() {
        let site = Site::new();
        let w = site.start();
        let mut following = Following::new(&w);
        let cancel = Cancel::default();
        let first = w.enter("a");
        first.acquire(&cancel).await.unwrap();
        let second = w.enter("b");
        {
            let next = second.acquire(&cancel);
            tokio::pin!(next);
            assert!(futures::poll!(&mut next).is_pending());
            site.set(json!({"slots":{"test-a":2}})).await;
            following
                .take(
                    site.h.as_ref(),
                    site.h.doc_get(RULES).await.unwrap().as_ref(),
                )
                .await
                .unwrap();
            next.await.unwrap();
        }
        following.take(site.h.as_ref(), None).await.unwrap();
        let third = w.enter("c");
        assert_eq!(w.line.borrow().counts(), (2, 1));
        drop(first);
        assert!(futures::poll!(std::pin::pin!(third.acquire(&cancel))).is_pending());
        drop(second);
        third.acquire(&cancel).await.unwrap();
        assert_eq!(w.line.borrow().counts(), (1, 0));
    }

    /// Builds with the recipe of the saved passes, with another and with none.
    const SAME: &str = "20261218-170000-00000a";
    const CHANGED: &str = "20261218-170000-00000b";
    const DIFFERENT_STEP: &str = "20261218-170000-00000d";
    const SILENT: &str = "20261218-170000-00000e";
    const UNREADABLE: &str = "20261218-170000-00000c";

    fn recipe_of(build: &str) -> String {
        match build {
            UNREADABLE => "no recipe".into(),
            DIFFERENT_STEP => recipe_of(SAME).replace("run='test'", "run='other'"),
            _ => format!("# {build}\nrepo='demo'\n[[step]]\nname='suite'\nrun='test'\n"),
        }
    }

    /// The builder answers each read of a recipe.
    async fn serve_recipes(memory: &MemoryHub) -> UnboundedReceiver<String> {
        use base64::{Engine, engine::general_purpose::STANDARD};
        memory.unit("builder", "builder", true);
        memory.only("req.builder.artifact", &["tester"]);
        let builder = memory.connect("builder.test-a");
        let mut asks = builder.requests("builder").await.unwrap();
        let (served, seen) = unbounded_channel();
        tokio::spawn(async move {
            while let Some(d) = asks.next().await {
                let d = d.unwrap();
                let m = d.message.clone().unwrap();
                let id = m.body["id"].as_str().unwrap();
                if id == SILENT {
                    d.ack().await.unwrap();
                    let _ = served.send(id.to_owned());
                    continue;
                }
                let text = recipe_of(id);
                let value = json!({"size":text.len(),"mode":0o644,"data":STANDARD.encode(text)});
                let reply = Reply::value(value).body(&m.env.id);
                builder.answer(&m, reply).await.unwrap();
                d.ack().await.unwrap();
                let _ = served.send(id.to_owned());
            }
        });
        seen
    }

    /// Runs that wait while a long one has the only ordinary place, and saved passes of
    /// their units, which took `minutes`.
    struct Queue {
        site: Site,
        w: Worker,
        following: Following,
        cancel: Cancel,
        long: line::Turn,
        served: UnboundedReceiver<String>,
    }

    impl Queue {
        async fn new(passes: &[(&str, u64)]) -> Self {
            let site = Site::new();
            let served = serve_recipes(&site.memory).await;
            let w = site.start();
            let cancel = Cancel::default();
            let long = w.enter("long");
            long.acquire(&cancel).await.unwrap();
            let following = Following::new(&w);
            let mut queue = Self {
                site,
                w,
                following,
                cancel,
                long,
                served,
            };
            for (n, (unit, minutes)) in passes.iter().enumerate() {
                queue.passed(n, unit, *minutes, SAME).await;
            }
            queue.rules(json!({})).await;
            queue
        }

        async fn passed(&self, n: usize, unit: &str, minutes: u64, build: &str) {
            let mut pass = Self::record(&format!("20261217-181500-{n:06}"), unit);
            pass["status"] = "pass".into();
            pass["wall_ms"] = (minutes * 60_000).into();
            pass["recipe_rev"] = lane::digest(recipe_of(build).as_bytes()).into();
            let name = key(field(&pass, "id").unwrap());
            self.site.h.doc_create(&name, pass).await.unwrap();
        }

        fn record(id: &str, unit: &str) -> Value {
            json!({"id":id,"host":"test-a","repo":"demo","unit":unit,"platform":"linux",
                "arch":"x86_64","kind":"release","purpose":"ready",
                "asked":{"event":{}}})
        }

        fn build(id: &str) -> Value {
            json!({"id":id,"host":"test-a","repo":"demo"})
        }

        async fn rules(&mut self, tester: Value) {
            self.site.set(tester).await;
            let doc = self.site.h.doc_get(RULES).await.unwrap();
            let h = self.site.h.as_ref();
            self.following.take(h, doc.as_ref()).await.unwrap();
        }

        /// A queued run of `unit` in the line, before its usual time is looked up.
        fn enters(&self, n: u32, unit: &str, purpose: &str) -> (Value, line::Turn) {
            let mut r = Self::record(&format!("20261218-181500-{n:06}"), unit);
            r["status"] = "queued".into();
            r["purpose"] = purpose.into();
            let landing = lane::landing(&r);
            let turn = self.w.enter_run(
                field(&r, "id").unwrap(),
                field(&r, "repo").unwrap(),
                landing,
            );
            (r, turn)
        }

        async fn learns(&self, r: &Value, build: &str) {
            let h = self.site.h.as_ref();
            self.w.learn_usual(h, r, &Self::build(build), None).await;
        }

        /// The same with its usual time looked up.
        async fn waits(&self, n: u32, unit: &str) -> line::Turn {
            let (r, turn) = self.enters(n, unit, "ready");
            self.learns(&r, SAME).await;
            turn
        }

        fn starts(&self, turn: &line::Turn) -> bool {
            let now = futures::FutureExt::now_or_never(turn.acquire(&self.cancel));
            now.is_some_and(|taken| taken.is_ok())
        }

        async fn shown(&mut self) -> Value {
            self.following.show(self.site.h.as_ref()).await;
            self.site.row().await
        }
    }

    #[tokio::test(start_paused = true)]
    async fn two_places_share_gates_between_repositories_in_arrival_order() {
        let site = Site::new();
        site.file("slots=2\nshort_slots=0");
        let w = site.start();
        let cancel = Cancel::default();
        let starts = |turn: &line::Turn| {
            futures::FutureExt::now_or_never(turn.acquire(&cancel)).is_some_and(|r| r.is_ok())
        };
        let ordinary = w.enter_run("ordinary", "second", false);
        let mut first = (0..24).map(|n| w.enter_run(&format!("first-{n}"), "first", true));
        let first_running = first.next().unwrap();
        let second_running = first.next().unwrap();
        assert!(!starts(&ordinary));
        assert!(!starts(&second_running));
        assert!(starts(&first_running));
        assert!(starts(&second_running));
        let backlog = first.collect::<Vec<_>>();
        let later = w.enter_run("later", "second", true);
        let last = w.enter_run("last", "second", true);
        let newer_ordinary = w.enter_run("newer-ordinary", "first", false);
        assert!(!starts(&later));

        drop(first_running);
        assert_eq!(w.line.borrow().of("later", "test-a", 2).unwrap().0, 1);
        assert!(!starts(&backlog[0]));
        assert!(!starts(&last));
        assert!(starts(&later));

        drop(second_running);
        // The second repository still holds a place, so the oldest gate starts.
        assert!(!starts(&last));
        assert!(starts(&backlog[0]));

        drop(later);
        assert!(!starts(&backlog[1]));
        assert!(starts(&last));
        drop(last);

        let mut backlog = backlog.into_iter().peekable();
        let running = backlog.next().unwrap();
        while let Some(next) = backlog.next() {
            assert!(!starts(&ordinary));
            if let Some(newer) = backlog.peek() {
                assert!(!starts(newer));
            }
            assert!(starts(&next));
            drop(next);
        }
        drop(running);
        assert!(!starts(&newer_ordinary));
        assert!(starts(&ordinary));
        assert!(starts(&newer_ordinary));
    }

    #[tokio::test(start_paused = true)]
    async fn a_short_run_starts_beside_the_long_ones_and_is_shown() {
        let mut q = Queue::new(&[("quick", 2)]).await;
        let id = "20261218-181500-000001";
        let (r, turn) = q.enters(1, "quick", "ready");
        q.site.h.doc_create(&key(id), r.clone()).await.unwrap();
        // The way that a run goes: it learns its usual time while it waits.
        let build = Queue::build(SAME);
        q.w.wait_for_place(q.site.h.as_ref(), &r, &build, &turn, &q.cancel, None)
            .await
            .unwrap();
        let row = q.shown().await;
        assert_eq!(row["used"], 1);
        assert_eq!(row["waiting"], 0);
        assert_eq!(row["running"], json!(["long", id]));
        assert_eq!(row["running_short"], json!([id]));
        assert_eq!(row["in_force"]["figures"]["short_slots"], 1);
        assert_eq!(row["in_force"]["figures"]["short_minutes"], 6);
        drop(turn);
        assert_eq!(q.shown().await["running_short"], json!([]));
    }

    #[tokio::test(start_paused = true)]
    async fn two_short_runs_share_one_extra_place_in_turn() {
        let q = Queue::new(&[("quick", 2)]).await;
        let first = q.waits(1, "quick").await;
        let second = q.waits(2, "quick").await;
        assert!(!q.starts(&second));
        assert!(q.starts(&first));
        assert!(!q.starts(&second));
        drop(first);
        assert!(q.starts(&second));
    }

    #[tokio::test(start_paused = true)]
    async fn a_run_without_a_known_time_or_with_a_long_one_waits_for_an_ordinary_place() {
        let mut q = Queue::new(&[("slow", 7), ("quick", 2)]).await;
        let unknown = q.waits(1, "new").await;
        let slow = q.waits(2, "slow").await;
        assert!(!q.starts(&unknown));
        assert!(!q.starts(&slow));
        // A longer limit counts at once, also for a run that waits already.
        q.rules(json!({"short_minutes":{"test-a":7}})).await;
        assert!(!q.starts(&unknown));
        assert!(q.starts(&slow));
        drop(std::mem::replace(&mut q.long, unknown));
        assert!(q.starts(&q.long));
        assert_eq!(q.w.line.borrow().counts(), (1, 0));
    }

    #[tokio::test(start_paused = true)]
    async fn a_landing_check_goes_before_an_older_short_run_whichever_answer_comes_first() {
        let q = Queue::new(&[("quick", 2)]).await;
        let (older, older_turn) = q.enters(1, "quick", "ready");
        let newer = q.waits(2, "quick").await;
        assert!(!q.starts(&newer), "passed an older run that is looked up");
        let (gate, gate_turn) = q.enters(3, "quick", "gate");
        q.learns(&older, SAME).await;
        assert!(!q.starts(&older_turn), "passed a landing check");
        q.learns(&gate, SAME).await;
        assert!(!q.starts(&older_turn));
        assert!(q.starts(&gate_turn));
        drop(gate_turn);
        assert!(!q.starts(&newer));
        assert!(q.starts(&older_turn));
        drop(older_turn);
        // One whose recipe cannot be read counts as long, and holds up no other.
        let (unread, unread_turn) = q.enters(4, "quick", "gate");
        assert!(!q.starts(&newer));
        q.learns(&unread, UNREADABLE).await;
        assert!(!q.starts(&unread_turn));
        assert!(q.starts(&newer));
    }

    #[tokio::test(start_paused = true)]
    async fn a_ledger_that_is_away_or_silent_holds_the_extra_place_only_to_the_deadline() {
        for silent in [true, false] {
            let q = Queue::new(&[("quick", 2)]).await;
            let (older, older_turn) = q.enters(1, "quick", "gate");
            let newer = q.waits(2, "quick").await;
            let ledger = format!("newest:{PREFIX}");
            if silent {
                q.site.memory.gate(&ledger);
            } else {
                // More than the retries before the deadline.
                for _ in 0..100 {
                    q.site.memory.cut(&ledger, 0);
                }
            }
            let lookup = q.learns(&older, SAME);
            tokio::pin!(lookup);
            assert!(futures::poll!(&mut lookup).is_pending());
            q.site.clock.advance(chrono::Duration::seconds(299));
            assert!(futures::poll!(&mut lookup).is_pending());
            assert!(!q.starts(&newer), "silent: {silent}");
            q.site.clock.advance(chrono::Duration::seconds(1));
            lookup.await;
            assert!(!q.starts(&older_turn), "silent: {silent}");
            assert!(q.starts(&newer), "silent: {silent}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn earlier_passes_count_when_the_selected_steps_stay_the_same() {
        let mut q = Queue::new(&[]).await;
        let builder = q.site.memory.connect("builder.test-a");
        for (n, build_id, minutes) in [(0, SAME, 2), (1, SILENT, 40)] {
            q.passed(n, "quick", minutes, build_id).await;
            let h = q.site.h.as_ref();
            let mut build: Value = serde_json::from_str(include_str!(
                "../../../../contracts/builder/doc.builder.build.v2.examples/ok/artifact-files.json"
            ))
            .unwrap();
            build["id"] = build_id.into();
            build["repo"] = "demo".into();
            build["host"] = "test-a".into();
            builder
                .doc_create(&format!("{}{build_id}", lane::BUILDS), build)
                .await
                .unwrap();
            let pass_id = key(&format!("20261217-181500-{n:06}"));
            let mut pass = h.doc_get(&pass_id).await.unwrap().unwrap();
            pass.value["build"] = build_id.into();
            h.doc_update(&pass_id, pass.value, pass.revision)
                .await
                .unwrap();
        }

        let (changed, turn) = q.enters(1, "quick", "gate");
        let build = Queue::build(CHANGED);
        let lookup = q.w.learn_usual(q.site.h.as_ref(), &changed, &build, None);
        let advance = async {
            let mut seen = BTreeSet::new();
            for _ in 0..3 {
                seen.insert(q.served.recv().await.unwrap());
            }
            assert_eq!(seen, [CHANGED, SAME, SILENT].map(str::to_owned).into());
            q.site.clock.advance(chrono::Duration::seconds(300));
        };
        tokio::join!(lookup, advance);
        assert!(q.starts(&turn));
        drop(turn);

        let h = q.site.h.as_ref();
        let silent = h
            .doc_get(&key("20261217-181500-000001"))
            .await
            .unwrap()
            .unwrap();
        h.doc_delete(&silent.name, silent.revision).await.unwrap();
        let (changed, turn) = q.enters(2, "quick", "gate");
        q.learns(&changed, DIFFERENT_STEP).await;
        assert!(!q.starts(&turn));
    }

    #[tokio::test(start_paused = true)]
    async fn a_waiting_gate_reports_the_full_short_lane_once_at_the_live_threshold() {
        let mut q = Queue::new(&[("quick", 2)]).await;
        let short = q.waits(1, "quick").await;
        assert!(q.starts(&short));
        let (gate, _gate_turn) = q.enters(2, "quick", "gate");
        q.learns(&gate, SAME).await;
        let h = q.site.h.as_ref();
        let id = field(&gate, "id").unwrap().to_owned();
        h.doc_create(&key(&id), gate).await.unwrap();
        let mut wait = Box::pin(q.w.keep_stated(h, &id));
        assert!(futures::poll!(&mut wait).is_pending());
        let before = get(h, &id).await.unwrap();
        assert!(
            !before.value["reason"]
                .as_str()
                .unwrap()
                .contains("extra short places")
        );

        q.site.clock.advance(chrono::Duration::seconds(20));
        assert!(futures::poll!(&mut wait).is_pending());
        assert_eq!(get(h, &id).await.unwrap().revision, before.revision);
        drop(wait);
        amend(h, &id, |r| {
            line::clear_for_requeue(r);
            Ok(true)
        })
        .await
        .unwrap();
        q.site.file("short_wait_seconds=21");
        q.following.reread(h).await;
        let mut wait = Box::pin(q.w.keep_stated(h, &id));
        assert!(futures::poll!(&mut wait).is_pending());
        assert_eq!(
            get(h, &id).await.unwrap().value["place_wait"]["since"],
            before.value["place_wait"]["since"]
        );

        q.site.clock.advance(chrono::Duration::seconds(1));
        assert!(futures::poll!(&mut wait).is_pending());
        let warned = get(h, &id).await.unwrap();
        assert!(
            warned.value["reason"]
                .as_str()
                .unwrap()
                .contains("extra short places are full, occupied by 20261218-181500-000001")
        );
        drop(wait);
        let handed = amend(h, &id, |r| {
            line::clear_for_requeue(r);
            Ok(true)
        })
        .await
        .unwrap();
        assert_eq!(
            handed.value["reason"],
            warned.value["place_wait"]["warning"]
        );
        let mut wait = Box::pin(q.w.keep_stated(h, &id));
        assert!(futures::poll!(&mut wait).is_pending());
        let resumed = get(h, &id).await.unwrap();
        assert_eq!(resumed.value["place_wait"], warned.value["place_wait"]);
        q.site.clock.advance(chrono::Duration::seconds(180));
        assert!(futures::poll!(&mut wait).is_pending());
        assert_eq!(get(h, &id).await.unwrap().revision, resumed.revision);
    }

    #[tokio::test(start_paused = true)]
    async fn turning_off_extra_places_leaves_existing_short_runs_in_place() {
        let mut q = Queue::new(&[("quick", 2)]).await;
        let first = q.waits(1, "quick").await;
        assert!(q.starts(&first));
        q.rules(json!({"short_slots":{"test-a":0}})).await;
        let row = q.shown().await;
        assert_eq!(row["running_short"], json!(["20261218-181500-000001"]));
        assert_eq!(row["in_force"]["figures"]["short_slots"], 0);
        let second = q.waits(2, "unknown").await;
        assert!(!q.starts(&second));
        drop(first);
        assert!(!q.starts(&second));
    }

    #[tokio::test(start_paused = true)]
    async fn a_step_restarts_the_idle_interval_and_a_stop_keeps_the_queue_visible() {
        let site = Site::new();
        let w = site.start();
        let mut following = Following::new(&w);
        let h = site.h.as_ref();
        let waiting = w.enter("a");
        following.take(h, None).await.unwrap();
        let since = site.row().await["idle_since"].clone();
        assert!(since.is_string());
        site.clock.advance(chrono::Duration::seconds(60));
        standby(h, &w.lane, true).await.unwrap();
        w.line.send_modify(|line| line.starts += 1);
        following.show(h).await;
        let row = site.row().await;
        assert_ne!(row["idle_since"], since);
        w.quiesce();
        drop(waiting);
        following.show(h).await;
        let mut row = site.row().await;
        assert_eq!(row["waiting"], 1);
        assert_eq!(row["used"], 0);
        let reason = handover(h, &mut row).await.unwrap();
        assert_eq!(row["standby_pid"], std::process::id());
        assert!(reason.contains("waits for the other slot to end"));
        assert_eq!(row["idle_since"], utc_stamp(site.clock.now()));
        site.clock.advance(chrono::Duration::seconds(3 * REFRESH));
        w.line.send_modify(|line| line.starts += 1);
        following.show(h).await;
        let mut row = site.row().await;
        assert!(handover(h, &mut row).await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_stop_during_the_build_read_keeps_the_queue_visible_through_the_threshold() {
        stop_before_admission(false).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_stop_during_the_first_run_read_keeps_the_registration_visible() {
        stop_before_admission(true).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_transferred_registration_is_removed_when_the_drain_read_returns() {
        let site = Site::new();
        let w = site.start();
        let h = site.h.as_ref();
        let id = "20261218-181500-000024";
        let name = key(id);
        let mut row = json!({"id":id,"host":"test-a","status":"queued"});
        let revision = h.doc_create(&name, row.clone()).await.unwrap();
        let activate = w.prepare(site.h.clone()).await.unwrap();
        let point = format!("get:{name}");
        let first = site.memory.gate(&point);
        activate();
        first.reached().await;
        row["host"] = "test-b".into();
        row["claims"] = json!([{"host":"test-a"}]);
        h.doc_update(&name, row, revision).await.unwrap();
        let check = site.memory.gate(&point);
        w.quiesce();
        w.drained().await;
        check.reached().await;
        let mut line = w.line.subscribe();
        assert!(line.borrow().returned.contains(id));
        check.open();
        line.changed().await.unwrap();
        assert!(!line.borrow().returned.contains(id));
        w.shutdown().await;
    }

    async fn stop_before_admission(first_read: bool) {
        let site = Site::new();
        site.file("slots=2");
        let w = site.start();
        let mut figures = Following::new(&w);
        let h = site.h.as_ref();
        figures.take(h, None).await.unwrap();
        let mut long = w.enter("long");
        long.acquire(&Cancel::default()).await.unwrap();
        long.queued = false;

        let id = "20261218-181500-000022";
        let row = json!({
            "id":id,"build":id,"host":"test-a","status":"queued",
            "platform":w.lane.here.platform,"arch":w.lane.here.arch
        });
        h.doc_create(&key(id), row).await.unwrap();
        // Let registration see the queued row before blocking the job.
        let cut = crate::cut::Cut::new(site.h.clone());
        let activate = w.prepare(cut.clone()).await.unwrap();
        let point = if first_read {
            format!("get:{}", key(id))
        } else {
            format!("get:doc.builder.build.{id}")
        };
        let read = site.memory.gate(&point);
        activate();
        read.reached().await;
        assert_eq!(w.line.borrow().counts(), (1, 0));
        let observer = first_read.then(|| site.memory.gate(&point));
        w.quiesce();
        w.drained().await;
        if let Some(check) = &observer {
            check.reached().await;
        }
        assert_eq!(get(h, id).await.unwrap().value["status"], "queued");
        check_idle_interval(&site, &mut figures).await;
        if let Some(check) = observer {
            // Transfer only after the observer has accepted a successful
            // local read and consumed the current value of its new watch.
            let changes = h.doc_watch(&key(id)).await.unwrap();
            let seen = Arc::new(tokio::sync::Notify::new());
            let signal = seen.clone();
            cut.give_watch(changes.inspect(move |_| signal.notify_one()).boxed());
            check.open();
            seen.notified().await;
            let mut line = w.line.subscribe();
            let mut d = get(h, id).await.unwrap();
            d.value["host"] = "test-b".into();
            d.value["claims"] = json!([{"host":"test-a"}]);
            h.doc_update(&d.name, d.value, d.revision).await.unwrap();
            line.changed().await.unwrap();
            figures.show(h).await;
            let row = site.row().await;
            assert_eq!(row["used"], 1);
            assert_eq!(row["waiting"], 0);
            assert!(row["idle_since"].is_null());
        }
        drop(long);
        w.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn the_row_shows_the_memory_of_the_steps_from_the_first_one_on() {
        let site = Site::new();
        let w = site.start();
        let mut figures = Following::new(&w);
        assert!(w.lane.memory_check().is_none());
        let looked = w.lane.memory();
        // The first row has it already.
        figures.take(site.h.as_ref(), None).await.unwrap();
        assert!(looked.has_changed().unwrap());
        let row = site.row().await;
        assert_eq!(row["memory"]["reserved_bytes"], 0);
        assert!(row["memory"]["alarm"].is_null());
        let check = w.lane.memory_check().unwrap();
        assert!(check.detail.starts_with("reserved 0,"), "{}", check.detail);

        // Where the ledger cannot be read no look succeeds.
        let ledger = site.dir.path().join("ledger");
        let away = site.dir.path().join("away");
        std::fs::rename(&ledger, &away).unwrap();
        std::fs::write(&ledger, "").unwrap();
        w.lane.look_at_memory();
        figures.show(site.h.as_ref()).await;
        let row = site.row().await;
        assert_eq!(row["memory"]["unavailable"], true);
        assert_eq!(row["memory"]["reserved_bytes"], 0);
        let check = w.lane.memory_check().unwrap();
        assert!(check.detail.contains("failed"), "{}", check.detail);
        std::fs::remove_file(&ledger).unwrap();
        std::fs::rename(&away, &ledger).unwrap();
        w.lane.look_at_memory();
        assert!(w.lane.memory().borrow().get("unavailable").is_none());
    }

    /// Two testers of one host. In the earlier one a run has a step that waits.
    struct Handover {
        site: Site,
        earlier: Worker,
        next: Worker,
        clocks: [Box<dyn Fn(u64)>; 2],
        held: Box<dyn std::any::Any>,
    }

    impl Handover {
        fn new() -> Self {
            let site = Site::new();
            let (mut before, mut after) = (site.lane(), site.lane());
            let clocks: [Box<dyn Fn(u64)>; 2] = [
                Box::new(before.script_pool()),
                Box::new(after.script_pool()),
            ];
            let (earlier, next) = (Worker::new(before), Worker::new(after));
            let held = earlier.lane.pool().unwrap().hold_and_wait("run-a");
            Self {
                site,
                earlier,
                next,
                clocks,
                held,
            }
        }

        /// The next tester has the work, and the step has waited six minutes.
        async fn hand_over(&self) {
            self.earlier.quiesce();
            self.earlier.hand_over().await;
            for clock in &self.clocks {
                clock(360);
            }
        }

        async fn shutdown(self) {
            self.earlier.shutdown().await;
            self.next.shutdown().await;
        }
    }

    /// hgl-ai#7288: a run goes on in the earlier tester, which writes the row no more.
    #[tokio::test(start_paused = true)]
    async fn after_a_handover_the_row_has_the_waits_of_the_earlier_tester() {
        let mut pair = Handover::new();
        pair.hand_over().await;
        let (site, next) = (&pair.site, &pair.next);
        let h = site.h.as_ref();
        let mut figures = Following::new(next);
        next.lane.look_at_memory();
        figures.take(h, None).await.unwrap();
        let memory = site.row().await["memory"].take();
        assert_eq!(memory["waiting_steps"], 1);
        assert_eq!(memory["oldest_wait"]["seconds"], 360);
        let alarm = memory["alarm"].as_str().unwrap();
        assert!(
            alarm.starts_with("step run-a has waited 6 minutes"),
            "{alarm}"
        );

        pair.held = Box::new(());
        next.lane.look_at_memory();
        figures.show(h).await;
        let memory = site.row().await["memory"].take();
        assert_eq!(memory["waiting_steps"], 0);
        assert!(memory["oldest_wait"].is_null() && memory["alarm"].is_null());
        pair.shutdown().await;
    }

    /// hgl-ai#8603: the first look was before the rules, and its fix named the host file's
    /// figure beside the one in force.
    #[tokio::test(start_paused = true)]
    async fn the_first_alarm_after_a_handover_names_the_figure_in_force() {
        // With a bad set the last good one is in force.
        for bad in [false, true] {
            let pair = Handover::new();
            let site = &pair.site;
            site.set(json!({"step_count_percent":{"test-a":50}})).await;
            if bad {
                let mut figures = Following::new(&pair.earlier);
                drop(figures.open(site.h.as_ref()).await.unwrap());
                site.set(json!({"step_count_percent":{"test-a":0}})).await;
            }
            pair.hand_over().await;
            pair.next.follow_figures(site.h.clone()).await;
            let row = site.row().await;
            assert_eq!(row["refused"].is_object(), bad);
            assert_eq!(row["in_force"]["figures"]["step_count_percent"], 50);
            let fix = row["memory"]["fix"].as_str().unwrap();
            assert!(fix.contains("step_count_percent (now 50)"), "{fix}");
            pair.shutdown().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_rules_change_refreshes_memory_advice_at_once() {
        let pair = Handover::new();
        let site = &pair.site;
        site.set(json!({"step_count_percent":{"test-a":50}})).await;
        pair.hand_over().await;
        pair.next.follow_figures(site.h.clone()).await;
        let mut rows = site.h.doc_watch(ROW).await.unwrap();
        let row = rows.next().await.unwrap().unwrap().value;
        assert_eq!(row["in_force"]["figures"]["step_count_percent"], 50);
        let fix = row["memory"]["fix"].as_str().unwrap();
        assert!(fix.contains("step_count_percent (now 50)"), "{fix}");

        site.set(json!({"step_count_percent":{"test-a":1}})).await;
        let row = rows.next().await.unwrap().unwrap().value;
        assert_eq!(row["in_force"]["figures"]["step_count_percent"], 1);
        assert!(row["memory"]["alarm"].is_string(), "{row}");
        let fix = row["memory"]["fix"].as_str().unwrap();
        assert!(!fix.contains("step_count_percent"), "{fix}");
        pair.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_periodic_look_cannot_restore_advice_superseded_by_a_rules_change() {
        let pair = Handover::new();
        let site = &pair.site;
        site.set(json!({"step_count_percent":{"test-a":50}})).await;
        pair.hand_over().await;
        let h = site.h.as_ref();
        let mut figures = Following::new(&pair.next);
        let doc = site.rules.doc_get(RULES).await.unwrap();
        figures.take(h, doc.as_ref()).await.unwrap();
        let mut rows = site.h.doc_watch(ROW).await.unwrap();
        rows.next().await.unwrap().unwrap();

        let (sampled_tx, sampled_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *pair.next.lane.after_memory_sample.lock().unwrap() = Some(Box::new(move || {
            sampled_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        }));
        let lane = pair.next.lane.clone();
        let periodic = tokio::spawn(async move { look_at_memory(&lane).await });
        tokio::task::spawn_blocking(move || sampled_rx.recv().unwrap())
            .await
            .unwrap();

        site.set(json!({"step_count_percent":{"test-a":1}})).await;
        let doc = site.rules.doc_get(RULES).await.unwrap();
        figures.take(h, doc.as_ref()).await.unwrap();
        let row = rows.next().await.unwrap().unwrap().value;
        assert_eq!(row["in_force"]["figures"]["step_count_percent"], 1);
        let fix = row["memory"]["fix"].as_str().unwrap();
        assert!(!fix.contains("step_count_percent"), "{fix}");

        release_tx.send(()).unwrap();
        periodic.await.unwrap();
        figures.show(h).await;
        let row = site.row().await;
        assert_eq!(row["in_force"]["figures"]["step_count_percent"], 1);
        let fix = row["memory"]["fix"].as_str().unwrap();
        assert!(!fix.contains("step_count_percent"), "{fix}");
        pair.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn an_unrelated_rules_edit_leaves_the_memory_row_untouched() {
        let pair = Handover::new();
        let site = &pair.site;
        site.set(json!({"step_count_percent":{"test-a":50}})).await;
        pair.hand_over().await;
        let h = site.h.as_ref();
        let mut figures = Following::new(&pair.next);
        let doc = site.rules.doc_get(RULES).await.unwrap();
        figures.take(h, doc.as_ref()).await.unwrap();
        let before = site.row().await;
        for clock in &pair.clocks {
            clock(1);
        }

        let mut doc = site.rules.doc_get(RULES).await.unwrap().unwrap();
        doc.value["builder"]["step_jobs"] = json!(4);
        site.rules
            .doc_update(RULES, doc.value.clone(), doc.revision)
            .await
            .unwrap();
        let doc = site.rules.doc_get(RULES).await.unwrap();
        figures.take(h, doc.as_ref()).await.unwrap();
        assert_eq!(site.row().await, before);
        pair.shutdown().await;
    }

    async fn check_idle_interval(site: &Site, figures: &mut Following) {
        let h = site.h.as_ref();
        let since = utc_stamp(site.clock.now());
        figures.show(h).await;
        site.clock.advance(chrono::Duration::seconds(180));
        figures.show(h).await;
        let row = site.row().await;
        assert_eq!(row["used"], 1);
        assert_eq!(row["waiting"], 1);
        assert_eq!(row["queue_stall_seconds"], 180);
        assert_eq!(row["idle_since"], since);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stop_during_reuse_counts_only_a_still_queued_run() {
        for ended in [false, true] {
            let site = Site::new();
            site.file("slots=2");
            let w = site.start();
            let h = site.h.as_ref();
            let mut figures = Following::new(&w);
            figures.take(h, None).await.unwrap();
            let mut long = w.enter("long");
            long.acquire(&Cancel::default()).await.unwrap();
            long.queued = false;

            let id = "20261218-181500-000023";
            let mut row = json!({"id":id,"host":"test-a","status":"queued"});
            if ended {
                not_run(&mut row, "ended", Some("ended"));
            }
            h.doc_create(&key(id), row.clone()).await.unwrap();
            let read = site.memory.gate(&format!("get:{}", key(id)));
            // A leader has answered. The follower enters begin without a place.
            let begin = w.begin(h, id, None);
            tokio::pin!(begin);
            tokio::select! {
                () = read.reached() => {}
                _ = &mut begin => panic!("begin finished before the run read"),
            }
            w.quiesce();
            read.open();
            assert!(begin.await.unwrap().is_none());
            assert_eq!(get(h, id).await.unwrap().value, row);
            if ended {
                figures.show(h).await;
                let shown = site.row().await;
                assert_eq!(shown["waiting"], 0);
                assert!(shown["idle_since"].is_null());
            } else {
                check_idle_interval(&site, &mut figures).await;
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_unbegun_run_returns_even_if_it_already_had_a_place() {
        let site = Site::new();
        let w = site.start();
        let mut following = Following::new(&w);
        let turn = w.enter("a");
        turn.acquire(&Cancel::default()).await.unwrap();
        assert_eq!(w.line.borrow().counts(), (1, 0));
        // The stop drops the run before begin can commit.
        w.quiesce();
        drop(turn);
        following.take(site.h.as_ref(), None).await.unwrap();
        let row = site.row().await;
        assert_eq!(row["waiting"], 1);
        assert_eq!(row["used"], 0);
        assert!(row["idle_since"].is_string());
    }

    #[tokio::test(start_paused = true)]
    async fn a_peer_finishing_a_shared_run_leaves_no_local_return_marker() {
        for offline in [false, true] {
            let site = Site::new();
            let w = site.start();
            let id = "20261218-181500-000025";
            let name = key(id);
            let row = json!({
                "id":id,"host":"test-a","kind":"release","purpose":"artifact",
                "status":"running","taking":true,"about":{"issue":12}
            });
            assert!(lane::shared(&row));
            assert!(task(&row).is_none());
            let dir = w.lane.take(&row).unwrap();
            let h = site.h.as_ref();
            let revision = h.doc_create(&name, row.clone()).await.unwrap();
            let cut = crate::cut::Cut::new(site.h.clone());
            let finish = |r: &mut Value| {
                r["host"] = "test-b".into();
                r["claims"] = json!([{"host":"test-a"}]);
                r["status"] = "pass".into();
                r["published"] = true.into();
            };
            if offline {
                *cut.offline.lock().unwrap() = Some(name.clone());
            } else {
                cut.compete(&name, 0, finish);
            }
            w.quiesce();
            let cancel = Cancel::default();
            w.give_back(cut, id, dir, &cancel).await.unwrap();
            w.shutdown().await;
            let marker = w.return_marker(id);
            if offline {
                assert!(marker.exists());
                let mut settled = row;
                finish(&mut settled);
                h.doc_update(&name, settled, revision).await.unwrap();
                let next = site.start();
                next.start(site.h.clone()).await.unwrap();
                next.shutdown().await;
            }
            assert!(!marker.exists());
            let saved = get(h, id).await.unwrap().value;
            assert_eq!(saved["host"], "test-b");
            assert_eq!(saved["status"], "pass");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_outage_throughout_drain_leaves_the_return_for_the_next_holder() {
        let site = Site::new();
        let w = site.start();
        let id = "20261218-181500-000018";
        let row = json!({
            "id":id,"host":"test-a","status":"running","taking":true,
            "claims":[{"host":"test-a"},{"host":"test-b"}]
        });
        let owner = w.for_run(&row);
        let dir = w.lane.take(&row).unwrap();
        let h = site.h.as_ref();
        h.doc_create(&key(id), row).await.unwrap();
        // A startup retry from the first local claim sees the run back
        // on this host, but cannot finish its read until after the rename.
        let read = site.memory.gate(&format!("get:{}", key(id)));
        let stale = w.follow_return(site.h.clone(), id.into(), ReturnCheck::Restore);
        read.reached().await;
        let cut = crate::cut::Cut::new(site.h.clone());
        *cut.offline.lock().unwrap() = Some(key(id));
        w.quiesce();
        let cancel = Cancel::default();
        owner.give_back(cut, id, dir, &cancel).await.unwrap();
        assert!(owner.return_marker(id).exists());
        read.open();
        stale.await.unwrap();
        assert!(owner.return_marker(id).exists());
        assert_eq!(get(h, id).await.unwrap().value["status"], "running");
        w.shutdown().await;
        let mut changes = h.doc_watch(&key(id)).await.unwrap();
        let before = changes.next().await.unwrap().unwrap();
        assert_eq!(before.value["status"], "running");
        let next = site.start();
        assert!(next.return_marker(id).exists());
        // Keep the returned record visible through the startup scan.
        next.quiesce();
        next.start(site.h.clone()).await.unwrap();
        let saved = changes.next().await.unwrap().unwrap().value;
        next.shutdown().await;
        assert_eq!(saved["status"], "queued");
        assert!(saved["taking"].is_null());
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_return_releases_the_slot_at_the_deadline() {
        let site = Site::new();
        let w = site.start();
        let id = "20261218-181500-000020";
        let row = json!({"id":id,"host":"test-a","status":"running"});
        let dir = w.lane.take(&row).unwrap();
        let h = site.h.as_ref();
        h.doc_create(&key(id), row).await.unwrap();
        let gate = site.memory.gate(&format!("put:{}", key(id)));
        w.quiesce();
        let cancel = Cancel::default();
        let returning = w.give_back(site.h.clone(), id, dir, &cancel);
        tokio::pin!(returning);
        tokio::select! {
            _ = gate.reached() => {}
            _ = &mut returning => panic!("no queue update"),
        }
        site.clock.advance(chrono::Duration::seconds(5));
        returning.await.unwrap();
        w.shutdown().await;
        assert!(w.return_marker(id).exists());
        assert_eq!(get(h, id).await.unwrap().value["status"], "running");
    }

    #[tokio::test(start_paused = true)]
    async fn a_lost_return_is_counted_when_reads_resume_during_drain() {
        let mut site = Site::new();
        site.file("slots=2");
        let w = site.start();
        let mut figures = Following::new(&w);
        let h = site.h.as_ref();
        figures.take(h, None).await.unwrap();
        let cancel = Cancel::default();
        let mut long = w.enter("long");
        long.acquire(&cancel).await.unwrap();
        long.queued = false;

        let id = "20261218-181500-000021";
        let mut fetch = w.enter(id);
        fetch.acquire(&cancel).await.unwrap();
        fetch.queued = false;
        let row = json!({"id":id,"host":"test-a","status":"running","taking":true});
        let dir = w.lane.take(&row).unwrap();
        let name = key(id);
        h.doc_create(&name, row).await.unwrap();
        let cut = crate::cut::Cut::new(site.h.clone());
        cut.lose_update_and_readback(&name);
        let wrote = site.memory.gate(&format!("wrote:{name}"));
        w.quiesce();
        let returning = w.give_back(cut.clone(), id, dir, &cancel);
        tokio::pin!(returning);
        tokio::select! {
            _ = wrote.reached() => {}
            _ = &mut returning => panic!("no return write"),
        }
        *cut.offline.lock().unwrap() = Some(name.clone());
        wrote.open();
        returning.await.unwrap();
        drop(fetch);
        assert_eq!(get(h, id).await.unwrap().value["status"], "queued");
        assert_eq!(figures.row()["waiting"], 0);

        // Both the outgoing deadline and the background retry have armed.
        let deadline = site.waits.recv().await.unwrap();
        assert_eq!(deadline, chrono::Duration::seconds(5));
        let retry = site.waits.recv().await.unwrap();
        let mut line = w.line.subscribe();
        *cut.offline.lock().unwrap() = None;
        site.clock.advance(retry);
        line.changed().await.unwrap();
        figures.show(h).await;
        let row = site.row().await;
        assert_eq!(row["used"], 1);
        assert_eq!(row["waiting"], 1);
        assert!(row["idle_since"].is_string());

        let mut end = get(h, id).await.unwrap();
        not_run(&mut end.value, "ended", Some("ended"));
        end.value["published"] = true.into();
        h.doc_update(&name, end.value, end.revision).await.unwrap();
        w.complete(h, id).await.unwrap();
        assert!(!w.return_marker(id).exists());
        assert_eq!(figures.row()["waiting"], 0);
        drop(long);
    }

    #[tokio::test(start_paused = true)]
    async fn a_lost_begin_reply_during_drain_does_not_create_a_waiter() {
        let site = Site::new();
        let w = site.start();
        let id = "20261218-181500-000019";
        let h = site.h.as_ref();
        let row = json!({"id":id,"host":"test-a","status":"queued","sent_start":true});
        h.doc_create(&key(id), row).await.unwrap();
        let cut = crate::cut::Cut::new(site.h.clone());
        cut.lose_update_and_readback(&key(id));
        let mut turn = w.enter(id);
        turn.acquire(&Cancel::default()).await.unwrap();
        let gate = site.memory.gate(&format!("wrote:{}", key(id)));
        {
            let begin = w.begin(cut.as_ref(), id, Some(&mut turn));
            tokio::pin!(begin);
            tokio::select! {
                _ = gate.reached() => {}
                _ = &mut begin => panic!("begin returned before the write"),
            }
            w.quiesce();
            gate.open();
            assert!(begin.await.unwrap().is_some());
        }
        drop(turn);
        assert_eq!(get(h, id).await.unwrap().value["status"], "running");
        Following::new(&w).take(h, None).await.unwrap();
        let row = site.row().await;
        assert_eq!(row["waiting"], 0);
        assert!(row["idle_since"].is_null());
    }

    #[tokio::test(start_paused = true)]
    async fn a_standby_reports_an_old_holders_live_runs_until_its_lease_expires() {
        let site = Site::new();
        let h = site.h.as_ref();
        let old = site.start();
        let next = site.start();
        let row = json!({"host":"test-a","used":16,"waiting":1,"in_force":null,
            "refused":null,"unknown":[]});
        h.doc_create(ROW, row.clone()).await.unwrap();
        let mut held = Vec::new();
        let mut ids = Vec::new();
        for n in 0..16 {
            let id = format!("20261218-181500-{n:06}");
            held.push(old.lane.live.register(&id, n).unwrap());
            h.doc_create(&key(&id), json!({"status":"running"}))
                .await
                .unwrap();
            ids.push(id);
        }
        let id = "20261218-181500-000017";
        let _queued = old.lane.live.register(id, 17).unwrap();
        let reason = "waits for a free place";
        let run = json!({"v":1,"id":id,"repo":"demo","host":"test-a","platform":"linux",
            "executor":"local","log_dir":"","started_at":"20261218T181500Z","steps":[],
            "status":"queued","reason":reason,"queue_position":1});
        h.doc_create(&key(id), run).await.unwrap();
        standby(h, &next.lane, true).await.unwrap();
        // The older holder rewrites all counts before the next refresh.
        let mut legacy = row;
        legacy["waiting"] = 2.into();
        replace(h, ROW, &legacy).await.unwrap();
        let args = [id.to_owned()];
        let status = crate::cli::client(h, "status", &args, None).await.unwrap();
        let table = crate::cli::client(h, "resources", &[], None).await.unwrap();
        assert_eq!(table.value[0]["slot_pid"], std::process::id());
        assert_eq!(table.value[0]["running"], json!(ids));
        let pid = format!("pid {}", std::process::id());
        for text in [&status.text, &table.text] {
            assert!(text.contains(&pid), "{text}");
            for run in &ids {
                assert!(text.contains(run), "{text}");
            }
        }
        assert!(!table.text.contains(id));
        assert!(status.text.len() <= crate::render::TEXT_LIMIT);
        // No clear write, as when a standby dies.
        site.clock.advance(chrono::Duration::seconds(3 * REFRESH));
        let status = crate::cli::client(h, "status", &args, None).await.unwrap();
        assert_eq!(status.value["reason"], reason);
        assert_eq!(status.value["queue_position"], 1);
        assert!(status.value["handover"].is_null());
        drop(held);
    }

    fn default_jobs(row: &Value) -> &Value {
        &row["in_force"]["figures"]["step_jobs"]
    }

    #[tokio::test(start_paused = true)]
    async fn a_change_is_taken_and_shown_and_a_bad_one_keeps_the_last_good_set() {
        let site = Site::new();
        let w = site.start();
        w.follow_figures(site.h.clone()).await;
        let mut rows = site.h.doc_watch(ROW).await.unwrap();
        let mut next = async || rows.next().await.unwrap().unwrap().value;
        let start = next().await;
        assert_eq!(*default_jobs(&start), 8, "{start}");
        assert_eq!(start["in_force"]["rules_revision"], Value::Null);

        let good = site
            .set(json!({"step_jobs":{"test-a":4,"test-b":7},"later":{"test-a":1}}))
            .await;
        let row = next().await;
        assert_eq!(
            (default_jobs(&row), &row["refused"]),
            (&json!(4), &Value::Null)
        );
        assert_eq!(row["in_force"]["rules_revision"], good);
        assert_eq!(row["in_force"]["set"], json!({"step_jobs":4}));
        assert_eq!(row["unknown"], json!(["later"]));

        // A good value beside a bad one is not taken either.
        let bad = json!({"step_jobs":{"test-a":5},"step_peak_runs":{"test-a":1001}});
        let bad = site.set(bad).await;
        let refused = next().await;
        assert_eq!(refused["in_force"], row["in_force"]);
        let why = "step_peak_runs must be from 0 to 1000, not 1001";
        assert_eq!(
            refused["refused"],
            json!({"rules_revision":bad,"error":why})
        );
        assert_eq!(w.lane.step_figures().0["step_jobs"], 4);

        // The command shows what the tester wrote.
        let args = ["test-a".to_owned()];
        let shown = crate::cli::client(site.h.as_ref(), "resources", &args, None);
        assert_eq!(shown.await.unwrap().value, json!([refused]));
        let all = crate::cli::client(site.h.as_ref(), "resources", &[], None);
        assert_eq!(all.await.unwrap().value, json!([refused]));

        // The row names the last revision that was refused, also for the same reason.
        let bad = json!({"step_peak_runs":{"test-a":1001}});
        let again = site.set(bad).await;
        let row = next().await;
        assert_eq!(row["refused"], json!({"rules_revision":again,"error":why}));
        // A section that is there without a table is not an absent one.
        let null = site.set(Value::Null).await;
        let row = next().await;
        assert_eq!(row["refused"]["rules_revision"], null, "{row}");
        assert_eq!(row["in_force"], refused["in_force"]);

        // Without a value the host file's figure is in force again.
        site.set(json!({})).await;
        assert_eq!(
            next().await["in_force"]["figures"],
            start["in_force"]["figures"]
        );
        w.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn the_host_file_counts_where_the_rules_set_nothing() {
        let site = Site::new();
        site.set(json!({"step_jobs":{"test-a":4}})).await;
        let w = site.start();
        w.follow_figures(site.h.clone()).await;
        let mut rows = site.h.doc_watch(ROW).await.unwrap();
        let before = rows.next().await.unwrap().unwrap().value;
        assert_eq!(*default_jobs(&before), 4);

        site.file("step_jobs=9\nstep_backfill_seconds=60");
        // As each request of a step reads it.
        assert!(w.lane.figures_check().line().contains(" step_jobs=4 "));
        let row = rows.next().await.unwrap().unwrap().value;
        assert_eq!(*default_jobs(&row), 4);
        assert_eq!(row["in_force"]["figures"]["step_backfill_seconds"], 60);
        assert_eq!(
            row["in_force"]["rules_revision"],
            before["in_force"]["rules_revision"]
        );

        // A misspelt figure is refused, and changes nothing.
        site.file("step_backfil_seconds=5");
        let line = w.lane.figures_check().line();
        assert!(line.contains("step_backfill_seconds=60"), "{line}");
        assert!(line.contains("host file is refused"), "{line}");
        w.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_restart_with_a_bad_set_in_the_rules_has_the_last_good_one() {
        let site = Site::new();
        let good = site.set(json!({"step_jobs":{"test-a":4}})).await;
        let w = site.start();
        w.follow_figures(site.h.clone()).await;
        w.shutdown().await;
        let bad = site.set(json!({"step_jobs":{"test-a":"4"}})).await;

        site.file("step_peak_runs=7");
        let w = site.start();
        w.follow_figures(site.h.clone()).await;
        let row = site.row().await;
        assert_eq!(*default_jobs(&row), 4, "{row}");
        assert_eq!(row["in_force"]["figures"]["step_peak_runs"], 7);
        assert_eq!(row["in_force"]["rules_revision"], good);
        assert_eq!(row["refused"]["rules_revision"], bad);
        w.shutdown().await;
    }

    /// Otherwise a queued run could start under the host file's figures alone.
    #[tokio::test(start_paused = true)]
    async fn nothing_begins_before_the_rules_and_the_last_good_set_are_read() {
        let mut site = Site::new();
        site.set(json!({"step_jobs":{"test-a":4}})).await;
        let w = site.start();
        w.follow_figures(site.h.clone()).await;
        w.shutdown().await;
        site.set(json!({"step_jobs":{"test-a":"4"}})).await;
        for unread in [RULES, ROW] {
            let cut = crate::cut::Cut::new(site.h.clone());
            cut.fail_next_read(unread);
            let w = site.start();
            {
                let follow = w.follow_figures(cut);
                tokio::pin!(follow);
                let retry = tokio::select! {
                    () = &mut follow => panic!("it began without {unread}"),
                    retry = site.waits.recv() => retry.unwrap(),
                };
                site.clock.advance(retry);
                follow.await;
            }
            assert_eq!(w.lane.step_figures().0["step_jobs"], 4, "{unread}");
            w.shutdown().await;
        }
    }

    /// The watch began before the deletion, and the document made after it is read. With too
    /// many writes the watch does not come to that one.
    #[tokio::test(start_paused = true)]
    async fn a_deletion_older_than_the_value_read_changes_nothing() {
        for dropped in [false, true] {
            let site = Site::new();
            site.set(json!({"step_jobs":{"test-a":4}})).await;
            let w = site.start();
            let changes = site.h.doc_watch(RULES).await.unwrap();
            let former = site.rules.doc_get(RULES).await.unwrap().unwrap().revision;
            site.rules.doc_delete(RULES, former).await.unwrap();
            let at = site.set(json!({"step_jobs":{"test-a":5}})).await;
            let given = move |d: &hgl_ai_kit::hub::Result<Doc>| {
                let is_it = d.as_ref().is_ok_and(|d| d.revision.0 == at);
                futures::future::ready(!(dropped && is_it))
            };
            let cut = crate::cut::Cut::new(site.h.clone());
            cut.give_watch(changes.filter(given).boxed());
            let mut rows = site.h.doc_watch(ROW).await.unwrap();
            let h: &dyn Hub = cut.as_ref();
            let mut following = Following::new(&w);
            let read = site.memory.gate("get:doc.rules.rules");
            let (watch, ()) = tokio::join!(following.open(h), async {
                read.reached().await;
                for _ in 0..5 {
                    site.set(json!({"step_jobs":{"test-a":6}})).await;
                }
                read.open();
            });
            let watch = watch.unwrap();
            let two = async {
                let first = rows.next().await.unwrap().unwrap().value;
                (first, rows.next().await.unwrap().unwrap().value)
            };
            let (first, second) = tokio::select! {
                error = following.follow(h, watch) => panic!("{error}"),
                two = two => two,
            };
            // The host file's 8 was never in force.
            assert_eq!(
                (default_jobs(&first), default_jobs(&second)),
                (&json!(5), &json!(6))
            );
            w.shutdown().await;
        }
    }

    /// The deletion, the good set and the bad ones are of one time. The good set was read,
    /// and then either so many bad ones came that the hub no longer has it, or it was deleted
    /// and fewer came, also with other documents written to the bucket, before and at each
    /// read of a revision.
    #[tokio::test(start_paused = true)]
    async fn a_good_set_that_left_the_history_counts_and_a_deleted_one_does_not() {
        let cases = [
            (false, HISTORY, 0),
            (true, 1, 0),
            (true, HISTORY - 1, 0),
            (true, 1, HISTORY),
        ];
        for (deleted, writes, others) in cases {
            let site = Site::new();
            site.set(json!({"step_jobs":{"test-a":4}})).await;
            let w = site.start();
            let cut = crate::cut::Cut::new(site.h.clone());
            cut.give_watch(site.h.doc_watch(RULES).await.unwrap());
            let former = site.rules.doc_get(RULES).await.unwrap().unwrap().revision;
            site.rules.doc_delete(RULES, former).await.unwrap();
            let good = site.set(json!({"step_jobs":{"test-a":5}})).await;
            let h: &dyn Hub = cut.as_ref();
            let mut rows = site.h.doc_watch(ROW).await.unwrap();
            let mut following = Following::new(&w);
            let read = site.memory.gate("get:doc.rules.rules");
            let (watch, bad) = tokio::join!(following.open(h), async {
                read.reached().await;
                if deleted {
                    site.rules.doc_delete(RULES, Revision(good)).await.unwrap();
                } else {
                    cut.expire(RULES, Revision(good));
                }
                for other in 0..others {
                    let name = format!("doc.rules.other-{other}");
                    site.rules.doc_create(&name, json!({})).await.unwrap();
                }
                if others > 0 {
                    let rules = Arc::new(site.memory.connect("rules"));
                    cut.write_at_reads(rules, "doc.rules.meanwhile");
                }
                let mut bad = 0;
                for _ in 0..writes {
                    let set = json!({"step_peak_margin_percent":{"test-a":1001}});
                    bad = site.set(set).await;
                }
                read.open();
                bad
            });
            let last = async {
                loop {
                    let row = rows.next().await.unwrap().unwrap().value;
                    if row["refused"]["rules_revision"] == bad {
                        break row;
                    }
                }
            };
            let row = tokio::select! {
                error = following.follow(h, watch.unwrap()) => panic!("{error}"),
                row = last => row,
            };
            // The host file has 8.
            let jobs = if deleted { 8 } else { 5 };
            assert_eq!(*default_jobs(&row), jobs, "{writes} {others} {row}");
            let meanwhile = site.rules.doc_get("doc.rules.meanwhile").await.unwrap();
            assert_eq!(meanwhile.is_some(), others > 0);
            w.shutdown().await;
        }
    }

    /// The watch began before the good set, and the bad one came while that was read.
    #[tokio::test(start_paused = true)]
    async fn a_good_set_that_was_read_counts_also_when_the_watch_began_before_it() {
        let site = Site::new();
        site.set(json!({"step_jobs":{"test-a":3}})).await;
        let w = site.start();
        let cut = crate::cut::Cut::new(site.h.clone());
        cut.give_watch(site.h.doc_watch(RULES).await.unwrap());
        let good = site.set(json!({"step_jobs":{"test-a":4}})).await;
        let h: &dyn Hub = cut.as_ref();
        let mut rows = site.h.doc_watch(ROW).await.unwrap();
        let mut following = Following::new(&w);
        let read = site.memory.gate("get:doc.rules.rules");
        let (watch, bad) = tokio::join!(following.open(h), async {
            read.reached().await;
            let bad = json!({"step_peak_margin_percent":{"test-a":1001}});
            let bad = site.set(bad).await;
            read.open();
            bad
        });
        let last = async {
            loop {
                let row = rows.next().await.unwrap().unwrap().value;
                if row["refused"]["rules_revision"] == bad {
                    break row;
                }
            }
        };
        let row = tokio::select! {
            error = following.follow(h, watch.unwrap()) => panic!("{error}"),
            row = last => row,
        };
        assert_eq!(*default_jobs(&row), 4, "{row}");
        assert_eq!(row["in_force"]["rules_revision"], good);
        w.shutdown().await;
    }

    /// All at one time of the hub, and before the first change is taken.
    #[tokio::test(start_paused = true)]
    async fn a_set_deleted_before_a_bad_one_is_not_the_last_good_one() {
        let site = Site::new();
        site.set(json!({"step_jobs":{"test-a":5}})).await;
        let w = site.start();
        let h = site.h.as_ref();
        let mut following = Following::new(&w);
        let watch = following.open(h).await.unwrap();
        let mut rows = h.doc_watch(ROW).await.unwrap();
        assert_eq!(*default_jobs(&rows.next().await.unwrap().unwrap().value), 5);
        let read = site.rules.doc_get(RULES).await.unwrap().unwrap().revision;
        site.rules.doc_delete(RULES, read).await.unwrap();
        let bad = json!({"step_peak_margin_percent":{"test-a":1001}});
        let bad = site.set(bad).await;
        let last = async {
            loop {
                let row = rows.next().await.unwrap().unwrap().value;
                if row["refused"]["rules_revision"] == bad {
                    break row;
                }
            }
        };
        let row = tokio::select! {
            error = following.follow(h, watch) => panic!("{error}"),
            row = last => row,
        };
        assert_eq!(*default_jobs(&row), 8, "{row}");
        w.shutdown().await;
    }

    /// Both deletions came after the values that the watch still holds, the second one
    /// after the read.
    #[tokio::test(start_paused = true)]
    async fn a_deleted_value_that_the_watch_still_holds_is_not_taken_again() {
        let site = Site::new();
        let w = site.start();
        let h = site.h.as_ref();
        let mut past = Vec::new();
        for jobs in [4, 5] {
            site.set(json!({"step_jobs":{"test-a":jobs}})).await;
            let doc = h.doc_get(RULES).await.unwrap().unwrap();
            site.rules.doc_delete(RULES, doc.revision).await.unwrap();
            let mut gone = doc.clone();
            (gone.value, gone.revision) = (Value::Null, Revision(0));
            past.extend([doc, gone]);
        }
        let read = past[2].clone();
        // With the read of the second value, after which the watch goes on, and of none.
        for (taken, from) in [(Some(&read), 3), (None, 0)] {
            let held: Vec<_> = past[from..].iter().cloned().map(Ok).collect();
            let later = h.doc_watch(RULES).await.unwrap();
            let changes = stream::iter(held).chain(later).boxed();
            let mut following = Following::new(&w);
            following.take(h, taken).await.unwrap();
            following.taken = taken.cloned();
            let mut rows = h.doc_watch(ROW).await.unwrap();
            let first = rows.next().await.unwrap().unwrap().value;
            assert_eq!(*default_jobs(&first), if taken.is_some() { 5 } else { 8 });
            let follow = following.follow(h, changes);
            tokio::pin!(follow);
            let mut next = async || {
                tokio::select! {
                    error = &mut follow => panic!("{error}"),
                    row = rows.next() => row.unwrap().unwrap().value,
                }
            };
            if taken.is_some() {
                assert_eq!(*default_jobs(&next().await), 8);
            }
            // Nothing between: neither 4 nor 5 was in force again.
            site.set(json!({"step_jobs":{"test-a":6}})).await;
            assert_eq!(*default_jobs(&next().await), 6);
            let now = site.rules.doc_get(RULES).await.unwrap().unwrap();
            site.rules.doc_delete(RULES, now.revision).await.unwrap();
            assert_eq!(*default_jobs(&next().await), 8);
        }
        w.shutdown().await;
    }

    /// The document was not there when it was read, and all the writes came before the first
    /// change was taken.
    #[tokio::test(start_paused = true)]
    async fn a_good_first_set_counts_also_when_a_bad_one_follows_at_once() {
        let site = Site::new();
        let w = site.start();
        let h = site.h.as_ref();
        let mut following = Following::new(&w);
        let watch = following.open(h).await.unwrap();
        let mut rows = h.doc_watch(ROW).await.unwrap();
        assert_eq!(*default_jobs(&rows.next().await.unwrap().unwrap().value), 8);
        let good = json!({"step_jobs":{"test-a":4}});
        let good = site.set(good).await;
        let bad = json!({"step_jobs":{"test-a":5},"step_peak_margin_percent":{"test-a":1001}});
        let mut newest = 0;
        for _ in 0..5 {
            newest = site.set(bad.clone()).await;
        }
        let last = async {
            loop {
                let row = rows.next().await.unwrap().unwrap().value;
                if row["refused"]["rules_revision"] == newest {
                    break row;
                }
            }
        };
        let row = tokio::select! {
            error = following.follow(h, watch) => panic!("{error}"),
            row = last => row,
        };
        assert_eq!(*default_jobs(&row), 4, "{row}");
        assert_eq!(row["in_force"]["rules_revision"], good);
        w.shutdown().await;
    }

    /// A good set was given, and then the hub did not say whether it is the current one, or
    /// the watch ended, also where the hub did not tell at first when it made the bucket.
    /// Meanwhile a bad one follows.
    #[tokio::test(start_paused = true)]
    async fn a_good_set_that_the_watch_gave_outlasts_a_fault_of_the_hub() {
        for (ended, untold) in [(false, false), (true, false), (true, true)] {
            let mut site = Site::new();
            let w = site.start();
            if untold {
                site.memory.cut("stream:KV_doc_rules", 0);
            }
            let cut = crate::cut::Cut::new(site.h.clone());
            let mut following = Following::new(&w);
            let mut watch = following.open(cut.as_ref()).await.unwrap();
            let mut rows = site.h.doc_watch(ROW).await.unwrap();
            assert_eq!(*default_jobs(&rows.next().await.unwrap().unwrap().value), 8);
            let good = site.set(json!({"step_jobs":{"test-a":4}})).await;
            let bad = json!({"step_peak_margin_percent":{"test-a":1001}});
            let mut newest = 0;
            if ended {
                let given = site.h.doc_get(RULES).await.unwrap().unwrap();
                newest = site.set(bad.clone()).await;
                watch = stream::iter([Ok(given)]).boxed();
            } else {
                cut.fail_next_read(RULES);
            }
            let run = following.run(cut.clone(), Ok(watch));
            tokio::pin!(run);
            // Armed after the fault.
            let retry = tokio::select! {
                () = &mut run => unreachable!("it runs on"),
                retry = site.waits.recv() => retry.unwrap(),
            };
            if !ended {
                newest = site.set(bad).await;
            }
            site.clock.advance(retry);
            let last = async {
                loop {
                    let row = rows.next().await.unwrap().unwrap().value;
                    if row["refused"]["rules_revision"] == newest {
                        let good = row["in_force"]["rules_revision"] == good;
                        // The refusal is shown before the good set is found again.
                        if good || !ended {
                            break row;
                        }
                    }
                }
            };
            let row = tokio::select! {
                () = &mut run => unreachable!("it runs on"),
                row = last => row,
            };
            assert_eq!(*default_jobs(&row), 4, "{row}");
            assert_eq!(row["in_force"]["rules_revision"], good);
            w.shutdown().await;
        }
    }

    /// The revisions of a bucket that was made again say nothing of a set of the former one.
    #[tokio::test(start_paused = true)]
    async fn a_set_that_is_held_does_not_outlast_its_bucket() {
        for untold in [false, true] {
            let mut site = Site::new();
            let w = site.start();
            if untold {
                site.memory.cut("stream:KV_doc_rules", 0);
            }
            let cut = crate::cut::Cut::new(site.h.clone());
            let mut following = Following::new(&w);
            let watch = following.open(cut.as_ref()).await.unwrap();
            let mut rows = site.h.doc_watch(ROW).await.unwrap();
            cut.fail_next_read(RULES);
            // The set and the new bucket are of one time.
            site.clock.advance(chrono::Duration::seconds(1));
            site.set(json!({"step_jobs":{"test-a":4}})).await;
            let run = following.run(cut.clone(), Ok(watch));
            tokio::pin!(run);
            tokio::select! {
                () = &mut run => unreachable!("it runs on"),
                _ = site.waits.recv() => {}
            }
            site.memory.remake_stream("KV_doc_rules");
            let bad = json!({"step_peak_margin_percent":{"test-a":1001}});
            site.set(bad.clone()).await;
            let newest = site.set(bad).await;
            loop {
                let row = tokio::select! {
                    () = &mut run => unreachable!("it runs on"),
                    wait = site.waits.recv() => {
                        site.clock.advance(wait.unwrap());
                        continue;
                    }
                    row = rows.next() => row.unwrap().unwrap().value,
                };
                assert_ne!(*default_jobs(&row), 4, "{row}");
                if *default_jobs(&row) == 6 {
                    break;
                }
                if row["refused"]["rules_revision"] == newest {
                    site.set(json!({"step_jobs":{"test-a":6}})).await;
                }
            }
            w.shutdown().await;
        }
    }

    /// Otherwise a run that looks again each minute goes on so to the end of that minute.
    #[tokio::test(start_paused = true)]
    async fn a_change_of_the_host_file_wakes_the_steps_that_wait() {
        let site = Site::new();
        site.file("step_poll_ms=60000");
        let w = site.start();
        w.follow_figures(site.h.clone()).await;
        let pool = w.lane.pool().unwrap();
        // The figures of the start wake nobody.
        pool.reread();
        let woken = pool.woken();
        assert_eq!(pool.poll(), std::time::Duration::from_secs(60));
        site.file("step_poll_ms=100");
        // As a look at the service's health reads it.
        w.lane.figures_check();
        woken.notified().await;
        assert_eq!(pool.poll(), std::time::Duration::from_millis(100));
        w.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_host_edit_releases_pending_progress_while_the_driver_is_quiet() {
        use crate::service::progress::{Change, Changes, enqueue, next_change};
        use std::time::Duration;
        use tokio::time::{Instant, advance};

        let site = Site::new();
        let w = site.start();
        w.follow_figures(site.h.clone()).await;
        let mut rate = w.lane.progress_rate();
        let mut observed_rate = rate.clone();
        assert_eq!(*rate.borrow(), 4);
        let (send, mut queued) = tokio::sync::watch::channel(Changes::default());
        let last = Instant::now();
        enqueue(
            &send,
            Change {
                passed: 3,
                failed: 1,
                left: 2,
                suite: None,
            },
            false,
        );
        let pending = next_change(&mut queued, Some(last), &mut rate);
        tokio::pin!(pending);
        assert!(futures::poll!(&mut pending).is_pending());
        advance(Duration::from_secs(5)).await;
        assert!(futures::poll!(&mut pending).is_pending());

        site.write_file("progress_per_minute=12", "step_reserve_gib=0");
        let delivered = tokio::select! {
            biased;
            changed = observed_rate.changed() => {
                changed.unwrap();
                None
            }
            change = &mut pending => Some(change),
        };
        // The blocking reader can notify either observer first.
        assert_eq!(*observed_rate.borrow(), 12);
        // A watch shows a new version before it wakes its waiters, so one poll is not enough.
        let change = match delivered {
            Some(change) => change,
            None => pending.await,
        }
        .unwrap();
        let released = Instant::now();
        // In paused time, the timer of the old rate, 4 a minute, releases it only then.
        let old_due = last + Duration::from_secs(15);
        assert!(
            released < old_due,
            "the updated rate should release pending progress"
        );
        assert_eq!((change.passed, change.failed, change.left), (3, 1, 2));
        w.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_host_file_that_is_bad_alone_is_refused_also_under_a_good_set() {
        let site = Site::new();
        site.set(json!({"step_reserve_gib":{"test-a":0}})).await;
        let w = site.start();
        w.follow_figures(site.h.clone()).await;
        let mut rows = site.h.doc_watch(ROW).await.unwrap();
        rows.next().await.unwrap().unwrap();
        // More than the host has.
        site.whole_file("step_reserve_gib=4294967295");
        let line = w.lane.figures_check().line();
        assert!(line.contains("host file is refused"), "{line}");
        // So the set can always be taken back.
        site.set(json!({})).await;
        let row = rows.next().await.unwrap().unwrap().value;
        assert_eq!(row["in_force"]["set"], json!({}), "{row}");
        assert_eq!(row["refused"], Value::Null);
        w.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_figure_changes_while_the_row_cannot_be_written_and_the_row_follows() {
        let mut site = Site::new();
        let w = site.start();
        w.follow_figures(site.h.clone()).await;
        let mut rows = site.h.doc_watch(ROW).await.unwrap();
        rows.next().await.unwrap().unwrap();
        // The memory sample also retries the row after the first failed write.
        site.memory.cut(ROW, 0);
        site.memory.cut(ROW, 0);
        site.set(json!({"step_jobs":{"test-a":4}})).await;
        // Armed once the write has failed.
        let retry = site.waits.recv().await.unwrap();
        assert_eq!(retry, chrono::Duration::seconds(60));
        assert_eq!(w.lane.step_figures().0["step_jobs"], 4);
        assert_eq!(*default_jobs(&site.row().await), 8);
        site.clock.advance(retry);
        let row = rows.next().await.unwrap().unwrap().value;
        assert_eq!(*default_jobs(&row), 4);

        // The bucket is made again: its revisions start again below the one in force.
        site.memory.remake_stream("KV_doc_rules");
        site.set(json!({"step_jobs":{"test-a":6}})).await;
        // Each event that comes during a wait arms it anew, so this may be more than one.
        let row = loop {
            tokio::select! {
                row = rows.next() => break row.unwrap().unwrap().value,
                wait = site.waits.recv() => site.clock.advance(wait.unwrap()),
            }
        };
        assert_eq!(*default_jobs(&row), 6);
        w.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn after_failure_follows_rules_and_host_file_and_refuses_bad_values() {
        let site = Site::new();
        let w = site.start();
        w.follow_figures(site.h.clone()).await;
        let mut rows = site.h.doc_watch(ROW).await.unwrap();
        let mut next = async || rows.next().await.unwrap().unwrap().value;

        let start = next().await;
        assert_eq!(
            start["in_force"]["figures"]["after_failure"],
            "finish-running"
        );
        assert_eq!(start["in_force"]["figures"]["after_failure_minutes"], 5);

        assert_eq!(start["queue_stall_seconds"], 180);

        // Rules document overrides the host file for this host only.
        let good = site
            .set(json!({
                "after_failure": {"test-a": "stop", "test-b": "go-on"},
                "after_failure_minutes": {"test-a": 10},
                "queue_stall_seconds": {"test-a": 20},
                "step_poll_ms": {"test-a": 200},
            }))
            .await;
        let row = next().await;
        assert_eq!(row["queue_stall_seconds"], 20);
        assert_eq!(row["in_force"]["figures"]["step_poll_ms"], 200);
        assert_eq!(row["in_force"]["figures"]["after_failure"], "stop");
        assert_eq!(row["in_force"]["figures"]["after_failure_minutes"], 10);
        assert_eq!(
            row["in_force"]["set"],
            json!({"after_failure": "stop", "after_failure_minutes": 10,
                "queue_stall_seconds": 20, "step_poll_ms": 200})
        );
        assert_eq!(row["in_force"]["rules_revision"], good);
        assert_eq!(row["refused"], Value::Null);
        assert!(
            w.lane
                .figures_check()
                .line()
                .contains("after_failure=stop after_failure_minutes=10")
        );

        // A bad value is refused and keeps the last good set in force.
        let bad = site
            .set(json!({
                "after_failure": {"test-a": "invalid"},
                "after_failure_minutes": {"test-a": 2},
            }))
            .await;
        let refused = next().await;
        assert_eq!(refused["in_force"], row["in_force"]);
        assert_eq!(refused["queue_stall_seconds"], 20);
        assert_eq!(refused["refused"]["rules_revision"], bad);

        // Host file change takes effect once rules clear the override.
        let dir = site.dir.path();
        let text = format!(
            "[tester]\nhost='test-a'\nroot={dir:?}\nrules_retry_seconds=60\n\
             after_failure='go-on'\nafter_failure_minutes=3\n\
             [tester.resources]\nconcurrency=1\nstep_reserve_gib=0\n"
        );
        std::fs::write(dir.join("host.toml"), text).unwrap();
        // While rules still override, reading the host file leaves rules in force.
        assert_eq!(
            w.lane.figures().after_failure,
            crate::config::AfterFailure::Stop
        );
        site.set(json!({})).await;
        let reverted = next().await;
        assert_eq!(reverted["queue_stall_seconds"], 180);
        assert_eq!(reverted["in_force"]["figures"]["step_poll_ms"], 1000);
        assert_eq!(reverted["in_force"]["figures"]["after_failure"], "go-on");
        assert_eq!(reverted["in_force"]["figures"]["after_failure_minutes"], 3);
        assert_eq!(reverted["refused"], Value::Null);

        // A subsequent host file edit updates the reported row directly.
        let text = format!(
            "[tester]\nhost='test-a'\nroot={dir:?}\nrules_retry_seconds=60\n\
             after_failure='finish-running'\nafter_failure_minutes=0\n\
             [tester.resources]\nconcurrency=1\nstep_reserve_gib=0\n"
        );
        std::fs::write(dir.join("host.toml"), text).unwrap();
        let _ = w.lane.figures();
        let updated = next().await;
        assert_eq!(
            updated["in_force"]["figures"]["after_failure"],
            "finish-running"
        );
        assert_eq!(updated["in_force"]["figures"]["after_failure_minutes"], 0);
        w.shutdown().await;
    }
}
