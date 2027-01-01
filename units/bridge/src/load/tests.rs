//! A scripted machine, the memory hub and scripted time: nothing is measured.
use super::{
    system::{Device, Room, Ticks, Volume, Work},
    *,
};
use kit::testing::player::{PLAYED_HOST, Player};
use std::{
    future::Future,
    task::{Context, Waker},
    time::Duration,
};

const NAME: &str = "doc.bridge.load.played-host";

/// `n` steps of 30 s after its start: a machine whose cores are half in use and
/// whose two disks had work for 3 s and 6 s of each step.
fn reading(n: u64) -> Reading {
    let device = |busy_ms: u64| Device {
        busy_ms: Some(busy_ms * n),
        bytes: 3_000_000 * n,
    };
    Reading {
        taken: Duration::from_secs(30 * n),
        cpu: Some(Ticks {
            busy: 1500 * n,
            total: 3000 * n,
        }),
        cores: Some(8),
        load: Some([n as f64, 2.0, 1.234]),
        memory: Some(Room {
            used: 40,
            total: 100,
        }),
        disk: Some(Room {
            used: 70,
            total: 200,
        }),
        devices: [("a", 3000), ("b", 6000)]
            .map(|(name, busy)| (name.to_owned(), device(busy)))
            .into(),
    }
}

#[test]
fn shares_and_rates_are_of_the_time_since_the_reading_before() {
    let first = figures(None, &reading(1));
    assert_eq!(
        Value::Object(first),
        json!({"cores":8,"load_1":1.0,"load_5":2.0,"load_15":1.23,
            "mem_used_bytes":40,"mem_total_bytes":100,"disk_used_bytes":70,"disk_total_bytes":200})
    );
    let next = figures(Some(&reading(1)), &reading(2));
    assert_eq!(next["cpu_pct"], 50.0);
    assert_eq!(next["disk_bytes_per_s"], 200_000);
    // The device that had work for longest, not the sum.
    assert_eq!(next["disk_busy_pct"], 20.0);
}

#[test]
fn what_is_not_known_is_left_out_and_not_guessed() {
    assert!(figures(None, &Reading::default()).is_empty());
    let (one, two) = (reading(1), reading(2));
    let lacks = |was: &Reading, is: &Reading, names: &[&str]| {
        let all = figures(Some(was), is);
        for name in ["cpu_pct", "disk_bytes_per_s", "disk_busy_pct"] {
            assert_eq!(all.contains_key(name), !names.contains(&name), "{name}");
        }
    };
    // Counters that began anew.
    lacks(
        &two,
        &Reading {
            taken: Duration::from_secs(90),
            ..one.clone()
        },
        &["cpu_pct", "disk_bytes_per_s", "disk_busy_pct"],
    );
    // Two looks at one instant.
    lacks(
        &two,
        &two,
        &["cpu_pct", "disk_bytes_per_s", "disk_busy_pct"],
    );
    let mut fewer = two.clone();
    fewer.devices.remove("b");
    lacks(&one, &fewer, &["disk_bytes_per_s", "disk_busy_pct"]);
    let mut silent = two.clone();
    silent.devices.get_mut("b").unwrap().busy_ms = None;
    lacks(&one, &silent, &["disk_busy_pct"]);
    // A tick over the interval is still a full share.
    let mut full = two.clone();
    full.devices.get_mut("b").unwrap().busy_ms = Some(6000 + 30_010);
    assert_eq!(figures(Some(&one), &full)["disk_busy_pct"], 100.0);
}

fn time(stamp: &str) -> Time {
    parse_stamp(stamp).unwrap()
}

fn load_of(value: f64) -> Figures {
    [("load_1".to_owned(), json!(value))].into_iter().collect()
}

#[test]
fn a_row_is_the_mean_of_its_stretch_and_the_oldest_go() {
    let tuning = Tuning {
        load_history_s: 1200,
        ..Default::default()
    };
    let mut history = History::default();
    let mut take = |stamp: &str, load: f64| {
        history.take(time(stamp), &load_of(load), &tuning);
        history.rows.clone()
    };
    assert!(take("20261218T120430Z", 1.0).is_empty());
    assert!(take("20261218T120930Z", 2.0).is_empty());
    // The sample at the end is of the stretch that ends there.
    let first = json!({"at":"20261218T121000Z","load_1":3.0});
    assert_eq!(take("20261218T121000Z", 6.0), std::slice::from_ref(&first));
    assert_eq!(take("20261218T121959Z", 5.0), std::slice::from_ref(&first));
    // None came at the end itself, and none in the stretch after.
    let second = json!({"at":"20261218T122000Z","load_1":5.0});
    assert_eq!(take("20261218T122950Z", 9.0), [first, second.clone()]);
    let third = json!({"at":"20261218T123000Z","load_1":9.0});
    assert_eq!(take("20261218T123010Z", 7.0), [second, third]);
    // A clock that was set back takes the rows from later with it.
    assert!(
        take("20261218T100000Z", 4.0)
            .iter()
            .all(|r| r["at"] == "20261218T100000Z")
    );
}

#[test]
fn a_new_step_keeps_the_samples_and_never_more_rows_than_the_setting() {
    let mut tuning = Tuning {
        load_history_every_s: 60,
        load_history_s: 60 * 288,
        ..Default::default()
    };
    let mut history = History::default();
    let start = time("20261218T000000Z");
    let at = |s: i64| start + chrono::Duration::seconds(s);
    for minute in 0..300 {
        history.take(at(minute * 60), &load_of(1.0), &tuning);
    }
    assert_eq!(history.rows.len(), 288);
    history.take(at(300 * 60 - 30), &load_of(1.0), &tuning);
    tuning.load_history_every_s = 600;
    tuning.load_history_s = 86400;
    history.take(at(300 * 60), &load_of(3.0), &tuning);
    assert_eq!(history.rows.len(), 288);
    let last = json!({"at":"20261218T050000Z","load_1":2.0});
    assert_eq!(history.rows.last(), Some(&last));
    tuning.load_history_rows = 144;
    history.trim(at(300 * 60), &tuning);
    assert_eq!(history.rows.len(), 144);
    assert_eq!(history.rows.last(), Some(&last));
}

#[test]
fn more_rows_than_the_default_stay_where_the_setting_has_them() {
    let tuning = Tuning {
        load_history_every_s: 60,
        load_history_s: 60 * 400,
        load_history_rows: 400,
        ..Default::default()
    };
    let mut history = History::default();
    let start = time("20261218T000000Z");
    for minute in 0..500 {
        let at = start + chrono::Duration::minutes(minute);
        history.take(at, &load_of(1.0), &tuning);
    }
    assert_eq!(history.rows.len(), 400);
}

#[test]
fn the_rows_that_fit_are_the_newest_to_the_byte() {
    // Each is 10 bytes long, and a comma stands between two.
    let rows = [11, 12, 13].map(|n| json!({"row":n}));
    for (room, left) in [(32, 3), (31, 2), (21, 2), (20, 1), (10, 1), (9, 0), (0, 0)] {
        let mut history = History {
            rows: rows.to_vec(),
            ..Default::default()
        };
        history.fit(room).unwrap();
        assert_eq!(history.rows, rows[3 - left..], "{room}");
    }
}

/// Gives the next reading at each look.
#[derive(Default)]
pub(super) struct Play(Mutex<(u64, Vec<PathBuf>)>, Mutex<Vec<Disk>>);

/// A volume as a test has it: `/<path>`, on the volume `id`.
struct Disk {
    path: &'static str,
    id: &'static str,
    used: u64,
    looks: u64,
    counters: Option<(u64, Device)>,
    /// A look at it ends once the test drops the other end.
    hangs: Option<Arc<Mutex<std::sync::mpsc::Receiver<()>>>>,
    asked: Arc<tokio::sync::Notify>,
    /// The thread of a look at it ended, so its answer is given.
    answered: Arc<tokio::sync::Notify>,
}

/// Tells of the end of the thread that keeps it.
struct Ends(Arc<tokio::sync::Notify>);

impl Drop for Ends {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

thread_local! {
    static LOOK: std::cell::RefCell<Option<Ends>> = const { std::cell::RefCell::new(None) };
}

impl Play {
    pub(super) fn has(&self, path: &'static str, id: &'static str, used: u64) {
        let mut disks = self.1.lock().unwrap();
        disks.retain(|d| d.path != path);
        disks.push(Disk {
            path,
            id,
            used,
            looks: 0,
            counters: None,
            hangs: None,
            asked: Default::default(),
            answered: Default::default(),
        });
    }

    fn with<T>(&self, path: &str, then: impl FnOnce(&mut Disk) -> T) -> T {
        let mut disks = self.1.lock().unwrap();
        then(disks.iter_mut().find(|d| d.path == path).unwrap())
    }
}

impl Machine for Play {
    fn read(&self) -> Reading {
        let mut play = self.0.lock().unwrap();
        play.0 += 1;
        reading(play.0).with_work(Work::default())
    }

    fn work(&self, path: &Path) -> Work {
        let n = {
            let mut play = self.0.lock().unwrap();
            play.1.push(path.to_owned());
            play.1.len() as u64
        };
        if let Some(volume) = self.volume(path) {
            return Work {
                taken: volume.taken,
                disk: Some(volume.room),
                devices: volume.devices,
            };
        }
        let read = reading(n);
        Work {
            taken: read.taken,
            disk: read.disk,
            devices: read.devices,
        }
    }

    /// By default, at look `n` a disk has moved `n` times its use and had work
    /// for 3 s of each 30 s.
    fn volume(&self, path: &Path) -> Option<Volume> {
        let (is, hangs) = {
            let mut disks = self.1.lock().unwrap();
            let disk = disks.iter_mut().find(|d| Path::new(d.path) == path)?;
            disk.looks += 1;
            disk.asked.notify_one();
            // Each look has a thread of its own.
            LOOK.set(Some(Ends(disk.answered.clone())));
            let n = disk.looks;
            let (seconds, device) = disk.counters.unwrap_or((
                30 * n,
                Device {
                    busy_ms: Some(3000 * n),
                    bytes: 30 * disk.used * n,
                },
            ));
            let is = Volume {
                id: disk.id.into(),
                taken: Duration::from_secs(seconds),
                room: Room {
                    used: disk.used,
                    total: 1000,
                },
                devices: [(disk.id.to_owned(), device)].into(),
            };
            (is, disk.hangs.clone())
        };
        if let Some(hangs) = hangs {
            let _ = hangs.lock().unwrap().recv();
        }
        Some(is)
    }
}

/// Gives its answer at each question, and none where it has none: it hangs.
#[derive(Default)]
struct Varz {
    answer: Mutex<Option<Result<Value, &'static str>>>,
    asked: tokio::sync::Notify,
    gate: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
}

impl Varz {
    fn set(&self, answer: Option<Result<Value, &'static str>>) {
        *self.answer.lock().unwrap() = answer;
    }

    fn uses(&self, used: u64) {
        self.set(Some(Ok(json!({"jetstream":{"config":{"max_storage":100},
            "stats":{"storage":used}}}))));
    }
}

#[async_trait::async_trait]
impl Port for Varz {
    async fn varz(&self, monitor: std::net::SocketAddr, _: u32) -> Result<Vec<u8>> {
        assert_eq!(monitor.to_string(), "127.0.0.1:8323");
        let answer = self.answer.lock().unwrap().clone();
        let gate = self.gate.lock().unwrap().take();
        self.asked.notify_one();
        if let Some(gate) = gate {
            gate.await?;
        }
        match answer {
            Some(Ok(varz)) => Ok(varz.to_string().into()),
            Some(Err(why)) => anyhow::bail!(why),
            None => std::future::pending().await,
        }
    }
}

struct T {
    p: Player,
    bus: Bus,
    dir: tempfile::TempDir,
    tuning: tuning::Shown,
    machine: Arc<Play>,
    port: Arc<Varz>,
}

impl T {
    fn new(tree: &str) -> Self {
        let paths = [PathBuf::from("../../contracts")];
        let p = Player::new(&paths).unwrap();
        p.clock.set(time("20261218T120910Z"));
        let bus = Bus {
            hub: p.connect(&p.identity("bridge")),
            contracts: Arc::new(Mutex::new(Contracts::open(&paths).unwrap())),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("host.toml"), tree).unwrap();
        Self {
            p,
            bus,
            dir,
            tuning: Default::default(),
            machine: Default::default(),
            port: Default::default(),
        }
    }

    fn start(&self) -> Load {
        let file = Some(self.dir.path().join("host.toml"));
        let machine = self.machine.clone();
        let port = self.port.clone();
        Load::of(&self.bus, PLAYED_HOST, file, &self.tuning, machine, port)
    }

    /// The document, once it is of `stamp`.
    async fn written(&self, stamp: &str) -> Value {
        let find = |hub: &kit::hub::memory::MemoryHub| {
            let writes = hub.writes().into_iter();
            writes
                .rev()
                .find(|w| w.name == NAME && w.value["at"] == stamp)
        };
        self.p.hub.until(|hub| find(hub).is_some()).await;
        find(&self.p.hub).unwrap().value
    }

    fn advance(&self, seconds: i64) {
        self.p.clock.advance(chrono::Duration::seconds(seconds));
    }

    /// `/work` as a volume, whose looks the test follows. Before the first sample.
    fn work_root(&self) -> WorkRoot<'_> {
        self.machine.has("/work", "w", 70);
        let (asked, answered) = self
            .machine
            .with("/work", |disk| (disk.asked.clone(), disk.answered.clone()));
        WorkRoot {
            machine: &self.machine,
            asked,
            answered,
        }
    }
}

/// The looks at the work root, one of each sample. Each is taken by one call here, so no
/// event of an earlier sample stands for a later one.
struct WorkRoot<'a> {
    machine: &'a Play,
    asked: Arc<tokio::sync::Notify>,
    answered: Arc<tokio::sync::Notify>,
}

impl WorkRoot<'_> {
    /// The look of this sample has ended.
    async fn answered(&self) {
        self.asked.notified().await;
        self.answered.notified().await;
    }

    /// The next look gives no answer until the test drops what this returns.
    fn holds(&self) -> std::sync::mpsc::Sender<()> {
        let (release, hangs) = std::sync::mpsc::channel();
        self.machine.with("/work", |disk| {
            disk.hangs = Some(Arc::new(Mutex::new(hangs)));
        });
        release
    }

    /// Let the look that is held answer, and wait until it has. Later ones are not held.
    async fn answers(&self, release: std::sync::mpsc::Sender<()>) {
        self.asked.notified().await;
        self.machine.with("/work", |disk| disk.hangs = None);
        drop(release);
        self.answered.notified().await;
    }
}

#[tokio::test(start_paused = true)]
async fn the_document_goes_on_from_its_history_after_a_restart() {
    let t = T::new("[tree]\nhost = 'one'\nwork_root = '/work'\nclone_url = '{repo}'\n");
    let load = t.start();
    // The first look has no share yet, and is written at once.
    let first = t.written("20261218T120910Z").await;
    assert_eq!(first["host"], PLAYED_HOST);
    assert_eq!(
        (&first["every_s"], &first["history_every_s"]),
        (&json!(30), &json!(600))
    );
    assert_eq!(first["now"]["load_1"], 1.0);
    assert!(first["now"].get("cpu_pct").is_none(), "{first}");
    assert_eq!(first["history"], json!([]));

    t.advance(30);
    let next = t.written("20261218T120940Z").await;
    assert_eq!(next["now"]["cpu_pct"], 50.0);
    t.advance(30);
    let third = t.written("20261218T121010Z").await;
    let row = json!({"at":"20261218T121000Z","cpu_pct":50.0,"load_1":1.5,"mem_used_bytes":40,
        "disk_used_bytes":70,"disk_busy_pct":20.0,"disk_bytes_per_s":200_000});
    assert_eq!(third["history"], json!([row]));
    let check = load.check().line();
    assert!(check.starts_with("ok"), "{check}");
    drop(load);

    t.advance(600);
    let _load = t.start();
    let again = t.written("20261218T122010Z").await;
    assert_eq!(again["history"], json!([row]));
    t.advance(600);
    let later = t.written("20261218T123010Z").await;
    assert_eq!(later["history"][0], row);
    assert_eq!(later["history"][1]["at"], "20261218T123000Z");
    let asked = &t.machine.0.lock().unwrap().1;
    assert_eq!(asked.len(), 5);
    assert!(asked.iter().all(|w| w == Path::new("/work")));
}

#[tokio::test(start_paused = true)]
async fn a_new_interval_holds_from_the_last_sample_without_a_restart() {
    let t = T::new("[tree]\nwork_root = '/work'\n");
    let _load = t.start();
    let first = t.written("20261218T120910Z").await;
    assert_eq!(first["silent_after"], 3);
    let tuning = Tuning {
        load_every_s: 5,
        load_silent_after: 4,
        ..Default::default()
    };
    t.tuning.set(tuning, None);
    t.advance(5);
    let next = t.written("20261218T120915Z").await;
    assert_eq!(next["every_s"], 5);
    assert_eq!(next["silent_after"], 4);
}

#[tokio::test(start_paused = true)]
async fn the_oldest_rows_go_where_the_document_would_pass_its_limit() {
    const ROWS: i64 = 9000;
    let t = T::new("[tree]\nwork_root = '/work'\n");
    let tuning = Tuning {
        load_every_s: 10,
        load_history_every_s: 10,
        load_history_s: 100_000,
        load_history_rows: 10_000,
        ..Default::default()
    };
    t.tuning.set(tuning, None);
    let stamp = "20261218T120910Z";
    let before = |rows: i64| utc_stamp(time(stamp) - chrono::Duration::seconds(10 * rows));
    let row = |n: i64| {
        json!({"at":before(n),"load_1":1.0,
            "volumes":[{"name":"a".repeat(32),"used_bytes":1_000_000_000_000_u64,
                "busy_pct":10.0,"bytes_per_s":1_000_000_000}]})
    };
    let rows: Vec<Value> = (1..=ROWS).rev().map(row).collect();
    let size = |value: &Value| serde_json::to_vec(value).unwrap().len();
    let old = json!({"host":PLAYED_HOST,"at":before(1),"every_s":10,"now":{},
        "history_every_s":10,"history":rows});
    assert!(size(&old) > MAX_MESSAGE_BYTES);
    t.bus.put(NAME, old, None).await.unwrap();

    let _load = t.start();
    let doc = t.written(stamp).await;
    let left = doc["history"].as_array().unwrap();
    // The newest are all there, and one more would not fit.
    assert_eq!(left.last().unwrap()["at"], stamp);
    assert_eq!(left[0]["at"], before(left.len() as i64 - 1));
    let whole = size(&doc);
    assert!(whole <= MAX_MESSAGE_BYTES, "{whole}");
    assert!(whole + size(&row(1)) + 1 > MAX_MESSAGE_BYTES, "{whole}");
}

#[tokio::test(start_paused = true)]
async fn a_write_that_fails_loses_no_sample_and_health_says_why() {
    let t = T::new("");
    let load = t.start();
    t.written("20261218T120910Z").await;
    let mut shown = load.shown.0.subscribe();
    let mut check = async |written: &str, failed: bool| {
        let wanted = |state: &State| {
            let wrong = state.wrong.as_ref();
            let not = wrong.is_some_and(|w| w.starts_with("not written"));
            state.written.as_deref() == Some(written) && not == failed
        };
        shown.wait_for(wanted).await.unwrap();
        load.check().line()
    };
    let line = check("20261218T120910Z", false).await;
    assert!(
        line.starts_with("warn") && line.contains("no [tree] work_root"),
        "{line}"
    );

    t.p.hub.cut(NAME, 0);
    t.advance(30);
    let line = check("20261218T120910Z", true).await;
    assert!(line.contains("last written: 20261218T120910Z"), "{line}");
    t.advance(30);
    let doc = t.written("20261218T121010Z").await;
    // 1 and 2: the sample that was not written counts.
    assert_eq!(doc["history"][0]["load_1"], 1.5);
    check("20261218T121010Z", false).await;
}

fn hub_host(warn: u32, fail: u32) -> String {
    format!(
        "[tree]\nwork_root = '/work'\n[hub_store]\nmonitor = '127.0.0.1:8323'\n\
         warn_percent = {warn}\nfail_percent = {fail}\n"
    )
}

impl T {
    /// The document's `hub_store` and the health row, both of the sample of `stamp`.
    async fn store(&self, load: &Load, stamp: &str) -> (Value, String) {
        let doc = self.written(stamp).await;
        assert!(doc["now"]["load_1"].is_number(), "{doc}");
        let mut shown = load.shown.0.subscribe();
        let of = |state: &State| state.written.as_deref() == Some(stamp);
        shown.wait_for(of).await.unwrap();
        (doc["hub_store"].clone(), load.check().line())
    }

    fn host_file(&self, text: &str) {
        std::fs::write(self.dir.path().join("host.toml"), text).unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn the_hubs_store_goes_by_the_host_file_as_it_is_at_each_sample() {
    let t = T::new(&hub_host(60, 85));
    t.port.uses(70);
    let load = t.start();
    let of = |level: &str| json!({"used_bytes":70,"limit_bytes":100,"level":level});
    let (store, health) = t.store(&load, "20261218T120910Z").await;
    assert_eq!(store, of("warn"));
    assert!(
        health.starts_with("ok") && health.contains("warns from 60% and fails from 85%"),
        "{health}"
    );

    t.host_file(&hub_host(50, 70));
    t.advance(30);
    let (store, health) = t.store(&load, "20261218T120940Z").await;
    assert_eq!(store, of("fail"));
    assert!(health.contains("from 50% and fails from 70%"), "{health}");

    // With 90 and 80 it would be ok.
    t.host_file(&hub_host(90, 80));
    t.advance(30);
    let (store, health) = t.store(&load, "20261218T121010Z").await;
    assert_eq!(store, of("fail"));
    assert!(
        health.starts_with("warn")
            && health.contains("warn_percent (90)")
            && health.contains("from 50% and fails from 70%"),
        "{health}"
    );

    // Not the hub's host any more.
    t.host_file("[tree]\nwork_root = '/work'\n");
    t.advance(30);
    let (store, health) = t.store(&load, "20261218T121040Z").await;
    assert_eq!(store, Value::Null);
    assert!(
        health.starts_with("ok") && !health.contains("store"),
        "{health}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_monitor_port_that_does_not_answer_holds_up_no_document() {
    let t = T::new(&hub_host(60, 85));
    t.port.set(Some(Err("connection refused")));
    let work = t.work_root();
    let load = t.start();
    let (store, health) = t.store(&load, "20261218T120910Z").await;
    assert_eq!(store, Value::Null);
    assert!(
        health.starts_with("warn") && health.contains("monitor port: connection refused"),
        "{health}"
    );
    t.port.asked.notified().await;
    work.answered().await;

    // One that takes the question and says nothing. The work root answers late, and before
    // the clock passes the wait that both have.
    t.port.set(None);
    let held = work.holds();
    t.advance(30);
    t.port.asked.notified().await;
    work.answers(held).await;
    t.advance(5);
    let mut shown = load.shown.0.subscribe();
    let late = |state: &State| {
        let wrong = state.wrong.as_ref();
        wrong.is_some_and(|w| w.contains("no answer in 5 s"))
    };
    let state = shown.wait_for(late).await.unwrap();
    let (written, wrong) = (state.written.clone(), state.wrong.clone().unwrap());
    drop(state);
    assert!(!wrong.contains("work root"), "{wrong}");
    let doc = t.written(&written.unwrap()).await;
    assert_eq!(doc["now"]["load_1"], 2.0);
    assert_eq!(doc["now"]["disk_used_bytes"], 70);
    assert!(doc.get("hub_store").is_none(), "{doc}");

    t.port.uses(1);
    t.advance(25);
    let (store, health) = t.store(&load, "20261218T121010Z").await;
    assert_eq!(store["level"], "ok");
    assert!(health.starts_with("ok"), "{health}");
}

#[tokio::test(start_paused = true)]
async fn a_queued_monitor_reply_past_the_deadline_is_left_out() {
    for delay in [4, 6] {
        let t = T::new(&hub_host(60, 85));
        t.port.uses(70);
        let work = t.work_root();
        let load = t.start();
        let (store, _) = t.store(&load, "20261218T120910Z").await;
        assert_eq!(store["level"], "warn");
        t.port.asked.notified().await;
        work.answered().await;

        let (release, gate) = tokio::sync::oneshot::channel();
        *t.port.gate.lock().unwrap() = Some(gate);
        let held = work.holds();
        t.advance(30);
        t.port.asked.notified().await;
        // The work root has answered in time, whatever becomes of the port.
        work.answers(held).await;
        // Both the timer and the reply can be ready before the sampler runs.
        t.advance(delay);
        release.send(()).unwrap();

        let mut shown = load.shown.0.subscribe();
        let second = shown
            .wait_for(|state| {
                state
                    .written
                    .as_deref()
                    .is_some_and(|stamp| stamp != "20261218T120910Z")
            })
            .await
            .unwrap()
            .written
            .clone()
            .unwrap();
        let doc = t.written(&second).await;
        assert_eq!(doc["now"]["load_1"], 2.0);
        assert_eq!(doc["now"]["disk_used_bytes"], 70);
        let health = load.check().line();
        assert!(!health.contains("the work root"), "{health}");
        if delay == 6 {
            assert!(doc.get("hub_store").is_none(), "{doc}");
            assert!(
                health.contains("monitor port: no answer in 5 s"),
                "{health}"
            );
        } else {
            assert_eq!(doc["hub_store"]["level"], "warn");
            assert!(health.starts_with("ok"), "{health}");
        }

        t.port.uses(1);
        t.advance(30 - delay);
        let (store, health) = t.store(&load, "20261218T121010Z").await;
        assert_eq!(store["level"], "ok");
        assert!(health.starts_with("ok"), "{health}");
    }
}

fn two_volumes(first: &str, second: &str) -> String {
    format!(
        "[tree]\nwork_root = '/work'\n[load]\nvolumes = [\n\
         {{ name = 'system', path = '{first}' }},\n{{ name = 'builds', path = '{second}' }}]\n"
    )
}

impl T {
    /// `now.volumes` and the health row, both of the sample of `stamp`.
    async fn volumes(&self, load: &Load, stamp: &str) -> (Value, String) {
        let doc = self.written(stamp).await;
        let mut shown = load.shown.0.subscribe();
        let of = |state: &State| state.written.as_deref() == Some(stamp);
        shown.wait_for(of).await.unwrap();
        (doc["now"]["volumes"].clone(), load.check().line())
    }
}

#[tokio::test(start_paused = true)]
async fn each_volume_has_its_own_figures_and_its_own_past() {
    let t = T::new(&two_volumes("/", "/builds"));
    t.machine.has("/", "a", 100);
    t.machine.has("/builds", "b", 400);
    let load = t.start();
    let (volumes, health) = t.volumes(&load, "20261218T120910Z").await;
    let room = |name: &str, used: u64| json!({"name":name,"used_bytes":used,"total_bytes":1000});
    assert_eq!(volumes, json!([room("system", 100), room("builds", 400)]));
    assert!(
        health.starts_with("ok") && health.contains("volumes: system (/), builds (/builds)"),
        "{health}"
    );

    // Filling one moves only that one.
    t.advance(30);
    let (volumes, _) = t.volumes(&load, "20261218T120940Z").await;
    let moved = |name: &str, used: u64| {
        json!({"name":name,"used_bytes":used,"total_bytes":1000,"busy_pct":10.0,
            "bytes_per_s":used})
    };
    assert_eq!(volumes, json!([moved("system", 100), moved("builds", 400)]));
    t.machine.with("/builds", |disk| disk.used = 700);
    t.advance(30);
    let doc = t.written("20261218T121010Z").await;
    assert_eq!(doc["now"]["volumes"][0], moved("system", 100));
    assert_eq!(doc["now"]["volumes"][1]["used_bytes"], 700);
    // The work root's figures are as they were.
    assert_eq!(doc["now"]["disk_used_bytes"], 70);
    let row = &doc["history"][0];
    assert_eq!(row["disk_used_bytes"], 70);
    let past = |name: &str, used: u64| json!({"name":name,"used_bytes":used,"busy_pct":10.0,"bytes_per_s":used});
    assert_eq!(
        row["volumes"],
        json!([past("system", 100), past("builds", 400)])
    );
}

#[test]
fn a_change_of_diagnostic_does_not_start_another_outage() {
    let disk = serde_json::from_value::<volumes::Named>(json!({"name":"builds","path":"/builds"}))
        .unwrap();
    let mut state = State::default();
    let mut warnings = Vec::new();
    let mut sample = |why: Option<&str>| {
        let missing = why
            .into_iter()
            .map(|why| (disk.clone(), why.to_owned()))
            .collect();
        state.record_volumes(std::slice::from_ref(&disk), missing, |line| {
            warnings.push(line.to_owned())
        });
        assert_eq!(state.missing.first().map(|(_, line)| line.as_str()), why);
    };
    sample(Some("5 seconds"));
    sample(Some("3 seconds"));
    sample(Some("absent"));
    sample(None);
    sample(Some("absent"));
    assert_eq!(warnings, ["5 seconds", "absent"]);
}

#[tokio::test(start_paused = true)]
async fn each_queued_volume_reply_is_judged_by_when_it_finished() {
    let disks = [("/", "a", "system"), ("/builds", "b", "builds")];
    for (first, second) in [(0, 1), (1, 0)] {
        for first_at in [4, 6] {
            let t = T::new(&two_volumes("/", "/builds"));
            let mut gates = disks.map(|(path, id, _)| {
                t.machine.has(path, id, 100);
                let (release, gate) = std::sync::mpsc::channel();
                let answered = t.machine.with(path, |disk| {
                    disk.hangs = Some(Arc::new(Mutex::new(gate)));
                    disk.answered.clone()
                });
                (Some(release), answered)
            });
            let named = volumes::read(&t.dir.path().join("host.toml"), 8).unwrap();
            let clock = t.bus.hub.clock();
            let machine: Arc<dyn Machine> = t.machine.clone();
            let mut volumes = volumes::Volumes::default();
            let mut sample = std::pin::pin!(volumes.sample(&named, None, &machine, &clock, 5, 8));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(sample.as_mut().poll(&mut cx).is_pending());

            t.advance(first_at);
            drop(gates[first].0.take());
            gates[first].1.notified().await;
            if first_at == 4 {
                t.advance(2);
            }
            // Resume after the deadline with one reply queued and its peer pending.
            let seen = sample.await;
            let (_, _, first_name) = disks[first];
            let (second_path, _, second_name) = disks[second];
            let missing = |name, path| format!("the volume {name}: {path} gave no answer in 5 s");
            if first_at == 4 {
                assert_eq!(seen.volumes.len(), 1);
                assert_eq!(seen.volumes[0].0, first_name);
                assert_eq!(
                    seen.missing,
                    [(named[second].clone(), missing(second_name, second_path))]
                );
            } else {
                assert!(seen.volumes.is_empty());
                assert_eq!(
                    seen.missing,
                    named
                        .iter()
                        .cloned()
                        .zip(disks.map(|(path, _, name)| missing(name, path)))
                        .collect::<Vec<_>>()
                );
            }
            drop(gates[second].0.take());
            gates[second].1.notified().await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_queued_work_root_reply_is_judged_by_when_it_finished() {
    for finished_at in [4, 6] {
        let t = T::new("[tree]\nwork_root = '/work'\n");
        t.machine.has("/work", "a", 100);
        let (release, gate) = std::sync::mpsc::channel();
        let answered = t.machine.with("/work", |disk| {
            disk.hangs = Some(Arc::new(Mutex::new(gate)));
            disk.answered.clone()
        });
        let machine: Arc<dyn Machine> = t.machine.clone();
        let clock = t.bus.hub.clock();
        let mut volumes = volumes::Volumes::default();
        let work = Some(Path::new("/work"));
        let mut sample = std::pin::pin!(volumes.sample(&[], work, &machine, &clock, 5, 8));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(sample.as_mut().poll(&mut cx).is_pending());

        t.advance(finished_at);
        drop(release);
        answered.notified().await;
        // Both the queued reply and the deadline are ready when collection resumes.
        t.advance(6 - finished_at);
        let seen = sample.await;
        let now = figures(None, &reading(1).with_work(seen.work));
        if finished_at == 4 {
            assert_eq!(now["disk_used_bytes"], 100);
            assert_eq!(now["disk_total_bytes"], 1000);
            assert!(seen.work_error.is_none());
        } else {
            assert!(!now.contains_key("disk_used_bytes"));
            assert!(!now.contains_key("disk_total_bytes"));
            assert_eq!(
                seen.work_error.as_deref(),
                Some("the work root /work gave no answer in 5 s")
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_volume_that_does_not_answer_or_is_not_there_is_left_out_alone() {
    let t = T::new(&two_volumes("/", "/builds"));
    t.machine.has("/", "a", 100);
    t.machine.has("/builds", "b", 400);
    let (release, hangs) = std::sync::mpsc::channel();
    let asked = t.machine.with("/builds", |disk| {
        disk.hangs = Some(Arc::new(Mutex::new(hangs)));
        disk.asked.clone()
    });
    let answered = t.machine.with("/", |disk| disk.answered.clone());
    t.machine.has("/work", "w", 70);
    let work = t.machine.with("/work", |disk| disk.answered.clone());
    let load = t.start();
    asked.notified().await;
    // The wait is for both: past it, one that answers late has no figures either.
    answered.notified().await;
    work.notified().await;
    t.advance(5);
    let mut shown = load.shown.0.subscribe();
    let written = shown.wait_for(|s| s.written.is_some()).await.unwrap();
    let first = written.written.clone().unwrap();
    drop(written);
    let (volumes, health) = t.volumes(&load, &first).await;
    let names = |volumes: &Value| {
        let all = volumes.as_array().unwrap().iter();
        all.map(|v| v["name"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(names(&volumes), ["system"]);
    let why = "the volume builds: /builds gave no answer in 5 s";
    assert!(
        health.starts_with("warn") && health.contains(why),
        "{health}"
    );
    assert_eq!(shown.borrow().missing[0].1, why);

    // Not asked again while it hangs, and the next sample waits for nothing.
    t.advance(25);
    let (volumes, health) = t.volumes(&load, "20261218T120940Z").await;
    assert_eq!(names(&volumes), ["system"]);
    assert!(health.contains(why), "{health}");
    assert_eq!(t.machine.with("/builds", |disk| disk.looks), 1);

    let next = async || {
        t.advance(30);
        t.volumes(&load, &utc_stamp(t.bus.hub.clock().now())).await
    };
    // Removing the entry drops its history, but the read is still running.
    t.host_file("[tree]\nwork_root = '/work'\n");
    let (volumes, health) = next().await;
    assert_eq!(volumes, Value::Null);
    assert!(health.starts_with("ok"), "{health}");
    for (name, used) in [("builds", 101), ("renamed", 102), ("builds", 103)] {
        t.host_file(&two_volumes("/", "/builds").replace("'builds'", &format!("'{name}'")));
        t.machine.with("/", |disk| disk.used = used);
        let (volumes, health) = next().await;
        assert_eq!(names(&volumes), ["system"]);
        assert_eq!(volumes[0]["used_bytes"], used);
        assert!(health.contains(&format!("the volume {name}: /builds gave no answer")));
        assert_eq!(t.machine.with("/builds", |disk| disk.looks), 1);
    }

    // Wait for the late reply, then require a fresh reading.
    let ended = t.machine.with("/builds", |disk| {
        disk.hangs = None;
        disk.used = 401;
        disk.answered.clone()
    });
    drop(release);
    ended.notified().await;
    let (volumes, health) = next().await;
    assert_eq!(t.machine.with("/builds", |disk| disk.looks), 2);
    assert_eq!(volumes[1]["used_bytes"], 401);
    assert_eq!(names(&volumes), ["system", "builds"]);
    assert!(health.starts_with("ok"), "{health}");

    t.machine.1.lock().unwrap().retain(|d| d.path != "/builds");
    let (volumes, health) = next().await;
    assert_eq!(names(&volumes), ["system"]);
    assert!(
        health.contains("the volume builds: /builds is not there or cannot be read"),
        "{health}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_missing_volume_sample_breaks_the_counter_baseline() {
    for times_out in [false, true] {
        let t = T::new(
            "[tree]\nwork_root = '/work'\n[load]\nvolumes = [{name = 'builds', path = '/builds'}]\n",
        );
        t.tuning.set(
            Tuning {
                load_history_every_s: 60,
                ..Default::default()
            },
            None,
        );
        // The return sample lands on a history boundary, before the next idle sample.
        let first = "20261218T120900Z";
        t.p.clock.set(time(first));
        let path = "/builds";
        let counters = |disk: &mut Disk, seconds, bytes, busy_ms| {
            disk.counters = Some((
                seconds,
                Device {
                    bytes,
                    busy_ms: Some(busy_ms),
                },
            ));
        };
        t.machine.has(path, "b", 400);
        let (asked, answered) = t.machine.with(path, |disk| {
            counters(disk, 0, 0, 0);
            (disk.asked.clone(), disk.answered.clone())
        });
        let load = t.start();
        t.volumes(&load, first).await;
        asked.notified().await;
        answered.notified().await;

        if times_out {
            let (release, hangs) = std::sync::mpsc::channel();
            t.machine.with(path, |disk| {
                counters(disk, 30, 6000, 12000);
                disk.hangs = Some(Arc::new(Mutex::new(hangs)));
            });
            t.advance(30);
            asked.notified().await;
            t.advance(5);
            let mut shown = load.shown.0.subscribe();
            shown
                .wait_for(|state| {
                    state.written.as_deref().is_some_and(|stamp| stamp != first)
                        && state
                            .missing
                            .iter()
                            .any(|(_, why)| why.contains("gave no answer in 5 s"))
                })
                .await
                .unwrap();
            t.machine.with(path, |disk| disk.hangs = None);
            drop(release);
            answered.notified().await;
        } else {
            t.machine.1.lock().unwrap().retain(|disk| disk.path != path);
            t.advance(30);
            let (volumes, health) = t.volumes(&load, "20261218T120930Z").await;
            assert_eq!(volumes, Value::Null);
            assert!(
                health.contains("is not there or cannot be read"),
                "{health}"
            );
            t.machine.has(path, "b", 400);
        }

        t.machine.with(path, |disk| counters(disk, 60, 6000, 12000));
        t.advance(if times_out { 25 } else { 30 });
        let returned = "20261218T121000Z";
        t.volumes(&load, returned).await;
        let doc = t.written(returned).await;
        assert_eq!(
            doc["now"]["volumes"],
            json!([{"name": "builds", "used_bytes": 400, "total_bytes": 1000}])
        );
        assert_eq!(
            doc["history"].as_array().unwrap().last().unwrap()["volumes"],
            json!([{"name": "builds", "used_bytes": 400}])
        );

        t.machine.with(path, |disk| counters(disk, 90, 6000, 12000));
        t.advance(30);
        let (volumes, _) = t.volumes(&load, "20261218T121030Z").await;
        assert_eq!(
            volumes,
            json!([{"name": "builds", "used_bytes": 400, "total_bytes": 1000,
                "bytes_per_s": 0, "busy_pct": 0.0}])
        );
    }
}

#[tokio::test(start_paused = true)]
async fn the_list_is_read_at_each_sample_and_a_bad_one_keeps_the_last() {
    let t = T::new(&two_volumes("/", "/home"));
    // Two paths on one volume are one, under the first name.
    t.machine.has("/", "a", 100);
    t.machine.has("/home", "a", 100);
    let load = t.start();
    let (volumes, _) = t.volumes(&load, "20261218T120910Z").await;
    assert_eq!(volumes.as_array().unwrap().len(), 1);
    assert_eq!(volumes[0]["name"], "system");

    t.host_file(&two_volumes("/", "builds"));
    t.advance(30);
    let (volumes, health) = t.volumes(&load, "20261218T120940Z").await;
    assert_eq!(volumes.as_array().unwrap().len(), 1);
    assert!(
        health.starts_with("warn")
            && health.contains("the path of volume builds is not absolute")
            && health.contains("volumes: system (/), builds (/home)"),
        "{health}"
    );

    t.host_file("[tree]\nwork_root = '/work'\n");
    t.advance(30);
    let (volumes, health) = t.volumes(&load, "20261218T121010Z").await;
    assert_eq!(volumes, Value::Null);
    assert!(
        health.starts_with("ok") && !health.contains("volumes"),
        "{health}"
    );
}

#[tokio::test(start_paused = true)]
async fn the_setting_says_how_many_volumes_the_list_may_have() {
    let t = T::new(&two_volumes("/", "/builds"));
    t.machine.has("/", "a", 100);
    t.machine.has("/builds", "b", 400);
    let most = |load_volumes: u32| {
        let tuning = Tuning {
            load_volumes,
            ..Default::default()
        };
        t.tuning.set(tuning, None);
    };
    most(1);
    let load = t.start();
    let (volumes, health) = t.volumes(&load, "20261218T120910Z").await;
    assert_eq!(volumes, Value::Null);
    let why = "volumes has more than 1, by load_volumes";
    assert!(
        health.starts_with("warn") && health.contains(why),
        "{health}"
    );

    most(2);
    t.advance(30);
    let (volumes, health) = t.volumes(&load, "20261218T120940Z").await;
    assert_eq!(volumes.as_array().unwrap().len(), 2);
    assert!(health.starts_with("ok"), "{health}");

    // Of the last good list, no more than the setting now has.
    most(1);
    t.advance(30);
    let (volumes, health) = t.volumes(&load, "20261218T121010Z").await;
    assert_eq!(volumes.as_array().unwrap().len(), 1);
    assert_eq!(volumes[0]["name"], "system");
    assert!(
        health.starts_with("warn") && health.contains(why),
        "{health}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_stalled_work_root_and_volume_leave_other_samples_running() {
    let host = hub_host(60, 85).replace("/work", "/builds/work");
    let t = T::new(&format!(
        "{host}[load]\nvolumes = [{{name='builds',path='/builds'}},{{name='system',path='/'}}]\n"
    ));
    t.machine.has("/", "a", 100);
    t.machine.has("/builds", "b", 400);
    t.machine.has("/builds/work", "b", 300);
    let paths = ["/builds", "/builds/work"];
    let gates = paths.map(|path| {
        let (release, hangs) = std::sync::mpsc::channel();
        t.machine.with(path, |disk| {
            disk.hangs = Some(Arc::new(Mutex::new(hangs)));
            (release, disk.asked.clone(), disk.answered.clone())
        })
    });
    let healthy = t.machine.with("/", |disk| disk.answered.clone());
    t.port.uses(10);
    let load = t.start();
    for (_, asked, _) in &gates {
        asked.notified().await;
    }
    healthy.notified().await;
    t.port.asked.notified().await;
    t.advance(6);

    let mut shown = load.shown.0.subscribe();
    let first = shown
        .wait_for(|s| s.written.is_some())
        .await
        .unwrap()
        .written
        .clone()
        .unwrap();
    for (stamp, used, step) in [(first.as_str(), 10, 1), ("20261218T120940Z", 20, 2)] {
        if step == 2 {
            t.port.uses(used);
            t.machine.with("/", |disk| disk.used = 200);
            t.advance(24);
        }
        let (store, health) = t.store(&load, stamp).await;
        assert_eq!(store["used_bytes"], used);
        assert!(
            health.contains("the volume builds: /builds gave no answer in 5 s"),
            "{health}"
        );
        assert!(
            health.contains("work root /builds/work gave no answer in 5 s"),
            "{health}"
        );
        let doc = t.written(stamp).await;
        let now = &doc["now"];
        assert_eq!(now["load_1"], f64::from(step));
        assert!(now.get("disk_used_bytes").is_none(), "{doc}");
        assert!(now.get("disk_bytes_per_s").is_none(), "{doc}");
        assert_eq!(now["volumes"].as_array().unwrap().len(), 1);
        assert_eq!(now["volumes"][0]["name"], "system");
        assert_eq!(now["volumes"][0]["used_bytes"], 100 * step);
        for path in paths {
            assert_eq!(t.machine.with(path, |disk| disk.looks), 1);
        }
    }

    for (path, (release, _, ended)) in paths.into_iter().zip(gates) {
        t.machine.with(path, |disk| {
            disk.hangs = None;
            disk.used += 1;
        });
        drop(release);
        ended.notified().await;
    }
    t.advance(30);
    let (volumes, health) = t.volumes(&load, "20261218T121010Z").await;
    assert!(health.starts_with("ok"), "{health}");
    assert_eq!(volumes[0]["used_bytes"], 401);
    let doc = t.written("20261218T121010Z").await;
    assert_eq!(doc["now"]["disk_used_bytes"], 301);
    for path in paths {
        assert_eq!(t.machine.with(path, |disk| disk.looks), 2);
    }
}

#[tokio::test(start_paused = true)]
async fn the_work_directory_and_whole_volume_answer_independently_at_one_path() {
    struct Shared {
        whole: Play,
        directory: Play,
    }

    impl Machine for Shared {
        fn read(&self) -> Reading {
            self.whole.read()
        }

        fn work(&self, path: &Path) -> Work {
            self.directory.work(path)
        }

        fn volume(&self, path: &Path) -> Option<Volume> {
            self.whole.volume(path)
        }
    }

    let t = T::new("[load]\nvolumes = [{name='builds',path='/builds'}]\n");
    let named = volumes::read(&t.dir.path().join("host.toml"), 8).unwrap();
    let work = Some(Path::new("/builds"));
    let clock = t.bus.hub.clock();
    for work_stalls in [true, false] {
        let shared = Arc::new(Shared {
            whole: Play::default(),
            directory: Play::default(),
        });
        shared.whole.has("/builds", "b", 400);
        shared.directory.has("/builds", "b", 300);
        let (slow, healthy) = if work_stalls {
            (&shared.directory, &shared.whole)
        } else {
            (&shared.whole, &shared.directory)
        };
        let (release, hangs) = std::sync::mpsc::channel();
        let (asked, ended) = slow.with("/builds", |disk| {
            disk.hangs = Some(Arc::new(Mutex::new(hangs)));
            (disk.asked.clone(), disk.answered.clone())
        });
        let answered = healthy.with("/builds", |disk| disk.answered.clone());
        let machine: Arc<dyn Machine> = shared.clone();
        let mut sampler = volumes::Volumes::default();
        let expire = async {
            asked.notified().await;
            answered.notified().await;
            t.advance(6);
        };
        let (first, ()) =
            tokio::join!(sampler.sample(&named, work, &machine, &clock, 5, 8), expire);
        t.advance(24);
        let second = sampler.sample(&named, work, &machine, &clock, 5, 8).await;
        for seen in [first, second] {
            if work_stalls {
                assert!(seen.work_error.unwrap().contains("gave no answer"));
                assert!(seen.work.disk.is_none());
                assert!(seen.missing.is_empty());
                assert_eq!(seen.volumes[0].1["used_bytes"], 400);
            } else {
                assert!(seen.work_error.is_none());
                assert_eq!(seen.work.disk.unwrap().used, 300);
                assert!(seen.missing[0].1.contains("gave no answer"));
                assert!(seen.volumes.is_empty());
            }
        }
        assert_eq!(slow.with("/builds", |disk| disk.looks), 1);
        assert_eq!(healthy.with("/builds", |disk| disk.looks), 2);
        drop(release);
        ended.notified().await;
    }
}
