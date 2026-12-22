//! Events skipped, given again by `unskip`, copied and pruned in between.
//! Whatever the order, the set comes to what the stream says, or refuses.
use super::*;
use hgl_ai_kit::Place;

const REPO: &str = "hgl-ai";
const RELEASE: &str = "f";

#[derive(Clone, Copy)]
enum E {
    // A version lands with this unit.
    Land(&'static str, &'static str),
    // A build of builder at a version, and a run of that build.
    Build(u64, &'static str, bool),
    Run(u64, u64, &'static str, bool),
}
use E::{Build, Land, Run};

fn head(version: &str) -> String {
    version.repeat(40)
}
fn id(n: u64) -> String {
    format!("20261218-{n:06}-abcdef")
}

impl E {
    fn at(self, seq: u64) -> Message {
        let word = |pass| if pass { "pass" } else { "fail" };
        let result = |n, version, pass| {
            json!({"id":id(n),"repo":REPO,"purpose":"artifact","unit":"builder",
                "version":head(version),"head":head(version),"platform":"linux","arch":"x86_64",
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
                ("evt.tester.verdict", body)
            }
        };
        let env = json!({"id":seq.to_string(),"kind":kind,"v":1,"time":"20261218T000000Z",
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
    // The version of builder that the release packs, by the landings.
    packs: Option<String>,
    // The versions that a package of the release can hold.
    holds: Vec<String>,
}

fn says(p: &mut Plan, events: &[E], expired: bool) -> Says {
    let rolls = p.candidate("builder", None).ok().map(|e| {
        let of = |map: &Map<String, String>| map["linux-x86_64"].clone();
        (e.version, of(&e.builds), of(&e.runs))
    });
    let packs = p
        .release_inputs
        .get(&head(RELEASE))
        .and_then(|inputs| inputs.get("builder"))
        .cloned();
    // Each version has an artifact that names its landing.
    let mut holds = Vec::new();
    for (n, event) in events.iter().enumerate() {
        let Land(version, "builder") = event else {
            continue;
        };
        let body = json!({"purpose":"artifact","repo":REPO,"unit":"builder",
            "head":head(version),"platform":"linux","arch":"x86_64"});
        let artifact = json!({"id":version,"unit":"builder","version":head(version),
            "platform":"linux","arch":"x86_64",
            "asked":{"event":{"kind":"evt.lander.landed","id":version,"body":body}}});
        let origin = Origin {
            event: (*version).into(),
            place: (!expired).then_some(10 * (n as u64 + 1)),
            other: false,
        };
        p.origins.insert((*version).into(), origin);
        let package = json!({"version":head(RELEASE)});
        if p.landing("release", &head(RELEASE)).is_some()
            && p.check_origin(REPO, &package, &artifact).is_ok()
        {
            holds.push(head(version));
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

struct Case<'a> {
    events: &'a [E],
    changed: Vec<Change>,
    attempts: usize,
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
    let mut order: Vec<(u64, E)> = Vec::new();
    for (n, event) in case.events.iter().enumerate() {
        let change = case.changed.iter().find(|change| change.event == n);
        if change.is_none_or(|change| !change.skipped) {
            order.push((10 * (n as u64 + 1), *event));
        }
        if let Some(copy) = change.and_then(|change| change.copy) {
            order.push((copy, *event));
        }
    }
    order.sort_by_key(|(at, _)| *at);
    let mut late: Vec<_> = case
        .changed
        .iter()
        .filter(|change| change.skipped)
        .map(|change| (10 * (change.event as u64 + 1), case.events[change.event]))
        .collect();
    if last_first {
        late.reverse();
    }
    for (n, (at, event)) in order.into_iter().chain(late).enumerate() {
        p.ingest(&event.at(at), REPO);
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
        let copies = (event + 1..=count).filter(|at| most < 3 || *at == count);
        let copies = copies.map(|at| Some(10 * at as u64 + 1 + event as u64));
        let mut choices = vec![(true, None)];
        for copy in copies {
            choices.push((true, copy));
            // A landing that was taken and dropped counts as a new one when
            // it is published again (#3186).
            if !matches!(what, Land(..)) {
                choices.push((false, copy));
            }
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
    let schemas = Schemas::open("../../contracts".into()).unwrap();
    let case = Case {
        events,
        changed,
        attempts: 1,
    };
    let mut p = run(&proof(&hub, &schemas), &case, Prune::Always, false).await;
    assert_eq!(says(&mut p, events, false), *expected);
}

fn proof<'a>(hub: &'a dyn Hub, schemas: &'a Schemas) -> Proof<'a> {
    Proof {
        hub,
        schemas,
        repo: REPO,
        manifests: std::path::Path::new(""),
    }
}

async fn any_order(events: &[E], most: usize) {
    let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    let hub = hub.connect("deploy");
    let schemas = Schemas::open("../../contracts".into()).unwrap();
    let proof = proof(&hub, &schemas);
    let straight = Case {
        events,
        changed: vec![],
        attempts: 8,
    };
    let mut p = run(&proof, &straight, Prune::Never, false).await;
    let truth = says(&mut p, events, false);
    for changed in changes(events, most) {
        let late = changed.iter().filter(|change| change.skipped).count();
        let prunes = [Prune::Never, Prune::Always]
            .into_iter()
            .chain((0..events.len() + most).map(Prune::After));
        for prune in prunes {
            for (attempts, last_first) in [(1, false), (1, true), (2, false), (2, true)] {
                if prune != Prune::Always && attempts > 1 || last_first && late < 2 {
                    continue;
                }
                let case = Case {
                    events,
                    changed: changed.clone(),
                    attempts,
                };
                let mut p = run(&proof, &case, prune, last_first).await;
                for expired in [false, true] {
                    let now = says(&mut p, events, expired);
                    let why = format!(
                        "{changed:?} {prune:?} attempts={attempts} last_first={last_first} \
                         expired={expired}: {now:?}, not {truth:?}"
                    );
                    if prune == Prune::Never {
                        assert_eq!(now.rolls, truth.rolls, "{why}");
                    }
                    assert!(now.rolls.is_none() || now.rolls == truth.rolls, "{why}");
                    assert!(now.packs.is_none() || now.packs == truth.packs, "{why}");
                    assert!(now.holds.iter().all(|v| truth.holds.contains(v)), "{why}");
                }
            }
        }
    }
}

const A: E = Land("a", "builder");
const B: E = Land("b", "builder");
const C: E = Land("c", "builder");
const D: E = Land("d", "builder");
const R: E = Land(RELEASE, "release");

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
}

#[tokio::test(start_paused = true)]
async fn a_unit_wants_its_last_landing() {
    let first = [A, Build(1, "a", true), Run(2, 1, "a", true)];
    let next = [B, Build(3, "b", true), Run(4, 3, "b", true)];
    any_order(&[&first[..], &next].concat(), 2).await;
    any_order(&[&first[..], &next, &[C]].concat(), 1).await;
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
            packs: Some(head("b")),
            holds: vec![head("b")],
        },
    )
    .await;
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
