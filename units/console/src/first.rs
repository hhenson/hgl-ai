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
    let asked = &value["asked"]["request"]["body"];
    Build {
        issue: asked["issue"].as_u64().filter(|n| *n > 0),
        life: asked["life"].as_u64().unwrap_or(0),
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
        made: second(text("id")?)?.to_owned(),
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
            run: &'a Run,
            /// Another run of the life was made in the same second.
            tied: bool,
        }
        let mut runs: Vec<_> = self.runs.values().collect();
        runs.sort_by_key(|&run| run.made.as_str());

        let mut lives: BTreeMap<_, Oldest> = BTreeMap::new();
        // When each task had its first run without a build record. Its life is not known, and the
        // runs of two lives can be mixed: it can be of any life that has no older run.
        let mut unknown: BTreeMap<_, &str> = BTreeMap::new();
        for run in runs {
            let build = self.builds.get(&format!("{BUILD}{}", run.build));
            // Without a task it is nobody's first.
            let Some(issue) = build.and_then(|b| b.issue).or(run.issue) else {
                continue;
            };
            let task = (&run.repo, issue, &run.platform);
            let Some(build) = build else {
                unknown.entry(task).or_insert(&run.made);
                continue;
            };
            match lives.entry((task, build.life)) {
                Entry::Vacant(place) => {
                    place.insert(Oldest { run, tied: false });
                }
                Entry::Occupied(mut place) => {
                    let oldest = place.get_mut();
                    oldest.tied |= oldest.run.made == run.made;
                }
            }
        }
        (lives.into_iter())
            .filter(|((task, _), oldest)| {
                let known = unknown
                    .get(task)
                    .is_none_or(|made| oldest.run.made.as_str() < *made);
                known && !oldest.tied
            })
            .filter_map(|(_, Oldest { run, .. })| match &run.came {
                Came::Open => None,
                Came::Ended { at, failed } => Some(First {
                    repo: run.repo.clone(),
                    platform: run.platform.clone(),
                    at: *at,
                    failed: *failed,
                }),
            })
            .collect()
    }
}

/// The second in an ID of a build or a run. What follows it is a hash, and no order.
pub(crate) fn second(id: &str) -> Option<&str> {
    id.get(..15)
}

/// Hold `new` under this name, or nothing. Whether that changes what is held.
pub(crate) fn set<T: PartialEq>(
    held: &mut BTreeMap<String, T>,
    name: &str,
    new: Option<T>,
) -> bool {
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
    fn after_a_run_without_its_build_no_other_life_has_a_known_first() {
        let mut tests = Tests::default();
        // Two lives, whose runs are mixed: a build of the older one took long.
        for (n, life, status) in [
            (1, 5, "pass"),
            (2, 9, "fail"),
            (3, 5, "pass"),
            (4, 9, "pass"),
        ] {
            if n != 2 {
                built(&mut tests, n, json!({ "issue": 7, "life": life }));
            }
            let asker = json!({ "notify_parts": { "issue": 7 } });
            ran(&mut tests, n, status, asker);
        }
        // Run 2 can be of any life but the one that has an older run.
        assert_eq!(firsts(&tests), linux(1, false));
        // With its build it has its place.
        built(&mut tests, 2, json!({ "issue": 7, "life": 9 }));
        assert_eq!(firsts(&tests), [linux(1, false), linux(2, true)].concat());
    }

    #[test]
    fn a_run_without_its_build_can_be_the_first_of_its_second() {
        let mut tests = Tests::default();
        ready(&mut tests, 1, "pass", json!({}));
        let other = json!({ "id": "20261220-020001-ffffff", "notify_parts": { "issue": 7 } });
        ran(&mut tests, 2, "fail", other);
        assert!(firsts(&tests).is_empty());
    }

    #[test]
    fn two_of_one_second_do_not_count() {
        let same = |id: &str| json!({ "id": format!("20261220-020000-{id}") });
        let mut tests = Tests::default();
        // Neither the digest in an id nor when the builds were asked says which test was first.
        ready(&mut tests, 1, "fail", same("ffffff"));
        ready(&mut tests, 2, "pass", same("000000"));
        // Nor is a later one the first.
        ready(&mut tests, 3, "pass", json!({}));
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
