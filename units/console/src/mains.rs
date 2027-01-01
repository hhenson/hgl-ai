//! Up to which commit each main is tested in full, and how many landings came after it
//! (hgl-ai#7985). A full run of a fixed main is a batch: a build for each platform of each unit
//! asked for, and the test run that each passing build reserves ("Full runs of a fixed main",
//! `contracts/README.md`).
//!
//! A batch counts only as a whole: each of its builds passed and so did the test run of each.
//! No record lists what a batch should hold, so what it did hold is told with the result.

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};

use hgl_ai_kit::{EventStep, Hub, HubError, Place, Time, hub::EVENTS};
use serde_json::{Value, json};

use crate::{
    first::{BUILD, RUN},
    schema,
};

pub const LANDED: &str = "evt.lander.landed";

/// Places of the events that one read covers.
const STEPS: std::num::NonZeroUsize = std::num::NonZeroUsize::new(10_000).unwrap();

/// The contract that a build or a run of a fixed main has in place of its source's.
pub fn contract(name: &str, value: &Value) -> Option<&'static str> {
    if value["purpose"] != "main" {
        None
    } else if name.starts_with(BUILD) {
        Some("doc.builder.build.v5")
    } else if name.starts_with(RUN) {
        Some("doc.tester.run.v3")
    } else {
        None
    }
}

/// What a build and its test run must agree on.
const HANDED: [&str; 12] = [
    "id",
    "batch",
    "repo",
    "head",
    "unit",
    "platform",
    "arch",
    "ask",
    "host",
    "tree",
    "recipe_rev",
    "handoff",
];
const SCOPE: [&str; 7] = [
    "purpose", "batch", "repo", "head", "unit", "platform", "arch",
];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Came {
    /// It waits or runs.
    Open,
    Pass,
    /// A run without an applicable test.
    Empty,
    Fail,
    /// It gave no result, or its record cannot be relied on.
    NotRun,
}

#[derive(Debug, PartialEq)]
struct Job {
    repo: String,
    batch: String,
    head: String,
    unit: String,
    platform: String,
    came: Came,
    /// Of a build what it hands over, of a run what it took.
    handed: Value,
}

fn same(a: &Value, b: &Value, fields: &[&str]) -> bool {
    fields.iter().all(|field| a[*field] == b[*field])
}

fn job(name: &str, value: &Value, accepted: bool) -> Option<Job> {
    let text = |field: &str| value[field].as_str().unwrap_or_default().to_owned();
    // Without these it can be put nowhere.
    let (repo, batch) = (value["repo"].as_str()?, value["batch"].as_str()?);
    let build = name.starts_with(BUILD);
    let (asked, handed) = if build {
        let asked = &value["asked"]["request"]["body"];
        (asked["id"] == value["id"], value)
    } else {
        let event = &value["asked"]["event"]["body"];
        let of = event["id"] == value["build"]
            && event["host"] == value["builder"]
            && event["handoff"]["run"] == value["id"]
            && same(event, value, &["ask", "tree"]);
        (of, event)
    };
    let scope = match build {
        true => &value["asked"]["request"]["body"],
        false => handed,
    };
    let good = accepted && asked && same(value, scope, &SCOPE);
    let came = match value["status"].as_str() {
        _ if !good => Came::NotRun,
        Some("queued" | "paused" | "running") => Came::Open,
        Some("pass") => Came::Pass,
        Some("skipped") => Came::Empty,
        Some("fail") => Came::Fail,
        _ => Came::NotRun,
    };
    // The records have the wire's name of the processor, the units' platforms the other.
    let arch = text("arch").replace("aarch64", "arm64");
    Some(Job {
        repo: repo.to_owned(),
        batch: batch.to_owned(),
        head: text("head"),
        unit: text("unit"),
        platform: format!("{}-{arch}", text("platform")),
        came,
        handed: HANDED.iter().map(|field| handed[*field].clone()).collect(),
    })
}

/// A landing that the lander told of.
#[derive(Clone, Debug, PartialEq)]
struct Landing {
    place: u64,
    repo: String,
    merge: String,
    main: String,
    previous: Option<String>,
}

/// Every landing that the hub still has, in its order.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Landings {
    created: Option<Time>,
    /// The last place read.
    at: u64,
    /// The last place at which a landing can be missing.
    unsure: u64,
    all: Vec<Landing>,
    /// The repository and the merge of each: an event can come twice.
    told: BTreeSet<(String, String)>,
}

/// Where a commit stands among the landings of its repository.
#[derive(Clone, Copy)]
struct Stand {
    /// The landings up to it, and those after it.
    before: usize,
    after: usize,
    /// One after it can be missing.
    unsure: bool,
}

impl Landings {
    /// Read on to the last event. It goes on from where a read that failed has stopped.
    pub async fn read(&mut self, hub: &dyn Hub) -> Result<(), HubError> {
        let state = hub.stream_state(LANDED).await?;
        // The stream was made again.
        if self.created != Some(state.created) || self.at > state.last {
            *self = Self {
                created: Some(state.created),
                ..Self::default()
            };
        }
        let filters = [LANDED.to_owned()];
        let through = Place::new(EVENTS, state.last);
        while self.at < state.last {
            let after = Place::new(EVENTS, self.at);
            let steps = hub.event_batch(&filters, &after, &through, STEPS).await?;
            let Some(last) = steps.last().and_then(EventStep::place).map(|p| p.seq) else {
                return Err(HubError::Invalid(format!("no event after {after}")));
            };
            for step in steps {
                self.take(step);
            }
            self.at = last;
        }
        Ok(())
    }

    fn take(&mut self, step: EventStep) {
        let Some(place) = step.place().map(|p| p.seq) else {
            return;
        };
        let landing = match step {
            EventStep::Passed(_) | EventStep::End => return,
            EventStep::Gap { .. } | EventStep::Unread(_) => None,
            EventStep::Event(m) => {
                let merge = &m.body["merge"];
                let sha = |field: &str| merge[field].as_str().map(str::to_owned);
                let repo = m.env.about.as_ref().and_then(|about| about.repo.clone());
                schema::accepts(&format!("{LANDED}.v{}", m.env.v), &m.body)
                    .then(|| {
                        Some(Landing {
                            place,
                            repo: repo?,
                            merge: sha("merge_commit")?,
                            main: sha("resulting_main")?,
                            previous: sha("previous_main"),
                        })
                    })
                    .flatten()
            }
        };
        let Some(new) = landing else {
            self.unsure = place;
            return;
        };
        if self.told.insert((new.repo.clone(), new.merge.clone())) {
            self.all.push(new);
        }
    }

    fn stand(&self, repo: &str, head: &str) -> Option<Stand> {
        let of: Vec<_> = self.all.iter().filter(|l| l.repo == repo).collect();
        // Each member of a train names the main after the last one, so the last one counts.
        let landed = of.iter().rposition(|l| l.merge == head || l.main == head);
        // A commit that no landing made has its place before the landing onto it.
        let onto = || of.iter().position(|l| l.previous.as_deref() == Some(head));
        let (before, place) = match landed {
            Some(n) => (n + 1, of[n].place),
            None => onto().map(|n| (n, of[n].place))?,
        };
        Some(Stand {
            before,
            after: of.len() - before,
            unsure: self.unsure > place,
        })
    }
}

/// Every build and run of a fixed main that the hub has, by its document's name.
#[derive(Default)]
pub struct Mains(BTreeMap<String, Job>);

#[derive(Default)]
struct Batch<'a> {
    /// The ID of its newest build, which begins with the time.
    made: &'a str,
    heads: BTreeSet<&'a str>,
    /// Each unit and platform, with what came of its build and its tests.
    jobs: Vec<(&'a str, &'a str, Came)>,
}

impl Batch<'_> {
    fn state(&self) -> &'static str {
        let any = |came: Came| self.jobs.iter().any(|(_, _, c)| *c == came);
        if any(Came::Fail) {
            "failed"
        } else if any(Came::NotRun) || self.heads.len() != 1 {
            "not-run"
        } else if any(Came::Open) {
            "running"
        } else if any(Came::Pass) {
            "passed"
        } else {
            "no-tests"
        }
    }

    fn rows<'b>(&'b self, keep: impl Fn(&str, Came) -> bool + 'b) -> Value {
        let rows: BTreeSet<_> = (self.jobs.iter())
            .filter(|(unit, _, came)| keep(unit, *came))
            .map(|(unit, platform, _)| (*unit, *platform))
            .collect();
        rows.into_iter()
            .map(|(unit, platform)| json!({ "unit": unit, "platform": platform }))
            .collect()
    }
}

impl Mains {
    /// Whether this changes what is held. `accepts`: whether a document is as its contract has it.
    pub fn put(&mut self, name: &str, value: &Value, accepts: impl Fn(&str) -> bool) -> bool {
        let new = contract(name, value)
            .filter(|_| value["withdrawn"] != true)
            .and_then(|contract| job(name, value, accepts(contract)));
        match new {
            None => self.0.remove(name).is_some(),
            Some(new) if self.0.get(name) == Some(&new) => false,
            Some(new) => {
                self.0.insert(name.to_owned(), new);
                true
            }
        }
    }

    /// Keep of the documents under `of` those with one of these names.
    pub fn keep(&mut self, of: &str, names: &BTreeSet<String>) {
        self.0
            .retain(|name, _| !name.starts_with(of) || names.contains(name));
    }

    fn batches(&self) -> BTreeMap<&str, BTreeMap<&str, Batch<'_>>> {
        let mut repos: BTreeMap<&str, BTreeMap<&str, Batch>> = BTreeMap::new();
        for (name, build) in &self.0 {
            let Some(id) = name.strip_prefix(BUILD) else {
                continue;
            };
            let came = match build.came {
                Came::Pass => self.tested(build),
                came => came,
            };
            let batch = repos.entry(&build.repo).or_default();
            let batch = batch.entry(&build.batch).or_default();
            batch.made = batch.made.max(id);
            batch.heads.insert(&build.head);
            batch.jobs.push((&build.unit, &build.platform, came));
        }
        repos
    }

    /// What came of the tests of a build that passed.
    fn tested(&self, build: &Job) -> Came {
        let handoff = &build.handed[HANDED.len() - 1];
        let run = handoff["run"].as_str().unwrap_or_default();
        match self.0.get(&format!("{RUN}{run}")) {
            // The tester has not taken it yet.
            None => Came::Open,
            Some(run) if run.handed == build.handed => run.came,
            Some(_) => Came::NotRun,
        }
    }

    /// A row for each repository. `tested` has the newest main on which each unit passed, the
    /// newest main first. `newest` is the last batch, where that is not one that passed.
    /// `landings`: `None` while they are not read, and then no row has a count.
    pub fn rows(&self, landings: Option<&Landings>) -> Vec<Value> {
        (self.batches().into_iter())
            .map(|(repo, batches)| {
                let mut best: BTreeMap<&str, (usize, &str, &str)> = BTreeMap::new();
                let passed = batches.iter().filter(|(_, b)| b.state() == "passed");
                for (&id, batch) in passed {
                    let head = batch.heads.first().copied().unwrap_or_default();
                    // By its place on main: an older commit can be tested later.
                    let stand = landings.and_then(|l| l.stand(repo, head));
                    let rank = (stand.map_or(0, |s| s.before), batch.made, id);
                    for (unit, ..) in &batch.jobs {
                        match best.entry(unit) {
                            Entry::Vacant(place) => {
                                place.insert(rank);
                            }
                            Entry::Occupied(mut place) if *place.get() < rank => {
                                place.insert(rank);
                            }
                            Entry::Occupied(_) => {}
                        }
                    }
                }
                let ranks: BTreeSet<_> = best.values().copied().collect();
                let tested = ranks.iter().rev().map(|rank| {
                    let batch = &batches[rank.2];
                    let head = batch.heads.first().copied().unwrap_or_default();
                    let stand = landings.and_then(|l| l.stand(repo, head));
                    json!({
                        "head": head,
                        "ran": batch.rows(|unit, _| best.get(unit) == Some(rank)),
                        "later": stand.map(|s| s.after),
                        "more": stand.is_some_and(|s| s.unsure),
                    })
                });
                let mut row = json!({ "repo": repo, "tested": tested.collect::<Value>() });
                let newest = batches.values().max_by_key(|b| b.made);
                if let Some(batch) = newest.filter(|b| b.state() != "passed") {
                    let state = batch.state();
                    let why = match state {
                        "failed" => batch.rows(|_, came| came == Came::Fail),
                        "not-run" => batch.rows(|_, came| came == Came::NotRun),
                        _ => json!([]),
                    };
                    // Of several heads none is the batch's.
                    let head = batch.heads.first().filter(|_| batch.heads.len() == 1);
                    row["newest"] = json!({ "head": head, "state": state, "of": why });
                }
                row
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINUX: (&str, &str) = ("linux", "x86_64");
    const MAC: (&str, &str) = ("macos", "aarch64");

    fn sha(c: char) -> String {
        c.to_string().repeat(40)
    }

    struct Main {
        mains: Mains,
        landings: Landings,
    }

    impl Main {
        /// Landings `a`, `b`, `c` and so on, one onto the other.
        fn landed(commits: &str) -> Self {
            let mut all = Vec::new();
            let mut previous = sha('0');
            for (n, c) in commits.chars().enumerate() {
                all.push(Landing {
                    place: 10 * (n as u64 + 1),
                    repo: "demo".into(),
                    merge: sha(c),
                    main: sha(c),
                    previous: Some(std::mem::replace(&mut previous, sha(c))),
                });
            }
            let landings = Landings {
                all,
                ..Landings::default()
            };
            Self {
                mains: Mains::default(),
                landings,
            }
        }

        /// Build `n` of batch `batch` on `head` and, where it has a status, its test run.
        fn ran(
            &mut self,
            n: u32,
            (batch, head, unit): (&str, char, &str),
            (platform, arch): (&str, &str),
            build: &str,
            run: Option<&str>,
        ) {
            let (id, test) = (
                format!("20270101-0100{n:02}-aa0000"),
                format!("20270101-0200{n:02}-bb0000"),
            );
            let scope = json!({
                "purpose": "main", "batch": batch, "repo": "demo", "head": sha(head), "unit": unit,
                "platform": platform, "arch": arch, "id": id,
            });
            let mut value = scope.clone();
            value["ask"] = json!(format!("ask-{n}"));
            value["host"] = json!("build-a");
            value["status"] = json!(build);
            if build == "pass" {
                value["handoff"] = json!({ "run": test, "test_plan": [] });
            }
            let event = value.clone();
            value["asked"] = json!({ "request": { "body": scope.clone() } });
            self.mains.put(&format!("{BUILD}{id}"), &value, |_| true);
            if let Some(status) = run {
                let mut value = scope;
                value["id"] = json!(test);
                value["build"] = json!(id);
                value["builder"] = json!("build-a");
                value["ask"] = event["ask"].clone();
                value["status"] = json!(status);
                value["asked"] = json!({ "event": { "body": event } });
                self.mains.put(&format!("{RUN}{test}"), &value, |_| true);
            }
        }

        fn row(&self) -> Value {
            self.mains.rows(Some(&self.landings)).remove(0)
        }

        /// The first letter of each tested commit, and the landings after it.
        fn tested(&self) -> Vec<(char, Option<u64>)> {
            (self.row()["tested"].as_array().unwrap().iter())
                .map(|t| {
                    let head = t["head"].as_str().unwrap().chars().next().unwrap();
                    (head, t["later"].as_u64())
                })
                .collect()
        }
    }

    #[test]
    fn a_batch_is_tested_once_each_platform_has_passed_its_build_and_tests() {
        let of = ("one", 'b', "cli");
        let mut main = Main::landed("abcd");
        main.ran(1, of, LINUX, "pass", Some("pass"));
        for (build, run, state) in [
            ("running", None, "running"),
            ("pass", None, "running"),
            ("pass", Some("running"), "running"),
            ("fail", None, "failed"),
            ("not-run", None, "not-run"),
            ("pass", Some("fail"), "failed"),
            ("pass", Some("not-run"), "not-run"),
            ("pass", Some("stopped"), "not-run"),
        ] {
            let mut main = Main::landed("abcd");
            main.ran(1, of, LINUX, "pass", Some("pass"));
            main.ran(2, of, MAC, build, run);
            assert!(main.tested().is_empty(), "{build} {run:?}");
            let newest = &main.row()["newest"];
            assert_eq!(newest["state"], state, "{build} {run:?}");
            assert_eq!(newest["head"], sha('b'));
            let wrong = json!([{ "unit": "cli", "platform": "macos-arm64" }]);
            let none = json!([]);
            let of = if state == "running" { none } else { wrong };
            assert_eq!(newest["of"], of, "{build} {run:?}");
        }
        main.ran(2, of, MAC, "pass", Some("pass"));
        assert_eq!(main.tested(), [('b', Some(2))]);
        let row = main.row();
        assert!(row.get("newest").is_none());
        let ran = json!([
            { "unit": "cli", "platform": "linux-x86_64" },
            { "unit": "cli", "platform": "macos-arm64" },
        ]);
        assert_eq!(row["tested"][0]["ran"], ran);
    }

    #[test]
    fn a_platform_without_an_applicable_test_holds_nothing_up_but_proves_nothing_alone() {
        let of = ("one", 'a', "cli");
        let mut main = Main::landed("a");
        main.ran(1, of, LINUX, "pass", Some("skipped"));
        assert!(main.tested().is_empty());
        assert_eq!(main.row()["newest"]["state"], "no-tests");
        main.ran(2, of, MAC, "pass", Some("pass"));
        assert_eq!(main.tested(), [('a', Some(0))]);
    }

    #[test]
    fn the_latest_is_by_the_place_on_main_and_stays_while_a_newer_one_fails() {
        let mut main = Main::landed("abcd");
        main.ran(1, ("one", 'c', "cli"), LINUX, "pass", Some("pass"));
        main.ran(2, ("two", 'a', "cli"), LINUX, "pass", Some("pass"));
        assert_eq!(main.tested(), [('c', Some(1))]);
        main.ran(3, ("three", 'd', "cli"), LINUX, "pass", Some("fail"));
        assert_eq!(main.tested(), [('c', Some(1))]);
        assert_eq!(main.row()["newest"]["state"], "failed");
    }

    #[test]
    fn a_later_batch_of_one_unit_does_not_speak_for_the_others() {
        let mut main = Main::landed("abc");
        main.ran(1, ("one", 'a', "cli"), LINUX, "pass", Some("pass"));
        main.ran(2, ("one", 'a', "kit"), LINUX, "pass", Some("pass"));
        main.ran(3, ("two", 'c', "cli"), LINUX, "pass", Some("pass"));
        assert_eq!(main.tested(), [('c', Some(0)), ('a', Some(2))]);
        let kit = json!([{ "unit": "kit", "platform": "linux-x86_64" }]);
        assert_eq!(main.row()["tested"][1]["ran"], kit);
    }

    #[test]
    fn a_batch_of_two_heads_or_with_a_record_that_does_not_fit_is_not_tested() {
        let mut main = Main::landed("ab");
        main.ran(1, ("one", 'a', "cli"), LINUX, "pass", Some("pass"));
        main.ran(2, ("one", 'b', "cli"), MAC, "pass", Some("pass"));
        assert!(main.tested().is_empty());
        assert_eq!(main.row()["newest"]["head"], Value::Null);

        let mut main = Main::landed("ab");
        main.ran(1, ("one", 'a', "cli"), LINUX, "pass", Some("pass"));
        let bad = json!({ "purpose": "main", "repo": "demo", "batch": "one", "status": "pass" });
        let name = format!("{BUILD}20270101-010002-aa0000");
        assert!(main.mains.put(&name, &bad, |_| false));
        assert!(main.tested().is_empty());
        main.mains.keep(BUILD, &BTreeSet::new());
        assert!(main.mains.rows(None).is_empty());
    }

    #[test]
    fn a_run_counts_only_for_the_build_as_it_was_handed_over() {
        let mut main = Main::landed("a");
        main.ran(1, ("one", 'a', "cli"), LINUX, "pass", Some("pass"));
        let run = format!("{RUN}20270101-020001-bb0000");
        let plan = json!([{ "name": "unit", "status": "planned" }]);
        main.mains.0.get_mut(&run).unwrap().handed[HANDED.len() - 1]["test_plan"] = plan;
        assert!(main.tested().is_empty());
        assert_eq!(main.row()["newest"]["state"], "not-run");
    }

    #[test]
    fn landings_are_counted_from_any_commit_that_they_name() {
        let mut landings = Main::landed("abcd").landings;
        // `b` and `c` landed as one train, which ended at `c`.
        landings.all[1].main = sha('c');
        let after = |l: &Landings, head| l.stand("demo", &sha(head)).map(|s| (s.after, s.unsure));
        for (head, later) in [('a', 3), ('b', 2), ('c', 1), ('d', 0), ('0', 4)] {
            assert_eq!(after(&landings, head), Some((later, false)), "{head}");
        }
        assert_eq!(after(&landings, 'e'), None);
        assert!(landings.stand("other", &sha('a')).is_none());
        // A landing that cannot be read can be missing after `b` and not after `c`.
        landings.unsure = 25;
        assert_eq!(after(&landings, 'b'), Some((2, true)));
        assert_eq!(after(&landings, 'c'), Some((1, false)));
    }

    #[test]
    fn without_the_landings_the_commit_is_told_and_no_count() {
        let mut main = Main::landed("ab");
        main.ran(1, ("one", 'a', "cli"), LINUX, "pass", Some("pass"));
        let row = main.mains.rows(None).remove(0);
        assert_eq!(row["tested"][0]["head"], sha('a'));
        assert_eq!(row["tested"][0]["later"], Value::Null);
    }
}
