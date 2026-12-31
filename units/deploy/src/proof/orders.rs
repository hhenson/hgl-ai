//! Events skipped, given again by `unskip`, copied and pruned in between, and
//! landings found through the record of a package.
//! Whatever the order, the set comes to what the stream says. It refuses only
//! what a prune left in doubt.
use super::*;
use hgl_ai_kit::Place;

const REPO: &str = "demo";
const RELEASES: [&str; 2] = ["f", "g"];

#[derive(Clone, Copy)]
enum E {
    // A version lands with this unit.
    Land(&'static str, &'static str),
    // A build of builder at a version, and a run of that build.
    Build(u64, &'static str, bool),
    Run(u64, u64, &'static str, bool),
    // A request for a version of builder that a tick carries out.
    Roll(&'static str),
}
use E::{Build, Land, Roll as Ask, Run};

fn head(version: &str) -> String {
    version.repeat(40)
}
// A build of a landing with a digit names an earlier commit as the version.
fn named(version: &str) -> String {
    if version.as_bytes()[0].is_ascii_digit() {
        format!("0{version}").repeat(20)
    } else {
        head(version)
    }
}
// Until a build names it, the set can have only the landing of a version.
fn landed(version: &str) -> String {
    head(version.trim_start_matches('0').get(..1).unwrap())
}
fn id(n: u64) -> String {
    format!("20261218-{n:06}-abcdef")
}

impl E {
    fn at(self, seq: u64) -> Message {
        self.given(seq, seq)
    }
    // A copy keeps the time of the first event.
    fn given(self, seq: u64, first: u64) -> Message {
        let word = |pass| if pass { "pass" } else { "fail" };
        let result = |n, version, pass| {
            json!({"id":id(n),"repo":REPO,"purpose":"artifact","unit":"builder",
                "version":named(version),"head":head(version),"platform":"linux","arch":"x86_64",
                "status":word(pass),"word":word(pass)})
        };
        let (kind, body) = match self {
            Land(version, unit) => (
                "evt.lander.landed",
                json!({"merge":{"resulting_main":head(version)},
                    "units":[{"unit":unit,"platforms":["linux-x86_64"]}]}),
            ),
            Build(n, version, pass) => ("evt.builder.built", result(n, version, pass)),
            Run(n, build, version, pass) => {
                let mut body = result(n, version, pass);
                body["kind"] = json!("release");
                body["build"] = json!(id(build));
                // The tester has only the landing.
                body.as_object_mut().unwrap().remove("version");
                ("evt.tester.verdict", body)
            }
            Ask(_) => ("evt.scheduler.tick", json!({})),
        };
        let time = format!("20261218T00{:02}{:02}Z", first / 60, first % 60);
        let env = json!({"id":seq.to_string(),"kind":kind,"v":1,"time":time,
            "sender":"demo","about":{"repo":REPO}});
        Message {
            env: serde_json::from_value(env).unwrap(),
            body,
            place: Place::new("EVT", seq),
        }
    }
}

#[derive(Debug, PartialEq)]
struct Says {
    // Version, build and run that would roll.
    rolls: Option<(String, String, String)>,
    // Each release and the version of builder that it packs, by the landings.
    packs: Vec<(&'static str, String)>,
    // Each release and the versions that its package can hold.
    holds: Vec<(&'static str, String)>,
}

// The record of an artifact of a version, which names its landing: event `n`
// of the case, if the hub still has it.
fn artifact(p: &mut Plan, unit: &str, version: &str, n: Option<usize>) -> Value {
    let body = json!({"purpose":"artifact","repo":REPO,"unit":unit,
        "head":head(version),"platform":"linux","arch":"x86_64"});
    let origin = Origin {
        event: version.into(),
        place: n.map(|n| 10 * (n as u64 + 1)),
        other: false,
    };
    p.origins.insert(version.into(), origin);
    json!({"id":version,"unit":unit,"version":named(version),"head":head(version),
        "platform":"linux","arch":"x86_64",
        "asked":{"event":{"kind":"evt.lander.landed","id":version,"body":body}}})
}

fn says(p: &mut Plan, events: &[E], expired: bool) -> Says {
    let rolls = p.candidate("builder", None).ok().map(|e| {
        let of = |map: &Map<String, String>| map["linux-x86_64"].clone();
        (e.version, of(&e.builds), of(&e.runs))
    });
    let packs = RELEASES.into_iter().filter_map(|release| {
        let inputs = p.inputs(&head(release));
        Some((release, landed(inputs.get("builder")?)))
    });
    let packs = packs.collect();
    let mut holds = Vec::new();
    for (n, event) in events.iter().enumerate() {
        let Land(version, "builder") = event else {
            continue;
        };
        let artifact = artifact(p, "builder", version, (!expired).then_some(n));
        for release in RELEASES {
            let package = json!({"version":head(release)});
            if p.landing("release", &head(release)).is_some()
                && p.check_origin(REPO, &package, &artifact).is_ok()
            {
                holds.push((release, head(version)));
            }
        }
        p.origins.remove(*version);
    }
    Says {
        rolls,
        packs,
        holds,
    }
}

// One event is skipped at first, or a copy of it comes later, or both.
#[derive(Clone, Copy, Debug)]
struct Change {
    event: usize,
    skipped: bool,
    copy: Option<u64>,
}

// The skipped originals are replayed after the ordered stream, in either direction.
struct Messages {
    order: Vec<(E, Message)>,
    late: Vec<(E, Message)>,
}

impl Messages {
    fn prepare(events: &[E], changed: &[Change]) -> Self {
        let mut order = Vec::new();
        for (n, event) in events.iter().copied().enumerate() {
            let change = changed.iter().find(|change| change.event == n);
            let first = 10 * (n as u64 + 1);
            if change.is_none_or(|change| !change.skipped) {
                order.push((first, first, event));
            }
            if let Some(copy) = change.and_then(|change| change.copy) {
                order.push((copy, first, event));
            }
        }
        order.sort_by_key(|(at, ..)| *at);
        let order = order
            .into_iter()
            .map(|(at, first, event)| (event, event.given(at, first)))
            .collect();
        let late = changed
            .iter()
            .filter(|change| change.skipped)
            .map(|change| {
                let first = 10 * (change.event as u64 + 1);
                let event = events[change.event];
                (event, event.at(first))
            })
            .collect();
        Self { order, late }
    }

    fn iter(&self, last_first: bool) -> impl Iterator<Item = &(E, Message)> {
        let late = self.late.iter();
        self.order
            .iter()
            .chain(late.clone().filter(move |_| !last_first))
            .chain(late.rev().filter(move |_| last_first))
    }
}

struct Case<'a> {
    events: &'a [E],
    messages: &'a Messages,
    attempts: usize,
    // A landing that a package's record shows, and the step before which it does.
    found: Option<(usize, usize)>,
}

// When the set is pruned: never, after each event, or after one of them.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Prune {
    Never,
    Always,
    After(usize),
}

async fn run(proof: &Proof<'_>, case: &Case<'_>, prune: Prune, last_first: bool) -> Plan {
    let mut p = Plan {
        places: Some(Places::default()),
        fences: Some(Default::default()),
        ..Default::default()
    };
    p.limits.values.attempts = case.attempts;
    for (n, (event, message)) in case.messages.iter(last_first).enumerate() {
        if let Some((landing, step)) = case.found
            && step == n
            && let Land(version, unit) = case.events[landing]
        {
            let artifact = artifact(&mut p, unit, version, Some(landing));
            proof.find_origin(&mut p, &artifact).await.unwrap();
            if prune == Prune::Always {
                proof.prune(&mut p, &Map::new()).await.unwrap();
            }
        }
        p.ingest(message, REPO);
        if let Ask(version) = *event {
            let ask = Roll {
                unit: "builder".into(),
                version: named(version),
                ..Default::default()
            };
            p.asks.insert("ask".into(), ask);
            p.set_target("ask");
            p.asks.remove("ask");
        }
        if prune == Prune::Always || prune == Prune::After(n) {
            proof.prune(&mut p, &Map::new()).await.unwrap();
        }
    }
    p
}

// Every choice of a few events to change. A copy comes at each later place,
// or for many changes after the last one.
fn changes(events: &[E], most: usize) -> Vec<Vec<Change>> {
    let mut all: Vec<Vec<Change>> = vec![vec![]];
    let count = events.len();
    for (event, what) in events.iter().enumerate() {
        if matches!(what, Ask(_)) {
            continue;
        }
        let copies = (event + 1..=count).filter(|at| most < 3 || *at == count);
        let copies = copies.map(|at| Some(10 * at as u64 + 1 + event as u64));
        let mut choices = vec![(true, None)];
        for copy in copies {
            choices.push((true, copy));
            choices.push((false, copy));
        }
        for changed in all.clone() {
            if changed.len() == most {
                continue;
            }
            for (skipped, copy) in &choices {
                let mut more = changed.clone();
                more.push(Change {
                    event,
                    skipped: *skipped,
                    copy: *copy,
                });
                all.push(more);
            }
        }
    }
    all
}

// The set after one choice, with one attempt kept and a prune at each event.
async fn any_change(events: &[E], changed: Vec<Change>, expected: &Says) {
    let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    let hub = hub.connect("deploy");
    let schemas = Schemas::built().unwrap();
    let messages = Messages::prepare(events, &changed);
    let case = Case {
        events,
        messages: &messages,
        attempts: 1,
        found: None,
    };
    let mut p = run(&proof(&hub, &schemas), &case, Prune::Always, false).await;
    assert_eq!(says(&mut p, events, false), *expected);
}

fn proof<'a>(hub: &'a dyn Hub, schemas: &'a Schemas) -> Proof<'a> {
    Proof {
        hub,
        schemas,
        repo: REPO,
        files: files::Files {
            archive: None,
            taken: None,
            keep: false,
        },
    }
}

async fn any_order(events: &[E], most: usize) {
    let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    let hub = hub.connect("deploy");
    let schemas = Schemas::built().unwrap();
    let proof = proof(&hub, &schemas);
    let straight_messages = Messages::prepare(events, &[]);
    let straight = Case {
        events,
        messages: &straight_messages,
        attempts: 8,
        found: None,
    };
    let mut p = run(&proof, &straight, Prune::Never, false).await;
    let truth = says(&mut p, events, false);
    let asked = events.iter().any(|event| matches!(event, Ask(_)));
    for changed in changes(events, most) {
        let prepared;
        let messages = if changed.is_empty() {
            &straight_messages
        } else {
            prepared = Messages::prepare(events, &changed);
            &prepared
        };
        let late = messages.late.len();
        let steps = messages.order.len() + late;
        // Each skipped landing can be found before any step. With many
        // changes, only where nothing was copied.
        let few = changed.len() < 3 || changed.iter().all(|change| change.copy.is_none());
        let found = changed
            .iter()
            .filter(|_| few)
            .filter(|change| change.skipped && matches!(events[change.event], Land(..)))
            .flat_map(|change| (0..steps).map(|step| Some((change.event, step))));
        for found in std::iter::once(None).chain(found) {
            // With a landing found, a prune at each event is the hardest case.
            let after = if found.is_some() { 0 } else { steps };
            let prunes = [Prune::Never, Prune::Always]
                .into_iter()
                .chain((0..after).map(Prune::After));
            for prune in prunes {
                for (attempts, last_first) in [(1, false), (1, true), (2, false), (2, true)] {
                    if prune != Prune::Always && attempts > 1
                        || found.is_some() && attempts > 1
                        || last_first && late < 2
                    {
                        continue;
                    }
                    let case = Case {
                        events,
                        messages,
                        attempts,
                        found,
                    };
                    let mut p = run(&proof, &case, prune, last_first).await;
                    for expired in [false, true] {
                        let now = says(&mut p, events, expired);
                        let why = || {
                            format!(
                                "{changed:?} {found:?} {prune:?} attempts={attempts} \
                             last_first={last_first} expired={expired}: {now:?}, not {truth:?}"
                            )
                        };
                        if prune == Prune::Never {
                            assert_eq!(now.rolls, truth.rolls, "{}", why());
                            assert_eq!(now.packs, truth.packs, "{}", why());
                            assert_eq!(now.holds, truth.holds, "{}", why());
                        }
                        // Nothing in use is in doubt, whatever was dropped.
                        if changed.is_empty() {
                            // The service refuses a request for a dropped version.
                            if !asked {
                                assert_eq!(now.rolls, truth.rolls, "{}", why());
                            }
                            let last = truth.packs.last();
                            assert_eq!(now.packs.last(), last, "{}", why());
                            assert_eq!(now.holds.last(), last, "{}", why());
                        }
                        assert!(now.rolls.is_none() || now.rolls == truth.rolls, "{}", why());
                        assert!(
                            now.packs.iter().all(|v| truth.packs.contains(v)),
                            "{}",
                            why()
                        );
                        assert!(
                            now.holds.iter().all(|v| truth.holds.contains(v)),
                            "{}",
                            why()
                        );
                    }
                }
            }
        }
    }
}

const A: E = Land("a", "builder");
const B: E = Land("b", "builder");
const C: E = Land("c", "builder");
const D: E = Land("d", "builder");
const R: E = Land("f", "release");
const S: E = Land("g", "release");

#[tokio::test(start_paused = true)]
async fn a_later_failure_of_a_build_always_counts() {
    any_order(
        &[
            A,
            Build(1, "a", true),
            Run(2, 1, "a", true),
            Run(3, 1, "a", false),
        ],
        3,
    )
    .await;
    let runs = [
        Build(1, "a", true),
        Run(2, 1, "a", true),
        Run(3, 1, "a", false),
        Run(4, 1, "a", true),
        Run(5, 1, "a", false),
    ];
    any_order(&[&[A][..], &runs].concat(), 2).await;
}

#[tokio::test(start_paused = true)]
async fn a_later_attempt_always_counts() {
    let first = [A, Build(1, "a", true), Run(2, 1, "a", true)];
    any_order(&[&first[..], &[Build(3, "a", false)]].concat(), 3).await;
    let more = [
        Build(3, "a", false),
        Build(4, "a", true),
        Run(5, 4, "a", true),
    ];
    any_order(&[&first[..], &more].concat(), 2).await;
}

#[tokio::test(start_paused = true)]
async fn results_without_their_landing_keep_their_order() {
    let failed = [
        A,
        Build(1, "a", true),
        Run(2, 1, "a", true),
        Run(3, 1, "a", false),
        // This version never lands.
        Build(4, "e", true),
    ];
    any_order(&failed, 3).await;
    let replaced = [
        A,
        Build(1, "a", true),
        Run(2, 1, "a", true),
        Build(3, "a", false),
        Build(4, "e", true),
    ];
    any_order(&replaced, 3).await;
}

#[tokio::test(start_paused = true)]
async fn a_release_packs_what_landed_last_before_it() {
    let events = [A, B, R, C, Build(1, "c", true), Run(2, 1, "c", true)];
    any_order(&events, 2).await;
    any_order(&[A, B, C, R, D], 3).await;
    any_order(&[A, B, R, C, D], 3).await;
    // One landing is dropped before the release, and one after it.
    let last = [Land("e", "builder"), Land("h", "builder")];
    any_order(&[&[A, B, C, R, D][..], &last].concat(), 1).await;
}

#[tokio::test(start_paused = true)]
async fn each_release_packs_what_landed_last_before_it() {
    any_order(&[A, B, R, S], 2).await;
    any_order(&[A, R, B, S, C], 2).await;
}

#[tokio::test(start_paused = true)]
async fn a_unit_wants_its_last_landing() {
    let first = [A, Build(1, "a", true), Run(2, 1, "a", true)];
    let next = [B, Build(3, "b", true), Run(4, 3, "b", true)];
    any_order(&[&first[..], &next].concat(), 2).await;
    any_order(&[&first[..], &next, &[C]].concat(), 1).await;
}

#[tokio::test(start_paused = true)]
async fn a_roll_by_request_stands_until_a_later_landing() {
    let built = [Build(1, "b", true), Run(2, 1, "b", true), Ask("b")];
    any_order(&[&[B, A, C][..], &built].concat(), 2).await;
    any_order(&[&[A, B][..], &built, &[C]].concat(), 1).await;
    any_order(&[&[B][..], &built, &[Build(3, "e", true)]].concat(), 1).await;
}

// The same with versions that only their builds name.
#[tokio::test(start_paused = true)]
async fn a_version_apart_from_its_landing_keeps_every_order() {
    let one = [
        Land("1", "builder"),
        Build(1, "1", true),
        Run(2, 1, "1", true),
    ];
    let two = [
        Land("2", "builder"),
        Build(3, "2", true),
        Run(4, 3, "2", true),
    ];
    any_order(&[&one[..], &two].concat(), 2).await;
    any_order(&[&one[..], &[Build(3, "1", false)]].concat(), 3).await;
}

#[tokio::test(start_paused = true)]
async fn a_release_packs_a_version_apart_from_its_landing() {
    let one = [
        Land("1", "builder"),
        Build(1, "1", true),
        Run(2, 1, "1", true),
    ];
    let two = [Land("2", "builder"), Build(3, "2", true)];
    any_order(&[&one[..], &[R], &two].concat(), 2).await;
    any_order(&[&two[..], &one, &[Ask("2"), R, S]].concat(), 1).await;
}

// With one attempt kept, the landing before the last one keeps its results.
#[tokio::test(start_paused = true)]
async fn the_landing_before_the_last_one_can_still_take_its_place() {
    let first = Change {
        event: 0,
        skipped: true,
        copy: Some(41),
    };
    let events = [A, B, Build(1, "b", true), Run(2, 1, "b", true), R];
    any_change(
        &events,
        vec![first],
        &Says {
            rolls: Some((head("b"), id(1), id(2))),
            packs: vec![("f", head("b"))],
            holds: vec![("f", head("b"))],
        },
    )
    .await;
}

// A copy of A hides the roll for a while.
#[tokio::test(start_paused = true)]
async fn a_roll_keeps_its_results_behind_a_later_landing() {
    let copied = Change {
        event: 1,
        skipped: true,
        copy: Some(61),
    };
    let events = [B, A, C, Build(1, "b", true), Run(2, 1, "b", true), Ask("b")];
    let expected = Says {
        rolls: Some((head("b"), id(1), id(2))),
        packs: vec![],
        holds: vec![],
    };
    any_change(&events, vec![copied], &expected).await;
}

// Before `unskip`: a release is known by its place alone, and what landed
// last before it was dropped.
#[tokio::test(start_paused = true)]
async fn a_release_that_was_found_does_not_hold_an_older_landing() {
    let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    let hub = hub.connect("deploy");
    let schemas = Schemas::built().unwrap();
    let proof = proof(&hub, &schemas);
    let events = [A, B, R, C, D];
    let mut p = Plan::default();
    p.limits.values.attempts = 1;
    for (at, event) in [(10, A), (20, B), (40, C), (50, D)] {
        p.ingest(&event.at(at), REPO);
    }
    proof.prune(&mut p, &Map::new()).await.unwrap();
    let package = artifact(&mut p, "release", "f", Some(2));
    proof.find_origin(&mut p, &package).await.unwrap();
    assert_eq!(says(&mut p, &events, false).holds, [("f", head("b"))]);
}

// Before `unskip`: it has no platforms yet, so it could not roll.
#[tokio::test(start_paused = true)]
async fn a_landing_that_was_found_is_not_wanted_yet() {
    let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    let hub = hub.connect("deploy");
    let schemas = Schemas::built().unwrap();
    let mut p = Plan::default();
    p.ingest(&A.at(10), REPO);
    let package = artifact(&mut p, "builder", "b", Some(1));
    proof(&hub, &schemas)
        .find_origin(&mut p, &package)
        .await
        .unwrap();
    assert_eq!(p.wanted["builder"], head("a"));
    assert_eq!(p.main_versions["builder"], head("b"));
    p.ingest(&B.at(20), REPO);
    assert_eq!(p.wanted["builder"], head("b"));
}

// Before `unskip`: only a copy of the build came, after a newer failure.
#[test]
fn tests_show_that_their_build_came_before_them() {
    let mut p = Plan::default();
    let events = [
        (1, A),
        (3, Run(2, 1, "a", true)),
        (4, Build(3, "a", false)),
        (5, Build(1, "a", true)),
    ];
    for (at, event) in events {
        p.ingest(&event.at(at), REPO);
    }
    let latest = p.artifact("builder", &head("a"), "linux-x86_64", None);
    assert!(latest.unwrap_err().to_string().contains(&id(3)));
}
