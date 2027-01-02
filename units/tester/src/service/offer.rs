//! What this host offers for tests and the runs that wait for a place here
//! (`doc.tester.offer.<host>`, `offer.v1`, hgl-ai#9082).
//!
//! Only the tester that writes the resource row writes it: on each change of the line, and
//! again every [`EVERY`].
use super::*;
use hgl_ai_kit::{
    Time,
    fleet::{Asked, Class, Kind, Machine, Offer, Takes},
    hub::is_repo,
};
use tokio::{sync::watch, time::Instant};

const EVERY: std::time::Duration = std::time::Duration::from_secs(30);

/// How many waiting runs an offer lists. `waiting_more` counts the others.
pub(super) const MOST: usize = 64;

/// What the order of a run goes by, as its record states it.
#[derive(Clone, Copy)]
pub(super) struct Ask {
    pub(super) class: Class,
    pub(super) at: Time,
}

impl Ask {
    pub(super) fn of(r: &Value, now: Time) -> Self {
        Self {
            class: class(r),
            at: r["id"].as_str().and_then(stamp).unwrap_or(now),
        }
    }
}

/// A custom run is work of none of the classes, unless it is for an `iterate`.
fn class(r: &Value) -> Class {
    match (r["kind"].as_str(), r["purpose"].as_str()) {
        (_, Some("iterate")) => Class::Iterate,
        (Some("release"), Some("gate")) => Class::Gate,
        (Some("release"), Some("ready")) => Class::Ready,
        (Some("release"), Some("artifact" | "release")) => Class::Artifact,
        _ => Class::Other,
    }
}

/// When a run was asked for, by its ID. Its `started_at` is set anew when it moves.
fn stamp(id: &str) -> Option<Time> {
    let at = chrono::NaiveDateTime::parse_from_str(id.get(..15)?, "%Y%m%d-%H%M%S");
    at.ok().map(|at| at.and_utc())
}

/// The part of an offer that the line tells.
#[derive(Clone, PartialEq)]
pub(super) struct Work {
    pub(super) takes: Takes,
    pub(super) places: u32,
    pub(super) used: u32,
    pub(super) running_gates: BTreeMap<String, u32>,
    pub(super) waiting: Vec<Asked>,
    pub(super) waiting_more: u32,
}

/// The repository as an offer may state it.
pub(super) fn repo(name: &str) -> Option<String> {
    is_repo(name).then(|| name.to_owned())
}

pub(super) struct Offers {
    line: watch::Receiver<line::Line>,
    lane: Arc<Lane>,
    /// Whether this tester still writes for its host (`Worker::hand_over`).
    reports: Arc<tokio::sync::Mutex<bool>>,
}

impl Offers {
    pub(super) fn new(worker: &Worker) -> Self {
        Self {
            line: worker.line.subscribe(),
            lane: worker.lane.clone(),
            reports: worker.reports.clone(),
        }
    }

    /// Keep the offer current until another tester has the work. A write that failed is
    /// made again at the next change or beat.
    pub(super) async fn follow(mut self, h: Bus) {
        let mut written = None;
        let mut due = Instant::now();
        loop {
            let work = self.line.borrow_and_update().offer();
            if written.as_ref() != Some(&work) || Instant::now() >= due {
                due = Instant::now() + EVERY;
                written = match self.write(h.as_ref(), &work).await {
                    Ok(true) => Some(work),
                    Ok(false) => return,
                    Err(error) => {
                        tracing::warn!(%error, "writing the offer of this host needs retry");
                        None
                    }
                };
            }
            tokio::select! {
                changed = self.line.changed() => if changed.is_err() { return },
                () = tokio::time::sleep_until(due) => {}
            }
        }
    }

    /// `false`: the next tester of this host writes it now.
    async fn write(&self, h: &dyn Hub, work: &Work) -> Result<bool> {
        let reports = self.reports.lock().await;
        if !*reports {
            return Ok(false);
        }
        let offer = self.offer(h.clock().now(), work.clone())?;
        hgl_ai_kit::fleet::offer::write(h, "tester", &offer).await?;
        Ok(true)
    }

    fn offer(&self, at: Time, work: Work) -> Result<Offer> {
        // The platform and processor by which this tester takes runs.
        let here = &self.lane.here;
        let machine = Machine {
            platform: here.platform.clone(),
            arch: here.arch.clone(),
            ..hgl_ai_kit::fleet::offer::machine()?
        };
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let memory_available_bytes = hgl_ai_kit::host_memory::available().ok();
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let memory_available_bytes = None;
        Ok(Offer {
            host: self.lane.cfg.host.clone(),
            kind: Kind::Test,
            at,
            every_s: EVERY.as_secs() as u32,
            silent_after: None,
            machine,
            memory_available_bytes,
            tools: BTreeMap::new(),
            sdks: self.sdks(),
            // A tester keeps no list: it takes the artifacts of any repository.
            repos: None,
            takes: work.takes,
            places: work.places,
            used: work.used,
            running_gates: Some(work.running_gates),
            waiting: work.waiting,
            waiting_more: work.waiting_more,
        })
    }

    /// Those that are there. One name that `offer.v1` refuses must not cost the whole offer.
    fn sdks(&self) -> BTreeSet<String> {
        let named = |name: &str| {
            let ok = |c: char| c.is_ascii_alphanumeric() || "_.+-".contains(c);
            !name.is_empty() && name.chars().all(ok)
        };
        let sdks = self.lane.cfg.sdk.iter();
        sdks.filter(|(name, dir)| named(name) && std::path::Path::new(dir).is_dir())
            .map(|(name, _)| name.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Peer;
    use hgl_ai_kit::{
        Clock, ScriptedClock,
        clock::parse_stamp,
        fleet::offer::read_all,
        hub::memory::{MemoryClient, MemoryHub},
    };

    const HOST: &str = "test-a";

    struct Site {
        memory: MemoryHub,
        clock: ScriptedClock,
        h: Bus,
        dir: tempfile::TempDir,
    }

    impl Site {
        fn new() -> Self {
            let (memory, clock) = MemoryHub::scripted();
            clock.set(parse_stamp("20270102T120000Z").unwrap());
            let h = Arc::new(memory.connect("tester"));
            let dir = tempfile::tempdir().unwrap();
            Self {
                memory,
                clock,
                h,
                dir,
            }
        }

        fn worker(&self, slots: u32) -> Worker {
            let root = self.dir.path();
            let cfg = json!({
                "host":HOST, "root":root,
                "sdk":{"demo-sdk":root, "gone-sdk":root.join("gone"), "bad name":root},
                "resources":{"concurrency":1, "slots":slots, "short_slots":0,
                    "step_reserve_gib":0}
            });
            let cfg = serde_json::from_value(cfg).unwrap();
            let lane = Lane::with_processors(cfg, crate::cap::Method::Rlimit, 16).unwrap();
            Worker::new(lane)
        }

        fn other(&self) -> MemoryClient {
            self.memory.connect("tester")
        }

        async fn offer(&self) -> Offer {
            let mut offers = read_all(&self.other(), Kind::Test).await.unwrap();
            assert_eq!(offers.len(), 1);
            offers.pop().unwrap()
        }

        /// The offer once `ready` holds for it.
        async fn until(&self, ready: impl Fn(&Offer) -> bool) -> Offer {
            let name = Kind::Test.doc_name(HOST);
            let mut offers = self.h.doc_watch(&name).await.unwrap();
            loop {
                let value = offers.next().await.unwrap().unwrap().value;
                let offer = Offer::read_for(Kind::Test, &value).unwrap();
                if ready(&offer) {
                    return offer;
                }
            }
        }
    }

    fn run(n: u32, kind: &str, purpose: &str) -> Value {
        json!({"id":format!("20270102-1159{n:02}-00000a"), "repo":"demo", "kind":kind,
            "purpose":purpose, "started_at":"20270102T120000Z"})
    }

    impl Worker {
        fn enters(&self, r: &Value, checking: bool) -> line::Turn {
            let id = field(r, "id").unwrap();
            let ask = Ask::of(r, Time::UNIX_EPOCH);
            let last = plan::fixed::is(r);
            self.enter_run_checking(id, "demo", lane::landing(r), checking, last, ask)
        }
    }

    fn ids(offer: &Offer) -> Vec<&str> {
        offer.waiting.iter().map(|a| a.id.as_str()).collect()
    }

    /// hgl-ai#9082: for a scripted line the offer has what the resource row and
    /// `Peer::here` have.
    #[tokio::test(start_paused = true)]
    async fn the_offer_equals_the_resource_row_and_the_platform_of_this_host() {
        let site = Site::new();
        let w = site.worker(2);
        let cancel = Cancel::default();
        let gate = w.enters(&run(1, "release", "gate"), false);
        gate.acquire(&cancel).await.unwrap();
        let ready = w.enters(&run(2, "release", "ready"), false);
        ready.acquire(&cancel).await.unwrap();
        let _waiting = [
            w.enters(&run(3, "release", "artifact"), false),
            w.enters(&run(4, "release", "gate"), false),
        ];
        w.follow_figures(site.h.clone()).await;
        let offer = site.until(|o| o.waiting.len() == 2).await;
        let name = format!("{}{HOST}", resources::IN_FORCE);
        let row = site.h.doc_get(&name).await.unwrap().unwrap().value;
        assert_eq!(json!(offer.used), row["used"]);
        assert_eq!(json!(offer.waiting.len()), row["waiting"]);
        assert_eq!(json!(offer.places), row["in_force"]["figures"]["slots"]);
        assert_eq!(row["draining"], false);
        assert_eq!(offer.takes, Takes::Yes);

        let here = Peer::here();
        assert_eq!(offer.machine.platform, here.platform);
        assert_eq!(offer.machine.arch, here.arch);
        assert_eq!((offer.every_s, offer.silent_after_or_default()), (30, 3));
        assert_eq!(offer.at, site.clock.now());
        assert_eq!(offer.sdks, BTreeSet::from(["demo-sdk".to_owned()]));
        assert_eq!(offer.repos, None);
        let gates = BTreeMap::from([("demo".to_owned(), 1)]);
        assert_eq!(offer.running_gates, Some(gates));

        // The gate goes first, and each has the time of its ID.
        let asked: Vec<_> = offer
            .waiting
            .iter()
            .map(|a| (a.class(), a.repo.as_deref(), utc_stamp(a.asked_at)))
            .collect();
        let at = |s: &str| format!("20270102T1159{s}Z");
        assert_eq!(
            asked,
            [
                (Class::Gate, Some("demo"), at("04")),
                (Class::Artifact, Some("demo"), at("03"))
            ]
        );
        w.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_change_is_written_at_once_and_an_idle_host_writes_each_beat() {
        let site = Site::new();
        let w = site.worker(1);
        // Polled by hand: paused time moves only where this test advances it.
        let follow = Offers::new(&w).follow(site.h.clone());
        tokio::pin!(follow);
        assert!(futures::poll!(&mut follow).is_pending());
        let first = site.offer().await;
        assert_eq!((first.places, first.used), (1, 0));
        let turn = w.enters(&run(1, "release", "ready"), false);
        turn.acquire(&Cancel::default()).await.unwrap();
        assert!(futures::poll!(&mut follow).is_pending());
        let changed = site.offer().await;
        assert_eq!((changed.at, changed.used), (first.at, 1));

        // Nothing changes, so nothing is written before the beat.
        let second = std::time::Duration::from_secs(1);
        site.clock.advance(chrono::Duration::seconds(30));
        tokio::time::advance(EVERY - second).await;
        assert!(futures::poll!(&mut follow).is_pending());
        assert_eq!(site.offer().await.at, changed.at);
        tokio::time::advance(second).await;
        assert!(futures::poll!(&mut follow).is_pending());
        let beat = site.offer().await;
        assert_eq!((beat.at, beat.used), (site.clock.now(), 1));

        // A write that the hub refuses is made again at the next beat.
        site.memory.cut(&Kind::Test.doc_name(HOST), 0);
        drop(turn);
        assert!(futures::poll!(&mut follow).is_pending());
        assert_eq!(site.offer().await.used, 1);
        tokio::time::advance(EVERY).await;
        assert!(futures::poll!(&mut follow).is_pending());
        assert_eq!(site.offer().await.used, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_drain_takes_no_work_and_after_a_handover_only_the_next_tester_writes() {
        let site = Site::new();
        let w = site.worker(1);
        w.follow_figures(site.h.clone()).await;
        let turns = [1, 2].map(|n| w.enters(&run(n, "release", "ready"), false));
        turns[0].acquire(&Cancel::default()).await.unwrap();
        site.until(|o| o.waiting.len() == 1).await;
        w.quiesce();
        let [running, waiting] = turns;
        drop(waiting);
        // It waits for the next tester of this host, as the resource row counts it.
        let drained = site.until(|o| o.waiting_more == 1).await;
        let Takes::No { why } = &drained.takes else {
            panic!("a draining host takes work")
        };
        assert!(why.starts_with("drain: "), "{why}");
        assert!(drained.waiting.is_empty());

        w.hand_over().await;
        let next = Offers::new(&site.worker(3));
        let work = next.line.borrow().offer();
        assert!(next.write(site.h.as_ref(), &work).await.unwrap());
        drop(running);
        let former = Offers::new(&w);
        let work = former.line.borrow().offer();
        assert!(!former.write(site.h.as_ref(), &work).await.unwrap());
        assert_eq!(site.offer().await.places, 3);
        w.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_run_that_waits_for_a_recipe_is_not_listed_and_a_long_line_is_cut() {
        let site = Site::new();
        let w = site.worker(1);
        let offers = Offers::new(&w);
        let held = w.enters(&run(0, "release", "ready"), false);
        held.acquire(&Cancel::default()).await.unwrap();
        let checking = w.enters(&run(1, "release", "ready"), true);
        // It waits for that recipe too: the Ready goes first if it has work.
        let main = w.enters(&run(3, plan::fixed::KIND, "main"), false);
        let offer = || {
            let work = offers.line.borrow().offer();
            offers.offer(site.clock.now(), work).unwrap()
        };
        assert!(offer().waiting.is_empty());
        assert_eq!(offer().waiting_more, 0);
        checking.recipe_checked();
        let both = ["20270102-115901-00000a", "20270102-115903-00000a"];
        assert_eq!(ids(&offer()), both);
        drop(main);
        let _more: Vec<_> = (0..MOST)
            .map(|_| w.enters(&run(2, "release", "ready"), false))
            .collect();
        assert_eq!(offer().waiting.len(), MOST);
        assert_eq!(offer().waiting_more, 1);
    }

    #[test]
    fn a_custom_run_has_a_class_only_for_an_iterate_and_others_that_of_their_purpose() {
        for (kind, purpose, class) in [
            ("release", "gate", Class::Gate),
            ("release", "ready", Class::Ready),
            ("custom", "iterate", Class::Iterate),
            ("release", "artifact", Class::Artifact),
            ("release", "release", Class::Artifact),
            ("release", "nightly", Class::Other),
            ("custom", "gate", Class::Other),
            ("custom", "custom", Class::Other),
            (plan::fixed::KIND, "main", Class::Other),
        ] {
            let ask = Ask::of(&run(7, kind, purpose), Time::UNIX_EPOCH);
            assert_eq!(ask.class, class, "{kind} {purpose}");
            assert_eq!(utc_stamp(ask.at), "20270102T115907Z");
        }
        let unknown = json!({"id":"20271399-000000-00000a"});
        assert_eq!(Ask::of(&unknown, Time::UNIX_EPOCH).at, Time::UNIX_EPOCH);
    }
}
