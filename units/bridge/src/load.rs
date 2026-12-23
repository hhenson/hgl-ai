//! The load of this machine, `doc.bridge.load.<host>` (hgl-ai#3879).
//!
//! It has a task of its own: a disk or a hub that does not answer holds up no
//! seat, and a bridge whose seats are held or drained still reports. The
//! document keeps the short history too, which goes on from it after a restart.
use super::*;
use kit::{Check, clock::parse_stamp};
use serde_json::Map;
use std::path::Path;
use system::{Here, Machine, Reading};
use tokio::sync::watch;

mod system;
pub(super) use system::free;

/// The most rows that the contract takes.
pub(super) const MOST_ROWS: u32 = 288;

/// The figures that a row of the history has: the means of `now`'s.
const MEANS: [&str; 6] = [
    "cpu_pct",
    "load_1",
    "mem_used_bytes",
    "disk_used_bytes",
    "disk_busy_pct",
    "disk_bytes_per_s",
];

type Figures = Map<String, Value>;

/// A figure as the contract has it: bytes are whole, and a share or a load has
/// two decimals.
fn figure(name: &str, value: f64) -> Value {
    if name.contains("_bytes") {
        json!(value.round() as u64)
    } else {
        json!((value * 100.0).round() / 100.0)
    }
}

/// `part` of `whole` in percent. Two counters are not read in one instant, so
/// a full share can come out a little over.
fn share(part: u64, whole: f64) -> f64 {
    (part as f64 / whole * 100.0).min(100.0)
}

/// What a reading states, with the shares and rates since the one before. A
/// counter that went back, or a device that came or went, gives none.
fn figures(was: Option<&Reading>, is: &Reading) -> Figures {
    let mut all = Figures::new();
    let mut put = |name: &str, value: Value| {
        all.insert(name.into(), value);
    };
    if let Some(cores) = is.cores {
        put("cores", json!(cores));
    }
    if let Some(load) = is.load {
        for (name, value) in ["load_1", "load_5", "load_15"].into_iter().zip(load) {
            put(name, figure(name, value));
        }
    }
    let rooms = [
        ("mem_used_bytes", "mem_total_bytes", is.memory),
        ("disk_used_bytes", "disk_total_bytes", is.disk),
    ];
    for (used, total, room) in rooms {
        if let Some(room) = room {
            put(used, json!(room.used));
            put(total, json!(room.total));
        }
    }
    let Some(was) = was else { return all };
    let cpu = was.cpu.zip(is.cpu).and_then(|(was, is)| {
        let total = is.total.checked_sub(was.total).filter(|t| *t > 0)?;
        Some(share(is.busy.checked_sub(was.busy)?, total as f64))
    });
    if let Some(cpu) = cpu {
        put("cpu_pct", figure("cpu_pct", cpu));
    }
    let seconds = is.taken.saturating_sub(was.taken).as_secs_f64();
    if seconds <= 0.0 || is.devices.is_empty() || !is.devices.keys().eq(was.devices.keys()) {
        return all;
    }
    let pairs = || is.devices.values().zip(was.devices.values());
    let bytes: Option<u64> = pairs()
        .map(|(is, was)| is.bytes.checked_sub(was.bytes))
        .sum();
    if let Some(bytes) = bytes {
        let rate = bytes as f64 / seconds;
        put("disk_bytes_per_s", figure("disk_bytes_per_s", rate));
    }
    // Of several devices, the one that had work for longest.
    let busy: Option<Vec<u64>> = pairs()
        .map(|(is, was)| is.busy_ms?.checked_sub(was.busy_ms?))
        .collect();
    if let Some(most) = busy.and_then(|all| all.into_iter().max()) {
        let busy = share(most, seconds * 1000.0);
        put("disk_busy_pct", figure("disk_busy_pct", busy));
    }
    all
}

/// The samples since the last row.
#[derive(Default)]
struct Stretch {
    end: Time,
    /// Of each figure, the sum and how many samples had it.
    sums: BTreeMap<&'static str, (f64, u32)>,
}

impl Stretch {
    fn row(&mut self) -> Option<Value> {
        let sums = std::mem::take(&mut self.sums);
        if sums.is_empty() {
            return None;
        }
        let mean = |(name, (sum, count)): (&str, (f64, u32))| {
            (name.to_owned(), figure(name, sum / f64::from(count)))
        };
        let mut row: Figures = sums.into_iter().map(mean).collect();
        row.insert("at".into(), json!(utc_stamp(self.end)));
        Some(Value::Object(row))
    }
}

fn row_at(row: &Value) -> Option<Time> {
    row["at"].as_str().and_then(parse_stamp)
}

/// The rows, oldest first, and the stretch that becomes the next one.
#[derive(Default)]
struct History {
    rows: Vec<Value>,
    stretch: Stretch,
}

impl History {
    /// Take the sample of `at`. A stretch ends at a whole multiple of `every`,
    /// so the rows of a day are at the same times whenever the bridge started.
    fn take(&mut self, at: Time, now: &Figures, tuning: &Tuning) {
        if at > self.stretch.end {
            self.close();
        }
        // Also where the setting changed: the samples so far stay.
        let every = i64::from(tuning.load_history_every_s);
        let end = at.timestamp().div_euclid(every) * every;
        let end = if end < at.timestamp() {
            end + every
        } else {
            end
        };
        self.stretch.end = Time::from_timestamp(end, 0).unwrap_or(at);
        for name in MEANS {
            if let Some(value) = now.get(name).and_then(Value::as_f64) {
                let (sum, count) = self.stretch.sums.entry(name).or_default();
                *sum += value;
                *count += 1;
            }
        }
        if at == self.stretch.end {
            self.close();
        }
        self.trim(at, tuning);
    }

    fn trim(&mut self, at: Time, tuning: &Tuning) {
        // A row from later is of a clock that was set back since.
        let oldest = at - chrono::Duration::seconds(tuning.load_history_s.into());
        self.rows
            .retain(|row| row_at(row).is_some_and(|t| t > oldest && t <= at));
        let over = self.rows.len().saturating_sub(MOST_ROWS as usize);
        self.rows.drain(..over);
    }

    fn close(&mut self) {
        let end = self.stretch.end;
        if let Some(row) = self.stretch.row() {
            // After a restart within its last second the row is there already.
            self.rows.retain(|r| row_at(r).is_some_and(|t| t < end));
            self.rows.push(row);
        }
    }

    /// Go on from what the document has from before the rows here.
    fn after(&mut self, kept: &[Value]) {
        let first = self.rows.first().and_then(row_at);
        let older = |row: &&Value| first.is_none_or(|first| row_at(row).is_some_and(|t| t < first));
        let older: Vec<Value> = kept.iter().filter(older).cloned().collect();
        self.rows.splice(..0, older);
    }
}

/// For health: when the document was last written, and what is wrong.
#[derive(Clone, Default)]
pub(super) struct Shown(Arc<watch::Sender<(Option<String>, Option<String>)>>);

impl Shown {
    fn set(&self, written: Option<String>, wrong: Option<String>) {
        self.0.send_modify(|shown| {
            if let Some(why) = wrong.as_ref().filter(|why| shown.1.as_ref() != Some(why)) {
                tracing::warn!("the load of this machine: {why}");
            }
            if written.is_some() {
                shown.0 = written;
            }
            shown.1 = wrong;
        });
    }

    pub fn check(&self) -> Check {
        let (written, wrong) = &*self.0.borrow();
        let written = written.as_deref().unwrap_or("nothing yet");
        match wrong {
            None => Check::ok("load", format!("last written: {written}")),
            Some(why) => Check::warn(
                "load",
                format!("{why}; last written: {written}"),
                "check the hub, and [tree] work_root in the host file",
            ),
        }
    }
}

/// Dropping it stops the readings.
pub(super) struct Load {
    task: tokio::task::JoinHandle<()>,
    shown: Shown,
}

impl Drop for Load {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Load {
    pub fn start(bus: &Bus, host: &str, file: Option<PathBuf>, tuning: &tuning::Shown) -> Self {
        Self::of(bus, host, file, tuning, Arc::new(Here::new()))
    }

    fn of(
        bus: &Bus,
        host: &str,
        file: Option<PathBuf>,
        tuning: &tuning::Shown,
        machine: Arc<dyn Machine>,
    ) -> Self {
        let shown = Shown::default();
        let keeper = Keeper {
            bus: bus.clone(),
            host: host.into(),
            file,
            machine,
            shown: shown.clone(),
            work: None,
            last: None,
            history: History::default(),
            read: false,
            revision: None,
        };
        let task = tokio::spawn(keeper.run(tuning.follow()));
        Self { task, shown }
    }

    pub fn check(&self) -> Check {
        self.shown.check()
    }
}

/// `[tree]` of the host file, of which this takes the one key.
#[derive(Deserialize)]
struct Tree {
    work_root: Option<String>,
}

pub(super) fn work_root(file: &Path) -> kit::settings::Result<Option<PathBuf>> {
    let tree: Tree = kit::settings::load_from(file, "tree")?;
    tree.work_root
        .as_deref()
        .map(kit::settings::expand)
        .transpose()
}

struct Keeper {
    bus: Bus,
    host: String,
    file: Option<PathBuf>,
    machine: Arc<dyn Machine>,
    shown: Shown,
    /// The work root, as the host file last had it.
    work: Option<PathBuf>,
    last: Option<Reading>,
    history: History,
    /// The document is as this task last read or wrote it, at `revision`.
    read: bool,
    revision: Option<Revision>,
}

impl Keeper {
    async fn run(mut self, mut tuning: watch::Receiver<tuning::InForce>) {
        let clock = self.bus.hub.clock();
        loop {
            let set = tuning.borrow_and_update().0;
            let at = clock.now();
            self.sample(&set).await;
            loop {
                let every = tuning.borrow_and_update().0.load_every_s;
                let next = at + chrono::Duration::seconds(every.into());
                tokio::select! {
                    biased;
                    () = clock.until(next) => break,
                    changed = tuning.changed() => if changed.is_err() {
                        return;
                    },
                }
            }
        }
    }

    async fn sample(&mut self, tuning: &Tuning) {
        // A file that cannot be read now leaves the last work root.
        if let Some(work) = self.file.as_deref().and_then(|f| work_root(f).ok()) {
            self.work = work;
        }
        // A volume that does not answer holds up this task alone.
        let (machine, work) = (self.machine.clone(), self.work.clone());
        let read = tokio::task::spawn_blocking(move || machine.read(work.as_deref())).await;
        let Ok(reading) = read else {
            return self.shown.set(None, Some("the reading failed".into()));
        };
        // To the second, as the stamp has it.
        let at = self.bus.hub.clock().now().timestamp();
        let at = Time::from_timestamp(at, 0).unwrap_or_default();
        let now = figures(self.last.as_ref(), &reading);
        self.last = Some(reading);
        self.history.take(at, &now, tuning);
        match self.write(at, now, tuning).await {
            Ok(()) => {
                let none = "no [tree] work_root in the host file, so no disk is reported";
                let wrong = self.work.is_none().then(|| none.to_owned());
                self.shown.set(Some(utc_stamp(at)), wrong);
            }
            Err(error) => {
                // Whether it was written is not known: read it again first.
                self.read = false;
                self.shown
                    .set(None, Some(format!("not written: {error:#}")));
            }
        }
    }

    async fn write(&mut self, at: Time, now: Figures, tuning: &Tuning) -> Result<()> {
        const CONTRACT: &str = "doc.bridge.load.v1";
        let name = format!("doc.bridge.load.{}", self.host);
        if !self.read {
            let doc = self.bus.hub.doc_get(&name).await?;
            self.revision = doc.as_ref().map(|d| d.revision);
            // One that is not valid is written anew, with no past.
            if let Some(doc) = doc.filter(|d| self.bus.check(CONTRACT, &d.value).is_ok()) {
                self.history.after(bindings::list(&doc.value, "history"));
                self.history.trim(at, tuning);
            }
            self.read = true;
        }
        let value = json!({"host":self.host,"at":utc_stamp(at),"every_s":tuning.load_every_s,
            "now":now,"history_every_s":tuning.load_history_every_s,"history":self.history.rows});
        self.bus.check(CONTRACT, &value)?;
        self.revision = Some(self.bus.put(&name, value, self.revision).await?);
        Ok(())
    }
}

#[cfg(test)]
mod tests;
