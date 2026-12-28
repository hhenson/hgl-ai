//! Which test run was the first of a task: of each life of a task and each platform, the
//! first Ready test, and whether it failed (hgl-ai#6539). The page counts them by time.
//!
//! Landing checks, repeats and results of other work are left out before the first is looked
//! for, and so is a run that ended without a result. The oldest of the rest is the first, and
//! while it goes on nothing counts. A first test that was replaced since still is one.
//!
//! Where the records do not say which run was the first, none counts.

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
    /// When the build was asked for.
    asked: Option<Time>,
}

#[derive(Debug, PartialEq)]
enum Came {
    /// It waits or runs.
    Open,
    Ended {
        /// A record need not state it. The start would put the run in a wrong span.
        at: Option<Time>,
        failed: bool,
    },
}

#[derive(Debug, PartialEq)]
pub struct Run {
    /// The second in which it was made, as its id has it. What follows there is no order.
    made: String,
    repo: String,
    platform: String,
    build: String,
    issue: Option<u64>,
    came: Came,
}

/// What a document says of it. `None`: nothing that counts.
#[derive(Debug)]
pub enum Fact {
    Other,
    Build(Option<Build>),
    Run(Option<Run>),
}

/// `accepts`: whether a document is as its contract has it. Only a Ready one is asked about.
pub fn read(name: &str, value: &Value, accepts: impl Fn(&Value) -> bool) -> Fact {
    let ready = || value["purpose"] == "ready" && value["withdrawn"] != true && accepts(value);
    if name.starts_with(BUILD) {
        Fact::Build(ready().then(|| build(value)))
    } else if name.starts_with(RUN) {
        Fact::Run(ready().then(|| run(value)).flatten())
    } else {
        Fact::Other
    }
}

fn build(value: &Value) -> Build {
    let request = &value["asked"]["request"];
    Build {
        issue: request["body"]["issue"].as_u64().filter(|n| *n > 0),
        life: request["body"]["life"].as_u64().unwrap_or(0),
        asked: request["env"]["time"].as_str().and_then(parse_stamp),
    }
}

fn run(value: &Value) -> Option<Run> {
    let text = |field: &str| value[field].as_str();
    let left_out = value["kind"] != "release"
        || value["automatic_retry"] == true
        || ["retry_of", "replaces", "reused"]
            .iter()
            .any(|field| !value[*field].is_null());
    if left_out {
        return None;
    }
    let came = match text("status")? {
        "queued" | "paused" | "running" => Came::Open,
        status @ ("pass" | "fail") => Came::Ended {
            at: text("ended_at").and_then(parse_stamp),
            failed: status == "fail",
        },
        _ => return None,
    };
    let platform = [text("platform"), text("arch")];
    Some(Run {
        made: text("id")?.get(..15)?.to_owned(),
        repo: text("repo")?.to_owned(),
        platform: platform.into_iter().flatten().collect::<Vec<_>>().join("-"),
        build: text("build")?.to_owned(),
        issue: value["notify_parts"]["issue"].as_u64(),
        came,
    })
}

/// A first test that ended.
#[derive(Clone, Debug, PartialEq)]
pub struct First {
    pub repo: String,
    pub platform: String,
    /// `None`: its record does not say when it ended.
    pub at: Option<Time>,
    pub failed: bool,
}

/// Every Ready build and Ready test that the hub has, by its document's name.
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
        /// The oldest run of a life.
        struct Oldest<'a> {
            order: (&'a str, Option<Time>),
            came: &'a Came,
            sure: bool,
        }
        let mut runs: Vec<_> = (self.runs.values())
            .map(|run| {
                let build = self.builds.get(&format!("{BUILD}{}", run.build));
                let order = (run.made.as_str(), build.and_then(|b| b.asked));
                (order, build, run)
            })
            .collect();
        runs.sort_by_key(|(order, ..)| *order);

        let mut lives: BTreeMap<_, Oldest> = BTreeMap::new();
        // The tasks whose last run has no build record, so that its life is not known. Lives
        // follow each other: it can be of the life of the task's next run, and of no later one.
        let mut unknown = BTreeSet::new();
        for (order, build, run) in runs {
            // Without a task it is nobody's first.
            let Some(issue) = build.and_then(|b| b.issue).or(run.issue) else {
                continue;
            };
            let task = (&run.repo, issue, &run.platform);
            let Some(build) = build else {
                unknown.insert(task);
                continue;
            };
            let sure = !unknown.remove(&task);
            match lives.entry((task, build.life)) {
                Entry::Vacant(place) => {
                    let came = &run.came;
                    place.insert(Oldest { order, came, sure });
                }
                // Two that nothing puts in an order.
                Entry::Occupied(mut place) if place.get().order == order => {
                    place.get_mut().sure = false;
                }
                Entry::Occupied(_) => {}
            }
        }
        (lives.into_iter())
            .filter(|(_, oldest)| oldest.sure)
            .filter_map(|(((repo, _, platform), _), oldest)| match oldest.came {
                Came::Open => None,
                Came::Ended { at, failed } => Some(First {
                    repo: repo.clone(),
                    platform: platform.clone(),
                    at: *at,
                    failed: *failed,
                }),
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
        let env = json!({ "time": format!("20261220T01000{n}Z") });
        let build =
            json!({ "purpose": "ready", "asked": { "request": { "env": env, "body": body } } });
        tests.put(&name, read(&name, &build, |_| true));
    }

    fn ran(tests: &mut Tests, n: u32, status: &str, more: Value) {
        let name = format!("{RUN}20261220-02000{n}-cd0000");
        let mut run = json!({
            "id": format!("20261220-02000{n}-cd0000"), "repo": "demo", "platform": "linux", "arch": "x86_64", "build": format!("b-{n}"),
            "kind": "release", "purpose": "ready", "status": status,
            "started_at": "20261220T020000Z", "ended_at": format!("20261220T03000{n}Z"),
        });
        for (field, value) in more.as_object().unwrap() {
            run[field] = value.clone();
        }
        tests.put(&name, read(&name, &run, |_| true));
    }

    /// Each first test: its platform, the second at which it ended, whether it failed.
    fn firsts(tests: &Tests) -> Vec<(String, i64, bool)> {
        (tests.firsts().into_iter())
            .map(|f| (f.platform, f.at.unwrap().timestamp() % 60, f.failed))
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
    fn a_repeat_and_a_result_of_other_work_are_left_out() {
        for left_out in [
            json!({ "retry_of": "20261220-010000-cd0000" }),
            json!({ "automatic_retry": true }),
            json!({ "replaces": "20261220-010000-cd0000" }),
            json!({ "reused": { "from": "20261220-010000-cd0000", "host": "a", "how": "pass" } }),
        ] {
            for status in ["running", "pass"] {
                let mut tests = Tests::default();
                ready(&mut tests, 1, "not-run", json!({}));
                ready(&mut tests, 2, status, left_out.clone());
                assert!(firsts(&tests).is_empty(), "{left_out}");
                // The next one that runs its own tests is the first.
                ready(&mut tests, 3, "fail", json!({}));
                assert_eq!(firsts(&tests), linux(3, true), "{left_out}");
            }
        }
    }

    #[test]
    fn a_first_test_that_was_replaced_since_still_counts() {
        let mut tests = Tests::default();
        let replaced = json!({ "replaced": { "by": "20261220-020002-cd0000" } });
        ready(&mut tests, 1, "fail", replaced);
        let replaces = json!({ "replaces": "20261220-020001-cd0000" });
        ready(&mut tests, 2, "pass", replaces);
        assert_eq!(firsts(&tests), linux(1, true));
    }

    #[test]
    fn a_run_without_its_build_leaves_the_next_life_open() {
        let mut tests = Tests::default();
        let life = |n: u64| json!({ "issue": 7, "life": n });
        let asker = json!({ "notify_parts": { "issue": 7 } });
        ran(&mut tests, 1, "fail", asker);
        // Its life is not known, and it is not taken for the first.
        assert!(firsts(&tests).is_empty());
        for (n, of) in [(2, 5), (3, 5), (4, 9)] {
            built(&mut tests, n, life(of));
            ran(&mut tests, n, "pass", json!({}));
        }
        // It can be of life 5, whose first test is then not known. It is not of life 9.
        assert_eq!(firsts(&tests), linux(4, false));
        // With its build it has its place.
        built(&mut tests, 1, life(5));
        assert_eq!(firsts(&tests), [linux(1, true), linux(4, false)].concat());
    }

    #[test]
    fn two_of_one_second_follow_the_order_of_their_builds_or_do_not_count() {
        let same = |id: &str| json!({ "id": format!("20261220-020000-{id}") });
        let mut tests = Tests::default();
        // The digest at the end of an id is no order.
        ready(&mut tests, 1, "fail", same("ffffff"));
        ready(&mut tests, 2, "pass", same("000000"));
        assert_eq!(firsts(&tests), linux(1, true));
        // Two runs of one build.
        let mut again = same("000000");
        again["build"] = json!("b-1");
        ran(&mut tests, 2, "pass", again);
        assert!(firsts(&tests).is_empty());
    }

    #[test]
    fn a_missing_end_is_told_and_not_guessed() {
        let mut tests = Tests::default();
        ready(&mut tests, 1, "fail", json!({ "ended_at": null }));
        ready(&mut tests, 2, "pass", json!({}));
        let first = &tests.firsts()[0];
        assert_eq!(
            (tests.firsts().len(), first.at, first.failed),
            (1, None, true)
        );
    }

    #[test]
    fn a_record_that_is_not_as_its_contract_has_it_is_not_taken() {
        let mut tests = Tests::default();
        ready(&mut tests, 1, "fail", json!({}));
        let name = format!("{RUN}20261220-020001-cd0000");
        let bad = json!({ "purpose": "ready", "kind": "release", "status": "pass" });
        assert!(tests.put(&name, read(&name, &bad, |_| false)));
        ready(&mut tests, 2, "pass", json!({}));
        assert_eq!(firsts(&tests), linux(2, false));
    }

    #[test]
    fn what_is_gone_from_the_hub_is_not_held() {
        let mut tests = Tests::default();
        ready(&mut tests, 1, "fail", json!({}));
        let name = format!("{RUN}20261220-020001-cd0000");
        tests.keep(BUILD, &BTreeSet::new());
        tests.keep(RUN, &BTreeSet::from([name.clone()]));
        assert_eq!((tests.builds.len(), tests.runs.len()), (0, 1));
        assert!(tests.put(&name, read(&name, &Value::Null, |_| true)));
        assert!(!tests.put(&name, read(&name, &Value::Null, |_| true)));
    }
}
