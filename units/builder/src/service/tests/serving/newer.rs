//! hgl-ai#7372: a build that an author asks for at a new head ends its older one.
mod authors;
use super::*;

const OLD: &str = "20261218-163500-4c2a19";
const NEW: &str = "20261218-164000-1b0c33";
const OTHER: &str = "20261218-163600-77aa10";
const LINT: &str = "[[step]]\nname='lint'\nrun='true'\n";

/// The scripted checkout stands at [`HEAD`].
fn other_head() -> String {
    "b".repeat(40)
}

/// The hub has [`OLD`], [`OTHER`] and [`NEW`] in this order.
pub(super) fn ask(id: &str, head: &str, set: impl FnOnce(&mut Value)) -> Message {
    let seq = match id {
        OLD => 1,
        OTHER => 2,
        _ => 3,
    };
    ask_at(seq, id, head, set)
}

fn ask_at(seq: u64, id: &str, head: &str, set: impl FnOnce(&mut Value)) -> Message {
    let mut m = json!({
        "env":{"id":format!("ask-{id}"),"kind":"req.builder.run","v":2,
            "time":"20261218T163500Z","sender":"bridge.host-a","role":"implementor",
            "seat_parts":{"kind":"worker","role":"impl","repo":"hgl-ai","issue":12},
            "about":{"repo":"hgl-ai","issue":12,"head":head}},
        "body":{"id":id,"repo":"hgl-ai","issue":12,"unit":"demo","head":head,
            "purpose":"iterate","steps":["lint"],"worktree_trigger":"manual"}});
    set(&mut m);
    let place = hgl_ai_kit::Place::new("REQ", seq);
    Message::decode(m.to_string().as_bytes(), place).unwrap()
}

fn debugger(m: &mut Value) {
    m["env"]["role"] = "debugger".into();
    m["env"]["seat_parts"]["role"] = "debug".into();
}

fn again(id: &str, sender: &str) -> Message {
    let m = json!({"env":{"id":format!("again-{id}"),"kind":"req.builder.again","v":2,
        "time":"20261218T165000Z","sender":sender},"body":{"id":id}});
    Message::decode(m.to_string().as_bytes(), hgl_ai_kit::Place::new("REQ", 1)).unwrap()
}

impl Site {
    /// `tests`: the TEST slots, without which no build of an author starts.
    pub(super) async fn of_authors(tests: u32) -> Self {
        let site = Self::with(LINT, |r| r.slots = Some(2)).await;
        site.test_slots(tests);
        site
    }

    /// One TEST slot for `hgl-ai`, held by a running build until the returned guard is dropped.
    pub(super) async fn of_authors_busy() -> (Self, queue::Hold) {
        let site = Self::of_authors(1).await;
        let busy = json!({"id":"20261218-160000-000000","repo":"hgl-ai","purpose":"iterate"});
        let hold = site.worker.slots.beside_build(None, "busy", &busy);
        (site, hold)
    }

    fn test_slots(&self, n: u32) {
        let tests = BTreeMap::from([("hgl-ai".to_owned(), n)]);
        self.worker.slots.resize(2, tests);
    }

    /// The record of a build that `m` asks for, which nobody has taken up.
    pub(super) async fn row(&self, m: &Message) -> Value {
        let (h, id) = (self.h.as_ref(), m.body["id"].as_str().unwrap());
        let mut r = self.worker.initial(h, id, json!({"request":m.to_json()}));
        self.worker.stamp(h, &mut r).await.unwrap();
        self.worker.note_order(h, m, &mut r).await.unwrap();
        r
    }

    /// What the kit keeps of the first request for the build `id`.
    async fn first_place(&self, id: &str, seq: u64) {
        let route = json!({"host":"host-a","passed":true,"from":{"stream":"REQ","seq":seq}});
        let name = format!("doc.builder.request-host.req.builder.run.ask-{id}");
        self.h.doc_create(&name, route).await.unwrap();
    }

    /// The queued record that a builder from before `asked_order` made for `m`.
    async fn left_before(&self, m: &Message) {
        let mut row = self.row(m).await;
        row.as_object_mut().unwrap().remove("asked_order");
        self.h
            .doc_create(&key(m.body["id"].as_str().unwrap()), row)
            .await
            .unwrap();
    }

    async fn take(&self, m: &Message) -> Reply {
        self.worker.request(self.h.clone(), m).await.unwrap()
    }

    /// The build `id` has ended for [`NEW`], and its own asker alone is told so.
    async fn replaced(&self, id: &str) {
        let row = self.ended(id).await;
        assert_eq!(row["status"], "not-run", "{row}");
        assert_eq!(row["not_run_cause"], "ended", "{row}");
        assert_eq!(row["reason"], superseded::reason(NEW), "{row}");
        assert_eq!(row["superseded_by"], NEW, "{row}");
    }

    /// The `not_run` events of `id`, by the ask that each names.
    fn told(&self, id: &str) -> Vec<Option<String>> {
        let sent = self
            .memory
            .stored()
            .into_iter()
            .map(|m| m.decode().unwrap());
        sent.filter(|m| m.env.kind == "evt.builder.not_run" && m.body["id"] == id)
            .map(|m| m.env.about.unwrap().ask)
            .collect()
    }
}

#[tokio::test(start_paused = true)]
async fn an_older_queued_build_ends_and_neither_its_replay_nor_again_brings_it_back() {
    let (site, busy) = Site::of_authors_busy().await;
    let old = ask(OLD, &other_head(), |_| {});
    site.take(&old).await;
    site.worker.slots.asked().await;
    site.take(&ask(NEW, HEAD, |_| {})).await;
    site.replaced(OLD).await;

    // The same request again, as after a lost answer.
    assert!(site.take(&old).await.repeated);
    for sender in ["coordinator", "operator"] {
        let again = again(OLD, sender);
        let refused = site.worker.request(site.h.clone(), &again).await;
        let refused = refused.unwrap_err().to_string();
        assert_eq!(refused, superseded::reason(NEW));
    }
    assert_eq!(site.saved(NEW).await["status"], "queued");
    drop(busy);
    let new = site.ended(NEW).await;
    assert_eq!(new["status"], "pass", "{new}");
    site.worker.drained().await;
    assert_eq!(site.told(OLD), [Some(format!("ask-{OLD}"))]);
    assert!(site.told(NEW).is_empty());
    assert_eq!(records(site.h.as_ref()).await.unwrap().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn an_older_running_build_stops_and_frees_the_checkout() {
    let site = Site::of_authors(1).await;
    let (up, _go) = site.hold_step();
    site.take(&ask(OLD, HEAD, |_| {})).await;
    up.await.unwrap();
    site.take(&ask(NEW, &other_head(), |_| {})).await;
    // Nobody lets the step go on.
    site.replaced(OLD).await;
    // It gets the checkout next, which the script has at another head.
    let new = site.ended(NEW).await;
    assert!(new["superseded_by"].is_null(), "{new}");
    site.worker.drained().await;
    let events = site.script.tree.lock().unwrap().events.clone();
    assert_eq!(events[0], "exited", "{events:?}");
}

/// The first delivery of the older ask comes after the newer one was taken.
#[tokio::test(start_paused = true)]
async fn a_late_ask_does_not_end_the_newer_build() {
    let (site, busy) = Site::of_authors_busy().await;
    site.take(&ask(NEW, HEAD, |_| {})).await;
    site.worker.slots.asked().await;
    site.take(&ask(OLD, &other_head(), |_| {})).await;
    site.replaced(OLD).await;
    assert_eq!(site.saved(NEW).await["status"], "queued");
    drop(busy);
    assert_eq!(site.ended(NEW).await["status"], "pass");
    site.worker.drained().await;
}

/// The builder stopped before it could end the older build, or tell that it did.
#[tokio::test(start_paused = true)]
async fn a_restart_ends_the_older_build() {
    for status in ["queued", "running"] {
        let (site, _busy) = Site::of_authors_busy().await;
        for (id, head, status) in [(OLD, other_head(), status), (NEW, HEAD.into(), "queued")] {
            let mut row = site.row(&ask(id, &head, |_| {})).await;
            row["status"] = status.into();
            site.h.doc_create(&key(id), row).await.unwrap();
        }
        site.worker.reconcile_runs(site.h.clone()).await.unwrap();
        site.replaced(OLD).await;
        assert_eq!(site.saved(NEW).await["status"], "queued");
        site.worker.quiesce();
        site.worker.drained().await;
    }
}

#[tokio::test(start_paused = true)]
async fn other_work_stays() {
    type Set = fn(&mut Value);
    let kept: [(&str, Set); 7] = [
        ("another task", |m| {
            m["env"]["about"]["issue"] = 13.into();
            m["env"]["seat_parts"]["issue"] = 13.into();
            m["body"]["issue"] = 13.into();
        }),
        ("another repository", |m| {
            m["env"]["about"]["repo"] = "demo".into();
            m["env"]["seat_parts"]["repo"] = "demo".into();
            m["body"]["repo"] = "demo".into();
        }),
        ("a former life", |m| m["body"]["life"] = 7.into()),
        ("a debugger's", debugger),
        ("a test writer's", |m| {
            m["env"]["role"] = "test-writer".into();
            m["env"]["seat_parts"]["role"] = "test".into();
        }),
        ("a Ready", |m| {
            m["body"]["purpose"] = "ready".into();
            for k in ["steps", "worktree_trigger"] {
                m["body"].as_object_mut().unwrap().remove(k);
            }
        }),
        ("a measurement", |m| m["body"]["measurement"] = true.into()),
    ];
    for (what, set) in kept {
        let site = Site::of_authors(1).await;
        site.worker.slots.resize(
            2,
            BTreeMap::from([("hgl-ai".to_owned(), 1), ("demo".to_owned(), 1)]),
        );
        // Drained, so that none starts.
        let control = "doc.builder.control.host-a";
        let draining = json!({"state":"draining"});
        site.h.doc_create(control, draining).await.unwrap();
        site.take(&ask(OLD, &other_head(), |_| {})).await;
        site.take(&ask(OTHER, &other_head(), set)).await;
        site.take(&ask(NEW, HEAD, |_| {})).await;
        site.replaced(OLD).await;
        let other = site.saved(OTHER).await;
        assert_eq!(other["status"], "queued", "{what}: {other}");
        let cancel = site.worker.active.lock().unwrap()[OTHER].clone();
        assert!(!cancel.is_cancelled(), "{what}");
        let by = site.worker.superseded(site.h.as_ref(), &other).await;
        assert_eq!(by.unwrap(), None, "{what}");
        site.worker.quiesce();
        site.worker.drained().await;
    }
}

/// Two units at one head are one round of the author, and a debugger replaces nobody.
#[tokio::test(start_paused = true)]
async fn only_an_authors_ask_at_another_head_ends_a_build() {
    for (head, set) in [
        (HEAD.to_owned(), (|_| {}) as fn(&mut Value)),
        (other_head(), debugger),
    ] {
        let site = Site::of_authors(1).await;
        let control = "doc.builder.control.host-a";
        let draining = json!({"state":"draining"});
        site.h.doc_create(control, draining).await.unwrap();
        site.take(&ask(OLD, HEAD, |_| {})).await;
        site.take(&ask(NEW, &head, set)).await;
        for id in [OLD, NEW] {
            assert_eq!(site.saved(id).await["status"], "queued");
            assert!(!site.worker.active.lock().unwrap()[id].is_cancelled());
        }
        site.worker.quiesce();
        site.worker.drained().await;
    }
}

/// The ID is the asker's choice, and its clock can stand still or go back.
#[tokio::test(start_paused = true)]
async fn the_hubs_order_of_the_first_asks_decides_whatever_their_ids_say() {
    for (old, new) in [
        ("20261218-163500-ffffff", "20261218-163500-000000"),
        ("20261218-163500-000000", "20261218-163500-ffffff"),
        ("20261218-170000-4c2a19", "20261218-163500-4c2a20"),
    ] {
        let (site, busy) = Site::of_authors_busy().await;
        let h = site.h.as_ref();
        site.take(&ask_at(1, old, &other_head(), |_| {})).await;
        site.take(&ask_at(2, new, HEAD, |_| {})).await;
        let row = site.ended(old).await;
        assert_eq!(row["reason"], superseded::reason(new), "{row}");
        // Sent again after the hub had forgotten it, the older ask has a later place.
        for id in [old, new, old] {
            let head = if id == old { other_head() } else { HEAD.into() };
            assert!(site.take(&ask_at(9, id, &head, |_| {})).await.repeated);
        }
        let again = again(old, "operator");
        let refused = site.worker.request(site.h.clone(), &again).await;
        assert_eq!(refused.unwrap_err().to_string(), superseded::reason(new));
        let row = site.saved(new).await;
        assert_eq!(row["status"], "queued", "{row}");
        assert_eq!(site.worker.superseded(h, &row).await.unwrap(), None);
        drop(busy);
        assert_eq!(site.ended(new).await["status"], "pass");
        site.worker.drained().await;
    }
}

/// A retry keeps the order of its ask, and ends for a newer one as the first build would.
#[tokio::test(start_paused = true)]
async fn a_retry_is_as_old_as_its_ask() {
    let (site, _busy) = Site::of_authors_busy().await;
    let h = site.h.as_ref();
    let mut old = site.row(&ask(OLD, &other_head(), |_| {})).await;
    old["status"] = "not-run".into();
    old["published"] = true.into();
    h.doc_create(&key(OLD), old.clone()).await.unwrap();
    let reply = site.take(&again(OLD, "coordinator")).await;
    let retry = reply.value.unwrap()["id"].as_str().unwrap().to_owned();
    assert_eq!(site.saved(&retry).await["asked_order"], old["asked_order"]);
    site.take(&ask(NEW, HEAD, |_| {})).await;
    site.replaced(&retry).await;
    assert_eq!(site.saved(NEW).await["status"], "queued");
    site.worker.quiesce();
    site.worker.drained().await;
}

/// The peer that passed the older ask on had it before the newer one was asked.
#[tokio::test(start_paused = true)]
async fn a_passed_copy_has_the_place_of_its_original() {
    let (site, _busy) = Site::of_authors_busy().await;
    site.first_place(OLD, 1).await;
    site.take(&ask(NEW, HEAD, |_| {})).await;
    site.take(&ask_at(7, OLD, &other_head(), |_| {})).await;
    site.replaced(OLD).await;
    assert_eq!(site.saved(NEW).await["status"], "queued");
    site.worker.quiesce();
    site.worker.drained().await;
}

/// The newer ask is refused, as another build holds its ID. Its record is there for a moment.
#[tokio::test(start_paused = true)]
async fn an_ask_that_does_not_get_its_id_ends_nothing() {
    let (site, _busy) = Site::of_authors_busy().await;
    let h = site.h.as_ref();
    site.take(&ask(OLD, &other_head(), |_| {})).await;
    let other = json!({"replaces":null,"again_of":null,"ask":"another"});
    assert!(ids::hold(h, NEW, &other).await.unwrap());
    site.worker.slots.asked().await;
    // The submission looks at who holds the ID once its record is there.
    let wrote = site.memory.gate(&format!("get:doc.builder.reserved.{NEW}"));
    let new = ask(NEW, HEAD, |_| {});
    let refused = site.worker.request(site.h.clone(), &new);
    let look = async {
        wrote.reached().await;
        assert_eq!(site.saved(NEW).await["status"], "queued");
        site.worker.stop_superseded(h).await.unwrap();
        let old = site.saved(OLD).await;
        assert_eq!(site.worker.superseded(h, &old).await.unwrap(), None);
        wrote.open();
    };
    let (refused, ()) = tokio::join!(refused, look);
    assert!(refused.unwrap_err().is::<IdTaken>());
    assert!(!site.worker.active.lock().unwrap()[OLD].is_cancelled());
    assert_eq!(site.saved(OLD).await["status"], "queued");
    site.worker.quiesce();
    site.worker.drained().await;
}

/// The builder before this one took the newer ask, and the older one was still on its way.
#[tokio::test(start_paused = true)]
async fn a_delayed_older_ask_does_not_end_a_newer_build_from_before_the_upgrade() {
    for known in [true, false] {
        let (site, _busy) = Site::of_authors_busy().await;
        site.first_place(OLD, 1).await;
        if known {
            site.first_place(NEW, 2).await;
        }
        site.left_before(&ask(NEW, HEAD, |_| {})).await;
        site.worker.reconcile_runs(site.h.clone()).await.unwrap();
        // The passed copy has a later place than either.
        site.take(&ask_at(7, OLD, &other_head(), |_| {})).await;
        if known {
            site.replaced(OLD).await;
        } else {
            // Nothing tells which is newer, so neither ends the other.
            let old = site.saved(OLD).await;
            assert_eq!(old["status"], "queued", "{old}");
            let by = site.worker.superseded(site.h.as_ref(), &old).await;
            assert_eq!(by.unwrap(), None);
        }
        let new = site.saved(NEW).await;
        assert_eq!(new["status"], "queued", "{new}");
        assert!(!site.worker.active.lock().unwrap()[NEW].is_cancelled());
        site.worker.quiesce();
        site.worker.drained().await;
    }
}

#[tokio::test(start_paused = true)]
async fn an_older_build_from_before_the_upgrade_ends_and_so_does_its_retry() {
    let (site, _busy) = Site::of_authors_busy().await;
    let h = site.h.as_ref();
    site.first_place(OLD, 1).await;
    site.left_before(&ask(OLD, &other_head(), |_| {})).await;
    // A retry that the former builder made of it.
    let mut retry = site.saved(OLD).await;
    retry["id"] = OTHER.into();
    h.doc_create(&key(OTHER), retry).await.unwrap();
    site.worker.reconcile_runs(site.h.clone()).await.unwrap();
    site.take(&ask(NEW, HEAD, |_| {})).await;
    site.replaced(OLD).await;
    site.replaced(OTHER).await;
    assert_eq!(site.saved(NEW).await["status"], "queued");
    site.worker.quiesce();
    site.worker.drained().await;
}

/// Somebody wanted the ID of the newer build, and stopped before it saw that build.
#[tokio::test(start_paused = true)]
async fn a_stranded_reservation_does_not_hide_the_newer_build() {
    for status in ["queued", "pass"] {
        let (site, _busy) = Site::of_authors_busy().await;
        let h = site.h.as_ref();
        let mut new = site.row(&ask(NEW, HEAD, |_| {})).await;
        new["status"] = status.into();
        new["published"] = (status == "pass").into();
        h.doc_create(&key(NEW), new).await.unwrap();
        let note = format!("doc.builder.reserved.{NEW}");
        let other = json!({"replaces":null,"again_of":null,"ask":"another"});
        let wanted = json!({"for":other,"held":false});
        h.doc_create(&note, wanted).await.unwrap();
        site.take(&ask(OLD, &other_head(), |_| {})).await;
        site.replaced(OLD).await;
        let again = again(OLD, "operator");
        let refused = site.worker.request(site.h.clone(), &again).await;
        assert_eq!(refused.unwrap_err().to_string(), superseded::reason(NEW));
        assert!(h.doc_get(&note).await.unwrap().is_none());
        // The one that wanted it goes on, and finds the ID taken.
        assert!(!ids::hold(h, NEW, &other).await.unwrap());
        assert_eq!(site.saved(NEW).await["status"], status);
        site.worker.drained().await;
    }
}

impl Site {
    /// The builder of host-a, which packs what has landed.
    pub(super) async fn of_landings() -> Self {
        let mut site = Self::new(LINT).await;
        site.memory.unit("builder", "builder", true);
        site.h = Arc::new(site.memory.connect("builder.host-a"));
        {
            let mut tree = site.script.tree.lock().unwrap();
            tree.busy = 1;
            let place = crate::lane::FIRST_POOL_TREE + 1;
            tree.checkout["key"] = format!("host-a=hgl-ai={place}").into();
        }
        site
    }

    pub(super) fn packaging(&self, id: &str, seq: u64) -> Value {
        let mut r = self.ask(id);
        r["asked"]["request"]["body"]["purpose"] = "artifact".into();
        r["purpose"] = "artifact".into();
        r["landing"] = 12.into();
        r["landing_seq"] = seq.into();
        r
    }

    /// Run [`FIRST`] until its steps have passed and it frees its checkout.
    async fn whole(&self) -> mpsc::Sender<()> {
        let old = self.packaging(FIRST, 1);
        let start = async {
            self.worker.submit(self.h.clone(), old).await.unwrap();
        };
        let go = self.hold_phase(&self.script.free, FIRST, start).await;
        assert_eq!(self.saved(FIRST).await["phase"], "cleanup");
        go
    }

    fn cancel(&self) -> Cancel {
        self.worker.active.lock().unwrap()[FIRST].clone()
    }
}

/// hgl-ai#8362.
#[tokio::test(start_paused = true)]
async fn a_package_that_is_whole_outlasts_the_stop_for_a_newer_landing() {
    for replaced in [true, false] {
        let site = Site::of_landings().await;
        let h = site.h.as_ref();
        let go = site.whole().await;
        if replaced {
            let new = site.packaging(SECOND, 2);
            h.doc_create(&key(SECOND), new).await.unwrap();
            site.worker.stop_superseded(h).await.unwrap();
        } else {
            site.cancel().cancel();
        }
        assert!(site.cancel().is_cancelled());
        go.send(()).unwrap();
        let row = site.ended(FIRST).await;
        if replaced {
            assert_eq!(row["status"], "pass", "{row}");
            assert!(row["package_present"].is_boolean(), "{row}");
            assert!(row["superseded_by"].is_null(), "{row}");
        } else {
            assert_eq!(row["status"], "not-run", "{row}");
        }
        site.worker.quiesce();
        site.worker.drained().await;
    }
}

/// The next builder asked for the end. Its wish says no more why once the build has stopped,
/// and the newer build has no record that counts.
#[tokio::test(start_paused = true)]
async fn a_builder_that_hands_over_keeps_why_it_stopped_a_build() {
    for whole in [true, false] {
        let site = Site::of_landings().await;
        let h = site.h.as_ref();
        let (up, _step) = site.hold_step();
        let go = if whole {
            site.script.run.lock().unwrap().take();
            Some(site.whole().await)
        } else {
            let old = site.packaging(FIRST, 1);
            site.worker.submit(site.h.clone(), old).await.unwrap();
            up.await.unwrap();
            None
        };
        let freeing = (!whole).then(|| {
            let (started, up) = oneshot::channel();
            let (go, resume) = mpsc::channel::<()>();
            *site.script.free.lock().unwrap() = Some(Box::new(move || {
                let _ = started.send(());
                let _ = resume.recv();
            }));
            (up, go)
        });
        let wishes = async {
            let (stopped, seen) = oneshot::channel();
            let stopped = Mutex::new(Some(stopped));
            let _hook = site.cancel().hook(move || {
                let _ = stopped.lock().unwrap().take().unwrap().send(());
            });
            site.worker.ask_end(h, FIRST, Some(SECOND)).await.unwrap();
            seen.await.unwrap();
            let go = match (go, freeing) {
                (Some(go), _) => go,
                (None, Some((up, go))) => {
                    up.await.unwrap();
                    go
                }
                (None, None) => unreachable!("one of them is held"),
            };
            let plain = json!({"id":FIRST});
            owner::replace(h, &handover::end_doc(FIRST), plain)
                .await
                .unwrap();
            go.send(()).unwrap();
            site.ended(FIRST).await
        };
        let (row, ()) = tokio::join!(wishes, site.worker.finish_held(h));
        if whole {
            assert_eq!(row["status"], "pass", "{row}");
            assert!(row["package_present"].is_boolean(), "{row}");
        } else {
            assert_eq!(row["status"], "not-run", "{row}");
            assert_eq!(row["reason"], landing::replaced_reason(SECOND), "{row}");
            assert_eq!(row["superseded_by"], SECOND, "{row}");
        }
    }
}

/// hgl-ai#8800 (2): a running landed packaging build superseded across a restart,
/// crashed draining process (with `doc.builder.end.<id>`), or recovery error still records
/// `superseded_by` so task cleanup does not wedge forever.
#[tokio::test(start_paused = true)]
async fn a_running_landed_build_superseded_across_restart_or_error_unblocks_cleanup() {
    for mode in ["restart", "wish", "error"] {
        let site = Site::of_landings().await;
        let h = site.h.as_ref();
        had_place(h, "host-a", "hgl-ai", 12).await;

        let mut old = site.packaging(FIRST, 1);
        old["status"] = "running".into();
        let claim = json!({
            "asked": old["asked"],
            "landing": 12,
            "submission": old,
        });
        h.doc_create(&format!("{CLAIMS}{FIRST}"), claim)
            .await
            .unwrap();
        h.doc_create(&key(FIRST), old).await.unwrap();

        let mut landed = ended_with(h, 9, json!([FIRST])).await;
        landed["repo"] = "hgl-ai".into();
        landed["issue"] = 12.into();
        let landing = landing::landing(h, "hgl-ai", 12);
        h.doc_create(&landing, landed).await.unwrap();

        if mode == "wish" {
            // Successor wrote `doc.builder.end.<FIRST>` with `by` before the draining process
            // crashed; SECOND is not even pending any more.
            site.worker.ask_end(h, FIRST, Some(SECOND)).await.unwrap();
        } else {
            let new = site.packaging(SECOND, 2);
            h.doc_create(&key(SECOND), new).await.unwrap();
        }

        if mode == "error" {
            let err = anyhow::anyhow!("preparation failed");
            site.worker.recover(h, FIRST, Some(&err)).await.unwrap();
            site.worker.look_at_landings(h).await;
        } else {
            site.worker.reconcile_runs(site.h.clone()).await.unwrap();
        }

        let row = site.saved(FIRST).await;
        assert_eq!(row["status"], "not-run", "{mode}: {row}");
        assert_eq!(row["superseded_by"], SECOND, "{mode}: {row}");
        assert_eq!(
            row["reason"],
            landing::replaced_reason(SECOND),
            "{mode}: {row}"
        );
        assert!(row["not_run_cause"].is_null(), "{mode}: {row}");

        let landing_doc = h.doc_get(&landing).await.unwrap().unwrap().value;
        assert_eq!(landing_doc["done"], true, "{mode}: {landing_doc}");
        assert_eq!(
            site.script.tree.lock().unwrap().removed,
            [PLACE],
            "{mode}: checkout must be removed"
        );
        site.worker.quiesce();
        site.worker.drained().await;
    }
}
