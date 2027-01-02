//! `hgl-ai roles run-build`: a run asks for a build of its work and ends its turn. A debugger
//! has it for the edits of its trial ([`crate::debug`], hgl-ai#5394), an implementor for its
//! change before the work is done (hgl-ai#7356). The build is `iterate`: it makes no Ready.
use crate::{
    Trees,
    job::{Item, Job},
    limits::Limits,
    note_send::{TurnHandler, TurnSend, work_result_at},
    prompt::quote_log,
    redact::{redact, single_line},
    target::{Choice, Named},
    test_writer::check_steps,
};
use anyhow::{Context as _, Result, bail, ensure};
use hgl_ai_kit::command::Done;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fmt::Write as _;

const USAGE: &str = "usage: hgl-ai roles run-build [--unit U] [--platform linux|macos|windows] \
     [--steps A,B] [--tests A,B [--times N] [--at COMMIT]]; a debugger has --custom in place of --unit, \
     --platform and --steps. --steps names steps of recipe.toml, for one that the usual build \
     leaves out, such as a step that only main runs: an `on` that it has must list main. --tests \
     names steps of tests.toml. --at builds and tests an earlier commit of the task's branch in \
     place of its head";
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
    /// The commit of the task's branch to build, in place of its head (hgl-ai#8521).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
}

pub async fn send_in_turn(env: &crate::Env, args: &[String]) -> Result<Done> {
    let turn = TurnSend::detect(env, "roles run-build")?;
    let sent = turn.submit("run_build", &Wanted::parse(args)?).await?;
    let of = match sent["at"].as_str() {
        Some(commit) => format!(" of commit {commit}"),
        None => String::new(),
    };
    let text = format!(
        "Build{of} deferred to the round end, after the push. This is no result: it starts a \
         later turn."
    );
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
                "--at" if wanted.at.is_none() => wanted.at = Some(value.to_owned()),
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
        ensure!(
            self.at.is_none() || !self.tests.is_empty(),
            "--at is for tests at an earlier commit: name them with --tests"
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
    /// The head is an earlier commit of the branch, which the author named with `--at`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    at: bool,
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
    /// not run has neither, and goes again. So does one with `--at` for a commit that was the
    /// head when it was built: only a result of `--at` goes into the next Ready.
    fn answered(&self, head: &str, at: bool, plan: &Value) -> Option<String> {
        let status = self.result.as_ref().filter(|status| *status != NOT_RUN)?;
        (self.head == head && self.at == at && self.plan == *plan).then(|| {
            format!(
                "nothing was asked for: build {} of this commit, with the same steps and \
                 tests, has answered already ({status}). Change the work or name others",
                self.id
            )
        })
    }

    /// For the prompt.
    pub fn told(&self) -> String {
        let earlier = if self.at {
            " You named that commit with `--at`, so its result is no result of the branch's head."
        } else {
            ""
        };
        format!(
            "The last build that you asked for with `hgl-ai roles run-build` is {}, of commit {}. A result of another build is not of that work.{earlier}",
            self.id, self.head
        )
    }

    /// Whether `item` brings the answer to this build.
    fn answers(&self, item: &Item) -> bool {
        item.matched.as_ref().is_some_and(|m| {
            let ours = match m.get("turn") {
                Some(turn) => *turn == self.turn,
                None => m["ref"] == self.id,
            };
            m["kind"] == "build" && ours
        })
    }

    /// The result that `item` brings, where it is of an earlier commit.
    pub fn result_at(&self, item: &Item) -> Option<String> {
        (self.at && self.answers(item)).then(|| work_result_at(item, EARLIER))
    }
}

/// Where a result of `--at` is of, before its commit.
const EARLIER: &str = "at an earlier commit of the branch, and not at its head";

/// The result of `--at`, as each later Ready of the task says it (hgl-ai#8521).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shown {
    commit: String,
    /// What was asked for at that commit.
    plan: Value,
    text: String,
}

/// How many results a Ready says, the newest ones, and how much of the failure each has.
const MAX_SHOWN: usize = 4;
const MAX_EXCERPT: usize = 2000;

impl Shown {
    fn of(asked: &Asked, item: &Item) -> Option<Self> {
        let result = asked.result_at(item)?;
        let body = &item.note["body"];
        let named = asked.plan["test"]["steps"].as_array();
        let named = named.into_iter().flatten().filter_map(Value::as_str);
        let named = named.collect::<Vec<_>>().join(", ");
        let mut text = format!(
            "Tests at commit {}, which the author named with `hgl-ai roles run-build --at`. This is no result of the head of this Ready.\nNamed tests: {named}.\n\n{result}\n",
            asked.head
        );
        if body["status"] == NOT_RUN {
            let why = body["reason"].as_str().unwrap_or("not stated");
            let _ = writeln!(
                text,
                "\nThe named tests: not run. {}",
                single_line(why, 512)
            );
        } else if item.note["env"]["kind"] != "note.test" {
            text.push_str("\nThe named tests: not run, as the build of this commit failed.\n");
        }
        let mut room = MAX_EXCERPT;
        for log in body["failure_logs"].as_array().into_iter().flatten() {
            let (Some(step), Some(log)) = (log["step"].as_str(), log["text"].as_str()) else {
                continue;
            };
            if room == 0 {
                break;
            }
            let log = redact(log);
            let end = (0..=room).rev().find(|end| log.is_char_boundary(*end));
            let part = &log[..end.unwrap_or(0)];
            room -= part.len();
            let cut = if part.len() < log.len() {
                room = 0;
                ", the start of its excerpt"
            } else {
                ""
            };
            let _ = writeln!(text, "\nFailed step {}{cut}\n", single_line(step, 80));
            quote_log(part, &mut text);
        }
        text.truncate(text.trim_end().len());
        Some(Self {
            commit: asked.head.clone(),
            plan: asked.plan.clone(),
            text,
        })
    }
}

/// Keep the result of `--at` that this turn brings, for the next Ready. It takes the place of
/// an older one of the same ask.
pub fn show(j: &Job, asked: Option<&Asked>, kept: &mut Vec<Shown>) {
    let Some(asked) = asked else { return };
    for shown in j.items().iter().filter_map(|item| Shown::of(asked, item)) {
        kept.retain(|old| old.commit != shown.commit || old.plan != shown.plan);
        kept.push(shown);
        let over = kept.len().saturating_sub(MAX_SHOWN);
        kept.drain(..over);
    }
}

/// What a Ready at `head` says of them. One of that very commit is of no earlier one.
pub fn shown(kept: &[Shown], head: &str) -> String {
    let earlier = kept.iter().filter(|shown| shown.commit != head);
    earlier.map(|shown| format!("\n\n{}", shown.text)).collect()
}

/// The commit that `--at` names, as a full ID, where the branch at `head` has it. `merged`: the
/// last main that the role merged, as the clone's own can be older.
fn earlier(trees: &Trees, named: &str, head: &str, merged: Option<&str>) -> Result<String> {
    let src = &trees.checkout;
    ensure!(
        (7..=40).contains(&named.len())
            && named
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "--at takes a commit ID of 7 to 40 characters, in lower case"
    );
    let spec = format!("{named}^{{commit}}");
    let found = trees
        .git
        .output(src, ["rev-parse", "--verify", "--quiet", &spec])?;
    let commit = found.stdout.trim();
    ensure!(
        found.ok && crate::check_head(commit).is_ok() && commit.starts_with(named),
        "--at {named}: the checkout has no one commit of this ID. Nothing was asked for"
    );
    ensure!(
        trees.holds(src, head, commit)?,
        "--at {named}: this commit is no ancestor of the branch's head {head}. Nothing was asked \
         for"
    );
    let mains = || std::iter::once("origin/main").chain(merged);
    let mut of_main = false;
    for main in mains() {
        of_main = of_main || trees.holds(src, main, commit)?;
    }
    let own = ["rev-list", "--first-parent", head, "--not"];
    let own = trees.git.run(src, own.into_iter().chain(mains()))?;
    let fork = match own.lines().last() {
        Some(first) => trees.rev(src, format!("{first}^"))?,
        None => head.to_owned(),
    };
    // A side branch that was merged can have commits from before the fork that no main has.
    ensure!(
        commit == fork || (!of_main && trees.holds(src, commit, &fork)?),
        "--at {named}: this commit is main's or older than where the branch left main, which is \
         {fork}: name that one or a later one of the branch. Nothing was asked for"
    );
    Ok(commit.to_owned())
}

/// The commit that the build of `wanted` is of, with the branch at `head`, and whether that is
/// an earlier one.
pub fn commit_of(
    trees: &Trees,
    wanted: &Wanted,
    head: &str,
    merged: Option<&str>,
) -> Result<(String, bool)> {
    let commit = match &wanted.at {
        Some(named) => earlier(trees, named, head, merged)?,
        None => head.to_owned(),
    };
    let at = commit != head;
    Ok((commit, at))
}

/// Where a build of an earlier commit runs. The task's own tree stands at the head on this host,
/// so the builder here takes the task's test tree, which the bridge lets an implementor name
/// (hgl-ai#8524). That name ties the build to this host. So there is none where the build is for
/// another platform, or where the rules give this host no place for it: then the builders choose
/// among the others, which have no writer's tree.
fn place(j: &Job, body: &mut Value) {
    let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
    let here = |key: &str, own: &str| body[key].as_str().is_none_or(|asked| asked == own);
    if !here("platform", os) || !here("arch", arch) {
        return;
    }
    if j.own_places.get() != Some(&false) {
        body["tree"] = json!(format!("{}=test", j.key()));
    } else if body["platform"].is_null() {
        // Without a platform the builders prefer the host of the asker.
        body["platform"] = json!(os);
    }
}

/// What the prompt says of a build that did not run or, where it is `tested`, of its tests.
pub fn not_run(tested: bool, reason: &str) -> String {
    let what = if tested {
        "The build passed, but its tests"
    } else {
        "The build"
    };
    format!(
        "{what} did not run, because: {}. That is no pass and no failure, and no other result \
         of this ask comes. Where the reason is in your request or your change, put it right and \
         ask again. Else ask for the same again at this commit, or go on without it and say in \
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
        if asked.answers(item)
            && let Some(status) = item.note["body"]["status"].as_str()
        {
            asked.result = Some(status.to_owned());
        }
    }
}

/// The message for the build that `wanted` asks for at the pushed `head`, and what the
/// journal keeps of it. `at`: that commit is an earlier one of the branch. None: the last one
/// has no answer yet, so nothing new goes out.
pub fn request(
    j: &Job,
    kept: Option<&Asked>,
    wanted: &Wanted,
    (head, at): (&str, bool),
    id: String,
    target: impl FnOnce(&Choice, Named) -> Result<Value>,
) -> Result<Option<(Value, Asked)>> {
    let plan = wanted.plan(target)?;
    if let Some(why) = kept.and_then(|kept| kept.runs(j)) {
        tracing::warn!("{why}");
        return Ok(None);
    }
    if let Some(why) = kept.and_then(|kept| kept.answered(head, at, &plan)) {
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
    if at {
        place(j, &mut body);
    }
    let message = json!({"kind":"req.builder.run","about":about,"body":body});
    let asked = Asked {
        id,
        head: head.to_owned(),
        plan,
        turn: j.turn_id.clone(),
        at,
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
        if wanted.at.is_some() {
            return self.build_at(wanted).await;
        }
        let plan = wanted.plan(|choice, named| choice.trial(self.trees, repo, named))?;
        if let Some(kept) = &self.kept.build {
            // Git works beside the runtime, which goes on to serve the run.
            let (trees, dir) = (self.trees.clone(), self.dir.to_owned());
            let settled = tokio::task::spawn_blocking(move || trees.settled_head(&dir));
            if let Some(head) = settled.await??
                && let Some(why) = kept.answered(&head, false, &plan)
            {
                bail!(why);
            }
        }
        self.defer(wanted, plan)
    }

    /// The same for an earlier commit. What is in the checkout now says nothing of it.
    async fn build_at(&self, mut wanted: Wanted) -> Result<Value> {
        let (trees, repo) = (self.trees.clone(), self.job.repo().to_owned());
        let (main, kept) = (self.kept.main.clone(), self.kept.build.clone());
        let dir = self.dir.to_owned();
        let settled = tokio::task::spawn_blocking(move || -> Result<_> {
            let (commit, _) = commit_of(&trees, &wanted, &trees.head()?, main.as_deref())?;
            let plan =
                wanted.plan(|choice, named| choice.trial_at(&trees, &commit, &repo, named))?;
            if let Some(kept) = kept {
                // With nothing to commit, the round end leaves the head where it is.
                let at = trees.settled_head(&dir)?.as_ref() != Some(&commit);
                if let Some(why) = kept.answered(&commit, at, &plan) {
                    bail!(why);
                }
            }
            wanted.at = Some(commit);
            Ok((wanted, plan))
        });
        let (wanted, plan) = settled.await??;
        self.defer(wanted, plan)
    }

    fn defer(&self, wanted: Wanted, plan: Value) -> Result<Value> {
        // Another command can have asked meanwhile.
        self.no_end_yet()?;
        let mut told = plan;
        if let Some(commit) = &wanted.at {
            told["at"] = json!(commit);
        }
        self.out.borrow_mut().build = Some(wanted);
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
        request(
            j,
            kept,
            &wanted(text).unwrap(),
            (head, false),
            ID.into(),
            demo,
        )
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

    /// hgl-ai#8521
    #[test]
    fn a_build_of_an_earlier_commit_is_in_the_test_tree_of_this_host_alone() {
        let j = Job::parse(&example("assign")).unwrap();
        let commit = "a".repeat(40);
        let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
        let other = if os == "macos" { "linux" } else { "macos" };
        let tree = format!("{}=test", j.key());
        let mut contracts = Contracts::built().unwrap();
        for (at, platform, arch, tree) in [
            (true, Some(os), Some(arch), Some(&tree)),
            (true, Some(os), None, Some(&tree)),
            (true, None, None, Some(&tree)),
            (true, Some(other), Some(arch), None),
            (true, None, Some("other"), None),
            (false, Some(os), Some(arch), None),
        ] {
            let target = |_: &Choice, _: Named| {
                let mut plan = json!({"unit":"demo"});
                for (key, value) in [("platform", platform), ("arch", arch)] {
                    if let Some(value) = value {
                        plan[key] = json!(value);
                    }
                }
                Ok(plan)
            };
            let wanted = wanted("--tests unit --at aaaaaaa").unwrap();
            let of = (commit.as_str(), at);
            let made = request(&j, None, &wanted, of, ID.into(), target).unwrap();
            let (message, asked) = made.unwrap();
            let body = &message["body"];
            assert_eq!(body["tree"].as_str(), tree.map(String::as_str), "{body}");
            assert_eq!(body["head"], commit);
            assert_eq!(message["about"]["head"], commit);
            assert_eq!(body["purpose"], "iterate");
            assert_eq!(body["test"]["steps"], json!(["unit"]));
            if arch != Some("other") {
                let errors = contracts.check_value("req.builder.run.v2", body);
                assert!(errors.is_empty(), "{errors:?}");
            }
            assert_eq!(asked.told().contains("no result of the branch's head"), at);
            // The journal of a program before this has no such field.
            assert_eq!(json!(asked).get("at").is_some(), at);
        }

        // Without a place on this host it is tied to none, and the platform keeps the builders
        // from taking this host first.
        for (own, platform, tree, sent) in [
            (true, None, Some(&tree), None),
            (false, None, None, Some(os)),
            (false, Some(os), None, Some(os)),
            (false, Some(other), None, Some(other)),
        ] {
            let j = Job::parse(&example("assign")).unwrap();
            j.own_places.set(own).unwrap();
            let target = |_: &Choice, _: Named| {
                let mut plan = json!({"unit":"repository"});
                if let Some(os) = platform {
                    plan["platform"] = json!(os);
                }
                Ok(plan)
            };
            let wanted = wanted("--tests unit --at aaaaaaa").unwrap();
            let of = (commit.as_str(), true);
            let made = request(&j, None, &wanted, of, ID.into(), target).unwrap();
            let body = made.unwrap().0["body"].take();
            assert_eq!(body["tree"].as_str(), tree.map(String::as_str), "{body}");
            assert_eq!(body["platform"].as_str(), sent, "{body}");
        }
    }

    /// Each refusal and each commit that is taken, by what Git answers.
    #[test]
    fn only_a_commit_of_the_branch_since_it_left_main_is_taken() {
        let [commit, head, main, first, fork] = ["a", "b", "c", "d", "e"].map(|c| c.repeat(40));
        let found = ("rev-parse --verify --quiet", 0, commit.as_str());
        let held = format!("--is-ancestor {commit} {head}");
        let (held, no_one) = ((held.as_str(), 0, ""), (held.as_str(), 1, ""));
        let in_origin = format!("--is-ancestor {commit} origin/main");
        let in_merged = format!("--is-ancestor {commit} {main}");
        let own = format!("rev-list --first-parent {head} --not origin/main {main}");
        let firsts = format!("{head}\n{first}\n");
        let parent = format!("{first}^^{{commit}}");
        let (not_origin, not_merged) = ((in_origin.as_str(), 1, ""), (in_merged.as_str(), 1, ""));
        let merged = (in_merged.as_str(), 0, "");
        let own = (own.as_str(), 0, firsts.as_str());
        let fork_is = (parent.as_str(), 0, fork.as_str());
        let since = format!("--is-ancestor {fork} {commit}");
        let own_one = vec![found, held, not_origin, not_merged, own, fork_is];
        let with = |last| [own_one.clone(), vec![last]].concat();
        for (named, calls, refused) in [
            ("aaaaaaa", with((since.as_str(), 0, "")), None),
            // No main has it, but a side branch that was merged left main before this one.
            (
                "aaaaaaa",
                with((since.as_str(), 1, "")),
                Some(fork.as_str()),
            ),
            // Where the branch left main.
            (
                "aaaaaaa",
                vec![found, held, not_origin, merged, own, (&parent, 0, &commit)],
                None,
            ),
            // Older than that, or merged from main since.
            (
                "aaaaaaa",
                vec![found, held, not_origin, merged, own, fork_is],
                Some(fork.as_str()),
            ),
            ("aaaaaaa", vec![found, no_one], Some("no ancestor")),
            (
                "aaaaaaa",
                vec![("rev-parse --verify --quiet", 1, "")],
                Some("no one commit"),
            ),
            // The name of a branch can look like an ID.
            ("bbbbbbb", vec![found], Some("no one commit")),
            ("HEAD~1", vec![], Some("7 to 40")),
            ("aaaaaa", vec![], Some("7 to 40")),
        ] {
            let f = crate::scripted::fixture();
            f.script.expect(&calls);
            let wanted = Wanted {
                at: Some(named.into()),
                ..Default::default()
            };
            match (commit_of(&f.trees, &wanted, &head, Some(&main)), refused) {
                (Ok(of), None) => assert_eq!(of, (commit.clone(), true)),
                (Err(why), Some(part)) => assert!(why.to_string().contains(part), "{why}"),
                (got, _) => panic!("{named} {refused:?}: {got:?}"),
            }
            f.script.done();
        }
        let f = crate::scripted::fixture();
        let plain = commit_of(&f.trees, &Wanted::default(), &head, None).unwrap();
        assert_eq!(plain, (head, false));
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
            "--at abcdef0",
            "--at abcdef0 --steps a",
        ] {
            assert!(asks(&j, None, bad, "head").is_err(), "{bad}");
        }
        for bad in [
            "--unit",
            "--unit a --unit b",
            "--steps",
            "--steps a --steps b",
            "--platform linux --platform=macos",
            "--at",
            "--at abcdef0 --at abcdef1",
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

    /// hgl-ai#8521: each answer says its commit, in the prompt and in the next Ready.
    #[test]
    fn a_result_of_an_earlier_commit_is_told_as_that_and_goes_into_the_next_ready() {
        for (kind, status, says) in [
            ("note.test", "fail", "Tests failed at an earlier commit"),
            ("note.test", "pass", "Tests passed at an earlier commit"),
            (
                "note.build",
                "fail",
                "not run, as the build of this commit failed",
            ),
            ("note.build", "not-run", "not run. no place on build-a"),
        ] {
            let mut j = answered(kind, "fail", "iterate");
            let body = &mut j.notes.as_mut().unwrap()[0].note["body"];
            body["status"] = json!(status);
            body["reason"] = json!("no place on build-a");
            body["failure_logs"] = match status {
                "fail" => json!([{"step":"unit","text":"left: 41\n".repeat(400)},
                    {"step":"more","text":"unseen"}]),
                _ => json!([]),
            };
            let item = &j.items()[0];
            let commit = item.note["body"]["head"].as_str().unwrap().to_owned();
            let turn = item.matched.as_ref().unwrap()["turn"].clone();
            let ask = |at| {
                let made = request(
                    &j,
                    None,
                    &wanted("--tests unit").unwrap(),
                    (&commit, at),
                    ID.into(),
                    demo,
                );
                let mut asked = made.unwrap().unwrap().1;
                asked.turn = turn.as_str().unwrap().into();
                asked
            };
            let mut kept = vec![];
            // A build of the head, or another turn's, goes into no Ready.
            let mut other = ask(true);
            other.turn = "another".into();
            for asked in [None, Some(&ask(false)), Some(&other)] {
                show(&j, asked, &mut kept);
                assert!(kept.is_empty());
                assert!(!shown_prompt(&j, asked).contains(EARLIER));
            }
            let asked = ask(true);
            // The same turn again adds no second one.
            for _ in 0..2 {
                show(&j, Some(&asked), &mut kept);
                assert_eq!(kept.len(), 1);
            }
            let text = shown(&kept, &"f".repeat(40));
            for part in [says, &commit, "Named tests: unit.", EARLIER] {
                assert!(text.contains(part), "{part}: {text}");
            }
            assert_eq!(text.contains("    left: 41\n"), status == "fail", "{text}");
            assert!(text.len() < 2 * MAX_EXCERPT + 1000 && !text.contains("unseen"));
            assert_eq!(shown(&kept, &commit), "");
            let prompt = shown_prompt(&j, Some(&asked));
            assert!(
                prompt.contains(&format!("{EARLIER} ({commit})")),
                "{prompt}"
            );
            assert!(!prompt.contains("at this head"), "{prompt}");

            // A result of the head is asked for again, for the Ready; one of `--at` is not.
            let mut done = ask(false);
            done.result = Some("fail".into());
            assert!(done.answered(&commit, true, &done.plan).is_none());
            done.at = true;
            assert!(done.answered(&commit, true, &done.plan).is_some());

            // Only the newest ones are kept.
            for n in 0..6 {
                let mut next = asked.clone();
                next.head = n.to_string().repeat(40);
                show(&j, Some(&next), &mut kept);
            }
            let heads: Vec<_> = kept.iter().map(|s| &s.commit[..1]).collect();
            assert_eq!(heads, ["2", "3", "4", "5"]);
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

    fn shown_prompt(j: &Job, build: Option<&Asked>) -> String {
        prompt::build(prompt::Context {
            job: j,
            file: &json!({}),
            held: None,
            refresh: None,
            formatted: None,
            format_errors: None,
            unsent: None,
            passed: None,
            pass: None,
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

        /// The body of an example of `note.UNIT`, as the answer to the author's build.
        fn body(asked: &Asked, unit: &str, v: u32, example: &str) -> Value {
            let example = format!("roles/note.{unit}.v{v}.examples/ok/{example}.json");
            let mut body = contract(&example)["body"].take();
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
            body
        }

        /// The service sends `body`. Gives the one turn that it starts, what the journal has
        /// then and the prompt.
        async fn answer(
            &mut self,
            ask: &str,
            asked: Asked,
            unit: &str,
            v: u32,
            body: Value,
        ) -> (Job, Asked, String) {
            let about = json!({"repo":"demo","issue":12,"head":HEAD,"ask":ask});
            let note = Draft::new(format!("note.{unit}"), body)
                .v(v)
                .about(serde_json::from_value(about).unwrap());
            let service = if unit == "build" { "builder" } else { "tester" };
            let service = self.hub.connect(&format!("{service}.build-a"));
            service.send_note_to(&self.seat, note).await.unwrap();
            let j = self.wakes(ask, &asked).await.expect("a turn");
            assert!(j.pass().is_none(), "no Ready is made of it");
            let mut kept = Some(asked);
            hear(&j, &mut kept);
            let prompt = shown_prompt(&j, kept.as_ref());
            let kept = kept.unwrap();
            assert!(prompt.contains(&kept.told()), "{prompt}");
            assert_eq!((self.stored("req."), self.stored("note.")), (1, 1));
            (j, kept, prompt)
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

            let mut body = Farm::body(&asked, unit, 1, example);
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
            let asked_steps = asked.plan["steps"].as_array().cloned();
            assert_eq!(asked_steps.is_some(), !text.starts_with("--tests"));
            let (_, kept, prompt) = farm.answer(&ask, asked, unit, 1, body).await;
            assert_eq!(kept.result.as_deref(), Some(status));
            for name in asked_steps.iter().flatten() {
                assert!(prompt.contains(&format!("\"name\":{name}")), "{prompt}");
            }
            for part in summary.iter().chain(&excerpt) {
                assert!(prompt.contains(part), "{part}: {prompt}");
            }
            let failed = prompt.contains("Failed step \"");
            assert_eq!(failed, status == "fail", "{prompt}");
        }
    }

    /// hgl-ai#8307: the word that the build or its tests did not run ends the wait, says why and
    /// lets the same ask go again.
    #[tokio::test(start_paused = true)]
    async fn a_build_that_did_not_run_tells_its_author_why_and_can_be_asked_for_again() {
        const WHY: &str = "did not run, because: no place on build-a after 1200s. That is no pass";
        for (text, unit, example, says) in [
            ("", "build", "no-builder", "The build"),
            ("--tests unit", "build", "no-builder", "The build"),
            (
                "--tests unit",
                "test",
                "no-tester",
                "The build passed, but its tests",
            ),
        ] {
            let mut farm = Farm::new().await;
            let (ask, asked) = farm.ask(text).await;
            let mut body = Farm::body(&asked, unit, 2, example);
            body["reason"] = json!("no place on build-a after 1200s");
            let (j, kept, prompt) = farm.answer(&ask, asked, unit, 2, body).await;
            assert!(!waits(&j) && !j.takes_main(""));
            assert_eq!(kept.result.as_deref(), Some(NOT_RUN));
            assert!(prompt.contains(&format!("{says} {WHY}")), "{prompt}");
            // The build that was tested is no unknown one.
            let passed = format!("Build {ID} (pass) on linux/x86_64.");
            assert_eq!(prompt.contains(&passed), unit == "test", "{prompt}");
            assert!(!prompt.contains("(unknown)"), "{prompt}");
            // The same ask at the same head is a new request.
            let (_, again) = asks(&j, Some(&kept), text, HEAD).unwrap().unwrap();
            assert!(again.result.is_none());
        }
    }
}
