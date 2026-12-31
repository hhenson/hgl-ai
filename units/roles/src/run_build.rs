//! `hgl-ai roles run-build`: a run asks for a build of its work and ends its turn. A debugger
//! has it for the edits of its trial ([`crate::debug`], hgl-ai#5394), an implementor for its
//! change before the work is done (hgl-ai#7356). The build is `iterate`: it makes no Ready.
use crate::{
    job::Job,
    note_send::{TurnHandler, TurnSend},
    target::Choice,
    test_writer::check_steps,
};
use anyhow::{Context as _, Result, bail, ensure};
use hgl_ai_kit::command::Done;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const USAGE: &str = "usage: hgl-ai roles run-build [--unit U] [--platform linux|macos|windows] \
     [--tests A,B [--times N]]; a debugger has --custom in place of --unit and --platform";
pub const ONE_END: &str = "this turn has asked for its build already: a turn ends with one build \
     or with one Ready";

/// The command as the run gives it to the role.
#[derive(Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Wanted {
    /// The steps of `tests.toml` to run once it has built.
    pub tests: Vec<String>,
    pub times: Option<u64>,
    /// Compile the tests alone, against the build whose test run failed.
    pub custom: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
}

pub async fn send_in_turn(env: &crate::Env, args: &[String]) -> Result<Done> {
    let turn = TurnSend::detect(env, "roles run-build")?;
    let sent = turn.submit("run_build", &Wanted::parse(args)?).await?;
    let text = "Build deferred to the round end, after the push. This is no result: it starts a \
                later turn.";
    Ok(Done::new(sent, text))
}

impl Wanted {
    pub fn parse(args: &[String]) -> Result<Self> {
        let mut wanted = Self::default();
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let (name, mut given) = match arg.split_once('=') {
                Some((name, value)) => (name, Some(value)),
                None => (arg.as_str(), None),
            };
            if name == "--custom" {
                ensure!(given.is_none() && !wanted.custom, USAGE);
                wanted.custom = true;
                continue;
            }
            if given.is_none() {
                given = args.next().map(String::as_str);
            }
            let value = given.context(USAGE)?;
            match name {
                "--tests" if wanted.tests.is_empty() => {
                    wanted.tests = value.split(',').map(str::to_owned).collect();
                }
                "--times" if wanted.times.is_none() => {
                    wanted.times = Some(value.parse().context(USAGE)?);
                }
                "--unit" if wanted.unit.is_none() => wanted.unit = Some(value.to_owned()),
                "--platform" if wanted.platform.is_none() => {
                    wanted.platform = Some(value.to_owned());
                }
                _ => bail!(USAGE),
            }
        }
        Ok(wanted)
    }

    /// What holds for the tests of any asker.
    pub fn check_tests(&self) -> Result<()> {
        if self.tests.is_empty() {
            ensure!(self.times.is_none() && !self.custom, USAGE);
            return Ok(());
        }
        check_steps(&self.tests)?;
        let times = self.times.unwrap_or(1);
        ensure!((1..=1000).contains(&times), "--times is from 1 to 1000");
        Ok(())
    }

    /// `test` of the request. None: no tests follow the build.
    pub fn test(&self) -> Option<Value> {
        let times = self.times.unwrap_or(1);
        (!self.tests.is_empty()).then(|| json!({"steps":self.tests,"times":times}))
    }

    /// What an implementor asks to be built, by the part of the request that `target` gives
    /// for its choice and its tests.
    fn plan(&self, target: impl FnOnce(&Choice, &[String]) -> Result<Value>) -> Result<Value> {
        ensure!(
            !self.custom,
            "--custom is a debugger's: name your tests with --tests alone"
        );
        self.check_tests()?;
        let choice = Choice::new(self.unit.clone(), self.platform.clone())?;
        let mut plan = target(&choice, &self.tests)?;
        if let Some(test) = self.test() {
            plan["test"] = test;
        }
        Ok(plan)
    }
}

/// The build that an author last asked for, as the journal keeps it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Asked {
    pub id: String,
    pub head: String,
    /// What was asked for at that head.
    plan: Value,
    /// The status that the author was given, once it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    result: Option<String>,
}

impl Asked {
    /// Why the same ask at `head` sends nothing, if it does not. `waits`: the seat still
    /// waits for an answer. Without one the request was refused or dropped, and goes again.
    fn stands(&self, head: &str, plan: &Value, waits: bool) -> Option<Stands> {
        if self.head != head || self.plan != *plan {
            return None;
        }
        match &self.result {
            Some(status) => Some(Stands::Answered(format!(
                "nothing was asked for: build {} of this commit, with the same tests, has \
                 answered already ({status}). Change the work or name other tests",
                self.id
            ))),
            None => waits.then(|| {
                Stands::Runs(format!(
                    "nothing was asked for: build {} of this commit, with the same tests, has no \
                     answer yet. End the turn: its result starts the next one",
                    self.id
                ))
            }),
        }
    }

    /// For the prompt.
    pub fn told(&self) -> String {
        format!(
            "The last build that you asked for with `hgl-ai roles run-build` is {}, of commit {}. A result of another build is not of that work.",
            self.id, self.head
        )
    }
}

#[derive(Debug, PartialEq)]
enum Stands {
    Runs(String),
    Answered(String),
}

/// Whether the seat waits for more than the owner's answer.
fn waits(j: &Job) -> bool {
    let question = |id: &Value| id.as_str().is_some_and(|id| id.starts_with("q-"));
    j.waits().iter().any(|id| !question(id))
}

/// Note in the journal the answer that this turn brings to the author's build.
pub fn hear(j: &Job, kept: &mut Option<Asked>) {
    let Some(asked) = kept else { return };
    for item in j.items() {
        let of = item.matched.as_ref().is_some_and(|m| {
            // A build that did not run is made again under another ID.
            m["kind"] == "build" && m["purpose"] == "iterate" && m["head"] == asked.head.as_str()
        });
        if of && let Some(status) = item.note["body"]["status"].as_str() {
            asked.result = Some(status.to_owned());
        }
    }
}

/// The message for the build that `wanted` asks for at the pushed `head`, and what the
/// journal keeps of it. None: that very build has no answer yet, so nothing new goes out.
pub fn request(
    j: &Job,
    kept: Option<&Asked>,
    wanted: &Wanted,
    head: &str,
    id: String,
    target: impl FnOnce(&Choice, &[String]) -> Result<Value>,
) -> Result<Option<(Value, Asked)>> {
    let plan = wanted.plan(target)?;
    match kept.and_then(|kept| kept.stands(head, &plan, waits(j))) {
        Some(Stands::Runs(why)) => {
            tracing::warn!("{why}");
            return Ok(None);
        }
        Some(Stands::Answered(why)) => bail!(why),
        None => {}
    }
    let mut about = j.task();
    about["head"] = json!(head);
    let mut body = plan.clone();
    for (key, value) in [
        ("id", json!(id)),
        ("repo", json!(j.repo())),
        ("issue", json!(j.issue())),
        ("head", json!(head)),
        ("purpose", json!("iterate")),
    ] {
        body[key] = value;
    }
    let message = json!({"kind":"req.builder.run","about":about,"body":body});
    let asked = Asked {
        id,
        head: head.to_owned(),
        plan,
        result: None,
    };
    Ok(Some((message, asked)))
}

impl TurnHandler<'_> {
    pub async fn run_build(&self, wanted: Wanted) -> Result<Value, String> {
        let deferred = match self.debug {
            Some(asked) => self.debug_build(wanted, asked),
            None => self.author_build(wanted).await,
        };
        deferred.map_err(|e| e.to_string())
    }

    fn no_end_yet(&self) -> Result<()> {
        let out = self.out.borrow();
        ensure!(out.build.is_none() && out.ready.is_none(), ONE_END);
        Ok(())
    }

    /// Keep the ask for the round end. What the checkout shows to be wrong is refused now, so
    /// that the model can correct it. The round end looks again, at the pushed commit.
    async fn author_build(&self, wanted: Wanted) -> Result<Value> {
        ensure!(
            self.job.role == "implementor",
            "only an implementor's or a debugger's turn asks for a build of its work"
        );
        self.no_end_yet()?;
        let plan = wanted.plan(|choice, tests| choice.trial(self.trees, tests))?;
        if let Some(kept) = &self.kept.build {
            // Git works beside the runtime, which goes on to serve the run.
            let (trees, dir) = (self.trees.clone(), self.dir.to_owned());
            let settled = tokio::task::spawn_blocking(move || trees.settled_head(&dir));
            if let Some(head) = settled.await??
                && let Some(Stands::Runs(why) | Stands::Answered(why)) =
                    kept.stands(&head, &plan, waits(self.job))
            {
                bail!(why);
            }
        }
        // Another command can have asked meanwhile.
        self.no_end_yet()?;
        self.out.borrow_mut().build = Some(wanted);
        let mut told = plan;
        told["deferred"] = json!(true);
        Ok(told)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job::{contract, example};
    use hgl_ai_kit::testing::player::Contracts;

    const ID: &str = "20261231-100000-ab0001";

    fn wanted(text: &str) -> Result<Wanted> {
        let args: Vec<_> = text.split_whitespace().map(str::to_owned).collect();
        Wanted::parse(&args)
    }

    /// The part that the checkout gives, played.
    fn demo(_: &Choice, tests: &[String]) -> Result<Value> {
        let mut plan = json!({"unit":"demo","platform":"linux","arch":"x86_64"});
        if tests.is_empty() {
            plan["steps"] = json!(["fmt", "compile"]);
        }
        Ok(plan)
    }

    fn asks(
        j: &Job,
        kept: Option<&Asked>,
        text: &str,
        head: &str,
    ) -> Result<Option<(Value, Asked)>> {
        request(j, kept, &wanted(text).unwrap(), head, ID.into(), demo)
    }

    #[test]
    fn an_author_s_build_is_one_iterate_request_of_the_pushed_head() {
        let j = Job::parse(&example("assign")).unwrap();
        let head = "a".repeat(40);
        let mut contracts = Contracts::built().unwrap();
        for (text, part) in [
            ("", json!({"steps":["fmt","compile"]})),
            (
                "--tests unit,contracts",
                json!({"test":{"steps":["unit","contracts"],"times":1}}),
            ),
        ] {
            let (message, asked) = asks(&j, None, text, &head).unwrap().unwrap();
            assert_eq!(message["kind"], "req.builder.run");
            let mut about = j.task();
            about["head"] = json!(head);
            assert_eq!(message["about"], about);
            let mut body = json!({"id":ID,"repo":j.repo(),"issue":j.issue(),"head":head,
                "purpose":"iterate","unit":"demo","platform":"linux","arch":"x86_64"});
            for (key, value) in part.as_object().unwrap() {
                body[key] = value.clone();
            }
            assert_eq!(message["body"], body);
            let errors = contracts.check_value("req.builder.run.v2", &message["body"]);
            assert!(errors.is_empty(), "{errors:?}");
            assert_eq!((asked.id.as_str(), asked.head), (ID, head.clone()));
        }
    }

    #[test]
    fn what_an_author_may_not_ask_is_refused() {
        let j = Job::parse(&example("assign")).unwrap();
        for bad in [
            "--custom --tests a",
            "--times 2",
            "--tests a,a",
            "--tests A",
            "--tests a --times 1001",
            "--platform plan9",
        ] {
            assert!(asks(&j, None, bad, "head").is_err(), "{bad}");
        }
        for bad in [
            "--unit",
            "--unit a --unit b",
            "--platform linux --platform=macos",
            "demo",
        ] {
            assert!(wanted(bad).is_err(), "{bad}");
        }
    }

    /// The turn that brings `note` as the answer to the author's build at its head.
    fn answered(kind: &str, status: &str, purpose: &str) -> Job {
        let mut v = example("matched-build-failure");
        let item = &mut v["notes"][0];
        let build = item["note"]["body"]["id"].clone();
        if kind == "note.test" {
            let head = item["note"]["body"]["head"].clone();
            let env = item["note"]["env"].clone();
            item["note"] = contract("roles/note.test.v1.examples/ok/fail.json");
            item["note"]["env"] = env;
            item["note"]["env"]["kind"] = json!(kind);
            item["note"]["env"]["sender"] = json!("tester");
            let body = &mut item["note"]["body"];
            body["repo"] = json!("demo");
            body["build"] = build;
            body["head"] = head;
            body["kind"] = json!("custom");
            body["platform"] = json!("linux");
            body["arch"] = json!("x86_64");
        }
        item["note"]["body"]["status"] = json!(status);
        item["note"]["body"]["purpose"] = json!(purpose);
        item["matched"]["purpose"] = json!(purpose);
        crate::service::sent(&mut item["note"]);
        Job::parse(&v).unwrap()
    }

    #[test]
    fn each_answer_starts_a_turn_of_the_model_and_ends_the_wait() {
        for (kind, status) in [
            ("note.build", "pass"),
            ("note.build", "fail"),
            ("note.test", "pass"),
            ("note.test", "fail"),
        ] {
            let j = answered(kind, status, "iterate");
            // No Ready is made of it, and the branch does not take main in.
            assert!(j.pass().is_none() && !j.takes_main(), "{kind} {status}");
            assert!(!waits(&j));
            let head = j.items()[0].note["body"]["head"].as_str().unwrap();
            let (_, asked) = asks(&j, None, "--tests unit", head).unwrap().unwrap();
            let mut kept = Some(asked);
            hear(&j, &mut kept);
            let kept = kept.as_ref();
            assert_eq!(kept.unwrap().result.as_deref(), Some(status));
            // The same again sends nothing and says so. Anything else is a new ask.
            let why = asks(&j, kept, "--tests unit", head).unwrap_err();
            assert!(why.to_string().contains(ID), "{why}");
            for (text, head) in [
                ("--tests contracts", head),
                ("", head),
                ("--tests unit", &"b".repeat(40)),
            ] {
                assert!(asks(&j, kept, text, head).unwrap().is_some(), "{text}");
            }
        }
        // The result of a Ready says nothing of it.
        let j = answered("note.build", "fail", "ready");
        let head = j.items()[0].note["body"]["head"].as_str().unwrap();
        let (_, asked) = asks(&j, None, "", head).unwrap().unwrap();
        let mut kept = Some(asked.clone());
        hear(&j, &mut kept);
        assert_eq!(kept, Some(asked));
    }

    #[test]
    fn a_second_ask_sends_nothing_while_the_first_has_no_answer() {
        let mut v = example("matched-build-failure");
        v["notes"][0].as_object_mut().unwrap().remove("matched");
        v["notes"][0]["note"] = example("assign")["notes"][0]["note"].take();
        v["notes"][0]["note"]["env"]["about"] = json!({"repo":"demo","issue":7});
        let waiting = Job::parse(&v).unwrap();
        assert!(waits(&waiting));
        let head = "a".repeat(40);
        let (_, asked) = asks(&waiting, None, "", &head).unwrap().unwrap();
        assert_eq!(asks(&waiting, Some(&asked), "", &head).unwrap(), None);
        // A new head has a build of its own.
        let next = asks(&waiting, Some(&asked), "", &"b".repeat(40)).unwrap();
        assert!(next.is_some());
        // The builder refused the first, or the wait was ended: it goes again. A question to
        // the owner is no build.
        for asked_ids in [json!([]), json!(["q-0001"])] {
            v["handoff"]["record"]["role"]["asked"] = asked_ids;
            let idle = Job::parse(&v).unwrap();
            assert!(asks(&idle, Some(&asked), "", &head).unwrap().is_some());
        }
    }
}
