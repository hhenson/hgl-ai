//! hgl-ai#8069: an author's own build goes to a host with room, and its next one to the host
//! that has compiled the change before, while the wait there is short.
use super::absent::{later, patience, rescuer};
use super::away::stop;
use super::newer::{NEW, of_author};
use super::ready_placement::{accept, answer, enable, look, offer, pairs, setup};
use super::*;
use crate::service::{accepted::is_unplaced, ready::For};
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

/// The TEST slots for the repository, by host.
async fn slots(memory: &MemoryHub, hosts: &[(&str, u32)]) {
    let rows: serde_json::Map<_, _> = (hosts.iter())
        .map(|(host, n)| (host.to_string(), json!({"demo":n})))
        .collect();
    let rules = memory.connect("rules");
    let value = json!({"builder":{"test_slots":rows}});
    owner::replace(&rules, "doc.rules.rules", value)
        .await
        .unwrap();
}

/// Each site knows all the others.
async fn fleet_of_three(memory: &MemoryHub) -> Vec<Site> {
    let mut sites = Vec::new();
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
        sites.push(site);
    }
    sites
}

/// The coordinator, which takes the candidate with the least work for its places.
async fn rank(memory: &MemoryHub) -> Message {
    let coordinator = memory.connect("coordinator");
    let mut stream = coordinator.requests("coordinator").await.unwrap();
    let got = stream.next().await.unwrap().unwrap();
    let m = got.message.as_ref().unwrap().clone();
    let pressure = |pair: &Value| {
        let of = |work: &Value| {
            let count = |k: &str| work[k].as_u64().unwrap();
            (count("used") + count("waiting") + 1) * 1000 / count("slots")
        };
        of(&pair["build"]).max(of(&pair["test"]))
    };
    let pairs = m.body["candidates"].as_array().unwrap();
    let best = pairs.iter().min_by_key(|pair| pressure(pair)).unwrap();
    let choice = json!({"host":best["host"],"reason":"ranked"});
    coordinator
        .answer(&m, Reply::value(choice).body(&m.env.id))
        .await
        .unwrap();
    got.ack().await.unwrap();
    m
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
    let sites = fleet_of_three(&memory).await;
    slots(&memory, &HOSTS.map(|host| (host, 2))).await;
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
        let sites = fleet_of_three(&memory).await;
        slots(&memory, &HOSTS.map(|host| (host, 2))).await;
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
    slots(&memory, &[(LINUX, 1), (MAC, 1)]).await;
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
    assert!(found().await.is_empty());
    // It waits at the author's host as before.
    let host = a.worker.route(h, &ask).await.unwrap();
    assert_eq!(host.as_deref(), Some(LINUX));
    slots(&memory, &[(LINUX, 0), (MAC, 1)]).await;
    assert_eq!(found().await, [MAC]);

    for (id, status) in [(SECOND, "running"), (THIRD, "queued")] {
        let other = open(id, &"b".repeat(40)).to_json();
        let mut row = a.worker.initial(h, id, json!({"request":other}));
        row["host"] = MAC.into();
        row["status"] = status.into();
        h.doc_create(&key(id), row).await.unwrap();
    }
    let candidates = async |ask: &Message| {
        let found = a.worker.candidates(h, &ask.body, &Value::Null, For::Ask);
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

#[tokio::test(start_paused = true)]
async fn a_newer_ask_ends_one_that_has_no_host_yet() {
    let (memory, _) = setup();
    let a = Site::new(&memory, LINUX).await;
    enable(&a);
    a.worker.admit();
    slots(&memory, &[(LINUX, 1), (MAC, 1)]).await;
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
    slots(&memory, &[(LINUX, 1), (MAC, 1)]).await;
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

/// The ask names no host, so it stays with none that is away, its author's neither.
#[tokio::test(start_paused = true)]
async fn a_placed_build_of_an_absent_host_gets_another_one() {
    let (memory, clock) = setup();
    let a = Site::new(&memory, LINUX).await;
    let b = Site::new(&memory, MAC).await;
    let (peer, _busy) = rescuer(&b).await;
    slots(&memory, &[(LINUX, 1), (MAC, 1)]).await;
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
    slots(&memory, &[(LINUX, 1), (MAC, 1)]).await;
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
