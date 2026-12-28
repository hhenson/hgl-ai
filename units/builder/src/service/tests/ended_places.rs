//! The place of a finished task goes once, however often its end is carried out, and a
//! checkout of a later life stays (hgl-ai#6654).
use super::*;
use crate::lane::scripted::{Place, Script};
use faulty::{Fault, Faulty};

const TASK: &str = "host-a=demo=12";
const ROW: &str = "doc.builder.landing.demo.12";
const EVENT: &str = "evt.coordinator.decision";

struct Ended {
    _root: tempfile::TempDir,
    memory: MemoryHub,
    h: Bus,
    worker: Worker,
    script: Arc<Script>,
}

impl Ended {
    /// The task has a place in the life `life`; the first is 0.
    async fn new(life: u64) -> Self {
        let (memory, h) = hub();
        let root = tempfile::tempdir().unwrap();
        let worker = worker(root.path()).await;
        let script = worker.lane.cfg.script.clone().unwrap();
        script.tree.lock().unwrap().place = Some(Place::default());
        let site = Self {
            _root: root,
            memory,
            h,
            worker,
            script,
        };
        site.open(life);
        site
    }

    /// A build has the place made again in `life`.
    fn open(&self, life: u64) {
        let mut tree = self.script.tree.lock().unwrap();
        tree.place.as_mut().unwrap().life = Some(life);
    }

    fn life(&self) -> Option<u64> {
        self.script
            .tree
            .lock()
            .unwrap()
            .place
            .as_ref()
            .unwrap()
            .life
    }

    fn removals(&self) -> usize {
        let removed = self.script.tree.lock().unwrap().removed.clone();
        assert!(removed.iter().all(|place| place == TASK), "{removed:?}");
        removed.len()
    }

    /// The task's end at the place `seq` of today's EVT.
    async fn end(&self, action: &str, seq: u64) -> Message {
        let made = self.h.stream_state(EVENT).await.unwrap().created;
        let event = json!({"env":{"id":format!("end-{seq}"),"kind":EVENT,"v":2,
            "time":"20261218T172001Z","sender":"coordinator","about":{"repo":"demo","issue":12}},
            "body":{"action":action,"state":"applied","trigger":0}});
        let place = hgl_ai_kit::Place::new("EVT", seq).with_accepted_at(made);
        Message::decode(event.to_string().as_bytes(), place).unwrap()
    }

    async fn look(&self) {
        self.worker.resume_landings(self.h.as_ref()).await.unwrap();
    }

    async fn row(&self) -> Value {
        self.h.doc_get(ROW).await.unwrap().unwrap().value
    }

    async fn build(&self, id: &str, status: &str, life: Option<u64>) {
        let mut r = record(id, status);
        r["issue"] = 12.into();
        r["asked"] = json!({"request":{"body":{"life":life}}});
        self.h.doc_create(&key(id), r).await.unwrap();
    }
}

/// Case 1: the row is written and the answer lost, so the event comes again. Case 2: the row
/// is not written, and a look at all rows comes between.
#[tokio::test(start_paused = true)]
async fn an_end_that_comes_again_leaves_the_checkout_that_was_opened_since() {
    for (fault, looks) in [
        (Fault::Lost, false),
        (Fault::Lost, true),
        (Fault::Away, true),
    ] {
        let site = Ended::new(0).await;
        site.build(FIRST, "pass", None).await;
        let end = site.end("closed", 50).await;
        let away = Faulty::at(&site.h, "create", ROW, fault, 1);
        site.worker.handle(away, &end).await.unwrap_err();
        assert_eq!(site.removals(), 0);

        site.open(70);
        site.build(SECOND, "running", Some(70)).await;
        if looks {
            site.look().await;
        }
        site.worker.handle(site.h.clone(), &end).await.unwrap();
        assert_eq!((site.life(), site.removals()), (Some(70), 0));
        assert_eq!(site.row().await["done"], true);
        // Nor does the end touch the builds of the later life.
        let first = get(site.h.as_ref(), FIRST).await.unwrap().value;
        assert_eq!(first["gone"], true, "{first}");
        let second = get(site.h.as_ref(), SECOND).await.unwrap().value;
        assert_eq!(second["status"], "running", "{second}");
        assert!(second["gone"].is_null(), "{second}");
    }
}

/// Case 3: the place is removed, and the row does not say so. By then the issue was opened
/// again, or the operator opened the place by hand in the life that it had.
#[tokio::test(start_paused = true)]
async fn an_unsaved_outcome_removes_no_second_checkout() {
    for life in [70, 0] {
        let site = Ended::new(0).await;
        let end = site.end("closed", 50).await;
        let away = Faulty::at(&site.h, "put", ROW, Fault::Away, 1);
        site.worker.handle(away, &end).await.unwrap();
        assert_eq!((site.life(), site.removals()), (None, 1));
        assert!(site.row().await["done"].is_null());

        site.open(life);
        site.look().await;
        site.worker.handle(site.h.clone(), &end).await.unwrap();
        assert_eq!((site.life(), site.removals()), (Some(life), 1));
        assert_eq!(site.row().await["done"], true);
    }
}

/// The places of an EVT that was made again start anew, so an opening at 20 can be later than
/// an end at 60.
#[tokio::test(start_paused = true)]
async fn an_end_of_an_earlier_evt_takes_only_a_place_of_the_first_life() {
    for (life, stays) in [(20, true), (0, false)] {
        for saved in [true, false] {
            let site = Ended::new(life).await;
            let named = Some(life).filter(|life| *life > 0);
            site.build(FIRST, "pass", named).await;
            let end = site.end("closed", 60).await;
            if saved {
                let away = Faulty::at(&site.h, "create", ROW, Fault::Lost, 1);
                site.worker.handle(away, &end).await.unwrap_err();
            }
            site.memory.remake_stream("EVT");
            if saved {
                site.look().await;
            } else {
                site.worker.handle(site.h.clone(), &end).await.unwrap();
            }
            assert_eq!(site.life().is_some(), stays, "{life} {saved}");
            // The end of that life in today's EVT, with a lower number than the old end.
            let end = site.end("closed", 40).await;
            site.worker.handle(site.h.clone(), &end).await.unwrap();
            assert_eq!((site.life(), site.removals()), (None, 1), "{life} {saved}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_task_that_ends_again_has_its_place_removed_again() {
    let site = Ended::new(0).await;
    let first = site.end("closed", 50).await;
    site.worker.handle(site.h.clone(), &first).await.unwrap();
    site.open(70);
    site.build(SECOND, "pass", Some(70)).await;
    // It lands this time, and its artifact is not built yet.
    let landed = json!({"builds":[THIRD],"landed_seq":79});
    let h = site.h.as_ref();
    let landing = site.worker.record_landing(h, "demo", 12, landed);
    landing.await.unwrap();
    let second = site.end("landed", 80).await;
    site.worker.handle(site.h.clone(), &second).await.unwrap();
    assert_eq!((site.life(), site.removals()), (Some(70), 1));

    let mut artifact = record(THIRD, "pass");
    artifact["purpose"] = "artifact".into();
    artifact["landing"] = 12.into();
    h.doc_create(&key(THIRD), artifact).await.unwrap();
    site.look().await;
    assert_eq!((site.life(), site.removals()), (None, 2));
    // Neither event of an end that is carried out says anything new.
    let row = site.row().await;
    assert_eq!(
        (&row["done"], &row["ended_seq"]),
        (&json!(true), &json!(80))
    );
    site.open(90);
    for end in [&first, &second] {
        site.worker.handle(site.h.clone(), end).await.unwrap();
    }
    assert_eq!(site.row().await, row);
    assert_eq!((site.life(), site.removals()), (Some(90), 2));
}

/// On a host that a bridge shares, a turn can take the place in a life of which this builder
/// had no build. The builder does not know that life, and the bridge clears the place.
#[tokio::test(start_paused = true)]
async fn a_place_of_a_life_that_no_build_here_had_is_left() {
    let site = Ended::new(70).await;
    site.build(FIRST, "pass", None).await;
    let end = site.end("closed", 80).await;
    site.worker.handle(site.h.clone(), &end).await.unwrap();
    assert_eq!((site.life(), site.removals()), (Some(70), 0));
    assert_eq!(site.row().await["done"], true);
}
