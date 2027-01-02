//! The load of this machine, `doc.bridge.load.<host>` (hgl-ai#3879).
//!
//! It has a task of its own: a disk or a hub that does not answer holds up no
//! seat, and a bridge whose seats are held or drained still reports. The
//! document keeps the short history too, which goes on from it after a restart.
use super::*;
use kit::{Check, clock::parse_stamp, hub::nats::MAX_MESSAGE_BYTES};
use serde_json::Map;
use std::path::Path;
use store::{Monitor, Port};
use system::{Device, Here, Machine, Reading};
use tokio::sync::watch;

pub(super) mod store;
pub(super) mod system;
mod volumes;
pub(super) use system::free;

/// The figures that a row of the history has: the means of `now`'s.
const MEANS: [&str; 6] = [
    "cpu_pct",
    "load_1",
    "mem_used_bytes",
    "disk_used_bytes",
    "disk_busy_pct",
    "disk_bytes_per_s",
];

/// The same of a volume.
const VOLUME_MEANS: [&str; 3] = ["used_bytes", "busy_pct", "bytes_per_s"];

type Figures = Map<String, Value>;

/// A figure as the contract has it: bytes are whole, and a share or a load has
/// two decimals.
fn figure(name: &str, value: f64) -> Value {
    if name.contains("bytes") {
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
    for (name, value) in moved(seconds, &was.devices, &is.devices) {
        let name = format!("disk_{name}");
        all.insert(name.clone(), figure(&name, value));
    }
    all
}

type Devices = BTreeMap<String, Device>;

/// How busy the devices of a volume were for these seconds, and the bytes each second.
fn moved(seconds: f64, was: &Devices, is: &Devices) -> Vec<(&'static str, f64)> {
    let mut all = Vec::new();
    if seconds <= 0.0 || is.is_empty() || !is.keys().eq(was.keys()) {
        return all;
    }
    let pairs = || is.values().zip(was.values());
    let bytes: Option<u64> = pairs()
        .map(|(is, was)| is.bytes.checked_sub(was.bytes))
        .sum();
    if let Some(bytes) = bytes {
        all.push(("bytes_per_s", bytes as f64 / seconds));
    }
    // Of several devices, the one that had work for longest.
    let busy: Option<Vec<u64>> = pairs()
        .map(|(is, was)| is.busy_ms?.checked_sub(was.busy_ms?))
        .collect();
    if let Some(most) = busy.and_then(|all| all.into_iter().max()) {
        all.push(("busy_pct", share(most, seconds * 1000.0)));
    }
    all
}

/// Of each figure, the sum and how many samples had it.
#[derive(Default)]
struct Sums(BTreeMap<&'static str, (f64, u32)>);

impl Sums {
    fn add(&mut self, names: &[&'static str], now: &Figures) {
        for name in names {
            if let Some(value) = now.get(*name).and_then(Value::as_f64) {
                let (sum, count) = self.0.entry(name).or_default();
                *sum += value;
                *count += 1;
            }
        }
    }

    fn means(self) -> Figures {
        let mean = |(name, (sum, count)): (&str, (f64, u32))| {
            (name.to_owned(), figure(name, sum / f64::from(count)))
        };
        self.0.into_iter().map(mean).collect()
    }
}

/// The samples since the last row.
#[derive(Default)]
struct Stretch {
    end: Time,
    sums: Sums,
    /// By name, in the order in which they came.
    volumes: Vec<(String, Sums)>,
}

impl Stretch {
    fn add(&mut self, now: &Figures) {
        self.sums.add(&MEANS, now);
        for volume in now
            .get("volumes")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let (Some(volume), Some(name)) = (volume.as_object(), volume["name"].as_str()) else {
                continue;
            };
            let at = self.volumes.iter().position(|(its, _)| its == name);
            let at = at.unwrap_or_else(|| {
                self.volumes.push((name.into(), Sums::default()));
                self.volumes.len() - 1
            });
            self.volumes[at].1.add(&VOLUME_MEANS, volume);
        }
    }

    fn row(&mut self) -> Option<Value> {
        let mut row = std::mem::take(&mut self.sums).means();
        let volumes = std::mem::take(&mut self.volumes);
        if !volumes.is_empty() {
            let volumes = volumes.into_iter().map(|(name, sums)| (name, sums.means()));
            row.insert("volumes".into(), listed(volumes));
        }
        if row.is_empty() {
            return None;
        }
        row.insert("at".into(), json!(utc_stamp(self.end)));
        Some(Value::Object(row))
    }
}

/// Volumes as the document has them.
fn listed(volumes: impl IntoIterator<Item = (String, Figures)>) -> Value {
    let one = |(name, mut figures): (String, Figures)| {
        figures.insert("name".into(), json!(name));
        Value::Object(figures)
    };
    volumes.into_iter().map(one).collect()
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
        self.stretch.add(now);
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
        let most = tuning.load_history_rows as usize;
        let over = self.rows.len().saturating_sub(most);
        self.rows.drain(..over);
    }

    /// Keep the newest rows that fit in `room` bytes of the document, with their commas.
    fn fit(&mut self, mut room: usize) -> Result<()> {
        let mut first = self.rows.len();
        for row in self.rows.iter().rev() {
            let bytes = serde_json::to_vec(row)?.len();
            if bytes > room {
                break;
            }
            room = room.saturating_sub(bytes + 1);
            first -= 1;
        }
        self.rows.drain(..first);
        Ok(())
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

#[derive(Default)]
struct State {
    /// When the document was last written.
    written: Option<String>,
    wrong: Option<String>,
    offer_wrong: Option<String>,
    /// The figures in force for the hub's store, on the hub's host.
    store: Option<store::Set>,
    /// The volumes that the host file names, and why some of them have no figures.
    named: Vec<volumes::Named>,
    missing: Vec<(volumes::Named, String)>,
}

impl State {
    fn record_volumes(
        &mut self,
        named: &[volumes::Named],
        missing: Vec<(volumes::Named, String)>,
        mut warn: impl FnMut(&str),
    ) {
        for (volume, why) in &missing {
            if !self.missing.iter().any(|(old, _)| old == volume) {
                warn(why);
            }
        }
        self.named = named.to_vec();
        self.missing = missing;
    }

    fn check(&self) -> Check {
        let written = self.written.as_deref().unwrap_or("nothing yet");
        let mut detail = format!("last written: {written}");
        if let Some(store) = &self.store {
            detail = format!("{detail}; {store}");
        }
        if !self.named.is_empty() {
            detail = format!("{detail}; volumes: {}", volumes::shown(&self.named));
        }
        let wrong: Vec<&str> = self
            .wrong
            .iter()
            .chain(self.offer_wrong.iter())
            .chain(self.missing.iter().map(|(_, why)| why))
            .map(|w| &**w)
            .collect();
        if wrong.is_empty() {
            return Check::ok("load", detail);
        }
        Check::warn(
            "load",
            format!("{}; {detail}", wrong.join("; ")),
            "check the hub, and [tree] work_root, [hub_store] and [load] in the host file",
        )
    }
}

/// For health.
#[derive(Clone, Default)]
pub(super) struct Shown(Arc<watch::Sender<State>>);

impl Shown {
    fn set(&self, written: Option<String>, wrong: Vec<String>, store: Option<&store::Set>) {
        let wrong = (!wrong.is_empty()).then(|| wrong.join("; "));
        self.0.send_modify(|shown| {
            if let Some(why) = wrong
                .as_ref()
                .filter(|why| shown.wrong.as_ref() != Some(why))
            {
                tracing::warn!("the load of this machine: {why}");
            }
            if written.is_some() {
                shown.written = written;
            }
            shown.wrong = wrong;
            shown.store = store.cloned();
        });
    }

    fn set_offer_error(&self, wrong: Option<String>) {
        self.0.send_modify(|shown| {
            if let Some(why) = wrong
                .as_ref()
                .filter(|why| shown.offer_wrong.as_ref() != Some(why))
            {
                tracing::warn!("the load of this machine: {why}");
            }
            shown.offer_wrong = wrong;
        });
    }

    /// Each volume that has no figures is said once in the log, until it has some.
    fn volumes(&self, named: &[volumes::Named], missing: Vec<(volumes::Named, String)>) {
        self.0.send_modify(|shown| {
            shown.record_volumes(named, missing, |why| {
                tracing::warn!("the load of this machine: {why}");
            });
        });
    }

    pub fn check(&self) -> Check {
        self.0.borrow().check()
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
    pub fn start(
        bus: &Bus,
        host: &str,
        file: Option<PathBuf>,
        tuning: &tuning::Shown,
        offer: &offer::State,
    ) -> Self {
        let machine = Arc::new(Here::new());
        Self::with_offer(
            bus,
            host,
            file,
            tuning,
            machine,
            Arc::new(Monitor),
            offer.clone(),
        )
    }

    #[cfg(test)]
    fn of(
        bus: &Bus,
        host: &str,
        file: Option<PathBuf>,
        tuning: &tuning::Shown,
        machine: Arc<dyn Machine>,
        port: Arc<dyn Port>,
    ) -> Self {
        Self::with_offer(
            bus,
            host,
            file,
            tuning,
            machine,
            port,
            offer::State::ready(offer::Snapshot::default()),
        )
    }

    pub(super) fn with_offer(
        bus: &Bus,
        host: &str,
        file: Option<PathBuf>,
        tuning: &tuning::Shown,
        machine: Arc<dyn Machine>,
        port: Arc<dyn Port>,
        offer: offer::State,
    ) -> Self {
        let shown = Shown::default();
        let keeper = Keeper {
            bus: bus.clone(),
            host: host.into(),
            file,
            machine,
            port,
            shown: shown.clone(),
            offer,
            offer_written: false,
            work: None,
            store: None,
            local_store: None,
            named: Vec::new(),
            volumes: Default::default(),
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

    #[cfg(test)]
    pub(super) async fn wait_check(&self, pred: impl Fn(&str) -> bool) -> String {
        let mut rx = self.shown.0.subscribe();
        let state = rx
            .wait_for(|state| pred(&state.check().line()))
            .await
            .unwrap();
        state.check().line()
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

pub(super) fn configured_volume_count(file: &Path) -> Result<u32> {
    volumes::read(file, kit::tuning::MOST_VOLUMES).map(|named| named.len() as u32)
}

struct Keeper {
    bus: Bus,
    host: String,
    file: Option<PathBuf>,
    machine: Arc<dyn Machine>,
    port: Arc<dyn Port>,
    shown: Shown,
    offer: offer::State,
    /// True once the offer has been written at least once from a live snapshot.
    offer_written: bool,
    /// The work root, as the host file last had it.
    work: Option<PathBuf>,
    /// The local monitor and its fallback thresholds.
    local_store: Option<store::Set>,
    /// The effective monitor and thresholds.
    store: Option<store::Set>,
    /// The last good list of volumes of the host file.
    named: Vec<volumes::Named>,
    volumes: volumes::Volumes,
    last: Option<Reading>,
    history: History,
    /// The document is as this task last read or wrote it, at `revision`.
    read: bool,
    revision: Option<Revision>,
}

impl Keeper {
    async fn run(mut self, mut tuning: watch::Receiver<tuning::Effective>) {
        let clock = self.bus.hub.clock();
        let mut offer = self.offer.follow();
        let mut offer_closed = false;
        loop {
            let (set, limits) = {
                let current = tuning.borrow_and_update();
                (current.0, current.2)
            };
            let at = clock.now();
            self.sample(&set, limits, &mut offer).await;
            loop {
                let every = tuning.borrow_and_update().0.load_every_s;
                let next = at + chrono::Duration::seconds(every.into());
                tokio::select! {
                    biased;
                    () = clock.until(next) => break,
                    changed = tuning.changed() => if changed.is_err() {
                        return;
                    },
                    changed = offer.changed(), if !self.offer_written && !offer_closed => {
                        match changed {
                            Ok(()) => {
                                let set = tuning.borrow_and_update().0;
                                let now = Time::from_timestamp(clock.now().timestamp(), 0)
                                    .unwrap_or_default();
                                self.write_offer(now, &set, &mut offer).await;
                            }
                            Err(_) => offer_closed = true,
                        }
                    }
                }
            }
        }
    }

    async fn sample(
        &mut self,
        tuning: &Tuning,
        limits: tuning::Limits,
        offer: &mut watch::Receiver<Option<offer::Snapshot>>,
    ) {
        // A file that cannot be read now leaves the last work root.
        if let Some(work) = self.file.as_deref().and_then(|f| work_root(f).ok()) {
            self.work = work;
        }
        let mut wrong = Vec::new();
        match self.file.as_deref().map(store::Set::read) {
            Some(Ok(set)) => self.local_store = set,
            Some(Err(error)) => wrong.push(format!("not taken: {error:#}")),
            None => {}
        }
        self.store = self
            .local_store
            .as_ref()
            .map(|local| match local.with_thresholds(limits) {
                Ok(effective) => effective,
                Err(error) => {
                    wrong.push(format!("store thresholds in live rules: {error}"));
                    let mut previous = self.store.clone().unwrap_or_else(|| local.clone());
                    previous.monitor = local.monitor;
                    previous
                }
            });
        let most = tuning.load_volumes;
        let named = self.file.as_deref().map(|file| volumes::read(file, most));
        match named {
            Some(Ok(named)) => self.named = named,
            Some(Err(error)) => wrong.push(format!("not taken: {error:#}")),
            None => {}
        }
        // The last good list can be from before the setting was lowered.
        self.named.truncate(most as usize);
        let mut volumes = std::mem::take(&mut self.volumes);
        let clock = self.bus.hub.clock();
        let wait = tuning.volume_wait_s.min(tuning.load_every_s);
        let (read, hub_store, seen) = tokio::join!(
            self.machine(),
            self.hub_store(tuning),
            volumes.sample(
                &self.named,
                self.work.as_deref(),
                &self.machine,
                &clock,
                wait,
                most
            )
        );
        self.volumes = volumes;
        self.shown.volumes(&self.named, seen.missing);
        let hub_store = hub_store.unwrap_or_else(|error| {
            wrong.push(format!("the hub's monitor port: {error:#}"));
            None
        });
        let Some((at, reading)) = read else {
            wrong.insert(0, "the reading failed".into());
            return self.shown.set(None, wrong, self.store.as_ref());
        };
        if let Some(why) = seen.work_error {
            wrong.push(why);
        }
        let reading = reading.with_work(seen.work);
        let mut now = figures(self.last.as_ref(), &reading);
        if !seen.volumes.is_empty() {
            now.insert("volumes".into(), listed(seen.volumes));
        }
        self.last = Some(reading);
        self.history.take(at, &now, tuning);
        let written = match self.write(at, now, hub_store, tuning).await {
            Ok(()) => {
                if self.work.is_none() {
                    let none = "no [tree] work_root in the host file, so no disk is reported";
                    wrong.insert(0, none.into());
                }
                Some(utc_stamp(at))
            }
            Err(error) => {
                // Whether it was written is not known: read it again first.
                self.read = false;
                wrong.insert(0, format!("not written: {error:#}"));
                None
            }
        };
        self.write_offer(at, tuning, offer).await;
        self.shown.set(written, wrong, self.store.as_ref());
    }

    async fn write_offer(
        &mut self,
        at: Time,
        tuning: &Tuning,
        offer: &mut watch::Receiver<Option<offer::Snapshot>>,
    ) {
        let Some(snapshot) = offer.borrow_and_update().clone() else {
            return;
        };
        let Some(reading) = self.last.as_ref() else {
            return;
        };
        match offer::write(&*self.bus.hub, &self.host, at, tuning, reading, &snapshot).await {
            Ok(()) => {
                self.offer_written = true;
                self.shown.set_offer_error(None);
            }
            Err(error) => {
                self.shown
                    .set_offer_error(Some(format!("offer not written: {error:#}")));
            }
        }
    }

    /// The machine's reading, and when it was taken.
    async fn machine(&self) -> Option<(Time, Reading)> {
        let machine = self.machine.clone();
        let read = tokio::task::spawn_blocking(move || machine.read()).await;
        // To the second, as the stamp has it.
        let at = self.bus.hub.clock().now().timestamp();
        Some((Time::from_timestamp(at, 0).unwrap_or_default(), read.ok()?))
    }

    /// `hub_store`, on the hub's host. A port that does not answer has at most
    /// the time to the next sample.
    async fn hub_store(&self, tuning: &Tuning) -> Result<Option<Value>> {
        let Some(set) = &self.store else {
            return Ok(None);
        };
        let clock = self.bus.hub.clock();
        let wait = tuning.hub_store_wait_s.min(tuning.load_every_s);
        let until = clock.now() + chrono::Duration::seconds(wait.into());
        let varz = self.port.varz(set.monitor, tuning.hub_store_answer_bytes);
        let varz = tokio::select! {
            biased;
            varz = varz => {
                // The port future can first yield its reply after the deadline.
                anyhow::ensure!(clock.now() < until, "no answer in {wait} s");
                varz?
            },
            () = clock.until(until) => anyhow::bail!("no answer in {wait} s"),
        };
        set.stated(&varz).map(Some)
    }

    async fn write(
        &mut self,
        at: Time,
        now: Figures,
        hub_store: Option<Value>,
        tuning: &Tuning,
    ) -> Result<()> {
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
        let mut value = json!({"host":self.host,"at":utc_stamp(at),"every_s":tuning.load_every_s,
            "silent_after":tuning.load_silent_after,"now":now,
            "history_every_s":tuning.load_history_every_s,"history":[]});
        if let Some(store) = hub_store {
            value["hub_store"] = store;
        }
        let rest = serde_json::to_vec(&value)?.len();
        self.history.fit(MAX_MESSAGE_BYTES.saturating_sub(rest))?;
        value["history"] = json!(self.history.rows);
        self.bus.check(CONTRACT, &value)?;
        self.revision = Some(self.bus.put(&name, value, self.revision).await?);
        Ok(())
    }
}

#[cfg(test)]
mod tests;
