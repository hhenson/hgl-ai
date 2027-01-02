//! hgl-ai#8069: an author's own build goes to a host with room, and its next one to the host
//! that has compiled the change before, while the wait there is short.
use super::absent::{later, patience, rescuer};
use super::away::{holds, stop};
use super::newer::{NEW, of_author};
use super::ready_placement::{
    accept, answer, answer_by, enable, installs, look, offer, pairs, setup,
};
use super::*;
use crate::service::{accepted::is_unplaced, authors::no_place, ready::For};
use crate::waits::Waits;

const THIRD_HOST: &str = "host-c";
const HOSTS: [&str; 3] = [LINUX, MAC, THIRD_HOST];

/// An author's ask on host-a that names no platform.
fn open(id: &str, head: &str) -> Message {
    let mut ask = of_author(id, head);
    for k in ["platform", "arch"] {
        ask.body.as_object_mut().unwrap().remove(k);
    }
    ask
}

/// The TEST slots for the repository that are in force, by host. Each of `workers` has its own.
async fn slots(memory: &MemoryHub, workers: &[&Worker], hosts: &[(&str, u32)]) {
    for (host, n) in hosts {
        limits(memory, workers, host, &json!({"test_slots":n})).await;
    }
}

/// Put the limits `set` in force for the repository at `host`, as its builder tells it. Each of
/// `workers` has its own.
pub(super) async fn limits(memory: &MemoryHub, workers: &[&Worker], host: &str, set: &Value) {
    let h = memory.connect(&format!("builder.{host}"));
    let name = format!("doc.builder.resources.{host}");
    let shown = h.doc_get(&name).await.unwrap();
    let mut shown = shown.map_or(json!({"host":host,"owner":0}), |d| d.value);
    let (mut told, mut section) = (json!({}), json!({}));
    for (figure, value) in set.as_object().unwrap() {
        told[figure] = json!({"demo":value});
        section[figure] = json!({host:{"demo":value}});
    }
    shown["in_force"]["set"] = told;
    owner::replace(&h, &name, shown).await.unwrap();
    for worker in workers.iter().filter(|w| w.lane.cfg.host == host) {
        let of = |figure: &str| {
            let n = set[figure].as_u64().map(|n| ("demo".to_owned(), n as u32));
            n.into_iter().collect()
        };
        let ranks = rank::Order::default();
        let (tests, named) = (of("test_slots"), of("author_step_slots"));
        (worker.slots).configure(worker.slots.limit(), tests, named, ranks);
        let (rules, _) = crate::operating::Rules::parse(&section, host).unwrap();
        worker.lane.operating.set(rules);
    }
}

/// Take the one place of `worker`, so that no build of a test begins.
async fn busy(worker: &Worker) -> queue::Hold {
    let hold = worker.slots.acquire().await.unwrap();
    assert_eq!(worker.slots.available_permits(), 0);
    hold
}

/// Each site knows all the others, and has two TEST slots.
async fn fleet_of_three(memory: &MemoryHub) -> (Vec<Site>, Vec<queue::Hold>) {
    let (mut sites, mut holds) = (Vec::new(), Vec::new());
    for host in HOSTS {
        let mut site = Site::new(memory, host).await;
        let mut cfg = site.worker.lane.cfg.clone();
        for peer in HOSTS.into_iter().filter(|peer| *peer != host) {
            let of = match peer == LINUX {
                true => json!({"platform":"linux","arch":"x86_64"}),
                false => json!({"platform":"macos","arch":"aarch64"}),
            };
            cfg.peers
                .insert(peer.into(), serde_json::from_value(of).unwrap());
        }
        let mut lane = Lane::for_shell(cfg).await.unwrap();
        lane.exec = site.worker.lane.exec.clone();
        lane.arch = site.worker.lane.arch.clone();
        site.worker = Worker::new(lane);
        enable(&site);
        site.worker.admit();
        holds.push(busy(&site.worker).await);
        slots(memory, &[&site.worker], &[(host, 2)]).await;
        sites.push(site);
    }
    (sites, holds)
}

/// The coordinator, which takes the candidate with the least work for its places.
async fn rank(memory: &MemoryHub) -> Message {
    let pressure = |pair: &Value| {
        let of = |work: &Value| {
            let count = |k: &str| work[k].as_u64().unwrap();
            (count("used") + count("waiting") + 1) * 1000 / count("slots")
        };
        of(&pair["build"]).max(of(&pair["test"]))
    };
    answer_by(memory, |m| {
        let pairs = m.body["candidates"].as_array().unwrap();
        let best = pairs.iter().min_by_key(|pair| pressure(pair)).unwrap();
        json!({"host":best["host"],"reason":"ranked"})
    })
    .await
}

/// Build `ask`, and give its host, why, and the hosts that the coordinator was asked about.
async fn build(
    memory: &MemoryHub,
    sites: &[Site],
    ask: &Message,
) -> (String, String, Option<Vec<String>>) {
    let a = &sites[0];
    let id = accept(a, ask).await.unwrap();
    let mut asked = None;
    {
        let choose = look(a, &id);
        tokio::pin!(choose);
        tokio::select! {
            done = &mut choose => { done.unwrap(); }
            m = rank(memory) => {
                let pairs = m.body["candidates"].as_array().unwrap().iter();
                let mut hosts: Vec<_> =
                    pairs.map(|p| p["host"].as_str().unwrap().to_owned()).collect();
                hosts.sort_unstable();
                asked = Some(hosts);
                choose.await.unwrap();
            }
        }
    }
    for site in &sites[1..] {
        look(site, &id).await.unwrap();
    }
    let doc = get(a.h.as_ref(), &id).await.unwrap();
    let mut row = doc.value;
    assert!(!is_unplaced(&row), "{row}");
    assert!(row["ready_placement"].is_null(), "that is a Ready's: {row}");
    let errors = Contracts::built()
        .unwrap()
        .check_value("doc.builder.build.v2", &row);
    assert!(errors.is_empty(), "{errors:?}");
    let text = |v: &Value| v.as_str().unwrap().to_owned();
    let got = (text(&row["host"]), text(&row["author_placement"]), asked);
    row["status"] = "pass".into();
    row["wall_ms"] = 240_000.into();
    row["published"] = true.into();
    owner::replace(a.h.as_ref(), &key(&id), row).await.unwrap();
    got
}

/// Of each host, how many builds and tests wait. None: it has room for both.
async fn queues(memory: &MemoryHub, clock: &ScriptedClock, waiting: [u32; 3]) {
    clock.advance(chrono::Duration::minutes(10));
    for (host, waiting) in HOSTS.into_iter().zip(waiting) {
        offer(memory, host, json!(["demo"]), waiting).await;
    }
}

#[tokio::test(start_paused = true)]
async fn an_author_who_asks_five_times_gets_room_and_then_the_compiled_files() {
    let (memory, clock) = setup();
    let (sites, _busy) = fleet_of_three(&memory).await;
    let ask = |n: u64| {
        let mut ask = open(&format!("20261218-16{n:02}00-4c2a19"), &format!("{n:040x}"));
        ask.env.id = format!("ask-{n}");
        ask.place = hgl_ai_kit::Place::new("REQ", n);
        ask
    };
    let all = || Some(HOSTS.map(String::from).to_vec());

    // The author's own host has the longest queue.
    queues(&memory, &clock, [8, 3, 0]).await;
    let (host, why, asked) = build(&memory, &sites, &ask(1)).await;
    assert_eq!((host.as_str(), asked), (THIRD_HOST, all()));
    assert_eq!(why, "ranked");

    // Two have to end before it starts, on four places with four minutes each.
    queues(&memory, &clock, [8, 0, 1]).await;
    let (host, why, asked) = build(&memory, &sites, &ask(2)).await;
    assert_eq!((host.as_str(), asked), (THIRD_HOST, None));
    assert!(
        why.contains("expected wait 120s of at most 300s, build 4/4 used and 1 waiting"),
        "{why}"
    );

    // Nine have to, which takes longer than to compile afresh.
    queues(&memory, &clock, [8, 0, 8]).await;
    let (host, _, asked) = build(&memory, &sites, &ask(3)).await;
    assert_eq!((host.as_str(), asked), (MAC, all()));

    // The last host comes first, also before an older one with more room.
    queues(&memory, &clock, [8, 1, 0]).await;
    let (host, _, asked) = build(&memory, &sites, &ask(4)).await;
    assert_eq!((host.as_str(), asked), (MAC, None));

    // A named platform limits the hosts, whatever waits there.
    queues(&memory, &clock, [8, 0, 0]).await;
    let mut linux = ask(5);
    linux.body["platform"] = "linux".into();
    let (host, _, asked) = build(&memory, &sites, &linux).await;
    assert_eq!((host.as_str(), asked), (LINUX, Some(vec![LINUX.into()])));
}

#[tokio::test(start_paused = true)]
async fn the_wait_for_which_an_author_keeps_the_compiled_files_is_a_live_setting() {
    for (seconds, warm) in [(119, false), (120, true)] {
        let (memory, clock) = setup();
        let (sites, _busy) = fleet_of_three(&memory).await;
        queues(&memory, &clock, [8, 3, 0]).await;
        let first = open(FIRST, &"a".repeat(40));
        assert_eq!(build(&memory, &sites, &first).await.0, THIRD_HOST);
        sites[0].worker.lane.cfg.waits.set(Waits {
            ready_placement: true,
            warm_wait: std::time::Duration::from_secs(seconds),
            ..Waits::default()
        });
        queues(&memory, &clock, [8, 0, 1]).await;
        let mut next = open(NEW, &"b".repeat(40));
        next.env.id = "next".into();
        let (host, _, asked) = build(&memory, &sites, &next).await;
        assert_eq!(host == THIRD_HOST, warm, "{seconds}");
        assert_eq!(asked.is_none(), warm, "{seconds}");
    }
}

/// A named host, the switch and a unit that no host knows leave the author's host as it was.
#[tokio::test(start_paused = true)]
async fn what_is_not_placed_by_room_keeps_its_former_way() {
    let (memory, _) = setup();
    let a = Site::new(&memory, LINUX).await;
    slots(&memory, &[&a.worker], &[(LINUX, 1), (MAC, 1)]).await;
    offer(&memory, LINUX, json!(["demo"]), 8).await;
    offer(&memory, MAC, json!(["demo"]), 0).await;
    let h = a.h.as_ref();
    let former = async |ask: &Message| {
        let accepted = a.worker.accept_ready(h, ask, None).await.unwrap();
        assert!(accepted.is_none());
        a.worker.route(h, ask).await.unwrap()
    };
    let ask = open(FIRST, &"a".repeat(40));
    assert_eq!(former(&ask).await.as_deref(), Some(LINUX));
    enable(&a);
    assert_eq!(a.worker.route(h, &ask).await.unwrap(), None);
    for (k, v) in [
        ("host", LINUX.to_owned()),
        ("tree", format!("{LINUX}=demo=12=test")),
    ] {
        let mut named = ask.clone();
        named.body[k] = v.into();
        assert_eq!(former(&named).await.as_deref(), Some(LINUX), "{k}");
    }
    // Only the author's own builds: a debugger works beside its tree.
    let mut debugger = ask.clone();
    debugger.env.role = Some("debugger".into());
    assert_eq!(former(&debugger).await.as_deref(), Some(LINUX));
    let mut new = ask.clone();
    new.body["unit"] = "new".into();
    assert_eq!(former(&new).await.as_deref(), Some(LINUX));
}

/// Without a TEST slot an author's build would never start.
#[tokio::test(start_paused = true)]
async fn a_host_counts_by_its_test_slots() {
    let (memory, _) = setup();
    let a = Site::new(&memory, LINUX).await;
    enable(&a);
    offer(&memory, LINUX, json!(["demo"]), 0).await;
    offer(&memory, MAC, json!(["demo"]), 0).await;
    let (h, ask) = (a.h.as_ref(), open(FIRST, &"a".repeat(40)));
    let found = async || pairs(&a, &ask, For::Ask).await;
    // A builder can refuse what the rules say, and keep what it had.
    let rules = memory.connect("rules");
    let asked = json!({"builder":{"test_slots":{LINUX:{"demo":1},MAC:{"demo":1}}}});
    rules.doc_create("doc.rules.rules", asked).await.unwrap();
    assert!(found().await.is_empty());
    // It waits at the author's host as before.
    let host = a.worker.route(h, &ask).await.unwrap();
    assert_eq!(host.as_deref(), Some(LINUX));
    slots(&memory, &[&a.worker], &[(LINUX, 0), (MAC, 1)]).await;
    assert_eq!(found().await, [MAC]);
    // The host itself goes by its own, whatever it has told.
    let b = Site::new(&memory, MAC).await;
    offer(&memory, MAC, json!(["demo"]), 0).await;
    let verified = async || {
        let (h, request) = (b.h.as_ref(), ask.to_json());
        let pair = b
            .worker
            .verify_ready(h, &request, &Value::Null, For::Ask, None);
        pair.await.is_ok()
    };
    assert!(!verified().await);
    slots(&memory, &[&b.worker], &[(MAC, 1)]).await;
    assert!(verified().await);

    for (id, status) in [(SECOND, "running"), (THIRD, "queued")] {
        let other = open(id, &"b".repeat(40)).to_json();
        let mut row = a.worker.initial(h, id, json!({"request":other}));
        row["host"] = MAC.into();
        row["status"] = status.into();
        h.doc_create(&key(id), row).await.unwrap();
    }
    let candidates = async |ask: &Message| {
        let request = ask.to_json();
        let found = a
            .worker
            .candidates(h, &request, &Value::Null, For::Ask, None);
        found.await.unwrap()
    };
    let full = json!({"slots":1,"used":1,"waiting":1});
    assert_eq!(candidates(&ask).await[0]["build"], full);
    // They take nothing from a Ready.
    let ready = super::ready_placement::either();
    for pair in candidates(&ready).await {
        assert_eq!(pair["build"], json!({"slots":4,"used":0,"waiting":0}));
    }
}

/// hgl-ai#8509: the limits of each host for the steps that an author names.
#[tokio::test(start_paused = true)]
async fn a_host_counts_by_what_an_author_may_name_there() {
    let (memory, _) = setup();
    let a = Site::new(&memory, LINUX).await;
    enable(&a);
    offer(&memory, LINUX, json!(["demo"]), 0).await;
    offer(&memory, MAC, json!(["demo"]), 0).await;
    slots(&memory, &[&a.worker], &[(LINUX, 2), (MAC, 2)]).await;
    let h = a.h.as_ref();
    let mut ask = open(FIRST, &"a".repeat(40));
    ask.body["worktree_trigger"] = "manual".into();
    let mut plain = ask.clone();
    plain.body["worktree_trigger"] = Value::Null;
    let mac = async |name: &str, value: Value| {
        let doc = format!("doc.builder.resources.{MAC}");
        let hub = memory.connect(&format!("builder.{MAC}"));
        let mut shown = hub.doc_get(&doc).await.unwrap().unwrap().value;
        shown["in_force"]["set"][name] = json!({"demo":value});
        owner::replace(&hub, &doc, shown).await.unwrap();
    };
    let both = [LINUX, MAC];
    let found = async |ask: &Message| pairs(&a, ask, For::Ask).await;
    assert_eq!(found(&ask).await, both);

    mac("author_step_slots", json!(0)).await;
    assert_eq!(found(&ask).await, [LINUX]);
    assert_eq!(found(&plain).await, both);
    mac("author_step_slots", json!(1)).await;
    assert_eq!(found(&ask).await, both);

    mac("author_steps", json!(["fmt"])).await;
    assert_eq!(found(&ask).await, [LINUX]);
    assert_eq!(found(&plain).await, both);
    // One that allows it counts also where it is draining or starts none now: the ask waits.
    a.control("draining").await;
    assert_eq!(found(&ask).await, [LINUX]);
    a.control("active").await;
    let slots = |n| {
        let (tests, named) = ([("demo".into(), 2)], [("demo".into(), n)]);
        let ranks = rank::Order::default();
        let limit = a.worker.slots.limit();
        (a.worker.slots).configure(limit, tests.into(), named.into(), ranks);
    };
    slots(0);
    assert_eq!(found(&ask).await, [LINUX]);
    // A draining one that starts it comes before an active one that does not.
    mac("author_steps", Value::Null).await;
    let control = async |state: &str| {
        let hub = memory.connect(&format!("builder.{MAC}"));
        let name = format!("doc.builder.control.{MAC}");
        owner::replace(&hub, &name, json!({"state":state}))
            .await
            .unwrap();
    };
    control("draining").await;
    assert_eq!(found(&ask).await, [MAC]);
    control("active").await;
    // With none that starts it, an accepted build still gets a host.
    mac("author_step_slots", json!(0)).await;
    assert_eq!(found(&ask).await, both);
    mac("author_step_slots", json!(1)).await;
    assert_eq!(found(&ask).await, [MAC]);
    slots(2);
    mac("author_steps", json!(["fmt"])).await;
    // No host allows it: the ask is refused, and no record is made.
    let section = json!({"author_steps":{LINUX:{"demo":[]}}});
    let (rules, _) = crate::operating::Rules::parse(&section, LINUX).unwrap();
    a.worker.lane.operating.set(rules);
    let refused = a.worker.accept_ready(h, &ask, None).await;
    let why = refused.err().unwrap().to_string();
    assert!(why.contains("may not name step lint"), "{why}");
    assert!(h.doc_get(&key(FIRST)).await.unwrap().is_none());
    // What was accepted before a change of the rules still gets a host.
    assert_eq!(found(&ask).await, both);
}

#[tokio::test(start_paused = true)]
async fn a_newer_ask_ends_one_that_has_no_host_yet() {
    let (memory, _) = setup();
    let a = Site::new(&memory, LINUX).await;
    enable(&a);
    a.worker.admit();
    let _busy = busy(&a.worker).await;
    slots(&memory, &[&a.worker], &[(LINUX, 1), (MAC, 1)]).await;
    offer(&memory, LINUX, json!(["demo"]), 0).await;
    let old = open(FIRST, &"a".repeat(40));
    accept(&a, &old).await.unwrap();
    let mut new = open(NEW, &"b".repeat(40));
    new.env.id = "next".into();
    accept(&a, &new).await.unwrap();
    assert!(look(&a, FIRST).await.unwrap());
    let row = get(a.h.as_ref(), FIRST).await.unwrap().value;
    assert_eq!(row["status"], "not-run", "{row}");
    assert_eq!(row["reason"], superseded::reason(NEW), "{row}");
    assert_eq!(row["superseded_by"], NEW, "{row}");
    assert_eq!(row["published"], true, "{row}");
    // The newer one goes on.
    let (got, _) = tokio::join!(look(&a, NEW), answer(&memory, LINUX));
    assert!(got.unwrap());
    let row = get(a.h.as_ref(), NEW).await.unwrap().value;
    assert_eq!(row["status"], "queued", "{row}");
}

/// The kit gives a request again if its answer was lost. A retry keeps the place of the ask.
#[tokio::test(start_paused = true)]
async fn an_accepted_build_and_its_retry_are_each_made_once() {
    let (memory, _) = setup();
    let a = Site::new(&memory, LINUX).await;
    enable(&a);
    a.worker.admit();
    slots(&memory, &[&a.worker], &[(LINUX, 1), (MAC, 1)]).await;
    offer(&memory, LINUX, json!(["demo"]), 0).await;
    let ask = open(FIRST, &"a".repeat(40));
    for repeated in [false, true] {
        let reply = a.worker.request(a.h.clone(), &ask).await.unwrap();
        assert_eq!(reply.repeated, repeated);
    }
    let doc = get(a.h.as_ref(), FIRST).await.unwrap();
    let mut row = doc.value;
    let order = row["asked_order"].clone();
    assert!(order.is_object(), "{row}");
    row["status"] = "not-run".into();
    row["published"] = true.into();
    owner::replace(a.h.as_ref(), &key(FIRST), row)
        .await
        .unwrap();
    let mut again = ask.clone();
    again.env.kind = "req.builder.again".into();
    again.env.id = "again".into();
    again.body = json!({"id":FIRST});
    let id = accept(&a, &again).await.unwrap();
    again.env.time += chrono::Duration::hours(1);
    assert_eq!(accept(&a, &again).await.unwrap(), id);
    let next = get(a.h.as_ref(), &id).await.unwrap().value;
    assert!(is_unplaced(&next), "{next}");
    assert_eq!(next["asked_order"], order);
    assert_eq!(a.h.doc_keys(PREFIX).await.unwrap().len(), 2);
}

/// [`open`] of a seat that a note can go to.
fn of_a_seat(id: &str, head: &str) -> Message {
    let ask = open(id, head);
    let mut m = ask.to_json();
    m["env"].as_object_mut().unwrap().remove("seat");
    let issue = m["env"]["about"]["issue"].clone();
    m["env"]["seat_parts"] = json!({"kind":"worker","role":"impl","repo":"demo","issue":issue});
    Message::decode(m.to_string().as_bytes(), ask.place).unwrap()
}

/// The coordinator asks again for [`FIRST`], which `ask` made.
fn by_coordinator(ask: &Message) -> Message {
    let mut again = ask.clone();
    again.env.kind = "req.builder.again".into();
    again.env.id = "again".into();
    again.env.sender = "coordinator".into();
    again.body = json!({"id":FIRST});
    again
}

/// host-a, which accepts the builds of authors. `wait`: `waits.author_wait`.
async fn with_deadline(memory: &MemoryHub, wait: std::time::Duration) -> Site {
    let a = Site::new(memory, LINUX).await;
    a.worker.lane.cfg.waits.set(Waits {
        ready_placement: true,
        author_wait: wait,
        ..Waits::default()
    });
    a.worker.admit();
    slots(memory, &[&a.worker], &[(LINUX, 1), (MAC, 1)]).await;
    offer(memory, LINUX, json!(["demo"]), 0).await;
    a
}

/// How many notes went to the author of the build `id`.
fn notes(memory: &MemoryHub, id: &str) -> usize {
    let stored = memory.stored().into_iter().map(|m| m.decode().unwrap());
    stored
        .filter(|m| m.env.kind == "note.build" && m.body["id"] == id)
        .count()
}

async fn end(site: &Site, id: &str) -> Value {
    let body = json!({"way":"end","item":{"id":id},"reason":"hand in"});
    let ov = serde_json::from_value(body.clone()).unwrap();
    let ended = site.worker.way(site.h.clone(), &message(&body), &ov).await;
    ended.unwrap().after.unwrap()
}

/// The author's build [`FIRST`] ended without a result. The coordinator has asked for it again,
/// and [`THIRD`], with this `status`, is of the same ask. Gives the ask and the retry's ID.
async fn retried_beside(a: &Site, status: &str) -> (Message, String) {
    let h = a.h.as_ref();
    let ask = of_a_seat(FIRST, &"a".repeat(40));
    assert_eq!(accept(a, &ask).await.unwrap(), FIRST);
    let mut row = get(h, FIRST).await.unwrap().value;
    row["status"] = "not-run".into();
    row["published"] = true.into();
    owner::replace(h, &key(FIRST), row.clone()).await.unwrap();
    let id = accept(a, &by_coordinator(&ask)).await.unwrap();
    let retry = get(h, &id).await.unwrap().value;
    assert_eq!(retry["automatic_retry"], true);
    row["id"] = THIRD.into();
    row["status"] = status.into();
    row.as_object_mut().unwrap().remove("placing");
    h.doc_create(&key(THIRD), row).await.unwrap();
    (ask, id)
}

/// The coordinator's own retry owes no answer that another build of the ask gives.
#[tokio::test(start_paused = true)]
async fn an_overdue_retry_leaves_the_answer_to_another_build() {
    let wait = std::time::Duration::from_secs(1200);
    for (by_operator, other, owes) in [
        (false, "pass", false),
        (false, "not-run", true),
        (true, "pass", false),
        (true, "queued", false),
        (true, "not-run", true),
    ] {
        let (memory, clock) = setup();
        let a = with_deadline(&memory, wait).await;
        let h = a.h.as_ref();
        let (_, id) = retried_beside(&a, "queued").await;
        clock.advance(chrono::Duration::seconds(1200));
        assert!(!look(&a, &id).await.unwrap());
        assert!(is_unplaced(&get(h, &id).await.unwrap().value));

        let mut row = get(h, THIRD).await.unwrap().value;
        row["status"] = other.into();
        owner::replace(h, &key(THIRD), row).await.unwrap();
        if by_operator {
            end(&a, &id).await;
        } else {
            assert!(look(&a, &id).await.unwrap());
        }
        let ended = get(h, &id).await.unwrap().value;
        assert_eq!(ended["status"], "not-run", "{ended}");
        assert_eq!(ended["note_owed"] == true, owes, "{other}: {ended}");
        assert_eq!(notes(&memory, &id), usize::from(owes), "{other}");
    }
}

/// hgl-ai#8629, hgl-ai#8792: ending another host's pending build takes the record; telling of
/// an end that another host already wrote keeps its recorded `host` in both record and note.
#[tokio::test(start_paused = true)]
async fn whoever_tells_of_an_end_has_the_record() {
    let wait = std::time::Duration::from_secs(1200);
    for case in ["retired", "no place", "left untold"] {
        let (memory, clock) = setup();
        let a = with_deadline(&memory, wait).await;
        let b = Site::new(&memory, MAC).await;
        b.worker.lane.cfg.waits.set(Waits {
            ready_placement: true,
            author_wait: wait,
            ..Waits::default()
        });
        let (h, ask) = (b.h.as_ref(), of_a_seat(FIRST, &"a".repeat(40)));
        let mut row = a
            .worker
            .initial(a.h.as_ref(), FIRST, json!({"request":ask.to_json()}));
        row["taking_tree"] = true.into();
        match case {
            "retired" => {
                a.h.doc_create(&key(FIRST), row).await.unwrap();
                let control = format!("doc.builder.control.{LINUX}");
                owner::replace(h, &control, json!({"state":"retired"}))
                    .await
                    .unwrap();
                clock.advance(holds());
                end(&b, FIRST).await;
            }
            "no place" => {
                assert_eq!(accept(&a, &ask).await.unwrap(), FIRST);
                clock.advance(chrono::Duration::seconds(1200));
                assert!(look(&b, FIRST).await.unwrap());
            }
            _ => {
                crate::service::authors::answer(a.h.as_ref(), &mut row, "no place");
                a.h.doc_create(&key(FIRST), row).await.unwrap();
                let (peer, _busy) = rescuer(&b).await;
                later(&clock, &b, patience()).await;
                absent::look(&peer, &b.h).await;
                stop(&peer).await;
            }
        }
        let row = get(h, FIRST).await.unwrap().value;
        assert_eq!(row["note_owed"], true, "{case}: {row}");
        let expected_host = if case == "left untold" { LINUX } else { MAC };
        assert_eq!(row["host"], expected_host, "{case}: {row}");
        if case != "left untold" {
            assert_eq!(row["away"], LINUX, "{case}: {row}");
            assert!(had(&row, LINUX), "{case}: {row}");
            assert!(row["taking_tree"].is_null(), "{case}: {row}");
        }
        assert_eq!(row["published"], true, "{case}: {row}");
        let stored = memory.stored().into_iter().map(|m| m.decode().unwrap());
        let told: Vec<_> = stored.filter(|m| m.env.kind == "note.build").collect();
        assert_eq!(told.len(), 1, "{case}");
        assert_eq!(told[0].env.id, format!("build-{FIRST}"), "{case}");
        assert_eq!(told[0].env.sender, format!("builder.{MAC}"), "{case}");
        assert_eq!(told[0].body["host"], expected_host, "{case}");
        // The same ask, given to the former builder again, is still this build.
        assert_eq!(accept(&a, &ask).await.unwrap(), FIRST, "{case}");
    }
}

/// The build [`FIRST`] of host-a, which has ended and owes its author a note that is not out.
/// The sign of host-a has run out.
async fn untold(memory: &MemoryHub, clock: &ScriptedClock) -> (Site, Site, Value) {
    let a = Site::new(memory, LINUX).await;
    let b = Site::new(memory, MAC).await;
    let ask = of_a_seat(FIRST, &"a".repeat(40));
    let mut row = a
        .worker
        .initial(a.h.as_ref(), FIRST, json!({"request":ask.to_json()}));
    crate::service::authors::answer(a.h.as_ref(), &mut row, "no place");
    a.h.doc_create(&key(FIRST), row.clone()).await.unwrap();
    clock.advance(holds());
    (a, b, row)
}

/// Do `tell` up to its next `point`, and no further: its builder dies there.
async fn dies_at(memory: &MemoryHub, point: &str, tell: impl Future) {
    let gate = memory.gate(point);
    tokio::select! {
        biased;
        () = gate.reached() => {}
        _ = tell => panic!("{point} was not reached"),
    }
}

/// The record and the sole note agree on `host`, the note comes from `sender`, and its ID
/// tells the state which build it is of (hgl-ai#8306).
async fn told_by(memory: &MemoryHub, host: &str, sender: &str, case: &str) {
    let hub = memory.connect("builder.host-b");
    let row = get(&hub, FIRST).await.unwrap().value;
    assert_eq!(row["host"], host, "{case}: {row}");
    assert_eq!(row["published"], true, "{case}: {row}");
    let stored = memory.stored().into_iter().map(|m| m.decode().unwrap());
    let told: Vec<_> = stored.filter(|m| m.env.kind == "note.build").collect();
    assert_eq!(told.len(), 1, "{case}");
    assert_eq!(told[0].env.id, format!("build-{FIRST}"), "{case}");
    assert_eq!(told[0].env.sender, format!("builder.{sender}"), "{case}");
    assert_eq!(told[0].body["host"], host, "{case}");
}

/// hgl-ai#8629: a builder that is gone may have told of the end, or not.
#[tokio::test(start_paused = true)]
async fn an_end_left_by_a_gone_builder_is_of_the_one_whose_note_is_out() {
    let mark = format!("put:{}", key(FIRST));
    for (case, sender) in [("note", LINUX), ("event", MAC), ("nothing", MAC)] {
        let (memory, clock) = setup();
        let (a, b, row) = untold(&memory, &clock).await;
        let tell = publish(a.h.as_ref(), &row, &a.worker.lane);
        match case {
            "note" => dies_at(&memory, &mark, tell).await,
            "event" => {
                let note = row["notify_parts"].clone();
                let seat: Seat = serde_json::from_value(note).unwrap();
                memory.cut(&format!("note.{}", seat.key().unwrap()), 0);
                tell.await.unwrap_err();
            }
            _ => drop(tell),
        }
        b.worker.publish_ended(b.h.as_ref(), FIRST).await.unwrap();
        told_by(&memory, LINUX, sender, case).await;
    }
}

/// hgl-ai#8792: A sends the event (or event and note) and dies; B sends (or replays) the note
/// and dies before updating the record. Whoever replays next leaves the record's host matching
/// the sole note's body, so readers do not reject the note.
#[tokio::test(start_paused = true)]
async fn both_builders_dying_during_publication_leave_note_and_record_aligned() {
    let mark = format!("put:{}", key(FIRST));
    for first_sent in ["event", "note"] {
        for retry_host in [MAC, THIRD_HOST] {
            let (memory, clock) = setup();
            let (a, b, row) = untold(&memory, &clock).await;
            let tell = publish(a.h.as_ref(), &row, &a.worker.lane);
            if first_sent == "event" {
                let note = row["notify_parts"].clone();
                let seat: Seat = serde_json::from_value(note).unwrap();
                memory.cut(&format!("note.{}", seat.key().unwrap()), 0);
                tell.await.unwrap_err();
            } else {
                dies_at(&memory, &mark, tell).await;
            }
            dies_at(&memory, &mark, b.worker.publish_ended(b.h.as_ref(), FIRST)).await;
            assert_eq!(notes(&memory, FIRST), 1, "{first_sent}/{retry_host}");
            if retry_host == MAC {
                b.worker.publish_ended(b.h.as_ref(), FIRST).await.unwrap();
            } else {
                let c = Site::new(&memory, THIRD_HOST).await;
                c.worker.publish_ended(c.h.as_ref(), FIRST).await.unwrap();
            }
            let case = format!("{first_sent}/{retry_host}");
            let want_sender = if first_sent == "note" { LINUX } else { MAC };
            told_by(&memory, LINUX, want_sender, &case).await;
        }
    }
}

/// The second builder dies too, before its note or after it. Its next start finishes
/// publication with the record's host unchanged.
#[tokio::test(start_paused = true)]
async fn a_builder_that_dies_as_it_tells_for_another_goes_on() {
    let mark = format!("put:{}", key(FIRST));
    for before_note in [true, false] {
        let (memory, clock) = setup();
        let (_a, b, row) = untold(&memory, &clock).await;
        if before_note {
            let seat: Seat = serde_json::from_value(row["notify_parts"].clone()).unwrap();
            memory.cut(&format!("note.{}", seat.key().unwrap()), 0);
            b.worker
                .try_publish_ended(b.h.as_ref(), FIRST)
                .await
                .unwrap_err();
            assert_eq!(notes(&memory, FIRST), 0);
        } else {
            dies_at(&memory, &mark, b.worker.publish_ended(b.h.as_ref(), FIRST)).await;
            assert_eq!(notes(&memory, FIRST), 1);
        }
        b.worker.publish_ended(b.h.as_ref(), FIRST).await.unwrap();
        told_by(&memory, LINUX, MAC, &format!("before_note={before_note}")).await;
    }
}

/// The former builder comes back while another one tells of its end, sends its note first,
/// and may even die before marking the record published: the record and note still agree.
#[tokio::test(start_paused = true)]
async fn the_first_note_settles_who_has_the_record() {
    let mark = format!("put:{}", key(FIRST));
    for owner_dies in [false, true] {
        let (memory, clock) = setup();
        let (a, b, row) = untold(&memory, &clock).await;
        let peer_send = memory.gate("publish:evt.builder.not_run");
        let peer_tells = b.worker.publish_ended(b.h.as_ref(), FIRST);
        let back = async {
            peer_send.reached().await;
            let tell = publish(a.h.as_ref(), &row, &a.worker.lane);
            if owner_dies {
                dies_at(&memory, &mark, tell).await;
            } else {
                tell.await.unwrap();
            }
            assert_eq!(notes(&memory, FIRST), 1);
            peer_send.open();
        };
        let (told, ()) = tokio::join!(peer_tells, back);
        told.unwrap();
        told_by(&memory, LINUX, LINUX, &format!("owner_dies={owner_dies}")).await;
    }
}

/// A builder that answers tells of its own end, so another one leaves it alone.
#[tokio::test(start_paused = true)]
async fn an_end_of_a_builder_that_answers_is_its_own_to_tell() {
    let (memory, clock) = setup();
    let (a, b, row) = untold(&memory, &clock).await;
    sign(a.h.as_ref(), LINUX).await;
    let left = b.worker.publish_ended(b.h.as_ref(), FIRST).await.unwrap();
    assert_eq!(left.value, row);
    assert_eq!(notes(&memory, FIRST), 0);
    later(&clock, &b, holds()).await;
    b.worker.publish_ended(b.h.as_ref(), FIRST).await.unwrap();
    told_by(&memory, LINUX, MAC, "gone").await;
}

/// The former builder goes on with an end whose record another one has: it neither sends a
/// note, which would keep the right one from the hub, nor marks the end as told.
#[tokio::test(start_paused = true)]
async fn a_former_builder_does_not_tell_of_an_end() {
    let (memory, clock) = setup();
    let (a, b, mut row) = untold(&memory, &clock).await;
    row["host"] = MAC.into();
    owner::replace(b.h.as_ref(), &key(FIRST), row.clone())
        .await
        .unwrap();
    publish(a.h.as_ref(), &row, &a.worker.lane).await.unwrap();
    let lost = a.worker.end_lost(a.h.as_ref(), FIRST).await.unwrap();
    assert_eq!(lost.unwrap().value, row);
    assert_eq!(notes(&memory, FIRST), 0);
    b.worker.publish_ended(b.h.as_ref(), FIRST).await.unwrap();
    told_by(&memory, MAC, MAC, "taken").await;
}

/// hgl-ai#8629: two retries with no event between them. Each owes its note, and that
/// of the last one counts, so the records have to tell which that is.
#[tokio::test(start_paused = true)]
async fn two_retries_before_the_next_event_have_an_order() {
    let wait = std::time::Duration::from_secs(1200);
    let (memory, clock) = setup();
    let a = with_deadline(&memory, wait).await;
    let h = a.h.as_ref();
    let (ask, _) = retried_beside(&a, "not-run").await;
    let mut ids = Vec::new();
    for (seq, sender) in [(101, "coordinator"), (102, "operator")] {
        let mut again = by_coordinator(&ask);
        again.env.id = format!("again-{sender}");
        again.env.sender = sender.into();
        again.place = hgl_ai_kit::Place::new("REQ", seq);
        ids.push(accept(&a, &again).await.unwrap());
    }
    end(&a, &ids[1]).await;
    clock.advance(chrono::Duration::seconds(1200));
    assert!(look(&a, &ids[0]).await.unwrap());
    let mut places = Vec::new();
    for id in &ids {
        let row = get(h, id).await.unwrap().value;
        assert_eq!(row["note_owed"], true, "{row}");
        assert_eq!(notes(&memory, id), 1);
        places.push(row["admitted"].clone());
    }
    for k in ["evt", "seen"] {
        assert_eq!(places[0][k], places[1][k], "{k}");
    }
    assert_eq!([&places[0]["req"], &places[1]["req"]], [101, 102]);
}

/// Without the setting the retry is placed, whatever became of the other build.
#[tokio::test(start_paused = true)]
async fn without_the_setting_a_retry_is_placed_beside_another_build() {
    for other in ["queued", "pass"] {
        let (memory, _) = setup();
        let a = with_deadline(&memory, std::time::Duration::ZERO).await;
        let _busy = busy(&a.worker).await;
        let h = a.h.as_ref();
        let (ask, id) = retried_beside(&a, other).await;
        let mut choose = std::pin::pin!(look(&a, &id));
        // A host that has compiled the change before is chosen without a question.
        let placed = tokio::select! {
            placed = &mut choose => placed,
            _ = answer(&memory, LINUX) => choose.await,
        };
        assert!(placed.unwrap());
        let row = get(h, &id).await.unwrap().value;
        assert_eq!(row["status"], "queued", "{row}");
        assert!(!is_unplaced(&row), "{row}");
        assert_eq!(row["asked"]["request"]["env"]["id"], json!(ask.env.id));
        a.worker.quiesce();
        a.worker.drained().await;
    }
}

/// The newer ask comes after the look for one, and before the end is written.
#[tokio::test(start_paused = true)]
async fn an_end_owes_no_note_once_a_newer_ask_is_there() {
    for by_operator in [true, false] {
        let (memory, clock) = setup();
        let a = with_deadline(&memory, std::time::Duration::from_secs(1200)).await;
        let h = a.h.as_ref();
        let old = of_a_seat(FIRST, &"a".repeat(40));
        assert_eq!(accept(&a, &old).await.unwrap(), FIRST);
        if !by_operator {
            clock.advance(chrono::Duration::seconds(1200));
            offer(&memory, LINUX, json!(["demo"]), 0).await;
        }
        let looked = memory.gate(&format!("get:{}", landing::landing(h, "demo", 12)));
        let newer = async {
            looked.reached().await;
            accept(&a, &of_a_seat(NEW, &"b".repeat(40))).await.unwrap();
            looked.open();
        };
        let ends = async {
            if by_operator {
                end(&a, FIRST).await;
            } else {
                assert!(!look(&a, FIRST).await.unwrap());
            }
        };
        tokio::join!(ends, newer);
        if !by_operator {
            assert!(look(&a, FIRST).await.unwrap());
        }
        let row = get(h, FIRST).await.unwrap().value;
        assert_eq!(row["superseded_by"], NEW, "{row}");
        assert_eq!(row["reason"], superseded::reason(NEW), "{row}");
        assert!(row["note_owed"].is_null(), "{row}");
        assert_eq!(notes(&memory, FIRST), 0);
    }
}

/// hgl-ai#8303: a build without a host ends with an answer as one in a queue does, and the
/// coordinator gets no other one for it.
#[tokio::test(start_paused = true)]
async fn an_accepted_build_without_a_host_ends_with_an_answer() {
    let wait = std::time::Duration::from_secs(1200);
    for (by_operator, set) in [(false, true), (true, true), (true, false)] {
        let (memory, clock) = setup();
        let a = with_deadline(&memory, if set { wait } else { Default::default() }).await;
        let ask = of_a_seat(FIRST, &"a".repeat(40));
        assert_eq!(accept(&a, &ask).await.unwrap(), FIRST);
        let reason = if by_operator {
            end(&a, FIRST).await;
            match set {
                true => "ended by the operator: hand in".to_owned(),
                false => "ended before a builder took it".to_owned(),
            }
        } else {
            clock.advance(chrono::Duration::seconds(1200));
            assert!(look(&a, FIRST).await.unwrap());
            no_place("any host", wait)
        };
        let row = get(a.h.as_ref(), FIRST).await.unwrap().value;
        assert_eq!(row["status"], "not-run", "{row}");
        assert_eq!(row["reason"], reason, "{row}");
        assert_eq!(row["not_run_cause"], "ended", "{row}");
        assert_eq!(row["note_owed"] == true, set, "{row}");
        assert_eq!(notes(&memory, FIRST), usize::from(set));

        offer(&memory, LINUX, json!(["demo"]), 0).await;
        let again = by_coordinator(&ask);
        let made = a.worker.request(a.h.clone(), &again).await;
        assert_eq!(made.is_err(), set, "{made:?}");
        if let Err(refused) = made {
            assert_eq!(refused.to_string(), reason);
        }
        let builds = a.h.doc_keys(PREFIX).await.unwrap().len();
        assert_eq!(builds, if set { 1 } else { 2 });
    }
}

/// The ask names no host, so it stays with none that is away, its author's neither.
#[tokio::test(start_paused = true)]
async fn a_placed_build_of_an_absent_host_gets_another_one() {
    let (memory, clock) = setup();
    let a = Site::new(&memory, LINUX).await;
    let b = Site::new(&memory, MAC).await;
    let (peer, _busy) = rescuer(&b).await;
    slots(&memory, &[&peer], &[(LINUX, 1), (MAC, 1)]).await;
    let ask = open(FIRST, &"a".repeat(40));
    let mut row = a
        .worker
        .initial(a.h.as_ref(), FIRST, json!({"request":ask.to_json()}));
    row["author_placement"] = "ranked".into();
    a.h.doc_create(&key(FIRST), row).await.unwrap();
    later(&clock, &b, patience()).await;
    offer(&memory, MAC, json!(["demo"]), 0).await;
    let (_, asked) = tokio::join!(absent::look(&peer, &b.h), answer(&memory, MAC));
    assert_eq!(asked.body["candidates"].as_array().unwrap().len(), 1);
    let row = get(b.h.as_ref(), FIRST).await.unwrap().value;
    assert_eq!(row["host"], MAC, "{row}");
    assert_eq!(row["author_placement"], "room for both queues");
    assert_eq!(row["moved"][0]["from"], LINUX);
    stop(&peer).await;
}

/// The author's own host could build it too, and has none of its files.
#[tokio::test(start_paused = true)]
async fn a_fresh_build_stays_on_the_host_that_was_chosen() {
    let (memory, _) = setup();
    let b = Site::new(&memory, MAC).await;
    let _busy = busy(&b.worker).await;
    slots(&memory, &[&b.worker], &[(LINUX, 1), (MAC, 1)]).await;
    offer(&memory, LINUX, json!(["demo"]), 0).await;
    offer(&memory, MAC, json!(["demo"]), 0).await;
    let (h, ask) = (b.h.as_ref(), open(FIRST, &"a".repeat(40)));
    let mut row = b.worker.initial(h, FIRST, json!({"request":ask.to_json()}));
    row["status"] = "pass".into();
    row["published"] = true.into();
    row["author_placement"] = "ranked".into();
    h.doc_create(&key(FIRST), row.clone()).await.unwrap();
    let mut fresh = placement::gate();
    fresh.env.kind = "req.builder.override".into();
    fresh.env.sender = "operator".into();
    fresh.body = json!({"way":"fresh","reason":"again","item":{"id":FIRST}});
    let made = b.worker.again(b.h.clone(), &fresh, &row, "fresh").await;
    let id = made.unwrap().value.unwrap()["id"].clone();
    let next = get(h, id.as_str().unwrap()).await.unwrap().value;
    assert_eq!(next["host"], MAC, "{next}");
    assert_eq!(next["replaces"], FIRST);
    assert!(next["author_placement"].is_string(), "{next}");
}

/// The checkout runs what a named step reads too, so the host needs the SDK for that.
#[tokio::test(start_paused = true)]
async fn a_named_step_brings_its_prerequisites_to_the_choice_of_a_host() {
    const BUILD: &str = "repo='demo'\nunit='demo'\n\
        [[step]]\nname='programs'\nrun='true'\nneeds=['sdk:maker']\nartifacts=['t.tar']\n\
        [[step]]\nname='lint'\nrun='true'\nneeds=['step:programs']\n";
    let (memory, _) = setup();
    let mut a = Site::new(&memory, LINUX).await;
    let mut cfg = a.worker.lane.cfg.clone();
    fs::write(cfg.installed_recipes("demo").join("demo"), BUILD).unwrap();
    cfg.peers.get_mut(MAC).unwrap().sdks.insert("maker".into());
    let mut lane = Lane::for_shell(cfg).await.unwrap();
    lane.exec = a.worker.lane.exec.clone();
    lane.arch = a.worker.lane.arch.clone();
    a.worker = Worker::new(lane);
    slots(&memory, &[&a.worker], &[(LINUX, 1), (MAC, 1)]).await;
    for host in [LINUX, MAC] {
        offer(&memory, host, json!(["demo"]), 0).await;
        installs(&memory, host, &json!({"demo":{"demo":BUILD}})).await;
    }
    let mut ask = open(FIRST, &"a".repeat(40));
    ask.body["worktree_trigger"] = "manual".into();
    assert_eq!(pairs(&a, &ask, For::Ask).await, [MAC]);
}

/// Of the builds of a task only those in its own checkout and output directory leave files
/// that the next one uses, and only such a build uses them.
#[tokio::test(start_paused = true)]
async fn a_copy_or_a_build_apart_makes_no_host_warm() {
    for (apart, k, v) in [
        (false, "", Value::Null),
        (true, "tree", format!("{THIRD_HOST}=demo=12=debug").into()),
        (true, "measurement", true.into()),
        (true, "cold", true.into()),
        (true, "replaces", FIRST.into()),
        (true, "gate_place", false.into()),
        (true, "probe", Value::Null),
    ] {
        let (memory, clock) = setup();
        let a = Site::new(&memory, LINUX).await;
        let h = a.h.as_ref();
        let row = |id: &str, host: &str, ask: &Message| {
            let mut row = a.worker.initial(h, id, json!({"request":ask.to_json()}));
            row["host"] = host.into();
            row["status"] = "pass".into();
            row
        };
        let plain = open(FIRST, &"a".repeat(40));
        let older = row(FIRST, MAC, &plain);
        h.doc_create(&key(FIRST), older).await.unwrap();
        clock.advance(chrono::Duration::minutes(1));
        let mut ask = open(SECOND, &"a".repeat(40));
        match k {
            "tree" | "measurement" | "cold" => ask.body[k] = v.clone(),
            "probe" => {
                ask.body["purpose"] = "custom".into();
                ask.body["head"] = "c".repeat(40).into();
            }
            _ => {}
        }
        let mut newer = row(SECOND, THIRD_HOST, &ask);
        if matches!(k, "replaces" | "gate_place") {
            newer[k] = v.clone();
        }
        h.doc_create(&key(SECOND), newer.clone()).await.unwrap();

        let room = json!({"slots":1,"used":0,"waiting":0});
        let pairs = [MAC, THIRD_HOST].map(|host| json!({"host":host,"build":room}));
        let next = row(THIRD, LINUX, &open(THIRD, &"b".repeat(40)));
        let choice = a.worker.warm(h, &next, &pairs).await.unwrap().unwrap();
        let want = if apart { MAC } else { THIRD_HOST };
        assert_eq!(choice["host"], want, "{k}");
        if matches!(k, "measurement" | "cold" | "replaces") {
            let none = a.worker.warm(h, &newer, &pairs).await.unwrap();
            assert!(none.is_none(), "{k}");
        }
    }
}

/// A task has one checkout on a host, so a free place there is not enough.
#[tokio::test(start_paused = true)]
async fn a_build_that_has_the_checkout_of_the_task_counts_as_a_wait() {
    // The same head, or an older one. The new ask ends that build only where the order of the
    // two is known, which a record from before builders kept it does not tell.
    let cases = [
        (true, true, 0, false),
        (true, true, 240, true),
        (false, true, 0, true),
        (false, false, 0, false),
        (false, false, 240, true),
    ];
    // With one TEST slot that build also has the only place, which a replaced one gives up.
    for (places, (same, ordered, seconds, warm)) in
        [1, 2].into_iter().flat_map(|n| cases.map(|case| (n, case)))
    {
        let (memory, clock) = setup();
        let (sites, _busy) = fleet_of_three(&memory).await;
        queues(&memory, &clock, [8, 3, 0]).await;
        let old = open(FIRST, &"a".repeat(40));
        assert_eq!(build(&memory, &sites, &old).await.0, THIRD_HOST);
        slots(&memory, &[&sites[2].worker], &[(THIRD_HOST, places)]).await;
        for site in &sites {
            site.worker.lane.cfg.waits.set(Waits {
                ready_placement: true,
                warm_wait: std::time::Duration::from_secs(seconds),
                ..Waits::default()
            });
        }
        queues(&memory, &clock, [8, 0, 0]).await;
        let (a, head) = (&sites[0], if same { "b" } else { "c" });
        let h = a.h.as_ref();
        let mut running = open(SECOND, &head.repeat(40));
        running.env.id = "running".into();
        let asked = json!({"request":running.to_json()});
        let mut row = a.worker.initial(h, SECOND, asked);
        a.worker.stamp(h, &mut row).await.unwrap();
        a.worker.note_order(h, &running, &mut row).await.unwrap();
        if !ordered {
            row.as_object_mut().unwrap().remove("asked_order");
        }
        row["host"] = THIRD_HOST.into();
        row["status"] = "running".into();
        h.doc_create(&key(SECOND), row).await.unwrap();

        let mut next = open(NEW, &"b".repeat(40));
        next.env.id = "next".into();
        let (host, _, asked) = build(&memory, &sites, &next).await;
        let case = format!("{places} {same} {ordered} {seconds}");
        assert_eq!(asked.is_none(), warm, "{case}");
        assert_eq!(host, if warm { THIRD_HOST } else { MAC }, "{case}");
    }
}

/// Without a pair, an author's build still avoids a 0-TEST-slot sibling while another
/// eligible host has TEST slots in force (live, away or refusing checkouts).
#[tokio::test(start_paused = true)]
async fn an_authors_build_does_not_hang_on_a_zero_slot_host_without_a_pair() {
    let (memory, _) = setup();
    let a = Site::new(&memory, LINUX).await;
    let b = Site::new(&memory, MAC).await;
    enable(&a);
    enable(&b);
    offer(&memory, LINUX, json!(["demo"]), 0).await;
    offer(&memory, MAC, json!(["demo"]), 0).await;
    slots(&memory, &[&a.worker, &b.worker], &[(LINUX, 0), (MAC, 4)]).await;
    let ask = open(FIRST, &"a".repeat(40));

    // A new unit not yet activated on main has no pair, yet routes to MAC with slots.
    let mut new_unit = ask.clone();
    new_unit.body["unit"] = "new".into();
    assert!(
        !a.worker
            .place_ready(a.h.as_ref(), &new_unit, &new_unit.to_json())
            .await
            .unwrap()
    );
    assert_eq!(
        a.worker
            .route(a.h.as_ref(), &new_unit)
            .await
            .unwrap()
            .as_deref(),
        Some(MAC)
    );
    let mut r = b
        .worker
        .initial(b.h.as_ref(), FIRST, json!({"request":new_unit.to_json()}));
    b.worker
        .admit_request(b.h.as_ref(), &new_unit, &mut r)
        .await
        .unwrap();
    assert!(pending(&r), "{r}");
    let mut wrong = a
        .worker
        .initial(a.h.as_ref(), FIRST, json!({"request":new_unit.to_json()}));
    assert!(
        a.worker
            .admit_request(a.h.as_ref(), &new_unit, &mut wrong)
            .await
            .is_err()
    );

    // While tester.host-b is restarting, has_pair is false, yet builder.host-b is up with slots.
    let t = memory.connect(&format!("tester.{MAC}"));
    let alive = format!("doc.tester.alive.{MAC}");
    let rev = t.doc_get(&alive).await.unwrap().unwrap().revision;
    t.doc_delete(&alive, rev).await.unwrap();
    assert!(
        !a.worker
            .has_pair(a.h.as_ref(), &ask.to_json(), For::Ask, None)
            .await
            .unwrap()
    );
    assert_eq!(
        a.worker.route(a.h.as_ref(), &ask).await.unwrap().as_deref(),
        Some(MAC)
    );
    let mut r = b
        .worker
        .initial(b.h.as_ref(), FIRST, json!({"request":ask.to_json()}));
    b.worker
        .admit_request(b.h.as_ref(), &ask, &mut r)
        .await
        .unwrap();
    assert!(pending(&r), "{r}");

    // While builder.host-b itself is away, do not trap the build on 0-slot LINUX.
    let away_to_mac = async || {
        assert_eq!(a.worker.route(a.h.as_ref(), &ask).await.unwrap(), None);
        let mut row = a
            .worker
            .initial(a.h.as_ref(), FIRST, json!({"request":ask.to_json()}));
        a.worker
            .admit_request(a.h.as_ref(), &ask, &mut row)
            .await
            .unwrap();
        assert_eq!(
            (&row["status"], &row["away"]),
            (&json!("not-run"), &json!(MAC)),
            "{row}"
        );
    };
    let b_hub = memory.connect(&format!("builder.{MAC}"));
    owner::replace(
        &b_hub,
        &format!("doc.builder.sign.{MAC}"),
        json!({"host":MAC,"owner":0,"holds_secs":0,"runs":false}),
    )
    .await
    .unwrap();
    away_to_mac().await;

    // During restart, B claims a new owner epoch before publishing its new resources row;
    // the old 4-slot row fails the epoch check, yet A must still not trap the build on 0 slots.
    owner::replace(&b_hub, &owner::owner_doc(MAC), json!({"epoch":1}))
        .await
        .unwrap();
    away_to_mac().await;

    // Once B's sign is live for epoch 1, before its new resources row is posted, route to B.
    owner::replace(
        &b_hub,
        &format!("doc.builder.sign.{MAC}"),
        json!({"host":MAC,"owner":1,"holds_secs":120,"runs":true}),
    )
    .await
    .unwrap();
    assert_eq!(
        a.worker.route(a.h.as_ref(), &ask).await.unwrap().as_deref(),
        Some(MAC)
    );
    let mut wrong = a
        .worker
        .initial(a.h.as_ref(), FIRST, json!({"request":ask.to_json()}));
    assert!(
        a.worker
            .admit_request(a.h.as_ref(), &ask, &mut wrong)
            .await
            .is_err()
    );
    let mut admitted_b = b
        .worker
        .initial(b.h.as_ref(), FIRST, json!({"request":ask.to_json()}));
    b.worker
        .admit_request(b.h.as_ref(), &ask, &mut admitted_b)
        .await
        .unwrap();
    assert!(pending(&admitted_b), "{admitted_b}");

    // Once B publishes confirmed 0 slots for epoch 1, both are confirmed 0 and A takes it.
    owner::replace(
        &b_hub,
        &format!("doc.builder.resources.{MAC}"),
        json!({"host":MAC,"owner":1,"in_force":{"figures":{"slots":4},"set":{"test_slots":{"demo":0}}},"used":0,"waiting":0}),
    )
    .await
    .unwrap();
    assert_eq!(
        a.worker.route(a.h.as_ref(), &ask).await.unwrap().as_deref(),
        Some(LINUX)
    );
}
/// hgl-ai#8850: when another host has a TEST slot, a 0/missing host is not chosen; when no
/// eligible host has one (missing key or 0), the build is refused at once and the seat hears it.
#[tokio::test(start_paused = true)]
async fn a_zero_or_missing_test_slot_avoids_the_host_or_refuses_at_once() {
    for (case, set_slots, detail) in [
        ("missing", json!({}), "is not set in the rules"),
        ("zero", json!({"test_slots":{"demo":0}}), "is 0"),
    ] {
        let (memory, _) = setup();
        let a = Site::new(&memory, LINUX).await;
        let b = Site::new(&memory, MAC).await;
        let b_hub = memory.connect(&format!("builder.{MAC}"));
        let a_hub = memory.connect(&format!("builder.{LINUX}"));

        // LINUX has missing/0, MAC has 1 -> MAC is chosen, not LINUX.
        let linux_slots = match set_slots["test_slots"]["demo"].as_u64() {
            Some(n) => BTreeMap::from([("demo".to_owned(), n as u32)]),
            None => BTreeMap::new(),
        };
        a.worker.slots.resize(4, linux_slots.clone());
        b.worker
            .slots
            .resize(4, BTreeMap::from([("demo".to_owned(), 1)]));
        owner::replace(
            &a_hub,
            &format!("doc.builder.resources.{LINUX}"),
            json!({"host":LINUX,"owner":0,"in_force":{"figures":{"slots":4},"set":set_slots},"used":0,"waiting":0}),
        )
        .await
        .unwrap();
        owner::replace(
            &b_hub,
            &format!("doc.builder.resources.{MAC}"),
            json!({"host":MAC,"owner":0,"in_force":{"figures":{"slots":4},"set":{"test_slots":{"demo":1}}},"used":0,"waiting":0}),
        )
        .await
        .unwrap();
        let mut ask = open(FIRST, &"a".repeat(40));
        ask.env.seat_parts = Some(
            serde_json::from_value(json!({"kind":"worker","role":"impl","repo":"demo","issue":12}))
                .unwrap(),
        );
        assert_eq!(
            a.worker.route(a.h.as_ref(), &ask).await.unwrap().as_deref(),
            Some(MAC),
            "{case}: another host has a place"
        );

        // Both hosts have missing/0 -> LINUX takes the ask and immediately ends it with a note.
        b.worker.slots.resize(4, linux_slots);
        owner::replace(
            &b_hub,
            &format!("doc.builder.resources.{MAC}"),
            json!({"host":MAC,"owner":0,"in_force":{"figures":{"slots":4},"set":set_slots},"used":0,"waiting":0}),
        )
        .await
        .unwrap();
        assert_eq!(
            a.worker.route(a.h.as_ref(), &ask).await.unwrap().as_deref(),
            Some(LINUX),
            "{case}"
        );
        a.worker.request(a.h.clone(), &ask).await.unwrap();
        let row = get(a.h.as_ref(), FIRST).await.unwrap().value;
        let want = format!(
            "settings fault: no TEST slot on {LINUX} for demo: \
             builder.test_slots.{LINUX}.demo {detail}"
        );
        assert_eq!(row["status"], "not-run", "{case}: {row}");
        assert_eq!(row["reason"], want, "{case}: {row}");
        assert!(row["queue_position"].is_null(), "{case}: {row}");
        assert_eq!(row["note_owed"], true, "{case}: {row}");
        assert_eq!(row["published"], true, "{case}: {row}");
        let notes: Vec<_> = memory
            .stored()
            .into_iter()
            .map(|m| m.decode().unwrap())
            .filter(|m| m.env.kind == "note.build" && m.body["id"] == FIRST)
            .collect();
        assert_eq!(notes.len(), 1, "{case}");
        assert_eq!(notes[0].env.v, 2, "{case}");
        assert_eq!(notes[0].body["reason"], want, "{case}");
    }
}

/// hgl-ai#8850 review finding 3: an unplaced (`placing: {}`) TEST build ends with a settings
/// fault and notifies the seat once all eligible hosts drop `builder.test_slots` to 0/missing,
/// while still waiting if a host with a slot merely has its tester down.
#[tokio::test(start_paused = true)]
async fn an_unplaced_test_build_ends_with_settings_fault_when_all_hosts_lose_test_slots() {
    let (memory, _) = setup();
    let a = Site::new(&memory, LINUX).await;
    enable(&a);
    offer(&memory, LINUX, json!(["demo"]), 0).await;
    offer(&memory, MAC, json!(["demo"]), 0).await;
    slots(&memory, &[&a.worker], &[(LINUX, 1), (MAC, 1)]).await;
    let mut ask = open(FIRST, &"a".repeat(40));
    ask.env.seat_parts = Some(
        serde_json::from_value(json!({"kind":"worker","role":"impl","repo":"demo","issue":12}))
            .unwrap(),
    );
    accept(&a, &ask).await.unwrap();

    // LINUX loses slots, MAC still has 1 slot but its tester is momentarily offline ->
    // place_accepted does NOT falsely end it as a settings fault.
    slots(&memory, &[&a.worker], &[(LINUX, 0)]).await;
    let t = memory.connect(&format!("tester.{MAC}"));
    let alive = format!("doc.tester.alive.{MAC}");
    let rev = t.doc_get(&alive).await.unwrap().unwrap().revision;
    t.doc_delete(&alive, rev).await.unwrap();
    assert!(look(&a, FIRST).await.is_err());
    assert_eq!(
        get(a.h.as_ref(), FIRST).await.unwrap().value["status"],
        "queued"
    );

    // Once MAC's test_slots key is also removed (missing), every eligible host has 0/missing ->
    // place_accepted ends it as not-run with settings fault and sends note.build.v2.
    let b_hub = memory.connect(&format!("builder.{MAC}"));
    owner::replace(
        &b_hub,
        &format!("doc.builder.resources.{MAC}"),
        json!({"host":MAC,"owner":0,"in_force":{"figures":{"slots":4},"set":{}},"used":0,"waiting":0}),
    )
    .await
    .unwrap();
    assert!(look(&a, FIRST).await.unwrap());
    let row = get(a.h.as_ref(), FIRST).await.unwrap().value;
    let want = format!(
        "settings fault: no TEST slot on any eligible host for demo: \
         builder.test_slots.{LINUX}.demo (0), builder.test_slots.{MAC}.demo (not set)"
    );
    assert_eq!(row["status"], "not-run", "{row}");
    assert_eq!(row["reason"], want, "{row}");
    assert_eq!(row["note_owed"], true, "{row}");
    assert_eq!(row["published"], true, "{row}");
    assert!(!is_unplaced(&row), "{row}");
    let status = crate::render::status(&row);
    assert!(status.contains("NOT-RUN (settings fault)"), "{status}");
    assert!(status.contains(&want), "{status}");
    let notes: Vec<_> = memory
        .stored()
        .into_iter()
        .map(|m| m.decode().unwrap())
        .filter(|m| m.env.kind == "note.build" && m.body["id"] == FIRST)
        .collect();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].env.v, 2);
    assert_eq!(notes[0].body["reason"], want);
}

/// hgl-ai#8806 & hgl-ai#8850: a manual iterate request addressed to a 0-TEST-slot host via
/// `env.host` alone passes admission and local validation there, just like naming that host in
/// `body.host`, and then fails at once with the settings fault rather than routing refusal. A
/// shared or kit-passed request is still rejected at admission on the 0-slot host while a peer
/// has slots.
#[tokio::test(start_paused = true)]
async fn a_manual_iterate_request_addressed_by_env_host_is_admitted_without_test_slots() {
    let (memory, _) = setup();
    let a = Site::new(&memory, LINUX).await;
    let b = Site::new(&memory, MAC).await;
    let _busy = busy(&a.worker).await;
    offer(&memory, LINUX, json!(["demo"]), 0).await;
    offer(&memory, MAC, json!(["demo"]), 0).await;
    slots(&memory, &[&a.worker, &b.worker], &[(LINUX, 0), (MAC, 1)]).await;

    let manual = |id: &str, sender: &str, role: Option<&str>| {
        let mut ask = open(id, &"a".repeat(40));
        ask.env.id = format!("ask-{id}");
        ask.env.sender = sender.into();
        ask.env.role = role.map(String::from);
        ask.body["worktree_trigger"] = "manual".into();
        ask.body["steps"] = json!(["lint"]);
        ask
    };
    let fault = format!(
        "settings fault: no TEST slot on {LINUX} for demo: builder.test_slots.{LINUX}.demo is 0"
    );

    // Addressed to A using only `env.host`, or naming A in `body.host`: both operator and
    // author pass admission and local validation on A, then hit the settings fault.
    for (id, sender, role, in_body) in [
        (FIRST, "operator", None, false),
        (SECOND, "bridge.host-a", Some("implementor"), false),
        (THIRD, "operator", None, true),
    ] {
        let mut ask = manual(id, sender, role);
        if in_body {
            ask.body["host"] = LINUX.into();
        } else {
            ask.env.host = Some(LINUX.into());
        }
        let mut row = a
            .worker
            .initial(a.h.as_ref(), id, json!({"request": ask.to_json()}));
        a.worker
            .admit_request(a.h.as_ref(), &ask, &mut row)
            .await
            .unwrap();
        assert!(pending(&row), "{sender}/{in_body}: {row}");
        a.worker
            .validate_local(a.h.as_ref(), &row["asked"], None, None)
            .await
            .unwrap();
        let err = a.worker.request(a.h.clone(), &ask).await.unwrap_err();
        assert_eq!(err.to_string(), fault, "{sender}/{in_body}");
    }

    // A kit-passed copy of an unaddressed request still refuses 0-slot A at admission
    // while B has a slot.
    let shared = manual(NEW, "operator", None);
    let mut deliveries = a.h.addressed_requests("builder").await.unwrap();
    b.h.pass(&shared, LINUX).await.unwrap();
    let passed = deliveries
        .next()
        .await
        .unwrap()
        .unwrap()
        .message
        .clone()
        .unwrap();
    assert_eq!(passed.env.host.as_deref(), Some(LINUX));
    let mut wrong = a
        .worker
        .initial(a.h.as_ref(), NEW, json!({"request":passed.to_json()}));
    let err = a
        .worker
        .admit_request(a.h.as_ref(), &passed, &mut wrong)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("builder no longer eligible"),
        "{err}"
    );
    a.worker.quiesce();
    a.worker.drained().await;
}

/// hgl-ai#8806: fallback placement skips superseded iterate builds when counting TEST slots
/// (and author named-step slots), matching pair placement (`own.rs`).
#[tokio::test(start_paused = true)]
async fn fallback_placement_skips_superseded_work_when_counting_test_slots() {
    for named_only in [false, true] {
        let (memory, _) = setup();
        let a = Site::new(&memory, LINUX).await;
        let b = Site::new(&memory, MAC).await;
        offer(&memory, LINUX, json!(["demo"]), 0).await;
        offer(&memory, MAC, json!(["demo"]), 0).await;
        if named_only {
            limits(
                &memory,
                &[&a.worker],
                LINUX,
                &json!({"test_slots":2,"author_step_slots":1}),
            )
            .await;
            limits(
                &memory,
                &[&b.worker],
                MAC,
                &json!({"test_slots":2,"author_step_slots":2}),
            )
            .await;
        } else {
            slots(&memory, &[&a.worker, &b.worker], &[(LINUX, 1), (MAC, 2)]).await;
        }
        // Mark B as busier (1 running slot) while A is idle (0 running slots).
        let b_hub = memory.connect(&format!("builder.{MAC}"));
        let b_res = format!("doc.builder.resources.{MAC}");
        let mut shown = b_hub.doc_get(&b_res).await.unwrap().unwrap().value;
        shown["in_force"]["figures"]["slots"] = 4.into();
        shown["used"] = 1.into();
        owner::replace(&b_hub, &b_res, shown).await.unwrap();
        let a_res = format!("doc.builder.resources.{LINUX}");
        let mut shown = a.h.doc_get(&a_res).await.unwrap().unwrap().value;
        shown["in_force"]["figures"]["slots"] = 4.into();
        shown["used"] = 0.into();
        owner::replace(a.h.as_ref(), &a_res, shown).await.unwrap();

        // A holds a queued author build for issue 12 that has already been superseded by a
        // running build of a newer head on B, before cleanup removes A's build.
        let h = a.h.as_ref();
        let mut old_ask = open(FIRST, &"a".repeat(40));
        old_ask.env.id = "old-12".into();
        old_ask.place = hgl_ai_kit::Place::new("REQ", 1);
        if named_only {
            old_ask.body["worktree_trigger"] = "manual".into();
            old_ask.body["steps"] = json!(["lint"]);
        }
        let mut old = a
            .worker
            .initial(h, FIRST, json!({"request":old_ask.to_json()}));
        a.worker.stamp(h, &mut old).await.unwrap();
        a.worker.note_order(h, &old_ask, &mut old).await.unwrap();
        old["host"] = LINUX.into();
        old["status"] = "queued".into();
        h.doc_create(&key(FIRST), old).await.unwrap();

        let mut new_ask = open(SECOND, &"b".repeat(40));
        new_ask.env.id = "new-12".into();
        new_ask.place = hgl_ai_kit::Place::new("REQ", 2);
        if named_only {
            new_ask.body["worktree_trigger"] = "manual".into();
            new_ask.body["steps"] = json!(["lint"]);
        }
        let mut newer =
            b.worker
                .initial(b.h.as_ref(), SECOND, json!({"request":new_ask.to_json()}));
        b.worker.stamp(b.h.as_ref(), &mut newer).await.unwrap();
        b.worker
            .note_order(b.h.as_ref(), &new_ask, &mut newer)
            .await
            .unwrap();
        newer["host"] = MAC.into();
        newer["status"] = "running".into();
        b.h.doc_create(&key(SECOND), newer).await.unwrap();

        // Another task asks for an iterate build via fallback placement (`ready_placement` off,
        // sender outside the two hosts so `own_builder` does not pin either).
        let mut other = open(THIRD, &"c".repeat(40));
        other.env.id = "other-13".into();
        other.env.about.as_mut().unwrap().issue = Some(13);
        other.body["issue"] = 13.into();
        if named_only {
            other.env.sender = "bridge.host-c".into();
            other.body["worktree_trigger"] = "manual".into();
            other.body["steps"] = json!(["lint"]);
        } else {
            other.env.sender = "operator".into();
            other.env.role = None;
        }
        let chosen = a.worker.route(h, &other).await.unwrap();
        assert_eq!(
            chosen.as_deref(),
            Some(LINUX),
            "named_only={named_only}: idle A must be preferred over busier B when A's only slot holds superseded work"
        );
    }
}
