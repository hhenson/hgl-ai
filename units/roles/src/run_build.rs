//! `hgl-ai roles run-build`: a run asks for a build of its work and ends its turn. A debugger
//! has it for the edits of its trial ([`crate::debug`], hgl-ai#5394), an implementor for its
//! change before the work is done (hgl-ai#7356). The build is `iterate`: it makes no Ready.
use crate::{
    job::Job,
    limits::Limits,
    note_send::{TurnHandler, TurnSend},
    redact::single_line,
    target::{Choice, Named},
    test_writer::check_steps,
};
use anyhow::{Context as _, Result, bail, ensure};
use hgl_ai_kit::command::Done;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const USAGE: &str = "usage: hgl-ai roles run-build [--unit U] [--platform linux|macos|windows] \
     [--steps A,B] [--tests A,B [--times N]]; a debugger has --custom in place of --unit, \
     --platform and --steps. --steps names steps of recipe.toml, for one that the usual build \
     leaves out, such as a step that only main runs: an `on` that it has must list main. --tests \
     names steps of tests.toml";
/// The status of a build or a test run that has no result.
const NOT_RUN: &str = "not-run";
pub const ONE_END: &str = "this turn has asked for its build already: a turn ends with one build \
     or with one Ready";

/// The command as the run gives it to the role.
#[derive(Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Wanted {
    /// The steps of `recipe.toml` to build, in place of those that the change selects.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<String>,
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
            let names = || value.split(',').map(str::to_owned).collect();
            match name {
                "--steps" if wanted.steps.is_empty() => wanted.steps = names(),
                "--tests" if wanted.tests.is_empty() => wanted.tests = names(),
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
    /// for its choice and the steps that it names.
    fn plan(&self, target: impl FnOnce(&Choice, Named) -> Result<Value>) -> Result<Value> {
        ensure!(
            !self.custom,
            "--custom is a debugger's: name your tests with --tests alone"
        );
        if !self.steps.is_empty() {
            check_steps(&self.steps)?;
        }
        self.check_tests()?;
        let choice = Choice::new(self.unit.clone(), self.platform.clone())?;
        let named = Named {
            steps: &self.steps,
            tests: &self.tests,
        };
        let mut plan = target(&choice, named)?;
        if !self.steps.is_empty() {
            plan["steps"] = json!(self.steps);
            // Without it the builder runs of them only what a pull request runs.
            plan["worktree_trigger"] = json!("manual");
        }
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
    /// The turn that asked. The bridge's match of an answer names it, also where the work was
    /// made again under another ID.
    turn: String,
    /// The status that the author was given, once it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    result: Option<String>,
}

impl Asked {
    /// Why no other build is asked for, while the seat waits for this one: a task has one at a
    /// time. A seat that does not wait has had the request refused or its wait ended.
    fn runs(&self, j: &Job) -> Option<String> {
        (self.result.is_none() && waits(j)).then(|| {
            format!(
                "nothing was asked for: build {} of commit {} has no answer yet, and a task has \
                 one such build at a time. End the turn: its result starts the next one",
                self.id, self.head
            )
        })
    }

    /// Why the same ask at `head` sends nothing once it has a pass or a failure. One that did
    /// not run has neither, and goes again.
    fn answered(&self, head: &str, plan: &Value) -> Option<String> {
        let status = self.result.as_ref().filter(|status| *status != NOT_RUN)?;
        (self.head == head && self.plan == *plan).then(|| {
            format!(
                "nothing was asked for: build {} of this commit, with the same steps and \
                 tests, has answered already ({status}). Change the work or name others",
                self.id
            )
        })
    }

    /// For the prompt.
    pub fn told(&self) -> String {
        format!(
            "The last build that you asked for with `hgl-ai roles run-build` is {}, of commit {}. A result of another build is not of that work.",
            self.id, self.head
        )
    }
}

/// What the prompt says of a build, or of its tests, that did not run.
pub fn not_run(reason: &str) -> String {
    format!(
        "Nothing ran, because: {}. This is no pass and no failure, and no other result of this \
         build comes. Where the reason is in your request or your change, put it right and ask \
         again. Else ask for the same build again at this commit, or go on without it and say in \
         Ready what was not built or tested.",
        single_line(reason, 1024).trim_end_matches('.')
    )
}

/// Why an author's build would only wait in the queue, by the rules of this turn's start.
/// `cargo`: the author has a compiler in its turn, so it needs none.
pub fn no_place(repo: &str, cargo: bool) -> String {
    let way = if cargo {
        "compile and test in this turn"
    } else {
        "read the change through and run the checks that need no compiler, such as the format \
         and the lists that a script checks. Say in Ready what you checked, and that nothing was \
         compiled or tested"
    };
    format!(
        "no builder has a place for these builds of {repo} now (`builder.test_slots` of the \
         rules), so `hgl-ai roles run-build` is refused in this turn: {way}"
    )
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
            let ours = match m.get("turn") {
                Some(turn) => *turn == asked.turn,
                None => m["ref"] == asked.id,
            };
            m["kind"] == "build" && ours
        });
        if of && let Some(status) = item.note["body"]["status"].as_str() {
            asked.result = Some(status.to_owned());
        }
    }
}

/// The message for the build that `wanted` asks for at the pushed `head`, and what the
/// journal keeps of it. None: the last one has no answer yet, so nothing new goes out.
pub fn request(
    j: &Job,
    kept: Option<&Asked>,
    wanted: &Wanted,
    head: &str,
    id: String,
    target: impl FnOnce(&Choice, Named) -> Result<Value>,
) -> Result<Option<(Value, Asked)>> {
    let plan = wanted.plan(target)?;
    if let Some(why) = kept.and_then(|kept| kept.runs(j)) {
        tracing::warn!("{why}");
        return Ok(None);
    }
    if let Some(why) = kept.and_then(|kept| kept.answered(head, &plan)) {
        bail!(why);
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
        turn: j.turn_id.clone(),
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
        let repo = self.job.repo();
        if self.job.build_places() == Some(false) {
            let cargo = self.job.author_cargo(&Limits::read(self.env));
            bail!(no_place(repo, cargo));
        }
        if let Some(why) = self.kept.build.as_ref().and_then(|b| b.runs(self.job)) {
            bail!(why);
        }
        let plan = wanted.plan(|choice, named| choice.trial(self.trees, repo, named))?;
        if let Some(kept) = &self.kept.build {
            // Git works beside the runtime, which goes on to serve the run.
            let (trees, dir) = (self.trees.clone(), self.dir.to_owned());
            let settled = tokio::task::spawn_blocking(move || trees.settled_head(&dir));
            if let Some(head) = settled.await??
                && let Some(why) = kept.answered(&head, &plan)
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
    use crate::{
        job::{contract, example},
        prompt,
    };
    use futures::{FutureExt as _, StreamExt as _};
    use hgl_ai_kit::{
        Answer, Draft, Hub as _, Reply,
        clock::ScriptedClock,
        hub::{
            Deliveries, Seat,
            memory::{MemoryClient, MemoryHub},
        },
        testing::player::Contracts,
    };

    const ID: &str = "20261231-100000-ab0001";

    fn wanted(text: &str) -> Result<Wanted> {
        let args: Vec<_> = text.split_whitespace().map(str::to_owned).collect();
        Wanted::parse(&args)
    }

    /// The part that the checkout gives, played.
    fn demo(_: &Choice, named: Named) -> Result<Value> {
        let mut plan = json!({"unit":"demo","platform":"linux","arch":"x86_64"});
        if named.steps.is_empty() && named.tests.is_empty() {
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
            (
                "--steps slow,fmt",
                json!({"steps":["slow","fmt"],"worktree_trigger":"manual"}),
            ),
            (
                "--tests unit --times 2 --steps=slow",
                json!({"steps":["slow"],"worktree_trigger":"manual",
                    "test":{"steps":["unit"],"times":2}}),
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
            "--steps a,a",
            "--steps A",
            "--steps a, --tests b",
            "--steps a --times 2",
            "--tests A",
            "--tests a --times 1001",
            "--platform plan9",
        ] {
            assert!(asks(&j, None, bad, "head").is_err(), "{bad}");
        }
        for bad in [
            "--unit",
            "--unit a --unit b",
            "--steps",
            "--steps a --steps b",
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
            assert!(j.pass().is_none() && !j.takes_main(""), "{kind} {status}");
            assert!(!waits(&j));
            let head = j.items()[0].note["body"]["head"].as_str().unwrap();
            // Only a build without tests is answered by its own pass.
            let (text, other_text) = match (kind, status) {
                ("note.build", "pass") => ("", "--tests unit"),
                _ => ("--tests unit", ""),
            };
            let (_, mut asked) = asks(&j, None, text, head).unwrap().unwrap();
            // Another turn's build at the same head is not this one.
            let mut other = Some(asked.clone());
            hear(&j, &mut other);
            assert_eq!(other.as_ref(), Some(&asked));
            // The turn names it, also where the work was made again under another ID.
            let matched = j.items()[0].matched.as_ref().unwrap();
            assert_ne!(matched["ref"], asked.id);
            asked.turn = matched["turn"].as_str().unwrap().into();
            let mut kept = Some(asked);
            hear(&j, &mut kept);
            let kept = kept.as_ref();
            assert_eq!(kept.unwrap().result.as_deref(), Some(status));
            // The same again sends nothing and says so. Anything else is a new ask.
            let why = asks(&j, kept, text, head).unwrap_err();
            assert!(why.to_string().contains(ID), "{why}");
            for (text, head) in [
                ("--tests contracts", head),
                ("--steps fmt,compile", head),
                (other_text, head),
                (text, &"b".repeat(40)),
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
        // One at a time: neither a new head nor other tests get a second one meanwhile.
        for (text, head) in [("", &"b".repeat(40)), ("--tests unit", &head)] {
            assert_eq!(asks(&waiting, Some(&asked), text, head).unwrap(), None);
        }
        // The builder refused the first, or the wait was ended: it goes again. A question to
        // the owner is no build.
        for asked_ids in [json!([]), json!(["q-0001"])] {
            v["handoff"]["record"]["role"]["asked"] = asked_ids;
            let idle = Job::parse(&v).unwrap();
            assert!(asks(&idle, Some(&asked), "", &head).unwrap().is_some());
        }
    }

    /// The hub in memory with a builder and a tester, and the bridge that the test plays: it
    /// publishes the turn's message, and makes the next turn of each note that comes.
    struct Farm {
        hub: MemoryHub,
        clock: ScriptedClock,
        bridge: MemoryClient,
        seat: Seat,
        inbox: Deliveries,
        /// The turn that asks.
        first: Value,
    }

    fn shown(j: &Job, build: Option<&Asked>) -> String {
        prompt::build(prompt::Context {
            job: j,
            file: &json!({}),
            held: None,
            refresh: None,
            formatted: None,
            format_errors: None,
            unsent: None,
            passed: None,
            elsewhere: &Default::default(),
            build,
            merge: None,
            ready: &crate::target::Ask::Plain,
            given: None,
            limits: &crate::limits::Limits::default(),
            relay: true,
        })
    }

    const HEAD: &str = "4f1c0b9a7e2d5c3b8a6f0e1d2c3b4a5968778695";

    impl Farm {
        async fn new() -> Self {
            let (hub, clock) = MemoryHub::scripted();
            for unit in ["bridge", "builder", "tester"] {
                hub.unit(unit, unit, true);
                hub.grant(unit, "note.>");
            }
            hub.only("req.builder.run", &["bridge"]);
            let first = example("assign");
            let seat: Seat = serde_json::from_value(first["seat"].clone()).unwrap();
            let bridge = hub.connect("bridge.host-a");
            let inbox = bridge.note_inbox("seat", &seat).await.unwrap().deliveries;
            Self {
                hub,
                clock,
                bridge,
                seat,
                inbox,
                first,
            }
        }

        /// The turn asks and ends. The builder accepts what comes. Gives the ID of the request.
        async fn ask(&self, text: &str) -> (String, Asked) {
            let j = Job::parse(&self.first).unwrap();
            let (message, asked) = asks(&j, None, text, HEAD).unwrap().unwrap();
            let draft = Draft::new("req.builder.run", message["body"].clone())
                .v(2)
                .about(serde_json::from_value(message["about"].clone()).unwrap())
                .from_parts(self.seat.clone(), &j.role);
            let builder = self.hub.connect("builder.build-a");
            let until = "2026-12-18T00:01:00Z".parse().unwrap();
            let accepts = async {
                let mut requests = builder.requests("builder").await.unwrap();
                let taken = requests.next().await.unwrap().unwrap();
                let request = taken.message.as_ref().unwrap();
                assert_eq!(request.body["purpose"], "iterate");
                let reply = Reply {
                    value: Some(json!({"id":request.body["id"]})),
                    ..Reply::accepted()
                };
                let body = reply.body(&request.env.id);
                builder.answer(request, body).await.unwrap();
                request.env.id.clone()
            };
            let (sent, id) = tokio::join!(self.bridge.request(draft, until), accepts);
            assert!(matches!(sent.unwrap(), Answer::Reply(_)));
            (id, asked)
        }

        fn stored(&self, kind: &str) -> usize {
            let all = self.hub.stored().into_iter();
            all.filter(|m| m.subject.starts_with(kind)).count()
        }

        /// The turn that the next note starts, after an hour in which nothing else comes.
        async fn wakes(&mut self, ask: &str, asked: &Asked) -> Option<Job> {
            let first = self.inbox.next().now_or_never();
            self.clock.set("2026-12-18T01:00:00Z".parse().unwrap());
            let taken = first?.unwrap().unwrap();
            taken.ack().await.unwrap();
            assert!(self.inbox.next().now_or_never().is_none(), "two turns");
            let message = taken.message.as_ref().unwrap();
            // The bridge's rule: a build that passed ends no wait for its tests.
            let passed = message.env.kind == "note.build" && message.body["status"] == "pass";
            assert!(!passed || asked.plan.get("test").is_none());
            let mut v = self.first.clone();
            v["turn_id"] = json!("20261220T080200Z-host-a-impl-demo-12-1-2");
            v["notes"][0]["note"] = json!({"env":message.env,"body":message.body});
            v["notes"][0]["matched"] = json!({"id":ask,"kind":"build","ref":asked.id,
                "turn":asked.turn,"head":HEAD,"purpose":"iterate",
                "platform":asked.plan["platform"],"arch":asked.plan["arch"]});
            v["handoff"] = json!({"revision":1,"record":{"role":{"turn":asked.turn,
                "head":HEAD,"asked":[ask]}}});
            Some(Job::parse(&v).unwrap())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_ask_is_one_request_and_each_answer_one_turn_with_its_summary() {
        for (text, unit, status, example, step) in [
            ("", "build", "pass", "container-pass", "fmt"),
            ("--steps fmt", "build", "pass", "container-pass", "fmt"),
            ("--steps fmt", "build", "fail", "fail-with-excerpts", "fmt"),
            ("--tests unit", "build", "fail", "fail-with-excerpts", "fmt"),
            ("--tests unit", "test", "pass", "ready-pass", "unit"),
            ("--tests unit", "test", "fail", "fail-with-excerpts", "unit"),
        ] {
            let mut farm = Farm::new().await;
            let (ask, asked) = farm.ask(text).await;
            // A turn that somebody forces meanwhile asks for no second one.
            let mut forced = farm.first.clone();
            forced["handoff"] = json!({"revision":1,"record":{"role":{"turn":asked.turn,
                "head":HEAD,"asked":[ask]}}});
            let forced = Job::parse(&forced).unwrap();
            assert_eq!(asks(&forced, Some(&asked), "", HEAD).unwrap(), None);

            let example = format!("roles/note.{unit}.v1.examples/ok/{example}.json");
            let mut body = contract(&example)["body"].take();
            let service = if unit == "build" { "builder" } else { "tester" };
            for (key, value) in [
                ("repo", json!("demo")),
                ("head", json!(HEAD)),
                ("host", json!("build-a")),
                ("platform", json!("linux")),
                ("arch", json!("x86_64")),
                ("purpose", json!("iterate")),
            ] {
                body[key] = value;
            }
            if unit == "build" {
                body["id"] = json!(asked.id);
            } else {
                body["build"] = json!(asked.id);
                body["kind"] = json!("custom");
            }
            if let Some(steps) = asked.plan["steps"].as_array() {
                // The builder runs what was named.
                let exit = i32::from(status == "fail");
                let row = |name: &Value| json!({"name":name,"status":status,"exit":exit});
                body["steps"] = steps.iter().map(row).collect();
                body["total_steps"] = json!(steps.len());
            }
            assert_eq!(body["status"], status);
            assert_eq!(body["steps"][0]["name"], step);
            assert_eq!(body["steps"][0]["status"], status);
            let excerpt = body["failure_logs"][0]["text"].as_str();
            let excerpt = excerpt.map(|text| text.lines().next().unwrap().to_owned());
            assert_eq!(excerpt.is_some(), status == "fail");
            let summary = [
                format!("\"steps\":{}", body["steps"]),
                format!("\"status\":\"{status}\""),
            ];
            let about = json!({"repo":"demo","issue":12,"head":HEAD,"ask":ask});
            let note = Draft::new(format!("note.{unit}"), body)
                .about(serde_json::from_value(about).unwrap());
            let service = farm.hub.connect(&format!("{service}.build-a"));
            service.send_note_to(&farm.seat, note).await.unwrap();

            let asked_steps = asked.plan["steps"].as_array().cloned();
            assert_eq!(asked_steps.is_some(), !text.starts_with("--tests"));
            let j = farm.wakes(&ask, &asked).await.expect("a turn");
            assert!(j.pass().is_none(), "no Ready is made of it");
            let mut kept = Some(asked);
            hear(&j, &mut kept);
            assert_eq!(kept.as_ref().unwrap().result.as_deref(), Some(status));
            let prompt = shown(&j, kept.as_ref());
            assert!(prompt.contains(&kept.unwrap().told()), "{prompt}");
            for name in asked_steps.iter().flatten() {
                assert!(prompt.contains(&format!("\"name\":{name}")), "{prompt}");
            }
            for part in summary.iter().chain(&excerpt) {
                assert!(prompt.contains(part), "{part}: {prompt}");
            }
            let failed = prompt.contains("Failed step \"");
            assert_eq!(failed, status == "fail", "{prompt}");
            assert_eq!((farm.stored("req."), farm.stored("note.")), (1, 1));
        }
    }

    /// hgl-ai#8307: the word that nothing ran ends the wait, says why and lets the same ask go
    /// again.
    #[tokio::test(start_paused = true)]
    async fn a_build_that_did_not_run_tells_its_author_why_and_can_be_asked_for_again() {
        for (text, unit, subject) in [
            ("", "build", "Build did not run"),
            ("--tests unit", "build", "Build did not run"),
            ("--tests unit", "test", "Tests did not run"),
        ] {
            let mut farm = Farm::new().await;
            let (ask, asked) = farm.ask(text).await;
            let (service, example) = match unit {
                "build" => ("builder", "no-builder"),
                _ => ("tester", "no-tester"),
            };
            let example = format!("roles/note.{unit}.v2.examples/ok/{example}.json");
            let mut body = contract(&example)["body"].take();
            let work = if unit == "build" { "id" } else { "build" };
            body[work] = json!(asked.id);
            body["head"] = json!(HEAD);
            body["host"] = json!("build-a");
            body["reason"] = json!("no place on build-a after 1200s");
            let about = json!({"repo":"demo","issue":12,"head":HEAD,"ask":ask});
            let note = Draft::new(format!("note.{unit}"), body)
                .v(2)
                .about(serde_json::from_value(about).unwrap());
            let service = farm.hub.connect(&format!("{service}.build-a"));
            service.send_note_to(&farm.seat, note).await.unwrap();

            let j = farm.wakes(&ask, &asked).await.expect("a turn");
            assert!(!waits(&j) && j.pass().is_none() && !j.takes_main(""));
            let mut kept = Some(asked);
            hear(&j, &mut kept);
            assert_eq!(kept.as_ref().unwrap().result.as_deref(), Some(NOT_RUN));
            let prompt = shown(&j, kept.as_ref());
            for part in [
                subject,
                "Nothing ran, because: no place on build-a after 1200s. This is no pass",
            ] {
                assert!(prompt.contains(part), "{part}: {prompt}");
            }
            // The same ask at the same head is a new request.
            let again = request(
                &j,
                kept.as_ref(),
                &wanted(text).unwrap(),
                HEAD,
                "b".into(),
                demo,
            );
            let (message, again) = again.unwrap().unwrap();
            assert_eq!(message["body"]["id"], "b");
            assert!(again.result.is_none());
            assert_eq!((farm.stored("req."), farm.stored("note.")), (1, 1));
        }
    }
}
