//! Up to which commit each main is tested in full, and how many landings came after it
//! (hgl-ai#7985). A full run of a fixed main is a batch: a build for each platform of each unit
//! asked for, and the test run that each passing build reserves ("Full runs of a fixed main",
//! `contracts/README.md`).
//!
//! A batch counts only as a whole. The `matrix` of its requests names each build that it should
//! hold (hgl-ai#8012): each of them is there and passed, and so did the test run of each.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use serde_json::{Value, json};

use crate::{
    first::{BUILD, RUN, second, set},
    landings::{Landings, Order},
};

/// The contract that a build or a run of a fixed main has in place of its source's.
pub fn contract(name: &str, value: &Value) -> Option<&'static str> {
    // One that lost its own purpose can still have the one that it was asked for.
    let asked = ["request", "event"].map(|from| &value["asked"][from]["body"]);
    let main = |of: &Value| of["purpose"] == "main";
    if !main(value) && !asked.into_iter().any(main) {
        None
    } else if name.starts_with(BUILD) {
        Some("doc.builder.build.v5")
    } else if name.starts_with(RUN) {
        Some("doc.tester.run.v3")
    } else {
        None
    }
}

/// What a build and its test run must agree on, as the tester has it (`check_build` in
/// `units/tester/src/plan/fixed.rs`).
const HANDED: [&str; 15] = [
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
    "main_head",
    "recipe_rev",
    "checkout_sha",
    "packed",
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

/// A build that a batch should hold.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Listed {
    id: String,
    unit: String,
    platform: String,
}

impl Listed {
    fn is(&self, build: &Job) -> bool {
        (&self.unit, &self.platform) == (&build.unit, &build.platform)
    }
}

#[derive(Debug, PartialEq)]
struct Job {
    repo: String,
    batch: String,
    head: String,
    unit: String,
    platform: String,
    came: Came,
    /// Of a build that can be relied on: the tip of main that its builder saw.
    seen: Option<String>,
    /// Of a build what it hands over, of a run what it took.
    handed: Value,
    /// The rows of resources in the same. The build's record alone can have more.
    resources: Value,
    /// Of a build what its request says that the batch should hold.
    matrix: Option<Arc<[Listed]>>,
}

/// The records have the wire's name of the processor, the units' platforms the other.
fn platform(os: &str, arch: &str) -> String {
    format!("{os}-{}", arch.replace("aarch64", "arm64"))
}

/// `None` where it does not say what the batch should hold: it is absent, it is empty or it names
/// a build or a platform of a unit twice.
fn matrix(value: &Value) -> Option<Arc<[Listed]>> {
    let rows: Vec<_> = (value.as_array()?.iter())
        .map(|row| {
            let text = |field: &str| row[field].as_str();
            Some(Listed {
                id: text("id")?.to_owned(),
                unit: text("unit")?.to_owned(),
                platform: platform(text("platform")?, text("arch")?),
            })
        })
        .collect::<Option<_>>()?;
    let ids: BTreeSet<_> = rows.iter().map(|row| &row.id).collect();
    let pairs: BTreeSet<_> = rows.iter().map(|row| (&row.unit, &row.platform)).collect();
    let once = ids.len() == rows.len() && pairs.len() == rows.len();
    (once && !rows.is_empty()).then(|| rows.into())
}

/// Whether the steps of a run that passed or had nothing to run are those of its plan, in its
/// order: each planned one passed, and each other one is skipped for the plan's reason. The tester
/// holds its record to the same (`check_rows` in `units/tester/src/plan/fixed.rs`).
fn follows_plan(run: &Value, plan: &Value) -> bool {
    let (Some(steps), Some(plan)) = (run["steps"].as_array(), plan.as_array()) else {
        return false;
    };
    let planned = |row: &Value| row["status"] == "planned";
    let fits = |(step, row): (&Value, &Value)| {
        step["name"] == row["name"]
            && if planned(row) {
                step["status"] == "pass"
            } else {
                step["status"] == "skipped" && step["reason"] == row["reason"]
            }
    };
    (run["status"] == "skipped") != plan.iter().any(planned)
        && steps.len() == plan.len()
        && steps.iter().zip(plan).all(fits)
}

fn same(a: &Value, b: &Value, fields: &[&str]) -> bool {
    fields.iter().all(|field| a[*field] == b[*field])
}

/// An envelope can leave out its repository and its head. What it states is that of `body`.
fn about_fits(env: &Value, body: &Value) -> bool {
    let about = &env["about"];
    (["repo", "head"].iter()).all(|field| about[*field].is_null() || about[*field] == body[*field])
}

/// Whether the build has each row of resources that its run took.
fn has_resources(build: &Value, run: &Value) -> bool {
    let known = build.as_array();
    (run.as_array().into_iter().flatten()).all(|row| known.is_some_and(|rows| rows.contains(row)))
}

fn job(name: &str, value: &Value, accepted: bool) -> Option<Job> {
    let build = name.starts_with(BUILD);
    let request = &value["asked"]["request"];
    let (fits, scope, handed) = if build {
        let asked = &request["body"];
        let fits = asked["id"] == value["id"]
            && value["id"].as_str() == name.strip_prefix(BUILD)
            && request["env"]["id"] == value["ask"]
            && about_fits(&request["env"], value);
        (fits, asked, value)
    } else {
        let env = &value["asked"]["event"]["env"];
        let event = &value["asked"]["event"]["body"];
        // The event is from the builder that it names.
        let sender = env["sender"]
            .as_str()
            .and_then(|from| from.strip_prefix("builder."));
        let fits = event["id"] == value["build"]
            && event["host"] == value["builder"]
            && event["handoff"]["run"] == value["id"]
            && same(event, value, &["ask", "tree"])
            && sender.is_some()
            && sender == event["host"].as_str()
            && about_fits(env, event);
        (fits, event, event)
    };
    // A record that lost a part of its scope still belongs to the batch that it was asked for.
    let text = |field: &str| {
        let said = scope[field].as_str().or_else(|| value[field].as_str());
        said.unwrap_or_default().to_owned()
    };
    let (repo, batch) = (text("repo"), text("batch"));
    // Without these a build can be put nowhere. A run is found by its build.
    if build && (repo.is_empty() || batch.is_empty()) {
        return None;
    }
    // What was built is the commit that was asked for.
    let checkout = &handed["checkout_sha"];
    let right = checkout.is_null() || *checkout == handed["head"];
    let good = accepted && fits && right && same(value, scope, &SCOPE);
    let came = match value["status"].as_str() {
        _ if !good => Came::NotRun,
        // A failure counts whatever its steps are.
        Some("pass" | "skipped")
            if !build && !follows_plan(value, &handed["handoff"]["test_plan"]) =>
        {
            Came::NotRun
        }
        Some("queued" | "paused" | "running") => Came::Open,
        Some("pass") => Came::Pass,
        Some("skipped") => Came::Empty,
        Some("fail") => Came::Fail,
        _ => Came::NotRun,
    };
    let seen = (build && good).then(|| value["main_head"].as_str().map(str::to_owned));
    Some(Job {
        repo,
        batch,
        seen: seen.flatten(),
        head: text("head"),
        unit: text("unit"),
        platform: platform(&text("platform"), &text("arch")),
        came,
        handed: HANDED.iter().map(|field| handed[*field].clone()).collect(),
        resources: handed["resources"].clone(),
        matrix: matrix(&scope["matrix"]).filter(|_| build),
    })
}

/// Every build and run of a fixed main that the hub has, by its document's name.
#[derive(Default)]
pub struct Mains {
    jobs: BTreeMap<String, Job>,
    /// Each matrix once: every build of a batch has the whole of it.
    matrices: BTreeSet<Arc<[Listed]>>,
}

struct Batch<'a> {
    /// The second of its newest build. What follows in an ID is no order.
    made: &'a str,
    heads: BTreeSet<&'a str>,
    /// Each unit and platform, with what came of its build and its tests.
    jobs: Vec<(&'a str, &'a str, Came)>,
    /// Each unit and platform that it should hold and has no record of. `None`: its records do
    /// not say, or not all the same, what it should hold.
    missing: Option<BTreeSet<(&'a str, &'a str)>>,
}

impl<'a> Batch<'a> {
    /// The batch of these builds, by ID.
    fn new(builds: &BTreeMap<&'a str, &'a Job>, came: impl Fn(&Job) -> Came) -> Self {
        let mut matrices = builds.values().map(|build| build.matrix.as_ref());
        let first = matrices.next().flatten();
        let listed: Option<BTreeMap<&str, &Listed>> = first
            .filter(|first| matrices.all(|other| other == Some(first)))
            .map(|rows| rows.iter().map(|row| (row.id.as_str(), row)).collect());
        let jobs = (builds.iter()).map(|(id, build)| {
            // One that the batch should not hold stands in for none, but its failure counts.
            let outside = (listed.as_ref())
                .is_some_and(|rows| !rows.get(id).is_some_and(|row| row.is(build)));
            let came = match came(build) {
                Came::Fail => Came::Fail,
                _ if outside => Came::NotRun,
                came => came,
            };
            (build.unit.as_str(), build.platform.as_str(), came)
        });
        let heads = builds.values().map(|build| build.head.as_str());
        Self {
            made: (builds.keys().map(|id| second(id).unwrap_or(id)).max()).unwrap_or_default(),
            heads: heads.filter(|head| !head.is_empty()).collect(),
            jobs: jobs.collect(),
            missing: listed.as_ref().map(|rows| {
                (rows.iter())
                    .filter(|(id, row)| !builds.get(*id).is_some_and(|build| row.is(build)))
                    .map(|(_, row)| (row.unit.as_str(), row.platform.as_str()))
                    .collect()
            }),
        }
    }

    fn state(&self) -> &'static str {
        let any = |came: Came| self.jobs.iter().any(|(_, _, c)| *c == came);
        if any(Came::Fail) {
            "failed"
        } else if any(Came::NotRun) || self.heads.len() != 1 {
            "not-run"
        } else if any(Came::Open) {
            "running"
        } else if self.missing.is_none() {
            "unknown"
        } else if self.missing.as_ref().is_some_and(|rows| !rows.is_empty()) {
            "incomplete"
        } else if any(Came::Pass) {
            "passed"
        } else {
            "no-tests"
        }
    }

    /// Whether a test of the unit passed. One of another unit says nothing about it.
    fn proves(&self, unit: &str) -> bool {
        let passed = |(of, _, came): &(&str, &str, Came)| *of == unit && *came == Came::Pass;
        self.jobs.iter().any(passed)
    }

    /// What the page is told of it: of a failure or of no result also where that was.
    fn told(&self) -> Value {
        let state = self.state();
        let why = match state {
            "failed" => Some(Came::Fail),
            "not-run" => Some(Came::NotRun),
            _ => None,
        };
        let of = (self.jobs.iter())
            .filter(|(_, _, came)| Some(*came) == why)
            .map(|(unit, platform, _)| (*unit, *platform));
        // Of several heads none is the batch's.
        let head = self.heads.first().filter(|_| self.heads.len() == 1);
        let missing = self.missing.iter().flatten().copied();
        json!({
            "head": head, "state": state, "of": pairs(of.collect()),
            "missing": pairs(missing.collect()),
        })
    }
}

fn pairs(rows: BTreeSet<(&str, &str)>) -> Value {
    rows.into_iter()
        .map(|(unit, platform)| json!({ "unit": unit, "platform": platform }))
        .collect()
}

impl Mains {
    /// Whether this changes what is held. `accepts`: whether a document is as its contract has it.
    pub fn put(&mut self, name: &str, value: &Value, accepts: impl Fn(&str) -> bool) -> bool {
        let new = contract(name, value)
            .filter(|_| value["withdrawn"] != true)
            .and_then(|contract| job(name, value, accepts(contract)))
            .map(|mut job| {
                job.matrix = job.matrix.map(|rows| self.shared(rows));
                job
            });
        set(&mut self.jobs, name, new)
    }

    fn shared(&mut self, rows: Arc<[Listed]>) -> Arc<[Listed]> {
        if let Some(held) = self.matrices.get(&rows) {
            return held.clone();
        }
        self.matrices.insert(rows.clone());
        rows
    }

    /// Keep of the documents under `of` those with one of these names.
    pub fn keep(&mut self, of: &str, names: &BTreeSet<String>) {
        self.jobs
            .retain(|name, _| !name.starts_with(of) || names.contains(name));
        self.matrices.retain(|rows| Arc::strong_count(rows) > 1);
    }

    fn batches(&self) -> BTreeMap<&str, BTreeMap<&str, Batch<'_>>> {
        let mut repos: BTreeMap<&str, BTreeMap<&str, BTreeMap<&str, &Job>>> = BTreeMap::new();
        for (name, build) in &self.jobs {
            if let Some(id) = name.strip_prefix(BUILD) {
                let batches = repos.entry(&build.repo).or_default();
                let builds = batches.entry(&build.batch).or_default();
                builds.insert(id, build);
            }
        }
        let came = |build: &Job| match build.came {
            Came::Pass => self.tested(build),
            came => came,
        };
        let batch = |(name, builds)| (name, Batch::new(&builds, came));
        (repos.into_iter())
            .map(|(repo, batches)| (repo, batches.into_iter().map(batch).collect()))
            .collect()
    }

    /// What came of the tests of a build that passed.
    fn tested(&self, build: &Job) -> Came {
        let handoff = &build.handed[HANDED.len() - 1];
        let run = handoff["run"].as_str().unwrap_or_default();
        match self.jobs.get(&format!("{RUN}{run}")) {
            // The tester has not taken it yet.
            None => Came::Open,
            Some(run)
                if run.handed == build.handed
                    && has_resources(&build.resources, &run.resources) =>
            {
                run.came
            }
            Some(_) => Came::NotRun,
        }
    }

    /// A row for each repository. `tested` has the newest main on which each unit passed, the
    /// newest main first. Where the records do not say which of two is newer both are there,
    /// each with `unordered`. `others` has those beyond a few for a unit, each with the units that
    /// it was left out for: one can have a row for another unit. `newest` has the last batch,
    /// where that is not one that passed. Of batches of one second none is known to be the last:
    /// it has them all, unless each passed.
    /// `landings`: `None` while they are not read, and then no row has a count.
    pub fn rows(&self, landings: Option<&Landings>) -> Vec<Value> {
        (self.batches().into_iter())
            .map(|(repo, batches)| {
                let builds = self.jobs.values().filter(|job| job.repo == repo);
                let seen = builds.filter_map(|job| Some((job.head.as_str(), job.seen.as_deref()?)));
                let order = Order::new(repo, landings, seen);
                let (tested, others) = tested(&batches, &order);
                let mut row = json!({ "repo": repo, "tested": tested, "others": others });
                let last = batches.values().map(|b| b.made).max();
                let newest = || batches.values().filter(|b| Some(b.made) == last);
                if newest().any(|b| b.state() != "passed") {
                    row["newest"] = newest().map(Batch::told).collect();
                }
                row
            })
            .collect()
    }
}

/// Of the commits of one unit whose order is not known, how many are shown in full.
const FEW: usize = 3;

/// The rows of the tested commits, and the further commits of which the order is not known, each
/// with the units that have no row for it.
fn tested(batches: &BTreeMap<&str, Batch<'_>>, order: &Order<'_>) -> (Value, Value) {
    // Of each unit and commit the last batch.
    let mut last: BTreeMap<&str, BTreeMap<&str, &Batch>> = BTreeMap::new();
    let mut heads: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for batch in batches.values().filter(|b| b.state() == "passed") {
        let units: BTreeSet<&str> = batch.jobs.iter().map(|(unit, ..)| *unit).collect();
        for unit in units.into_iter().filter(|unit| batch.proves(unit)) {
            let head = batch.heads.first().copied().unwrap_or_default();
            let held = last.entry(unit).or_default().entry(head).or_insert(batch);
            if held.made < batch.made {
                *held = batch;
            }
            heads.entry(head).or_default().insert(unit);
        }
    }
    // Of each unit every commit that no other one is known to follow.
    let later = order.tested_later(&heads);
    let mut shown: BTreeMap<(&str, &str), BTreeSet<&str>> = BTreeMap::new();
    let mut others: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (unit, commits) in &last {
        let mut open: Vec<_> = (commits.iter())
            .filter(|(head, _)| !later.get(*head).is_some_and(|units| units.contains(unit)))
            .map(|(head, batch)| (order.knows(head), batch.made, *head))
            .collect();
        // First those with a known place, then the last tested.
        open.sort_unstable_by(|a, b| b.cmp(a));
        let more = open.split_off(open.len().min(FEW));
        for (_, _, head) in more {
            others.entry(head).or_default().insert(unit);
        }
        for (_, made, head) in open {
            shown.entry((made, head)).or_default().insert(unit);
        }
    }

    // The newest main first, and where that is not known the last one tested.
    let mut left: Vec<_> = shown.into_iter().collect();
    let all: BTreeSet<&str> = left.iter().map(|((_, head), _)| *head).collect();
    let stands: BTreeMap<_, _> = all.iter().map(|h| (*h, order.stand(h))).collect();
    let newer = |a: &str, b: &str| stands[b].is_before(a);
    let mut rows = Vec::new();
    while !left.is_empty() {
        let first = |((_, head), _): &((&str, &str), _)| {
            !left.iter().any(|((_, other), _)| newer(other, head))
        };
        let at = left.iter().rposition(first).unwrap_or(left.len() - 1);
        let ((_, head), units) = left.remove(at);
        let ran: BTreeSet<_> = (units.iter())
            .flat_map(|unit| {
                let jobs = last[unit][head].jobs.iter();
                // One without an applicable test ran none.
                jobs.filter(move |(of, _, came)| of == unit && *came == Came::Pass)
                    .map(|(unit, platform, _)| (*unit, *platform))
            })
            .collect();
        let count = stands[head].count();
        let open = |o: &&str| **o != *head && !newer(o, head) && !newer(head, o);
        rows.push(json!({
            "head": head,
            "ran": ran.into_iter()
                .map(|(unit, platform)| json!({ "unit": unit, "platform": platform }))
                .collect::<Value>(),
            "later": count.map(|(later, _)| later),
            "more": count.is_some_and(|(_, more)| more),
            "unordered": all.iter().any(open),
        }));
    }
    let others = (others.into_iter())
        .map(|(head, units)| json!({ "head": head, "units": units }))
        .collect();
    (rows.into(), others)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::landings::tests::sha;

    const LINUX: (&str, &str) = ("linux", "x86_64");
    const MAC: (&str, &str) = ("macos", "aarch64");

    type Change = fn(&mut Value);

    struct Main {
        mains: Mains,
        landings: Landings,
        /// The main that a builder sees.
        tip: char,
        /// The end of each ID.
        hash: &'static str,
        /// Of each batch its builds and its matrix.
        batches: BTreeMap<String, (Vec<Value>, Vec<Value>)>,
    }

    impl Main {
        /// Landings `a`, `b`, `c` and so on, one onto the other.
        fn landed(commits: &str) -> Self {
            Self {
                mains: Mains::default(),
                landings: Landings::chain(commits),
                tip: commits.chars().last().unwrap(),
                hash: "aa0000",
                batches: BTreeMap::new(),
            }
        }

        /// Let each request of the batch name this build too. The matrix by now.
        fn asked(&mut self, batch: &str, build: &Value) -> Value {
            let (builds, matrix) = self.batches.entry(batch.to_owned()).or_default();
            matrix.push(json!({
                "unit": build["unit"], "platform": build["platform"], "arch": build["arch"],
                "id": build["id"],
            }));
            for build in builds {
                build["asked"]["request"]["body"]["matrix"] = json!(matrix);
                let name = format!("{BUILD}{}", build["id"].as_str().unwrap());
                self.mains.put(&name, build, |_| true);
            }
            json!(matrix)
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
                format!("20270101-0100{n:02}-{}", self.hash),
                format!("20270101-0200{n:02}-{}", self.hash),
            );
            let scope = json!({
                "purpose": "main", "batch": batch, "repo": "demo", "head": sha(head), "unit": unit,
                "platform": platform, "arch": arch, "id": id,
            });
            // A run without an applicable test has a plan that leaves each out.
            let none = run == Some("skipped");
            let row = |status: &str| match none {
                true => json!({ "name": "unit", "status": "skipped", "reason": "not here" }),
                false => json!({ "name": "unit", "status": status }),
            };
            let plan = json!([row("planned")]);
            let mut value = scope.clone();
            value["ask"] = json!(format!("ask-{n}"));
            value["host"] = json!("build-a");
            value["status"] = json!(build);
            value["main_head"] = json!(sha(self.tip));
            if build == "pass" {
                value["checkout_sha"] = json!(sha(head));
                value["handoff"] = json!({ "run": test, "test_plan": plan });
            }
            let event = value.clone();
            let env = json!({ "id": value["ask"] });
            value["asked"] = json!({ "request": { "env": env, "body": scope.clone() } });
            let builds = &mut self.batches.entry(batch.to_owned()).or_default().0;
            builds.push(value);
            self.asked(batch, &scope);
            if let Some(status) = run {
                let mut value = scope;
                value["id"] = json!(test);
                value["build"] = json!(id);
                value["builder"] = json!("build-a");
                value["ask"] = event["ask"].clone();
                value["status"] = json!(status);
                value["steps"] = json!([row(status)]);
                let env = json!({ "sender": "builder.build-a" });
                value["asked"] = json!({ "event": { "env": env, "body": event } });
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
            let newest = &main.row()["newest"][0];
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
        assert_eq!(main.row()["newest"][0]["state"], "no-tests");
        main.ran(2, of, MAC, "pass", Some("pass"));
        assert_eq!(main.tested(), [('a', Some(0))]);
        // The platform without a test is not among those that ran.
        let ran = json!([{ "unit": "cli", "platform": "macos-arm64" }]);
        assert_eq!(main.row()["tested"][0]["ran"], ran);
    }

    #[test]
    fn the_latest_is_by_the_place_on_main_and_stays_while_a_newer_one_fails() {
        let mut main = Main::landed("abcd");
        main.ran(1, ("one", 'c', "cli"), LINUX, "pass", Some("pass"));
        main.ran(2, ("two", 'a', "cli"), LINUX, "pass", Some("pass"));
        assert_eq!(main.tested(), [('c', Some(1))]);
        main.ran(3, ("three", 'd', "cli"), LINUX, "pass", Some("fail"));
        assert_eq!(main.tested(), [('c', Some(1))]);
        assert_eq!(main.row()["newest"][0]["state"], "failed");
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
        assert_eq!(main.row()["newest"][0]["head"], Value::Null);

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
        let run = format!("{RUN}20270101-020001-aa0000");
        let plan = json!([{ "name": "other", "status": "planned" }]);
        main.mains.jobs.get_mut(&run).unwrap().handed[HANDED.len() - 1]["test_plan"] = plan;
        assert!(main.tested().is_empty());
        assert_eq!(main.row()["newest"][0]["state"], "not-run");
    }

    /// Build 1 of batch `one` passed and so did its tests, whose record `change` was made to.
    fn run_with(change: impl Fn(&mut Value)) -> Main {
        let mut main = Main::landed("a");
        main.ran(1, ("one", 'a', "cli"), LINUX, "pass", None);
        let night = json!({ "name": "night", "status": "skipped", "reason": "nightly" });
        let id = "20270101-020001-aa0000";
        let build = &mut main.batches.get_mut("one").unwrap().0[0];
        build["handoff"]["test_plan"] = json!([{ "name": "unit", "status": "planned" }, night]);
        let name = format!("{BUILD}{}", build["id"].as_str().unwrap());
        main.mains.put(&name, build, |_| true);
        let mut run = json!({
            "id": id, "build": build["id"], "builder": build["host"], "ask": build["ask"],
            "status": "pass", "steps": [{ "name": "unit", "status": "pass" }, night],
            "asked": { "event": { "env": { "sender": "builder.build-a" }, "body": build } },
        });
        for field in SCOPE {
            run[field] = build[field].clone();
        }
        change(&mut run);
        main.mains.put(&format!("{RUN}{id}"), &run, |_| true);
        main
    }

    #[test]
    fn a_pass_counts_only_with_the_steps_of_its_plan() {
        assert_eq!(run_with(|_| ()).tested(), [('a', Some(0))]);
        let wrong: [(&str, Change); 8] = [
            ("another name", |r| r["steps"][0]["name"] = json!("other")),
            ("another order", |r| {
                r["steps"].as_array_mut().unwrap().reverse();
            }),
            ("one too few", |r| {
                r["steps"].as_array_mut().unwrap().pop();
            }),
            ("one too many", |r| {
                let more = json!({ "name": "more", "status": "pass" });
                r["steps"].as_array_mut().unwrap().push(more);
            }),
            ("a planned one skipped", |r| {
                r["steps"][0]["status"] = json!("skipped");
            }),
            ("another reason", |r| r["steps"][1]["reason"] = json!("?")),
            ("no steps", |r| r["steps"] = Value::Null),
            ("nothing to run", |r| r["status"] = json!("skipped")),
        ];
        for (what, change) in wrong {
            let main = run_with(change);
            assert!(main.tested().is_empty(), "{what}");
            assert_eq!(main.row()["newest"][0]["state"], "not-run", "{what}");
        }
        // A failure stays one.
        let failed = run_with(|r| {
            r["status"] = json!("fail");
            r["steps"] = json!([]);
        });
        assert_eq!(failed.row()["newest"][0]["state"], "failed");
    }

    #[test]
    fn a_run_counts_only_with_what_the_tester_compares_with_its_build() {
        let wrong: [(&str, Change); 5] = [
            ("main_head", |r| {
                r["asked"]["event"]["body"]["main_head"] = json!(sha('b'));
            }),
            ("packed", |r| {
                r["asked"]["event"]["body"]["packed"] = json!(["unit"]);
            }),
            ("resources", |r| {
                r["asked"]["event"]["body"]["resources"] = json!([{ "step": "unit" }]);
            }),
            ("another head", |r| {
                r["asked"]["event"]["env"]["about"] = json!({ "head": sha('b') });
            }),
            ("another sender", |r| {
                r["asked"]["event"]["env"]["sender"] = json!("builder.other");
            }),
        ];
        for (what, change) in wrong {
            let main = run_with(change);
            assert!(main.tested().is_empty(), "{what}");
            assert_eq!(main.row()["newest"][0]["state"], "not-run", "{what}");
        }
        // The build's record alone can have rows of resources.
        let mut main = run_with(|_| ());
        let mut build = main.batches["one"].0[0].clone();
        build["resources"] = json!([{ "step": "unit" }]);
        let name = format!("{BUILD}20270101-010001-aa0000");
        main.mains.put(&name, &build, |_| true);
        assert_eq!(main.tested(), [('a', Some(0))]);
    }

    #[test]
    fn a_build_counts_only_for_the_request_that_it_answers() {
        let wrong: [(&str, Change); 4] = [
            ("another request", |b| {
                b["asked"]["request"]["env"]["id"] = json!("ask-9");
            }),
            ("no ID", |b| b["asked"]["request"]["env"] = Value::Null),
            ("another head", |b| {
                b["asked"]["request"]["env"]["about"] = json!({ "head": sha('b') });
            }),
            ("another repository", |b| {
                b["asked"]["request"]["env"]["about"] = json!({ "repo": "other" });
            }),
        ];
        for (what, change) in wrong {
            let mut main = run_with(|_| ());
            let mut build = main.batches["one"].0[0].clone();
            change(&mut build);
            let name = format!("{BUILD}20270101-010001-aa0000");
            main.mains.put(&name, &build, |_| true);
            assert!(main.tested().is_empty(), "{what}");
            assert_eq!(main.row()["newest"][0]["state"], "not-run", "{what}");
        }
    }

    #[test]
    fn a_batch_counts_once_each_build_that_it_should_hold_is_there() {
        let of = ("one", 'a', "cli");
        let arm = json!({
            "unit": "cli", "platform": "linux", "arch": "aarch64", "id": "20270101-010002-aa0000",
        });
        let missing = json!([{ "unit": "cli", "platform": "linux-arm64" }]);
        for (run, state) in [
            ("pass", "incomplete"),
            ("skipped", "incomplete"),
            ("running", "running"),
            ("fail", "failed"),
        ] {
            let mut main = Main::landed("a");
            main.ran(1, of, LINUX, "pass", Some(run));
            // The request for the other platform is refused.
            main.asked("one", &arm);
            assert!(main.tested().is_empty(), "{run}");
            let newest = &main.row()["newest"][0];
            assert_eq!(newest["state"], state, "{run}");
            assert_eq!(newest["missing"], missing, "{run}");
        }

        // A build of that platform with another ID does not stand in for it.
        let mut main = Main::landed("a");
        main.ran(1, of, LINUX, "pass", Some("pass"));
        main.asked("one", &arm);
        let mut other = main.batches["one"].0[0].clone();
        for (field, to) in [("id", "20270101-010003-aa0000"), ("arch", "aarch64")] {
            other[field] = json!(to);
            other["asked"]["request"]["body"][field] = json!(to);
        }
        let name = format!("{BUILD}20270101-010003-aa0000");
        main.mains.put(&name, &other, |_| true);
        assert!(main.tested().is_empty());
        let newest = &main.row()["newest"][0];
        assert_eq!(newest["state"], "not-run");
        assert_eq!(newest["missing"], missing);
    }

    #[test]
    fn a_batch_that_does_not_say_what_it_should_hold_is_not_tested() {
        let of = ("one", 'a', "cli");
        let changes: [(&str, Change); 3] = [
            ("none", |m| *m = Value::Null),
            ("empty", |m| *m = json!([])),
            ("another than the other build's", |m| {
                m.as_array_mut().unwrap().pop();
            }),
        ];
        for (what, change) in changes {
            let mut main = Main::landed("a");
            main.ran(1, of, LINUX, "pass", Some("pass"));
            main.ran(2, of, MAC, "pass", Some("pass"));
            assert_eq!(main.tested().len(), 1, "{what}");
            let mut build = main.batches["one"].0[0].clone();
            change(&mut build["asked"]["request"]["body"]["matrix"]);
            let name = format!("{BUILD}20270101-010001-aa0000");
            main.mains.put(&name, &build, |_| true);
            assert!(main.tested().is_empty(), "{what}");
            let newest = &main.row()["newest"][0];
            assert_eq!(newest["state"], "unknown", "{what}");
            assert_eq!(newest["missing"], json!([]), "{what}");
        }
        // The same platform twice, in each request.
        let mut main = Main::landed("a");
        main.ran(1, of, LINUX, "pass", Some("pass"));
        let mut twice = main.batches["one"].1[0].clone();
        twice["id"] = json!("20270101-010009-aa0000");
        main.asked("one", &twice);
        assert_eq!(main.row()["newest"][0]["state"], "unknown");
    }

    #[test]
    fn of_two_batches_of_one_second_both_outcomes_are_told() {
        let mut main = Main::landed("ab");
        main.hash = "ffffff";
        main.ran(1, ("one", 'a', "cli"), LINUX, "pass", Some("pass"));
        main.hash = "000001";
        main.ran(1, ("two", 'b', "cli"), LINUX, "pass", Some("fail"));
        assert_eq!(main.tested(), [('a', Some(1))]);
        let row = main.row();
        let newest = row["newest"].as_array().expect("the failure is told");
        let told: Vec<_> = (newest.iter())
            .map(|b| (b["head"].clone(), b["state"].as_str().unwrap()))
            .collect();
        let both = [(json!(sha('a')), "passed"), (json!(sha('b')), "failed")];
        assert_eq!(told, both);
        // A later one that passed stands for both.
        main.ran(2, ("three", 'b', "cli"), LINUX, "pass", Some("pass"));
        assert!(main.row().get("newest").is_none());
    }

    #[test]
    fn the_builds_of_a_batch_hold_one_matrix() {
        let mut main = Main::landed("a");
        main.ran(1, ("one", 'a', "cli"), LINUX, "pass", None);
        main.ran(2, ("one", 'a', "cli"), MAC, "pass", None);
        let names: BTreeSet<_> = main.mains.jobs.keys().cloned().collect();
        main.mains.keep(BUILD, &names);
        assert_eq!(main.mains.matrices.len(), 1);
        main.mains.keep(BUILD, &BTreeSet::new());
        assert!(main.mains.matrices.is_empty());
    }

    #[test]
    fn a_later_test_of_an_older_commit_does_not_win_over_one_told_of_first() {
        let mut main = Main::landed("b");
        // The older merge, told of after the newer one.
        main.landings.land(9, 'a', 'b', None);
        main.ran(1, ("one", 'b', "cli"), LINUX, "pass", Some("pass"));
        main.ran(2, ("two", 'a', "cli"), LINUX, "pass", Some("pass"));
        assert_eq!(main.tested(), [('b', Some(0))]);
    }

    #[test]
    fn a_tip_that_no_landing_names_is_told_beside_the_other() {
        let mut main = Main::landed("ab");
        main.ran(1, ("one", 'b', "cli"), LINUX, "pass", Some("pass"));
        main.tip = 'e';
        main.ran(2, ("two", 'e', "cli"), LINUX, "pass", Some("pass"));
        assert_eq!(main.tested(), [('e', None), ('b', Some(0))]);
        for row in main.row()["tested"].as_array().unwrap() {
            assert_eq!(row["unordered"], true);
        }
        // Once its landing is told of it has its place.
        main.landings.land(8, 'e', 'e', Some('b'));
        assert_eq!(main.tested(), [('e', Some(0))]);
        assert_eq!(main.row()["tested"][0]["unordered"], false);
    }

    #[test]
    fn of_many_commits_without_a_known_order_a_few_are_shown_in_full() {
        let mut main = Main::landed("ab");
        main.ran(1, ("one", 'b', "cli"), LINUX, "pass", Some("pass"));
        for (n, head) in (2..).zip("123456".chars()) {
            main.tip = head;
            let batch = format!("batch-{n}");
            main.ran(n, (&batch, head, "cli"), LINUX, "pass", Some("pass"));
        }
        // The one with a place on main stays, however many were tested since.
        let heads: Vec<_> = main.tested().into_iter().map(|(head, _)| head).collect();
        assert_eq!(heads, ['6', '5', 'b']);
        let others: Vec<_> = ('1'..='4')
            .map(|head| json!({ "head": sha(head), "units": ["cli"] }))
            .collect();
        assert_eq!(main.row()["others"], json!(others));
    }

    #[test]
    fn a_commit_left_out_for_one_unit_is_told_though_another_unit_shows_it() {
        let mut main = Main::landed("z");
        for (n, head) in (1..).zip("4321".chars()) {
            main.tip = head;
            let batch = format!("batch-{n}");
            main.ran(n + 1, (&batch, head, "cli"), LINUX, "pass", Some("pass"));
            if head == '4' {
                main.ran(1, (&batch, head, "kit"), LINUX, "pass", Some("pass"));
            }
        }
        let row = main.row();
        let shown = |unit: &str| -> Vec<_> {
            let of = |t: &&Value| {
                t["ran"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|r| r["unit"] == unit)
            };
            let rows = row["tested"].as_array().unwrap().iter().filter(of);
            rows.map(|t| t["head"].as_str().unwrap().to_owned())
                .collect()
        };
        assert_eq!(shown("cli"), ['1', '2', '3'].map(sha));
        assert_eq!(shown("kit"), [sha('4')]);
        assert_eq!(
            row["others"],
            json!([{ "head": sha('4'), "units": ["cli"] }])
        );
    }

    #[test]
    fn a_long_history_of_tested_commits_leaves_the_last_one() {
        let mut main = Main::landed("a");
        let commit = |n: u32| format!("{n:040x}");
        for n in 1..=2000 {
            main.landings.follow(n.into(), &commit(n + 1), &commit(n));
            let name = format!("{BUILD}20270101-{n:06}-aa0000");
            let handed = json!([{ "run": n.to_string() }]);
            let job = |came, handed: &Value| Job {
                repo: "demo".into(),
                batch: format!("batch-{n}"),
                head: commit(n),
                unit: "cli".into(),
                platform: "linux-x86_64".into(),
                came,
                seen: Some(commit(n)),
                handed: std::iter::repeat_n(Value::Null, HANDED.len() - 1)
                    .chain([handed[0].clone()])
                    .collect(),
                resources: Value::Null,
                matrix: Some(Arc::from([Listed {
                    id: format!("20270101-{n:06}-aa0000"),
                    unit: "cli".into(),
                    platform: "linux-x86_64".into(),
                }])),
            };
            main.mains.jobs.insert(name, job(Came::Pass, &handed));
            main.mains
                .jobs
                .insert(format!("{RUN}{n}"), job(Came::Pass, &handed));
        }
        let row = main.row();
        assert_eq!(row["tested"].as_array().unwrap().len(), 1);
        assert_eq!(row["tested"][0]["head"], commit(2000));
        assert_eq!(row["tested"][0]["later"], 1);
        assert_eq!(row["others"], json!([]));
    }

    #[test]
    fn a_unit_without_an_applicable_test_keeps_its_earlier_commit() {
        let mut main = Main::landed("ab");
        main.ran(1, ("one", 'a', "kit"), LINUX, "pass", Some("pass"));
        main.ran(2, ("two", 'b', "cli"), LINUX, "pass", Some("pass"));
        main.ran(3, ("two", 'b', "kit"), LINUX, "pass", Some("skipped"));
        assert_eq!(main.tested(), [('b', Some(0)), ('a', Some(1))]);
        let unit = |n: usize| main.row()["tested"][n]["ran"][0]["unit"].clone();
        assert_eq!([unit(0), unit(1)], ["cli", "kit"]);
    }

    /// The record of build 2 of batch `one`, as `change` leaves it, beside build 1 that passed.
    fn beside(change: impl Fn(&mut Value)) -> Main {
        let mut main = Main::landed("ab");
        main.ran(1, ("one", 'a', "cli"), LINUX, "pass", Some("pass"));
        let scope = json!({
            "purpose": "main", "batch": "one", "repo": "demo", "head": sha('a'), "unit": "cli",
            "platform": "macos", "arch": "aarch64", "id": "20270101-010002-aa0000",
        });
        let matrix = main.asked("one", &scope);
        let mut value = scope.clone();
        value["asked"] = json!({ "request": { "body": scope } });
        value["asked"]["request"]["body"]["matrix"] = matrix;
        value["status"] = json!("pass");
        value["checkout_sha"] = json!(sha('a'));
        value["handoff"] = json!({ "run": "20270101-020002-aa0000" });
        change(&mut value);
        let name = format!("{BUILD}20270101-010002-aa0000");
        let whole = SCOPE.iter().all(|field| value[*field].is_string());
        main.mains.put(&name, &value, |_| whole);
        main
    }

    #[test]
    fn a_build_of_another_commit_or_without_its_scope_spoils_its_batch() {
        assert_eq!(beside(|_| ()).row()["newest"][0]["state"], "running");
        let other = beside(|v| v["checkout_sha"] = json!(sha('b')));
        assert_eq!(other.row()["newest"][0]["state"], "not-run");
        for field in SCOPE {
            let lost = beside(|v| {
                v.as_object_mut().unwrap().remove(field);
            });
            assert!(lost.tested().is_empty(), "{field}");
            let newest = &lost.row()["newest"][0];
            assert_eq!(newest["state"], "not-run", "{field}");
            let of = json!([{ "unit": "cli", "platform": "macos-arm64" }]);
            assert_eq!(
                (&newest["of"], &newest["head"]),
                (&of, &json!(sha('a'))),
                "{field}"
            );
        }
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
