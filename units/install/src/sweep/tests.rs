//! On virtual time, with a hub that only counts.
use super::*;
use futures::channel::oneshot;
use hgl_ai_kit::hub::nats::maintenance::{Busy, Holder};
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
    /// What one page of each pass of a unit does, or why it fails.
    passes: RefCell<BTreeMap<&'static str, std::result::Result<u64, &'static str>>>,
    /// Markers in each next page of the builder's bucket, before those above.
    pages: RefCell<VecDeque<u64>>,
    /// No figures come once a pass has failed.
    lost: Cell<bool>,
    /// What was last kept for doctor.
    kept: RefCell<String>,
    /// Where [`Settings::read`] looks when the test reads `sweep.toml` from disk.
    settings_root: Option<(PathBuf, u32)>,
    /// Written to `sweep.toml` after the call with this number completes.
    rewrite_settings: RefCell<Option<(usize, &'static str)>>,
    start: Option<Instant>,
}

impl Scripted {
    fn called(&self, name: String, purged: u64) {
        let at = self.start.unwrap().elapsed();
        self.calls.borrow_mut().push((at, name, purged));
        let calls = self.calls.borrow().len();
        if let Some((_, text)) = self
            .rewrite_settings
            .borrow_mut()
            .take_if(|(at_call, _)| calls >= *at_call)
            && let Some((base, _)) = &self.settings_root
        {
            crate::refusal::tests::file(&base.join("nats").join(FILE), text, 0o600);
        }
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
        if let Some((base, uid)) = &self.settings_root {
            return Settings::read(&Managed::new(base, *uid), base);
        }
        Ok(self.settings.borrow().clone())
    }

    async fn size(&self, unit: &str) -> Result<Size> {
        let failed = matches!(self.passes.borrow().get(unit), Some(Err(_)));
        let swept = self.names().iter().any(|name| name == unit);
        ensure!(!(self.lost.get() && failed && swept), "the hub went away");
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
        let next = (unit == "builder").then(|| self.pages.borrow_mut().pop_front());
        let (markers, left) = match next.flatten() {
            Some(markers) => (markers.min(how.records.get() as u64), 1),
            None => self.purge(unit, how.records.get()),
        };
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

    async fn reclaim(&self, pass: &mut Pass<'_>, records: usize) -> Result<u64> {
        assert!(pass.cursor.is_none() && records <= 10);
        self.called("pass".into(), 0);
        let unit = self.passes.borrow().get(pass.unit()).copied();
        let purged = unit.unwrap_or(Ok(0)).map_err(anyhow::Error::msg)?;
        // They take records of the bucket too.
        self.purge(pass.unit(), purged as usize);
        Ok(purged)
    }

    fn keep(&self, record: &Record) -> Result<()> {
        self.kept.replace(serde_json::to_string(record)?);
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
    assert!((600..602).contains(&(calls[5].0 - calls[4].0).as_secs()));

    let of = |unit: &str| &record.buckets[unit];
    assert!(of("forge").swept.is_some() && of("forge").trouble.is_none());
    let busy = of("coordinator");
    assert!(busy.swept.is_none());
    let trouble = busy.trouble.as_ref().unwrap();
    assert!(trouble.contains("MAINT_doc_coordinator is held by another"));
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
    hub.settings.borrow_mut().purges_a_second = 10;
    hub.markers
        .borrow_mut()
        .extend(UNITS.map(|unit| (unit, 100)));
    // Ten calls of each, one pass of two of them and two of the coordinator.
    let (_, took) = run_until(&mut hub, 34).await;
    assert!((34..37).contains(&took.as_secs()), "{took:?}");
    within(&hub, 10);
}

/// No second has more purges than `most`, over the calls.
fn within(hub: &Scripted, most: u64) {
    let calls = hub.calls.borrow();
    for (i, (at, ..)) in calls.iter().enumerate() {
        let near = calls[i..]
            .iter()
            .take_while(|call| call.0 < *at + Duration::from_secs(1));
        let purged = near.map(|call| call.2).sum::<u64>();
        assert!(purged <= most, "{purged} from {at:?}: {calls:?}");
    }
}

/// A page with few markers leaves the next one only what is left of the second.
#[tokio::test(start_paused = true)]
async fn pages_of_any_mixture_stay_within_the_allowance() {
    for pages in [
        vec![1, 100, 100],
        vec![60, 100, 1, 1, 99, 100],
        vec![0, 30, 30, 30, 100, 0, 100, 49, 51, 100],
    ] {
        let mut hub = Scripted::default();
        let calls = pages.len();
        hub.pages.borrow_mut().extend(pages);
        hub.markers.borrow_mut().insert("builder", 500);
        run_until(&mut hub, calls + 6).await;
        within(&hub, 100);
    }
}

/// A service that is started again and again begins no call before the allowance of the one
/// before it is over, and goes on with the bucket that waits longest.
#[tokio::test(start_paused = true)]
async fn a_start_waits_for_its_allowance_and_begins_with_the_oldest() {
    let mut hub = Scripted::default();
    let (end, asked) = oneshot::channel();
    let start = Instant::now();
    hub.start = Some(start);
    hub.end = RefCell::new(Some((1, end)));
    let clock = Virtual(start);
    let bucket = |swept: Option<u64>| Bucket {
        since: clock.now(),
        swept: swept.map(|hours| clock.now() - Duration::from_secs(3600 * hours)),
        trouble: None,
    };
    let buckets = [("builder", 1), ("coordinator", 3), ("forge", 2)]
        .map(|(unit, hours)| (unit.to_owned(), bucket(Some(hours))));
    let record = Record {
        buckets: buckets.into(),
    };
    let stop = Box::pin(async { asked.await.unwrap() });
    let mut service = Service::new(&hub, &clock, stop, &UNITS, record).unwrap();
    service.run().await.unwrap();
    assert_eq!(hub.names(), ["coordinator"]);
    assert!(hub.calls.borrow()[0].0 >= Duration::from_secs(1));
}

/// Doctor counts from there, whether its turn ever comes or not.
#[tokio::test(start_paused = true)]
async fn each_bucket_is_on_record_before_the_first_call() {
    let mut hub = Scripted::default();
    hub.markers.borrow_mut().insert("builder", 1000);
    run_until(&mut hub, 1).await;
    let record: Record = serde_json::from_str(&hub.kept.borrow()).unwrap();
    assert!(record.buckets.keys().eq(UNITS));
    let later = Virtual(Instant::now()).at(Duration::from_secs(25 * 3600));
    let rows = rows(
        &Settings::default(),
        &UNITS,
        Some(&record),
        &Locks::new(),
        later,
    );
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|row| row.line().starts_with("warn")));
}

/// Each answer as late as it may be. The kit sends eight purges at once and waits 10 s for
/// them; for each record of a pass it asks up to five things, and the client waits 5 s.
#[test]
fn a_stop_waits_for_the_longest_call() {
    let sweep = (RECORDS.div_ceil(8) + 20) * 10;
    let pass = (PASS_RECORDS * 5 + 10) * 5;
    assert!(u64::from(sweep.max(pass)) < STOP.as_secs());
}

#[tokio::test(start_paused = true)]
async fn another_command_with_the_hubs_directory_only_delays_it() {
    let mut hub = Scripted::default();
    hub.taken.set(5);
    let (record, took) = run_until(&mut hub, 7).await;
    assert_eq!(hub.names()[0], "builder");
    assert!((6..8).contains(&took.as_secs()), "{took:?}");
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
    hub.passes.borrow_mut().insert("builder", Ok(4));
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
        "10 keys (260 before), 20 messages, 1000 bytes, 250 markers purged, 4 records purged by stuck",
        "picture 250 records 2500 bytes",
    ] {
        assert!(first.contains(part), "{part}: {first}");
    }
    assert!(second.contains(" 0 markers purged") && !second.contains("picture"));
}

/// The line is of the whole turn: what the passes took is in its figures too.
#[tokio::test(start_paused = true)]
async fn the_line_is_written_after_the_passes_also_where_one_fails() {
    let mut hub = Scripted::default();
    hub.markers
        .borrow_mut()
        .extend([("builder", 105), ("forge", 105)]);
    hub.settings.borrow_mut().purges_a_second = 50;
    hub.passes
        .borrow_mut()
        .extend([("coordinator", Ok(3)), ("forge", Err("no answer"))]);
    run_until(&mut hub, 12).await;
    let lines = hub.lines.borrow();
    let says = |unit: &str, part: &str| {
        let line = lines.iter().find(|l| l.contains(&format!(" {unit}: ")));
        assert!(line.unwrap().contains(part), "{part}: {lines:?}");
    };
    says(
        "builder",
        "105 markers purged, 0 records purged by stuck; read",
    );
    says(
        "coordinator",
        "3 records purged by evidence, 3 records purged by stuck",
    );
    says("forge", "105 markers purged, passes not finished; read");
    assert!(
        lines
            .iter()
            .any(|l| l.contains("forge: passed over: no answer"))
    );
}

/// Why a pass failed is what doctor needs, also where the hub gives no figures after it.
#[tokio::test(start_paused = true)]
async fn a_report_that_fails_does_not_hide_why_a_pass_did() {
    let mut hub = Scripted::default();
    hub.passes.borrow_mut().insert("builder", Err("no answer"));
    hub.lost.set(true);
    let (record, _) = run_until(&mut hub, 5).await;
    let trouble = record.buckets["builder"].trouble.as_ref().unwrap();
    assert!(trouble.contains("no answer") && trouble.contains("the hub went away"));
    assert!(record.buckets["coordinator"].trouble.is_none());
}

/// The hub goes away while doctor looks: each bucket keeps its row, and what stopped the
/// last turn of those that it did not get to.
#[tokio::test]
async fn a_lock_that_cannot_be_read_takes_no_row_away() {
    let now: Time = "2027-01-03T12:00:00Z".parse().unwrap();
    let asked = Cell::new(0);
    let (found, failed) = locks(&UNITS, async |name| {
        asked.set(asked.get() + 1);
        ensure!(!name.starts_with("MAINT_doc_coordinator"), "no answer");
        Ok((name == "MAINT_doc_builder").then(|| Lock {
            name,
            subject: "_maintenance.abc".into(),
            since: now,
        }))
    })
    .await;
    let failed = format!("{:#}", failed.unwrap());
    assert!(
        failed.contains("MAINT_doc_coordinator: no answer"),
        "{failed}"
    );
    assert_eq!(asked.get(), 3);
    let bucket = |unit: &str| {
        let bucket = Bucket {
            since: now,
            swept: Some(now),
            trouble: Some("held by X".into()),
        };
        (unit.to_owned(), bucket)
    };
    let record = Record {
        buckets: UNITS.map(bucket).into(),
    };
    let rows = rows(&Settings::default(), &UNITS, Some(&record), &found, now);
    let lines: Vec<_> = rows.iter().map(Check::line).collect();
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert!(lines[0].contains("holder abc"), "{lines:?}");
    for line in &lines[1..] {
        assert!(line.contains("last gone over") && line.contains("held by X"));
    }
}

#[test]
fn every_family_is_named_the_largest_first() {
    let family = |i: u64| Family {
        records: i,
        bytes: 1,
    };
    let all = (1..=30).map(|i| (format!("f{i}"), family(i))).collect();
    let line = shown(all);
    assert_eq!(line.split(", ").count(), 30);
    assert!(
        line.starts_with("f30 30 records 1 bytes, f29 ") && line.ends_with("f1 1 records 1 bytes")
    );
}

#[test]
fn doctor_says_when_and_warns_after_a_day() {
    let now: Time = "2027-01-03T12:00:00Z".parse().unwrap();
    let ago = |hours: u64| now - Duration::from_secs(hours * 3600);
    let bucket = |swept: Option<u64>, trouble: Option<&str>| Bucket {
        since: ago(100),
        swept: swept.map(ago),
        trouble: trouble.map(Into::into),
    };
    let one = |bucket: Bucket, locks: &Locks| {
        let record = Record {
            buckets: BTreeMap::from([("builder".to_owned(), bucket)]),
        };
        let rows = rows(
            &Settings::default(),
            &["builder"],
            Some(&record),
            locks,
            now,
        );
        assert_eq!(rows.len(), 1);
        rows[0].line()
    };
    let none = Locks::from([("builder".to_owned(), vec![])]);
    let row = |bucket| one(bucket, &none);
    let fine = row(bucket(Some(24), None));
    assert!(
        fine.starts_with("ok") && fine.contains("20270102T120000Z"),
        "{fine}"
    );
    // One failure is no news while the last round is young.
    assert!(row(bucket(Some(1), Some("no answer"))).starts_with("ok"));
    for (late, says) in [
        (bucket(Some(25), None), "20270102T110000Z"),
        (bucket(None, None), "not gone over since 20261230T080000Z"),
        (bucket(Some(25), Some("no answer")), "no answer"),
    ] {
        let line = row(late);
        assert!(line.starts_with("warn") && line.contains(says), "{line}");
    }
    // Without the hub nobody can look whether that lock is still there.
    let line = one(bucket(Some(1), Some("held by X")), &Locks::new());
    assert!(line.starts_with("warn") && line.contains("held by X"));

    // What is there now is named at any age.
    let lock = |name: &str, subject: &str| Lock {
        name: name.into(),
        subject: subject.into(),
        since: ago(2),
    };
    let two = vec![
        lock("MAINT_doc_builder", "_maintenance.sweep.abc"),
        lock("MAINT_doc_builder=guard", "_maintenance.guard.doc_builder"),
    ];
    let other = vec![lock("MAINT_doc_builder", "_maintenance.def")];
    for (held, parts) in [
        (two, ["the sweep abc", "MAINT_doc_builder=guard is held"]),
        (other, ["holder def", "it holds the sweep up"]),
    ] {
        let locks = Locks::from([("builder".to_owned(), held)]);
        for (hours, late) in [(1, false), (25, true)] {
            let line = one(bucket(Some(hours), Some("why")), &locks);
            assert!(line.starts_with("warn"), "{line}");
            assert!(parts.iter().all(|part| line.contains(part)), "{line}");
            assert!(line.contains("20270103T100000Z"), "{line}");
            assert_eq!(line.contains("over a day ago"), late, "{line}");
        }
    }

    let empty = Record::default();
    let without = |record| {
        let all = rows(&Settings::default(), &["builder"], record, &none, now);
        assert_eq!(all.len(), 1);
        all[0].line()
    };
    assert!(without(None).contains("has not begun"));
    let line = without(Some(&empty));
    assert!(line.starts_with("warn") && line.contains("not on the service's record"));
    let left_out = Settings {
        leave_out: BTreeSet::from(["builder".to_owned()]),
        ..Default::default()
    };
    let out = rows(&left_out, &["builder"], Some(&empty), &none, now);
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
        "purges_a_second = 9",
        "purges_a_second = 1001",
        "pause_seconds = 0",
        "pause_seconds = 43201",
        "leave_out = ['missing']",
    ] {
        assert!(of(bad).unwrap().validate().is_err(), "{bad}");
    }
}

/// hgl-ai#8787: `Settings::read` checks the same bounds as profile validation.
#[test]
fn settings_read_validates_bounds_and_leave_out() {
    use crate::refusal::tests::{file, place};

    let (_dir, base, uid) = place();
    let managed = Managed::new(&base, uid);
    let nats = base.join("nats");
    managed.mkdir(&nats).unwrap();
    let path = nats.join(FILE);

    assert_eq!(
        Settings::read(&managed, &base).unwrap(),
        Settings::default()
    );
    file(&path, "marker_hours = 48\npurges_a_second = 25\n", 0o600);
    let valid = Settings::read(&managed, &base).unwrap();
    assert_eq!((valid.marker_hours, valid.purges_a_second), (48, 25));

    for bad in [
        "marker_hours = 11\n",
        "purges_a_second = 0\n",
        "purges_a_second = 9\n",
        "purges_a_second = 1001\n",
        "pause_seconds = 0\n",
        "pause_seconds = 43201\n",
        "leave_out = ['missing']\n",
    ] {
        file(&path, bad, 0o600);
        assert!(Settings::read(&managed, &base).is_err(), "{bad}");
    }
}

/// hgl-ai#8787: editing the live `sweep.toml` to `purges_a_second = 0` or restarting with it
/// fails cleanly instead of panicking on a zero allowance.
#[tokio::test(start_paused = true)]
async fn zero_purges_a_second_in_live_settings_fails_without_panicking() {
    use crate::refusal::tests::{file, place};

    async fn run_err(hub: &mut Scripted) -> String {
        let start = Instant::now();
        hub.start = Some(start);
        let clock = Virtual(start);
        let (_end, asked) = oneshot::channel::<()>();
        let stop = Box::pin(async { asked.await.unwrap() });
        let mut service = Service::new(&*hub, &clock, stop, &UNITS, Record::default()).unwrap();
        service.run().await.unwrap_err().to_string()
    }

    let (_dir, base, uid) = place();
    let nats = base.join("nats");
    Managed::new(&base, uid).mkdir(&nats).unwrap();
    let path = nats.join(FILE);

    // Valid at start; edited to zero after the first bucket completes so the reread sees it.
    file(&path, "purges_a_second = 100\n", 0o600);
    let mut hub = Scripted {
        settings_root: Some((base.clone(), uid)),
        rewrite_settings: RefCell::new(Some((2, "purges_a_second = 0\n"))),
        ..Default::default()
    };
    hub.markers
        .borrow_mut()
        .extend([("builder", 10), ("coordinator", 10)]);
    let err = run_err(&mut hub).await;
    assert!(err.contains("purges_a_second of [sweep] is 0"), "{err}");
    assert_eq!(hub.names(), ["builder", "pass"]);

    // Restarting against the same file fails cleanly before touching any bucket.
    let mut restarted = Scripted {
        settings_root: Some((base, uid)),
        ..Default::default()
    };
    restarted.markers.borrow_mut().insert("builder", 10);
    let err = run_err(&mut restarted).await;
    assert!(err.contains("purges_a_second of [sweep] is 0"), "{err}");
    assert!(restarted.names().is_empty());

    // Even a hub that bypasses `Settings::read` cannot panic the service with zero allowance.
    let mut direct = Scripted::default();
    direct.settings.borrow_mut().purges_a_second = 0;
    direct.markers.borrow_mut().insert("builder", 10);
    let err = run_err(&mut direct).await;
    assert!(err.contains("purges_a_second of [sweep] is 0"), "{err}");
    assert!(direct.names().is_empty());
}
