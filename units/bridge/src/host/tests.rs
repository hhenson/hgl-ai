//! A scripted `tree list`, the memory hub and scripted time: no program starts
//! and no disk is measured.
use super::*;
use kit::{
    Clock,
    testing::player::{PLAYED_HOST, Player},
};

type Answer = oneshot::Sender<Result<Said, Fault>>;

/// Each listing waits for its answer.
struct Play {
    /// Those with the sizes.
    asks: mpsc::UnboundedSender<Answer>,
    /// Those without. None: each says at once that there are no trees. One that nobody
    /// receives fails, as with a tree from before the option.
    quick: Option<mpsc::UnboundedSender<Answer>>,
    free: Mutex<Option<u64>>,
    /// The volume does not answer.
    stuck: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl Look for Play {
    async fn list(&self, words: &[&str]) -> Result<Said, Fault> {
        let (answer, said) = oneshot::channel();
        if words == LIST {
            self.asks.send(answer).unwrap();
        } else {
            assert_eq!(words, ["list", "--local", "--no-size", "--json"]);
            let Some(quick) = &self.quick else {
                let result = json!([]);
                return Ok(Said { exit: 0, result });
            };
            let _ = quick.send(answer);
        }
        said.await.unwrap_or(Err("was killed".into()))
    }

    async fn free(&self, work: &Path) -> Option<u64> {
        assert_eq!(work, Path::new("/work"));
        if self.stuck.load(std::sync::atomic::Ordering::Relaxed) {
            return std::future::pending().await;
        }
        *self.free.lock().unwrap()
    }
}

struct T {
    p: Player,
    dir: tempfile::TempDir,
    tuning: tuning::Shown,
    play: Arc<Play>,
    asked: mpsc::UnboundedReceiver<Answer>,
    /// Next size-listing request already received by [`Self::asks_after`].
    pending_asked: Option<Answer>,
    /// The listings without the sizes.
    quick: mpsc::UnboundedReceiver<Answer>,
    room: Room,
    first: oneshot::Receiver<Vec<Value>>,
}

fn scripted_room(
    bus: &Bus,
    dir: &Path,
    tuning: &tuning::Shown,
    first: oneshot::Sender<Vec<Value>>,
    quick: Option<mpsc::UnboundedSender<Answer>>,
) -> (Room, Arc<Play>, mpsc::UnboundedReceiver<Answer>) {
    let file = dir.join("host.toml");
    std::fs::write(&file, "[tree]\nwork_root = '/work'\n").unwrap();
    let (asks, asked) = mpsc::unbounded_channel();
    let play = Arc::new(Play {
        asks,
        quick,
        free: Mutex::new(Some(41_999_999_999)),
        stuck: Default::default(),
    });
    let host = bus.host().unwrap();
    let room = Room::of(bus, host, Some(file), tuning, play.clone(), first);
    (room, play, asked)
}

impl T {
    /// The listing without the sizes is over at once.
    fn new() -> Self {
        Self::of(false)
    }

    /// `held`: that listing waits for its answer too.
    fn of(held: bool) -> Self {
        let paths = [PathBuf::from("../../contracts")];
        let p = Player::new(&paths).unwrap();
        let bus = Bus {
            hub: p.connect(&p.identity("bridge")),
            contracts: Arc::new(Mutex::new(Contracts::open(&paths).unwrap())),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
        let dir = tempfile::tempdir().unwrap();
        let tuning = tuning::Shown::default();
        let (first, listed) = oneshot::channel();
        let (asks, quick) = mpsc::unbounded_channel();
        let asks = held.then_some(asks);
        let (room, play, asked) = scripted_room(&bus, dir.path(), &tuning, first, asks);
        Self {
            p,
            dir,
            tuning,
            play,
            asked,
            pending_asked: None,
            quick,
            room,
            first: listed,
        }
    }

    async fn answer(&mut self, exit: i32, result: Value) {
        let answer = match self.pending_asked.take() {
            Some(answer) => answer,
            None => self.asked.recv().await.unwrap(),
        };
        let _ = answer.send(Ok(Said { exit, result }));
    }

    async fn answer_quick(&mut self, exit: i32, result: Value) {
        let answer = self.quick.recv().await.unwrap();
        let _ = answer.send(Ok(Said { exit, result }));
    }

    async fn wait_progress(&self, pred: impl Fn(&Progress) -> bool) {
        let mut progress = self.room.progress();
        let _ = progress.wait_for(pred).await.unwrap();
    }

    async fn wait_sizes_sleep(&self, seconds: i64) {
        let target = self.p.clock.now() + chrono::Duration::seconds(seconds);
        self.wait_progress(|p| p.sizes_wait == Some(target)).await;
    }

    async fn wait_quick_sleep(&self, seconds: i64) {
        let target = self.p.clock.now() + chrono::Duration::seconds(seconds);
        self.wait_progress(|p| p.quick_wait == Some(target)).await;
    }

    async fn wait_quick_done(&self) {
        self.wait_progress(|p| p.quick_done).await;
    }

    /// No listing is asked for until `seconds` from now, and then one is.
    async fn asks_after(&mut self, seconds: i64) {
        assert!(self.pending_asked.is_none());
        self.wait_sizes_sleep(seconds).await;
        assert!(self.asked.try_recv().is_err(), "a listing is asked for");
        self.advance(seconds - 1);
        assert!(self.asked.try_recv().is_err(), "a listing is asked for");
        self.advance(1);
        self.pending_asked = Some(self.asked.recv().await.expect("no listing is asked for"));
    }

    fn advance(&self, seconds: i64) {
        self.p.clock.advance(chrono::Duration::seconds(seconds));
    }

    fn events(&self) -> Vec<Message> {
        let stored = self.p.hub.stored().into_iter();
        let of = stored.filter(|s| s.subject == "evt.bridge.host");
        of.map(|s| s.decode().unwrap()).collect()
    }

    async fn wait_events(&self, count: usize) -> Vec<Message> {
        self.p
            .hub
            .until(|hub| {
                hub.stored()
                    .iter()
                    .filter(|s| s.subject == "evt.bridge.host")
                    .count()
                    >= count
            })
            .await;
        self.events()
    }

    async fn wait_shows(&self, level: &str, what: &str) {
        let mut changes = self.room.changes();
        loop {
            changes.borrow_and_update();
            let line = self.room.check().line();
            if line.starts_with(level) && line.contains(what) {
                return;
            }
            changes.changed().await.unwrap();
        }
    }

    fn shows(&self, level: &str, what: &str) {
        let line = self.room.check().line();
        assert!(line.starts_with(level) && line.contains(what), "{line}");
    }
}

/// Keep the reporter blocked on its first volume measurement through the bind.
pub(crate) async fn with_stalled_volume(bus: &Bus, bind: impl Future<Output = ()>) {
    let dir = tempfile::tempdir().unwrap();
    let tuning = tuning::Shown::default();
    let (first, listed) = oneshot::channel();
    // So the users come from the listing with the sizes, just before the volume is asked.
    let (none, _) = mpsc::unbounded_channel();
    let (_room, play, mut asked) = scripted_room(bus, dir.path(), &tuning, first, Some(none));
    play.stuck.store(true, std::sync::atomic::Ordering::Relaxed);
    let answer = asked.recv().await.unwrap();
    let _ = answer.send(Ok(Said {
        exit: 0,
        result: json!([]),
    }));
    listed.await.unwrap();
    // test-sleeps: exception: guard a bind that waits on the stalled volume.
    tokio::time::timeout(std::time::Duration::from_secs(5), bind)
        .await
        .expect("takeover waited for the host report");
}

/// A row as `tree list` has it, with what the event leaves out.
fn row(key: &str, kind: &str, more: Value) -> Value {
    let mut row = json!({"host":PLAYED_HOST,"key":format!("{PLAYED_HOST}={key}"),"kind":kind,
        "path":format!("/work/{key}"),"branch":null,"created_at":"20261218T160000Z","age_secs":60});
    let row_of = row.as_object_mut().unwrap();
    row_of.extend(more.as_object().unwrap().clone());
    row
}

fn listing() -> Value {
    let task = json!({"repo":"demo","issue":12});
    let user = json!({"kind":"build","build":"20261219-090500-ab12cd"});
    json!([
        row(
            "demo",
            "main",
            json!({"repo":"demo","size_bytes":4_200,"build_bytes":1_900})
        ),
        row(
            "demo=12",
            "task",
            json!({"task":task,"review":false,"size_bytes":912,"build_bytes":null})
        ),
        row(
            "demo=12=gate",
            "gate",
            json!({"task":task,"review":true,"user":user,"size_bytes":470,"build_bytes":231})
        ),
    ])
}

/// As `--no-size` has it.
fn unsized_listing() -> Value {
    let mut rows = listing();
    for row in rows.as_array_mut().unwrap() {
        let row = row.as_object_mut().unwrap();
        row.remove("size_bytes");
        row.remove("build_bytes");
    }
    rows
}

#[tokio::test(start_paused = true)]
async fn the_event_has_the_free_room_and_each_tree_without_its_path() {
    let mut t = T::new();
    t.shows("ok", "nothing yet");
    t.answer(0, listing()).await;
    let task = json!({"repo":"demo","issue":12});
    let key = |key: &str| format!("{PLAYED_HOST}={key}");
    let expected = json!({"host":PLAYED_HOST,"work_root_free_gb":41,"free_measured":true,"trees":[
        {"key":key("demo"),"kind":"main","repo":"demo","size_bytes":4_200,"build_bytes":1_900},
        {"key":key("demo=12"),"kind":"task","task":task,"review":false,
            "size_bytes":912,"build_bytes":null},
        {"key":key("demo=12=gate"),"kind":"gate","task":task,"review":true,
            "user":{"kind":"build","build":"20261219-090500-ab12cd"},
            "size_bytes":470,"build_bytes":231}]});
    let events = t.wait_events(1).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].body, expected);
    let at = utc_stamp(t.p.clock.now());
    t.wait_shows(
        "ok",
        &format!("last published: {at}, with the sizes of {at}"),
    )
    .await;

    // Room that is not known is 0, and says so. A host can have no trees.
    *t.play.free.lock().unwrap() = None;
    t.asks_after(600).await;
    t.answer(0, json!([])).await;
    let expected =
        json!({"host":PLAYED_HOST,"work_root_free_gb":0,"free_measured":false,"trees":[]});
    assert_eq!(t.wait_events(2).await[1].body, expected);
    t.wait_shows("warn", "free room of the work root is not known")
        .await;
}

#[tokio::test(start_paused = true)]
async fn a_failed_listing_publishes_nothing_and_the_next_beat_tries_again() {
    let mut t = T::new();
    t.answer(0, listing()).await;
    t.wait_events(1).await;
    let first = utc_stamp(t.p.clock.now());
    let mut foreign = listing();
    foreign[1]["host"] = json!("elsewhere");
    let mut pathless = listing();
    pathless[1].as_object_mut().unwrap().remove("path");
    let failed = json!({"code":"tree","error":"private words"});
    let mut wait = 600;
    for (exit, result, why) in [
        (1, failed, "tree list failed: tree"),
        (2, Value::Null, "tree list failed with exit 2"),
        (0, Value::Null, "invalid answer"),
        (0, pathless, "invalid answer"),
        (0, foreign, "of another host"),
    ] {
        t.asks_after(wait).await;
        t.answer(exit, result).await;
        t.wait_shows("warn", why).await;
        t.shows("warn", &format!("last published: {first}"));
        assert!(!t.room.check().line().contains("private"));
        assert_eq!(t.events().len(), 1, "{why}");
        wait = 30;
    }
    t.asks_after(30).await;
    t.answer(0, listing()).await;
    assert_eq!(t.wait_events(2).await.len(), 2);
    t.wait_shows("ok", "last published").await;
    t.asks_after(600).await;
}

#[tokio::test(start_paused = true)]
async fn a_listing_that_does_not_end_is_the_only_one_and_health_says_so() {
    let mut t = T::new();
    let answer = t.asked.recv().await.unwrap();
    let since = utc_stamp(t.p.clock.now());
    t.advance(599);
    assert!(t.asked.try_recv().is_err(), "a listing is asked for");
    t.shows("ok", "nothing yet");
    t.advance(1);
    t.wait_shows("warn", &format!("tree list runs since {since}"))
        .await;
    t.advance(6000);
    assert!(t.asked.try_recv().is_err(), "a listing is asked for");
    assert!(t.events().is_empty());
    let result = listing();
    let _ = answer.send(Ok(Said { exit: 0, result }));
    assert_eq!(t.wait_events(1).await.len(), 1);
    // The sizes are as old as the start of their listing.
    let at = utc_stamp(t.p.clock.now());
    t.wait_shows(
        "ok",
        &format!("last published: {at}, with the sizes of {since}"),
    )
    .await;
    // The next is as long after its end as any.
    t.asks_after(600).await;
}

#[tokio::test(start_paused = true)]
async fn an_event_that_the_hub_did_not_confirm_goes_again_without_a_new_listing() {
    let mut t = T::new();
    t.p.hub.cut("evt.bridge.host", 0);
    t.answer(0, listing()).await;
    t.wait_shows("warn", "not confirmed").await;
    t.wait_sizes_sleep(30).await;
    assert!(t.events().is_empty());
    assert!(t.asked.try_recv().is_err(), "a listing is asked for");
    t.advance(30);
    assert_eq!(t.wait_events(1).await.len(), 1);
    t.wait_shows("ok", "last published").await;
    assert!(t.asked.try_recv().is_err(), "a listing is asked for");
}

/// As an older `tree` gives them: the event's contract needs the figure.
#[tokio::test(start_paused = true)]
async fn an_event_that_the_contract_refuses_waits_for_the_next_interval() {
    let mut t = T::new();
    let mut old = listing();
    old[1].as_object_mut().unwrap().remove("build_bytes");
    t.answer(0, old).await;
    t.wait_shows("warn", "not published: invalid evt.bridge.host.v1")
        .await;
    assert!(t.events().is_empty());
    t.asks_after(600).await;
}

#[tokio::test(start_paused = true)]
async fn the_interval_and_the_work_root_are_taken_without_a_restart() {
    let mut t = T::new();
    t.answer(0, listing()).await;
    t.wait_events(1).await;
    t.wait_sizes_sleep(600).await;
    let tuning = Tuning {
        host_every_s: 5,
        ..Default::default()
    };
    t.tuning.set(tuning, None);
    t.asks_after(5).await;
    t.answer(0, listing()).await;
    t.wait_events(2).await;
    t.wait_sizes_sleep(5).await;

    let file = t.dir.path().join("host.toml");
    std::fs::write(&file, "[tree]\nhost = 'one'\n").unwrap();
    t.advance(5);
    t.wait_shows("warn", "no [tree] work_root").await;
    assert!(t.asked.try_recv().is_err(), "a listing is asked for");
    std::fs::write(&file, "[tree]\nwork_root = '/work'\n").unwrap();
    t.asks_after(5).await;
}

fn turn(role: &str) -> Value {
    json!({"kind":"turn","turn":format!("20261219T102500Z-host-a-{role}-demo-12-1-3"),
        "seat":{"kind":"worker","role":role,"repo":"demo","issue":12}})
}

/// The bridge ends by it the claims of turns that do not run (hgl-ai#5032), those of the
/// readers too, whose trees have no row (hgl-ai#8167). A tree from before `--no-size` tells
/// them in the listing with the sizes.
#[tokio::test(start_paused = true)]
async fn the_first_listing_that_is_good_is_handed_on_with_its_users() {
    let build = json!({"kind":"build","build":"20261219-090500-ab12cd"});
    for writer in [None, Some(turn("impl"))] {
        let mut t = T::of(true);
        t.answer_quick(2, Value::Null).await;
        t.wait_shows(
            "warn",
            "who has the trees is not known: tree list failed with exit 2",
        )
        .await;
        t.answer(2, Value::Null).await;
        t.wait_shows(
            "warn",
            "who has the trees is not known: tree list failed with exit 2; tree list failed with \
             exit 2",
        )
        .await;
        assert!(t.first.try_recv().is_err());
        t.asks_after(30).await;
        let mut rows = listing();
        rows[1]["reads"] = json!([
            {"path":"/work/reader-one","user":turn("review")},
            {"path":"/work/reader-two"},
            {"path":"/work/reader-three","user":turn("review-final")},
        ]);
        if let Some(writer) = &writer {
            rows[1]["user"] = writer.clone();
        }
        t.answer(0, rows).await;
        let row = |key: &str, user| json!({"key":format!("{PLAYED_HOST}={key}"),"user":user});
        let task = writer.iter().cloned();
        let task = task.chain([turn("review"), turn("review-final")]);
        let mut expected: Vec<_> = task.map(|user| row("demo=12", user)).collect();
        expected.push(row("demo=12=gate", build.clone()));
        assert_eq!((&mut t.first).await.unwrap(), expected);
        // The event has neither the readers nor their paths.
        let event = t.wait_events(1).await[0].body.clone();
        assert_eq!(event["trees"][1].get("user"), writer.as_ref());
        assert!(event["trees"][1].get("reads").is_none());
        assert!(!event.to_string().contains("/work/"), "{event}");
    }
}

/// As an older tree gives them, or where no reader has a tree of its own.
#[tokio::test(start_paused = true)]
async fn a_listing_without_readers_hands_on_the_users_of_its_rows() {
    let mut t = T::of(true);
    t.answer_quick(0, unsized_listing()).await;
    let gate = &listing()[2];
    let expected = vec![json!({"key":gate["key"],"user":gate["user"]})];
    assert_eq!(t.first.await.unwrap(), expected);
}

#[tokio::test(start_paused = true)]
async fn a_volume_that_does_not_answer_keeps_no_listing_back() {
    let mut t = T::of(true);
    t.answer_quick(2, Value::Null).await;
    t.play
        .stuck
        .store(true, std::sync::atomic::Ordering::Relaxed);
    t.answer(0, listing()).await;
    assert_eq!((&mut t.first).await.unwrap().len(), 1, "the gate's user");
    assert!(t.events().is_empty());
}

/// hgl-ai#8586: on a host with many trees the walk for the sizes takes minutes, and a tree
/// that a turn cut short still has lets no other turn start.
#[tokio::test(start_paused = true)]
async fn the_users_of_the_trees_do_not_wait_for_the_sizes() {
    let mut t = T::of(true);
    let quick = t.quick.recv().await.unwrap();
    assert!(
        t.asked.try_recv().is_err(),
        "size listing started before quick"
    );
    // Where it fails the sizes are measured, and it is asked again beside them.
    let _ = quick.send(Ok(Said {
        exit: 1,
        result: json!({"code":"tree","error":"gone"}),
    }));
    t.wait_shows("warn", "tree list failed: tree").await;
    let sizes = t.asked.recv().await.expect("the listing with the sizes");
    t.wait_quick_sleep(30).await;
    t.advance(29);
    assert!(
        t.quick.try_recv().is_err(),
        "asked again before the next beat"
    );
    t.advance(1);
    t.answer_quick(0, unsized_listing()).await;
    assert_eq!((&mut t.first).await.unwrap().len(), 1, "the gate's user");
    t.wait_shows("ok", "nothing yet").await;
    t.wait_quick_done().await;
    assert!(t.events().is_empty());

    // It has told all that it is for. The event has the sizes.
    t.advance(60);
    assert!(
        t.quick.try_recv().is_err(),
        "asked again after a good answer"
    );
    let result = listing();
    let _ = sizes.send(Ok(Said { exit: 0, result }));
    let events = t.wait_events(1).await;
    assert_eq!(events[0].body["trees"][1]["size_bytes"], 912);
}

#[tokio::test(start_paused = true)]
async fn health_names_a_listing_without_sizes_that_does_not_end() {
    let mut t = T::of(true);
    let since = utc_stamp(t.p.clock.now());
    let quick = t.quick.recv().await.unwrap();
    assert!(
        t.asked.try_recv().is_err(),
        "size listing started before quick"
    );
    t.advance(600);
    t.wait_shows("warn", &format!("tree list runs since {since}"))
        .await;
    let _ = quick.send(Ok(Said {
        exit: 0,
        result: unsized_listing(),
    }));
    t.wait_shows("ok", "nothing yet").await;
    let _sizes = t.asked.recv().await.expect("no listing with the sizes");
}

/// Each listing has a fault of its own, and the way to look at it.
#[tokio::test(start_paused = true)]
async fn a_good_answer_on_the_users_hides_no_listing_of_the_sizes_that_does_not_end() {
    let mut t = T::of(true);
    t.answer_quick(2, Value::Null).await;
    let since = utc_stamp(t.p.clock.now());
    let sizes = t.asked.recv().await.expect("the listing with the sizes");
    // The second try, which takes longer than the first listing with the sizes may.
    t.advance(30);
    let quick = t.quick.recv().await.unwrap();
    t.advance(570);
    t.wait_shows(
        "warn",
        &format!("; tree list runs since {since}; last published: nothing yet"),
    )
    .await;
    let both = [
        "who has the trees is not known: tree list failed with exit 2".to_owned(),
        format!("; tree list runs since {since}; last published: nothing yet"),
        "`hgl-ai tree list --local --no-size --json` and `hgl-ai tree list --local --json`".into(),
    ];
    both.iter().for_each(|what| t.shows("warn", what));
    let _ = quick.send(Ok(Said {
        exit: 0,
        result: unsized_listing(),
    }));
    t.wait_shows("warn", "run `hgl-ai tree list --local --json` as")
        .await;
    t.shows("warn", &format!("tree list runs since {since}"));
    assert!(!t.room.check().line().contains("who has the trees"));
    let result = listing();
    let _ = sizes.send(Ok(Said { exit: 0, result }));
    t.wait_shows("ok", "last published").await;
}
