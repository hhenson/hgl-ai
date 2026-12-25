//! The test writer (hgl-ai#5372; workflow 9 of design/v3): the ask of a `note.write-tests`,
//! what this host keeps of it between turns, and the words that the run may send. The turn
//! itself is [`crate::turn::test_writer`]'s.
use crate::{
    check_head,
    job::{Item, Job, build_id, id, matches},
    note_send::{Draft, TurnHandler, TurnSend, new_build_id, new_id},
    redact::redact,
    utc_now_stamp,
};
use anyhow::{Context, Result, bail, ensure};
use hgl_ai_kit::{command::Done, hub::Seat};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, path::PathBuf};

pub const ROLE: &str = "test-writer";
pub const KIND: &str = "note.write-tests";
/// What a later turn of an open ask can bring: the answer to a test run, or word to go on.
const LATER: [&str; 4] = ["note.build", "note.test", "note.assign", "note.said"];

pub const NOTES: &str = "a test writer sends a report, or a blocked note where it cannot do the \
     work. It makes no Ready and no review receipt, and asks for no helper";
pub const NO_QUESTION: &str = "a test writer asks the owner nothing: its question goes in the \
     report, to the seat that asked for the tests";
const ONE_END: &str = "this turn has its answer already: a turn has one test run, one report or one \
     blocked note";

/// What a `note.write-tests.v1` asks for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Ask {
    /// The `evt.roles.asked` that the report answers.
    pub ask: String,
    /// The seat that asked, by its parts.
    pub asker: Value,
    pub build: String,
    pub times: u64,
}

impl Ask {
    fn parse(j: &Job, note: &Value) -> Result<Self> {
        let (env, body) = (&note["env"], &note["body"]);
        ensure!(
            env["v"] == 1
                && env["sender"] == "coordinator"
                && crate::close::addressed(env, &j.seat),
            "an ask for tests comes from the coordinator to its test writer"
        );
        ensure!(
            body["text"].as_str().is_some_and(|s| !s.is_empty()),
            "an ask for tests without a text"
        );
        let text = |key: &str, fits: fn(&str) -> bool| {
            let value = body[key].as_str().filter(|s| fits(s));
            value.map(str::to_owned)
        };
        let ask = text("ask", id).context("an ask for tests without its ask")?;
        ensure!(
            env["about"].get("ask").is_none_or(|a| *a == ask),
            "an ask for tests that names two asks"
        );
        let build = text("build", build_id).context("an ask for tests without its build")?;
        let times = match body.get("times") {
            None => 1,
            Some(n) => n
                .as_u64()
                .filter(|n| (1..=1000).contains(n))
                .context("an ask for tests with a bad `times`")?,
        };
        let asker: Seat = serde_json::from_value(body["asker"].clone())
            .context("an ask for tests without its asker")?;
        let asker = json!(asker);
        ensure!(
            asker["kind"] == "control"
                || (asker["repo"] == j.seat["repo"] && asker["issue"] == j.seat["issue"]),
            "an ask for tests from another task"
        );
        ensure!(
            asker != j.seat,
            "an ask for tests from the test writer itself"
        );
        Ok(Self {
            ask,
            asker,
            build,
            times,
        })
    }

    /// The newest ask among the notes of the worker's earlier turns. A worker that was bound
    /// to another host has it from there alone.
    pub fn earlier(j: &Job) -> Option<Self> {
        let mut notes = j.history.iter().flatten().rev();
        let note = notes.find(|n| n["env"]["kind"] == KIND)?;
        Self::parse(j, note).ok()
    }
}

/// Check the deliveries of a test writer's turn, and read the ask that one of them has.
pub fn check(j: &Job, notes: &[Item]) -> Result<Option<Ask>> {
    let kind = |i: &Item| {
        i.note["env"]["kind"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    };
    if let Some(item) = notes.iter().find(|i| kind(i) == KIND) {
        ensure!(notes.len() == 1, "deliver an ask for tests alone");
        return Ask::parse(j, &item.note).map(Some);
    }
    ensure!(
        notes.iter().all(|i| LATER.contains(&kind(i).as_str())),
        "bad or foreign delivery"
    );
    Ok(None)
}

/// The build under test, by the builder's record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Tested {
    pub head: String,
    /// The `main` that a gate's build merged the head onto.
    pub base: Option<String>,
    pub unit: String,
    pub platform: Option<String>,
    pub arch: Option<String>,
}

impl Tested {
    /// `record` is `doc.builder.build.<build>`.
    pub fn read(j: &Job, build: &str, record: &Value) -> Result<Self> {
        ensure!(
            !record.is_null(),
            "the builder has no record of build {build}"
        );
        ensure!(
            record["id"] == build && record["repo"] == j.repo(),
            "build {build} is of another repository"
        );
        let about = &record["asked"]["request"]["env"]["about"];
        ensure!(
            about.get("issue").is_none_or(|n| *n == j.issue()),
            "build {build} is of another task"
        );
        let text = |key: &str| record[key].as_str().map(str::to_owned);
        let head = text("head").context("the build's record has no head")?;
        check_head(&head)?;
        let base = if record["purpose"] == "gate" {
            let base = text("base_sha").context("the gate's record has no base")?;
            check_head(&base)?;
            Some(base)
        } else {
            None
        };
        Ok(Self {
            head,
            base,
            unit: text("unit").context("the build's record has no unit")?,
            platform: text("platform"),
            arch: text("arch"),
        })
    }
}

/// An ask that this host works on. It is kept beside the claims and not in the tree: `tree
/// copy` needs its commit before it says where the tree is.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Open {
    pub ask: Ask,
    pub tested: Tested,
    /// The probe branch's head that the forge has. None: nothing was pushed for the ask.
    pub head: Option<String>,
    /// Where the tree was, once it was made.
    pub dir: Option<PathBuf>,
    /// The commit that a run started at whose round end is not on the forge.
    pub owes: Option<String>,
    /// The custom build that the last test run was asked for with.
    pub run: Option<String>,
    /// The number of the worker's binding that last worked on it here.
    pub binding: u64,
}

impl Open {
    pub fn new(ask: Ask, tested: Tested) -> Self {
        Self {
            ask,
            tested,
            head: None,
            dir: None,
            owes: None,
            run: None,
            binding: 0,
        }
    }

    /// One branch for each ask: a later ask can be of a commit that does not hold the first
    /// one's tests, and no push is forced.
    pub fn branch(&self, issue: u64) -> String {
        let digest = format!("{:x}", Sha256::digest(&self.ask.ask));
        format!("probe/q{issue}-tests-{}", &digest[..12])
    }

    /// The request to `tree copy`: the tests so far, else the commit that was built.
    pub fn copy(&self, j: &Job) -> Value {
        let mut ask = json!({"task":j.task(),"purpose":"test","from_build":self.ask.build,
            "user":{"kind":"turn","seat":j.seat,"turn":j.turn_id}});
        match (&self.head, &self.tested.base) {
            (Some(head), _) => ask["at"] = json!(head),
            (None, Some(base)) => ask["merge"] = json!({"head":self.tested.head,"base":base}),
            (None, None) => ask["at"] = json!(self.tested.head),
        }
        if let Some(life) = j.life {
            ask["life"] = life.into();
        }
        ask
    }
}

/// How a test writer's turn ends. Both need its commit on the forge, so they wait for that.
#[derive(Debug, Clone, PartialEq)]
pub enum End {
    Run(Vec<String>),
    Report(String),
}

impl End {
    /// The messages at `head`, which the forge has on `branch`, and the ID of the build that
    /// a test run is asked for with.
    pub fn messages(
        &self,
        j: &Job,
        open: &Open,
        branch: &str,
        head: &str,
    ) -> (Vec<Value>, Option<String>) {
        let (ask, tested) = (&open.ask, &open.tested);
        match self {
            Self::Run(steps) => {
                let build = new_build_id();
                let mut body = json!({"id":build,"repo":j.repo(),"issue":j.issue(),"head":head,
                    "purpose":"custom","unit":tested.unit,"for":ask.build,"tree":j.tree_key(),
                    "test":{"steps":steps,"times":ask.times}});
                for (key, value) in [("platform", &tested.platform), ("arch", &tested.arch)] {
                    if let Some(value) = value {
                        body[key] = json!(value);
                    }
                }
                let run = json!({"kind":"req.builder.run","about":j.task(),"body":body});
                (vec![run], Some(build))
            }
            Self::Report(text) => {
                let mut about = j.task();
                about["ask"] = json!(ask.ask);
                let done = format!(
                    "[{}] Done: tests for build {}. The report is sent.\n",
                    j.binding.runtime, ask.build
                );
                let report = json!({"kind":"note.report","to":ask.asker,"about":about,
                    "body":{"text":text,"of":"tests","ask":ask.ask,"build":ask.build,
                        "branch":branch,"head":head}});
                let done = json!({"kind":"evt.roles.done","about":about,
                    "body":{"text":done,"for":"tests","ask":ask.ask}});
                (vec![report, done], None)
            }
        }
    }
}

/// `hgl-ai roles run-tests`, as the run gives it to the role.
#[derive(Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Wanted {
    steps: Vec<String>,
}

pub async fn send_in_turn(env: &crate::Env, args: &[String]) -> Result<Done> {
    let turn = TurnSend::detect(env, "roles run-tests")?;
    let sent = turn.submit("run_tests", &parse(args)?).await?;
    let text = format!(
        "Test run of {} ({} times) deferred to the round end, after the push. This is no result: \
         it starts a later turn.",
        sent["steps"], sent["times"]
    );
    Ok(Done::new(sent, text))
}

fn parse(args: &[String]) -> Result<Wanted> {
    let steps = match args {
        [flag, steps] if flag == "--steps" => steps.as_str(),
        [one] => one.strip_prefix("--steps=").unwrap_or_default(),
        _ => "",
    };
    ensure!(
        !steps.is_empty(),
        "usage: hgl-ai roles run-tests --steps A,B"
    );
    let steps = steps.split(',').map(str::to_owned).collect();
    Ok(Wanted { steps })
}

/// The tester runs a list only where it names each step once.
pub(crate) fn check_steps(steps: &[String]) -> Result<()> {
    ensure!(!steps.is_empty(), "name at least one step");
    let mut named = BTreeSet::new();
    for step in steps {
        ensure!(
            matches(step, r"^[a-z0-9][a-z0-9_.-]{0,39}$"),
            "{step:?} is no name of a step"
        );
        ensure!(named.insert(step), "step {step} is named twice");
    }
    Ok(())
}

impl TurnHandler<'_> {
    pub fn run_tests(&self, wanted: Wanted) -> Result<Value, String> {
        self.defer_run(wanted).map_err(|e| e.to_string())
    }

    fn defer_run(&self, Wanted { steps }: Wanted) -> Result<Value> {
        let open = self
            .tests
            .context("only a test writer's turn runs tests of its own")?;
        check_steps(&steps)?;
        let mut out = self.out.borrow_mut();
        ensure!(out.tests.is_none() && out.messages.is_empty(), ONE_END);
        out.tests = Some(End::Run(steps.clone()));
        Ok(json!({"deferred":true,"build":open.ask.build,"steps":steps,"times":open.ask.times}))
    }

    /// A note of a test writer's run: its report, or that it is blocked.
    pub fn tests_note(&self, d: Draft) -> Result<Value> {
        let (j, b) = (self.job, &self.job.binding);
        let open = self.tests.context("no ask for tests is open")?;
        let report = match d.kind.as_str() {
            "report" => true,
            "blocked" => false,
            _ => bail!(NOTES),
        };
        let given = d.check_tests()?;
        ensure!(
            given.is_none_or(|ask| report && ask == open.ask.ask),
            "the report of this turn answers {} alone",
            open.ask.ask
        );
        let head = self.trees.head()?;
        let (text, mut about) = (redact(d.text()), j.task());
        let mut out = self.out.borrow_mut();
        ensure!(out.tests.is_none() && out.messages.is_empty(), ONE_END);
        let (kind, body) = if report {
            out.tests = Some(End::Report(text.clone()));
            about["ask"] = json!(open.ask.ask);
            let body = json!({"text":text,"of":"tests","ask":open.ask.ask,"build":open.ask.build,
                "branch":open.branch(j.issue()),"head":head});
            ("note.report", body)
        } else {
            let body = json!({"text":text});
            out.messages
                .push(json!({"kind":"evt.roles.blocked","about":about,"body":body}));
            ("evt.roles.blocked", body)
        };
        let mut env = json!({"id":new_id(if report {"note"} else {"evt"}),"kind":kind,"v":1,
            "about":about,"time":utc_now_stamp(),"sender":format!("bridge.{}", b.host),
            "seat":"test","worker":j.seat,"role":j.role});
        if report {
            let asker = &open.ask.asker;
            env["to"] = asker.get("name").unwrap_or(&asker["role"]).clone();
            env["to_parts"] = asker.clone();
        }
        // `head` of a report is the one before the round end, which sets the last one.
        Ok(
            json!({"seq":0,"duplicate":false,"note":{"env":env,"body":body},"repo":j.repo(),
            "issue":j.issue(),"head":head,"main":null,"family":b.family,"model":b.model,
            "runtime":b.runtime,"comment_head":null,"deferred":report}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUILD: &str = "20261218-164657-83181b";
    const HEAD: &str = "4f1c0b9a7e2d5c3b8a6f0e1d2c3b4a5968778695";

    /// The first turn of the contract's own note.
    fn request() -> Value {
        let mut v = crate::job::example("debug-first-turn");
        v["seat"]["role"] = json!("test");
        v["role"] = json!(ROLE);
        v["turn_id"] = json!("20261218T171000Z-host-b-test-demo-12-1-1");
        v["target"]["tree"] = json!("host-b=demo=12=test");
        v["notes"][0]["note"] =
            crate::job::contract("roles/note.write-tests.v1.examples/ok/tests.json");
        v
    }

    fn asked(v: &Value) -> Result<Ask> {
        Job::parse(v).map(|j| j.tests.expect("an ask"))
    }

    fn tested() -> Tested {
        Tested {
            head: HEAD.into(),
            base: None,
            unit: "demo".into(),
            platform: Some("linux".into()),
            arch: None,
        }
    }

    #[test]
    fn times_is_the_notes_and_one_where_it_has_none() {
        let mut v = request();
        let ask = asked(&v).unwrap();
        assert_eq!((ask.times, ask.build.as_str()), (5, BUILD));
        assert_eq!(ask.ask, "evt-0035-7c1e");
        assert_eq!(ask.asker["role"], "impl");
        let body = v["notes"][0]["note"]["body"].as_object_mut().unwrap();
        body.remove("times");
        assert_eq!(asked(&v).unwrap().times, 1);
    }

    #[test]
    fn a_malformed_ask_is_refused() {
        let other = json!({"kind":"worker","role":"impl","repo":"demo","issue":13});
        let own = json!({"kind":"worker","role":"test","repo":"demo","issue":12});
        for (path, value) in [
            ("body/times", json!(0)),
            ("body/times", json!(1001)),
            ("body/times", json!("5")),
            ("body/times", Value::Null),
            ("body/build", json!("latest")),
            ("body/build", Value::Null),
            ("body/ask", json!("two words")),
            ("body/ask", json!("evt-other")),
            ("body/asker", json!("seat-a")),
            ("body/asker", other),
            ("body/asker", own.clone()),
            ("body/text", json!("")),
            ("env/v", json!(2)),
            ("env/sender", json!("bridge.host-a")),
            ("env/about/issue", json!(13)),
            ("env/kind", json!("note.debug")),
        ] {
            let mut bad = request();
            *bad.pointer_mut(&format!("/notes/0/note/{path}")).unwrap() = value.clone();
            assert!(Job::parse(&bad).is_err(), "{path} {value}");
        }
        // By its parts it is for this worker alone.
        let mut parts = request();
        let env = parts["notes"][0]["note"]["env"].as_object_mut().unwrap();
        env.remove("to");
        env.insert("to_parts".into(), own);
        assert!(Job::parse(&parts).is_ok());
        parts["notes"][0]["note"]["env"]["to_parts"]["issue"] = json!(13);
        assert!(Job::parse(&parts).is_err());
    }

    #[test]
    fn the_newest_ask_of_the_earlier_notes_is_the_open_one() {
        let mut v = request();
        assert_eq!(Ask::earlier(&Job::parse(&v).unwrap()), None);
        let first = v["notes"][0]["note"].clone();
        let mut second = first.clone();
        second["body"]["ask"] = json!("evt-second");
        second["env"]["about"]["ask"] = json!("evt-second");
        let mut result = first.clone();
        result["env"]["kind"] = json!("note.test");
        v["history"] = json!([first, second, result]);
        let ask = Ask::earlier(&Job::parse(&v).unwrap()).unwrap();
        assert_eq!((ask.ask.as_str(), ask.times), ("evt-second", 5));
    }

    #[test]
    fn it_works_in_the_test_tree_and_an_ask_comes_alone() {
        let v = request();
        let j = Job::parse(&v).unwrap();
        assert_eq!(j.tree_key(), "host-b=demo=12=test");
        for (key, value) in [
            ("tree", Value::Null),
            ("tree", json!("host-b=demo=12=debug")),
            ("tree", json!("host-a=demo=12=test")),
            ("review", json!(true)),
        ] {
            let mut bad = v.clone();
            bad["target"][key] = value.clone();
            assert!(Job::parse(&bad).is_err(), "{key} {value}");
        }
        let mut bad = v.clone();
        bad["target"].as_object_mut().unwrap().remove("tree");
        assert!(Job::parse(&bad).is_err());
        let mut two = v.clone();
        let again = v["notes"][0].clone();
        two["notes"].as_array_mut().unwrap().push(again);
        assert!(Job::parse(&two).is_err());
        // No other worker takes the ask.
        let mut other = crate::job::example("assign");
        other["notes"][0]["note"] = v["notes"][0]["note"].clone();
        assert!(Job::parse(&other).is_err());
    }

    #[test]
    fn the_tree_is_put_at_the_build_and_then_at_the_tests() {
        let j = Job::parse(&request()).unwrap();
        let mut record =
            crate::job::contract("builder/doc.builder.build.v2.examples/ok/ready-worker.json");
        record["id"] = json!(BUILD);
        record["asked"]["request"]["env"]["about"]["issue"] = json!(12);
        let read = |record: &Value| Tested::read(&j, BUILD, record);
        let at = read(&record).unwrap();
        assert_eq!((at.head.as_str(), at.base.as_ref()), (HEAD, None));
        let mut open = Open::new(j.tests.clone().unwrap(), at);
        let copy = open.copy(&j);
        assert_eq!(
            (&copy["at"], &copy["from_build"]),
            (&json!(HEAD), &json!(BUILD))
        );
        assert_eq!(copy["purpose"], "test");
        // A gate's commit is a merge that is pushed nowhere: tree makes it again.
        let mut gate = record.clone();
        gate["purpose"] = json!("gate");
        gate["base_sha"] = json!("a".repeat(40));
        open.tested = read(&gate).unwrap();
        let copy = open.copy(&j);
        assert!(copy.get("at").is_none());
        assert_eq!(copy["merge"], json!({"head":HEAD,"base":"a".repeat(40)}));
        open.head = Some("b".repeat(40));
        let copy = open.copy(&j);
        assert_eq!(copy["at"], "b".repeat(40));
        assert!(copy.get("merge").is_none());
        for (key, value) in [
            ("repo", json!("other")),
            ("head", json!("main")),
            ("unit", Value::Null),
        ] {
            let mut bad = record.clone();
            bad[key] = value;
            assert!(read(&bad).is_err(), "{key}");
        }
        record["asked"]["request"]["env"]["about"]["issue"] = json!(7);
        assert!(read(&record).is_err());
        assert!(read(&Value::Null).is_err());
    }

    #[test]
    fn a_run_has_the_times_of_the_ask_and_a_report_goes_to_the_asker() {
        let j = Job::parse(&request()).unwrap();
        let open = Open::new(j.tests.clone().unwrap(), tested());
        let head = "c".repeat(40);
        let branch = open.branch(12);
        assert!(branch.starts_with("probe/q12-tests-"));
        let run = End::Run(vec!["drain".into()]);
        let (sent, build) = run.messages(&j, &open, &branch, &head);
        let body = &sent[0]["body"];
        assert_eq!((sent.len(), &body["id"]), (1, &json!(build.unwrap())));
        assert_eq!(body["test"], json!({"steps":["drain"],"times":5}));
        assert_eq!(
            (&body["for"], &body["purpose"]),
            (&json!(BUILD), &json!("custom"))
        );
        assert_eq!(
            (&body["head"], &body["tree"]),
            (&json!(head), &json!("host-b=demo=12=test"))
        );
        assert!(body.get("arch").is_none());

        let report = End::Report("One fails one time in five.".into());
        let (sent, build) = report.messages(&j, &open, &branch, &head);
        assert!(build.is_none());
        let kinds: Vec<_> = sent.iter().map(|m| m["kind"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["note.report", "evt.roles.done"]);
        assert_eq!(sent[0]["to"], open.ask.asker);
        for message in &sent {
            assert_eq!(message["body"]["ask"], "evt-0035-7c1e");
            assert_eq!(message["about"]["ask"], "evt-0035-7c1e");
        }
        assert_eq!(sent[0]["body"]["head"], head);
        assert_eq!(sent[0]["body"]["branch"], branch);
        assert_eq!(sent[1]["body"]["for"], "tests");
    }

    #[test]
    fn steps_are_named_once_each() {
        let parsed = |args: &[&str]| {
            let args: Vec<_> = args.iter().map(|s| (*s).to_owned()).collect();
            parse(&args).and_then(|w| check_steps(&w.steps).map(|()| w.steps))
        };
        assert_eq!(parsed(&["--steps", "a,b-c"]).unwrap(), ["a", "b-c"]);
        assert_eq!(parsed(&["--steps=a"]).unwrap(), ["a"]);
        for bad in [
            &[][..],
            &["--steps"],
            &["--steps="],
            &["a"],
            &["--steps", "a,a"],
            &["--steps", "a,,b"],
            &["--steps", "A"],
            &["--steps", "a", "--times"],
        ] {
            assert!(parsed(bad).is_err(), "{bad:?}");
        }
    }
}
