//! Which test run was the first of a task: of each life of a task and each platform, the
//! first Ready test, and whether it failed (hgl-ai#6539). The page counts them by time.
//!
//! The oldest run that gave a result, or still can, has the place. If its result does not
//! count, since it is a repeat, states another run's work or was replaced, then no run of
//! that life counts on that platform: a later one would not be the first. A run that ended
//! without a result has no place.

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};

use hgl_ai_kit::{Time, clock::parse_stamp};
use serde_json::Value;

pub const BUILD: &str = "doc.builder.build.";
pub const RUN: &str = "doc.tester.run.";

/// The task that a Ready build is of. Its request alone names the life: a run's record has none.
#[derive(Debug, PartialEq)]
pub struct Build {
    issue: Option<u64>,
    /// 0: the task's first life.
    life: u64,
}

#[derive(Debug, PartialEq)]
enum Came {
    /// It waits or runs.
    Open,
    Ended {
        at: Time,
        failed: bool,
        /// Not a repeat, not another run's work, and still in force.
        counts: bool,
    },
}

#[derive(Debug, PartialEq)]
pub struct Run {
    repo: String,
    platform: String,
    build: String,
    issue: Option<u64>,
    came: Came,
}

/// What a document says of it. `None`: it is no Ready build, or no Ready test with a result.
#[derive(Debug)]
pub enum Fact {
    Other,
    Build(Option<Build>),
    Run(Option<Run>),
}

pub fn read(name: &str, value: &Value) -> Fact {
    let ready = value["purpose"] == "ready" && value["withdrawn"] != true;
    if name.starts_with(BUILD) {
        Fact::Build(ready.then(|| build(value)))
    } else if name.starts_with(RUN) {
        let ready = ready && value["kind"] == "release";
        Fact::Run(ready.then(|| run(value)).flatten())
    } else {
        Fact::Other
    }
}

fn build(value: &Value) -> Build {
    let asked = &value["asked"]["request"]["body"];
    Build {
        issue: asked["issue"].as_u64().filter(|n| *n > 0),
        life: asked["life"].as_u64().unwrap_or(0),
    }
}

fn run(value: &Value) -> Option<Run> {
    let text = |field: &str| value[field].as_str();
    let came = match text("status")? {
        "queued" | "paused" | "running" => Came::Open,
        status @ ("pass" | "fail") => Came::Ended {
            at: parse_stamp(text("ended_at").or(text("started_at"))?)?,
            failed: status == "fail",
            counts: value["automatic_retry"] != true
                && ["retry_of", "replaces", "reused", "replaced"]
                    .iter()
                    .all(|field| value[*field].is_null()),
        },
        _ => return None,
    };
    let platform = [text("platform"), text("arch")];
    Some(Run {
        repo: text("repo")?.to_owned(),
        platform: platform.into_iter().flatten().collect::<Vec<_>>().join("-"),
        build: text("build")?.to_owned(),
        issue: value["notify_parts"]["issue"].as_u64(),
        came,
    })
}

/// A first test that ended and counts.
#[derive(Clone, Debug, PartialEq)]
pub struct First {
    pub repo: String,
    pub platform: String,
    pub at: Time,
    pub failed: bool,
}

/// Every Ready build and Ready test that the hub has, by its document's name. A name ends in
/// an id that begins with the time at which it was asked, so their order is that of the asks.
#[derive(Default)]
pub struct Tests {
    builds: BTreeMap<String, Build>,
    runs: BTreeMap<String, Run>,
}

impl Tests {
    /// Whether this changes what is held.
    pub fn put(&mut self, name: &str, fact: Fact) -> bool {
        match fact {
            Fact::Other => false,
            Fact::Build(build) => set(&mut self.builds, name, build),
            Fact::Run(run) => set(&mut self.runs, name, run),
        }
    }

    /// Keep of the documents under `of` those with one of these names.
    pub fn keep(&mut self, of: &str, names: &BTreeSet<String>) {
        match of {
            BUILD => self.builds.retain(|name, _| names.contains(name)),
            RUN => self.runs.retain(|name, _| names.contains(name)),
            _ => {}
        }
    }

    pub fn firsts(&self) -> Vec<First> {
        let mut seen = BTreeMap::new();
        for run in self.runs.values() {
            let build = self.builds.get(&format!("{BUILD}{}", run.build));
            // Without a task it is nobody's first.
            let Some(issue) = build.and_then(|b| b.issue).or(run.issue) else {
                continue;
            };
            let life = build.map_or(0, |b| b.life);
            if let Entry::Vacant(place) = seen.entry((&run.repo, issue, life, &run.platform)) {
                place.insert(&run.came);
            }
        }
        (seen.into_iter())
            .filter_map(|((repo, _, _, platform), came)| match came {
                Came::Ended {
                    at,
                    failed,
                    counts: true,
                } => Some(First {
                    repo: repo.clone(),
                    platform: platform.clone(),
                    at: *at,
                    failed: *failed,
                }),
                _ => None,
            })
            .collect()
    }
}

fn set<T: PartialEq>(held: &mut BTreeMap<String, T>, name: &str, new: Option<T>) -> bool {
    match new {
        None => held.remove(name).is_some(),
        Some(new) if held.get(name) == Some(&new) => false,
        Some(new) => {
            held.insert(name.to_owned(), new);
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The build and the test run number `n` of task 7, with `more` in the run's record.
    fn ready(tests: &mut Tests, n: u32, status: &str, more: Value) {
        built(tests, n, json!({ "issue": 7 }));
        ran(tests, n, status, more);
    }

    fn built(tests: &mut Tests, n: u32, body: Value) {
        let name = format!("{BUILD}b-{n}");
        let build = json!({ "purpose": "ready", "asked": { "request": { "body": body } } });
        tests.put(&name, read(&name, &build));
    }

    fn ran(tests: &mut Tests, n: u32, status: &str, more: Value) {
        let name = format!("{RUN}20261220-02000{n}-cd0000");
        let mut run = json!({
            "repo": "demo", "platform": "linux", "arch": "x86_64", "build": format!("b-{n}"),
            "kind": "release", "purpose": "ready", "status": status,
            "started_at": "20261220T020000Z", "ended_at": format!("20261220T03000{n}Z"),
        });
        for (field, value) in more.as_object().unwrap() {
            run[field] = value.clone();
        }
        tests.put(&name, read(&name, &run));
    }

    /// Each first test: its platform, the second at which it ended, whether it failed.
    fn firsts(tests: &Tests) -> Vec<(String, i64, bool)> {
        (tests.firsts().into_iter())
            .map(|f| (f.platform, f.at.timestamp() % 60, f.failed))
            .collect()
    }

    fn linux(second: i64, failed: bool) -> Vec<(String, i64, bool)> {
        vec![("linux-x86_64".to_owned(), second, failed)]
    }

    #[test]
    fn only_the_first_ready_test_of_a_task_counts() {
        let mut tests = Tests::default();
        // Whatever the order in which they are read.
        ready(&mut tests, 2, "pass", json!({}));
        ready(&mut tests, 1, "fail", json!({}));
        assert_eq!(firsts(&tests), linux(1, true));
    }

    #[test]
    fn each_platform_has_its_own_first() {
        let mut tests = Tests::default();
        ready(&mut tests, 1, "fail", json!({}));
        let mac = json!({ "platform": "macos", "arch": "aarch64" });
        ready(&mut tests, 2, "pass", mac);
        let mut both = linux(1, true);
        both.push(("macos-aarch64".to_owned(), 2, false));
        assert_eq!(firsts(&tests), both);
    }

    #[test]
    fn a_task_that_was_opened_again_has_a_first_test_again() {
        let mut tests = Tests::default();
        for (n, status, body) in [
            (1, "fail", json!({ "issue": 7 })),
            (2, "pass", json!({ "issue": 7 })),
            (3, "pass", json!({ "issue": 7, "life": 118204 })),
            (4, "fail", json!({ "issue": 7, "life": 118204 })),
        ] {
            built(&mut tests, n, body);
            ran(&mut tests, n, status, json!({}));
        }
        assert_eq!(firsts(&tests), [linux(1, true), linux(3, false)].concat());
    }

    #[test]
    fn landing_checks_artifact_tests_and_a_role_s_own_runs_are_left_out() {
        let mut tests = Tests::default();
        for (n, purpose) in ["gate", "artifact", "release", "nightly", "iterate"]
            .into_iter()
            .enumerate()
        {
            let n = u32::try_from(n).unwrap();
            ready(&mut tests, n, "fail", json!({ "purpose": purpose }));
        }
        ready(&mut tests, 6, "fail", json!({ "kind": "custom" }));
        assert!(firsts(&tests).is_empty());
        // None of them has the place of the first Ready test.
        ready(&mut tests, 7, "pass", json!({}));
        assert_eq!(firsts(&tests), linux(7, false));
    }

    #[test]
    fn a_run_that_gave_no_result_is_not_the_first() {
        for status in ["not-run", "stopped"] {
            let mut tests = Tests::default();
            ready(&mut tests, 1, status, json!({}));
            assert!(firsts(&tests).is_empty(), "{status}");
            ready(&mut tests, 2, "fail", json!({}));
            assert_eq!(firsts(&tests), linux(2, true), "{status}");
        }
    }

    #[test]
    fn a_first_test_that_goes_on_is_waited_for() {
        for status in ["queued", "paused", "running"] {
            let mut tests = Tests::default();
            ready(&mut tests, 1, status, json!({}));
            ready(&mut tests, 2, "pass", json!({}));
            assert!(firsts(&tests).is_empty(), "{status}");
            ready(&mut tests, 1, "fail", json!({}));
            assert_eq!(firsts(&tests), linux(1, true), "{status}");
        }
    }

    #[test]
    fn a_repeat_and_a_result_of_other_work_do_not_count_nor_does_what_follows() {
        for left_out in [
            json!({ "retry_of": "20261220-010000-cd0000" }),
            json!({ "automatic_retry": true }),
            json!({ "replaces": "20261220-010000-cd0000" }),
            json!({ "replaced": { "by": "20261220-040000-cd0000" } }),
            json!({ "reused": { "from": "20261220-010000-cd0000", "host": "a", "how": "pass" } }),
        ] {
            let mut tests = Tests::default();
            ready(&mut tests, 2, "fail", left_out.clone());
            ready(&mut tests, 3, "pass", json!({}));
            assert!(firsts(&tests).is_empty(), "{left_out}");
            // After a first test of its own it changes nothing.
            ready(&mut tests, 1, "fail", json!({}));
            assert_eq!(firsts(&tests), linux(1, true), "{left_out}");
        }
    }

    #[test]
    fn the_task_is_the_builds_or_else_the_asking_workers() {
        let mut tests = Tests::default();
        ran(&mut tests, 1, "fail", json!({}));
        assert!(firsts(&tests).is_empty());
        ran(
            &mut tests,
            1,
            "fail",
            json!({ "notify_parts": { "issue": 7 } }),
        );
        assert_eq!(firsts(&tests), linux(1, true));
        ready(&mut tests, 2, "pass", json!({}));
        assert_eq!(firsts(&tests), linux(1, true));
    }

    #[test]
    fn what_is_gone_from_the_hub_is_not_held() {
        let mut tests = Tests::default();
        ready(&mut tests, 1, "fail", json!({}));
        let name = format!("{RUN}20261220-020001-cd0000");
        tests.keep(BUILD, &BTreeSet::new());
        tests.keep(RUN, &BTreeSet::from([name.clone()]));
        assert_eq!((tests.builds.len(), tests.runs.len()), (0, 1));
        assert!(tests.put(&name, read(&name, &Value::Null)));
        assert!(!tests.put(&name, read(&name, &Value::Null)));
    }
}
