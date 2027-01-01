//! On virtual time, with a hub that only counts.
use super::*;
use futures::channel::oneshot;
use hgl_ai_kit::hub::nats::maintenance::Holder;
use std::cell::{Cell, RefCell};

/// Goes with the time of the paused runtime.
struct Virtual(Instant);

impl Virtual {
    fn at(&self, after: Duration) -> Time {
        "2027-01-01T00:00:00Z".parse::<Time>().unwrap() + after
    }
}

#[async_trait::async_trait]
impl Clock for Virtual {
    fn now(&self) -> Time {
        self.at(self.0.elapsed())
    }
    async fn until(&self, _: Time) {
        unreachable!("the service waits by itself")
    }
}

#[derive(Default)]
struct Scripted {
    settings: RefCell<Settings>,
    /// Markers that are old enough, by unit.
    markers: RefCell<BTreeMap<&'static str, u64>>,
    /// Who has the lock of a unit.
    held: RefCell<BTreeMap<&'static str, Holder>>,
    /// For so many calls another command has the directory.
    taken: Cell<usize>,
    /// Each sweep and pass: its time, its unit and what it purged.
    calls: RefCell<Vec<(Duration, String, u64)>>,
    lines: RefCell<Vec<String>>,
    /// The service is asked to end during the call with this number.
    end: RefCell<Option<(usize, oneshot::Sender<()>)>>,
    start: Option<Instant>,
}

impl Scripted {
    fn called(&self, name: String, purged: u64) {
        let at = self.start.unwrap().elapsed();
        self.calls.borrow_mut().push((at, name, purged));
        let calls = self.calls.borrow().len();
        if let Some((_, end)) = self.end.borrow_mut().take_if(|(last, _)| calls >= *last) {
            end.send(()).unwrap();
        }
    }

    /// Purge up to `records` markers of `unit`, and say what is left.
    fn purge(&self, unit: &str, records: usize) -> (u64, u64) {
        let mut markers = self.markers.borrow_mut();
        let Some(left) = markers.get_mut(unit) else {
            return (0, 0);
        };
        let purged = (*left).min(records as u64);
        *left -= purged;
        (purged, *left)
    }
}

impl Buckets for &Scripted {
    type Place = u64;

    fn settings(&self) -> Result<Settings> {
        Ok(self.settings.borrow().clone())
    }

    async fn size(&self, unit: &str) -> Result<Size> {
        let keys = 10 + self.markers.borrow().get(unit).copied().unwrap_or(0);
        Ok(Size {
            keys,
            messages: 2 * keys,
            bytes: 100 * keys,
        })
    }

    async fn sweep(&self, unit: &str, how: Sweep, from: Option<u64>) -> Result<Page<u64>> {
        if self.taken.get() > 0 {
            self.taken.set(self.taken.get() - 1);
            return Err(std::fs::TryLockError::WouldBlock.into());
        }
        if let Some(holder) = self.held.borrow().get(unit) {
            return Err(Busy {
                lock: format!("MAINT_doc_{unit}"),
                holder: *holder,
                since: "2026-12-31T00:00:00Z".parse()?,
            }
            .into());
        }
        let (markers, left) = self.purge(unit, how.records.get());
        self.called(unit.into(), markers);
        let family = Family {
            records: markers,
            bytes: 10 * markers,
        };
        Ok(Page {
            next: from.unwrap_or(0) + markers,
            end: left == 0,
            families: BTreeMap::from([("picture".into(), family)]),
            markers,
            lock_kept: false,
        })
    }

    async fn reclaim(&self, pass: &mut Pass<'_>, _: usize) -> Result<u64> {
        assert!(pass.cursor.is_none());
        self.called("pass".into(), 0);
        Ok(0)
    }

    fn keep(&self, _: &Record) -> Result<()> {
        Ok(())
    }

    fn say(&self, line: &str) {
        self.lines.borrow_mut().push(line.into());
    }

    fn replaced(&self) -> bool {
        false
    }
}

const UNITS: [&str; 3] = ["builder", "coordinator", "forge"];

/// Run the service until the call with the number `last`. Gives what it kept, and when it
/// ended.
async fn run_until(hub: &mut Scripted, last: usize) -> (Record, Duration) {
    let (end, asked) = oneshot::channel();
    let start = Instant::now();
    hub.start = Some(start);
    hub.end = RefCell::new(Some((last, end)));
    let clock = Virtual(start);
    let stop = Box::pin(async { asked.await.unwrap() });
    let mut service = Service::new(&*hub, &clock, stop, &UNITS, Record::default()).unwrap();
    service.run().await.unwrap();
    (service.record, start.elapsed())
}

impl Scripted {
    fn names(&self) -> Vec<String> {
        let calls = self.calls.borrow();
        calls.iter().map(|(_, name, _)| name.clone()).collect()
    }
}

#[tokio::test(start_paused = true)]
async fn a_bucket_with_a_busy_lock_is_passed_over_and_the_others_go_on() {
    let mut hub = Scripted::default();
    hub.markers
        .borrow_mut()
        .extend([("builder", 150), ("forge", 30)]);
    hub.held.borrow_mut().insert("coordinator", Holder::Other);
    // Two calls and a pass, a call and a pass. The next is of the second round.
    let (record, _) = run_until(&mut hub, 6).await;
    let round = ["builder", "builder", "pass", "forge", "pass", "builder"];
    assert_eq!(hub.names(), round);
    let purged: Vec<_> = hub.calls.borrow().iter().map(|call| call.2).collect();
    assert_eq!(purged, [100, 50, 0, 30, 0, 0]);
    // The pause between the rounds.
    let calls = hub.calls.borrow();
    assert!(calls[5].0 - calls[4].0 >= Duration::from_secs(600));
    assert!(calls[5].0 < Duration::from_secs(605));

    let of = |unit: &str| &record.buckets[unit];
    assert!(of("forge").swept.is_some() && of("forge").trouble.is_none());
    let busy = of("coordinator");
    assert!(busy.swept.is_none());
    let trouble = busy.trouble.as_ref().unwrap();
    assert!(
        trouble.held
            && trouble
                .why
                .contains("MAINT_doc_coordinator is held by another")
    );
    // Once in the log, however many rounds find it so.
    let lines = hub.lines.borrow();
    let over = lines.iter().filter(|l| l.contains("passed over"));
    assert_eq!(over.count(), 1, "{lines:?}");
}

/// hgl-ai#7911: the markers of the largest bucket on the day of the order.
#[tokio::test(start_paused = true)]
async fn many_markers_take_their_time_at_the_default_pace() {
    const MARKERS: u64 = 459_191;
    let mut hub = Scripted::default();
    hub.markers.borrow_mut().insert("builder", MARKERS);
    let pages = MARKERS.div_ceil(100) as usize;
    let (_, took) = run_until(&mut hub, pages + 1).await;
    let calls = hub.calls.borrow();
    assert_eq!(calls.iter().map(|call| call.2).sum::<u64>(), MARKERS);
    for pair in calls[..pages].windows(2) {
        assert!(pair[1].0 - pair[0].0 >= Duration::from_secs(1));
    }
    let minutes = took.as_secs_f64() / 60.0;
    assert!((76.0..81.0).contains(&minutes), "{minutes}");
}

#[tokio::test(start_paused = true)]
async fn a_slower_pace_holds_over_all_buckets() {
    let mut hub = Scripted::default();
    hub.settings.borrow_mut().purges_a_second = 5;
    hub.markers
        .borrow_mut()
        .extend(UNITS.map(|unit| (unit, 100)));
    // A call of each, one pass of two of them and two of the coordinator.
    let (_, took) = run_until(&mut hub, 7).await;
    assert!((60..62).contains(&took.as_secs()), "{took:?}");
}

#[tokio::test(start_paused = true)]
async fn another_command_with_the_hubs_directory_only_delays_it() {
    let mut hub = Scripted::default();
    hub.taken.set(5);
    let (record, took) = run_until(&mut hub, 7).await;
    assert_eq!(hub.names()[0], "builder");
    assert!((5..7).contains(&took.as_secs()), "{took:?}");
    assert!(record.buckets.values().all(|b| b.trouble.is_none()));
}

#[tokio::test(start_paused = true)]
async fn a_bucket_that_is_left_out_is_not_touched() {
    let mut hub = Scripted::default();
    hub.settings.borrow_mut().leave_out.insert("builder".into());
    let (record, _) = run_until(&mut hub, 5).await;
    assert!(!hub.names().contains(&"builder".to_owned()));
    assert!(!record.buckets.contains_key("builder"));
}

#[tokio::test(start_paused = true)]
async fn the_log_has_a_line_after_the_first_round_and_then_once_a_day() {
    let mut hub = Scripted::default();
    hub.markers.borrow_mut().insert("builder", 250);
    hub.settings.borrow_mut().pause_seconds = 3600;
    // Two calls more in the first round, then 7 in each of 25 rounds.
    run_until(&mut hub, 2 + 7 * 26).await;
    let lines = hub.lines.borrow();
    let of: Vec<_> = lines.iter().filter(|l| l.contains(" builder: ")).collect();
    let [first, second] = of[..] else {
        panic!("{lines:?}");
    };
    for part in [
        "20270101T0000",
        "10 keys (260 before), 20 messages, 1000 bytes, 250 markers purged",
        "picture 250 records 2500 bytes",
    ] {
        assert!(first.contains(part), "{part}: {first}");
    }
    assert!(second.contains(" 0 markers purged") && !second.contains("picture"));
}

#[test]
fn doctor_says_when_and_warns_after_a_day() {
    let now: Time = "2027-01-03T12:00:00Z".parse().unwrap();
    let ago = |hours: u64| now - Duration::from_secs(hours * 3600);
    let bucket = |swept: Option<u64>, trouble: Option<(&str, bool)>| Bucket {
        since: ago(100),
        swept: swept.map(ago),
        trouble: trouble.map(|(why, held)| Trouble {
            why: why.into(),
            held,
        }),
        lock_kept: false,
    };
    let row = |bucket: Bucket| {
        let record = Record {
            buckets: BTreeMap::from([("builder".to_owned(), bucket)]),
        };
        let rows = rows(&Settings::default(), &["builder"], Some(&record), now);
        assert_eq!(rows.len(), 1);
        rows[0].line()
    };
    let fine = row(bucket(Some(24), None));
    assert!(
        fine.starts_with("ok") && fine.contains("20270102T120000Z"),
        "{fine}"
    );
    // One failure is no news while the last round is young.
    assert!(row(bucket(Some(1), Some(("no answer", false)))).starts_with("ok"));
    for (late, says) in [
        (bucket(Some(25), None), "20270102T110000Z"),
        (bucket(None, None), "not gone over since 20261230T080000Z"),
        (bucket(Some(25), Some(("no answer", false))), "no answer"),
        (
            bucket(Some(1), Some(("held by X", true))),
            "held up: held by X",
        ),
    ] {
        let line = row(late);
        assert!(line.starts_with("warn") && line.contains(says), "{line}");
    }
    let mut kept = bucket(Some(1), None);
    kept.lock_kept = true;
    assert!(row(kept).contains("MAINT_doc_builder"));

    let without = rows(&Settings::default(), &["builder"], None, now);
    assert!(without[0].line().contains("has not begun"));
    let left_out = Settings {
        leave_out: BTreeSet::from(["builder".to_owned()]),
        ..Default::default()
    };
    let out = rows(&left_out, &["builder"], Some(&Record::default()), now);
    assert!(out[0].line().contains("builder left out"));
}

#[test]
fn settings_have_defaults_and_bounds() {
    let of = |text: &str| Settings::of(Some(text));
    assert_eq!(Settings::of(None).unwrap(), Settings::default());
    assert_eq!(of("").unwrap(), Settings::default());
    assert!(of("marker_days = 1").is_err());
    let some = of("marker_hours = 48\nleave_out = ['builder']").unwrap();
    some.validate().unwrap();
    assert_eq!((some.marker_hours, some.purges_a_second), (48, 100));
    assert_eq!(of(&toml::to_string(&some).unwrap()).unwrap(), some);
    for bad in [
        "marker_hours = 11",
        "purges_a_second = 0",
        "pause_seconds = 0",
        "pause_seconds = 43201",
        "leave_out = ['missing']",
    ] {
        assert!(of(bad).unwrap().validate().is_err(), "{bad}");
    }
}
