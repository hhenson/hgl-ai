//! Prove each cited gate result from immutable hub positions. The final
//! check of the same bounds under lock rejects a change or a new stream.
use super::{Pass, Train, plan::Plans};
use crate::receiver::{Config, hub, wait};
use anyhow::{Context, Result, ensure};
use futures::{TryStreamExt, stream};
use hgl_ai_kit::testing::player::Contracts;
use hgl_ai_kit::{
    Message, Place,
    hub::{EVENTS, is_host},
};
use serde_json::Value;
use std::{
    cell::{Cell, OnceCell, RefCell},
    collections::BTreeMap,
    num::NonZeroUsize,
};

mod kept;
mod repository;
pub(super) mod scoped;

#[cfg(test)]
mod tests;

pub(super) fn verify(
    cfg: &Config,
    repo: &str,
    train: &Train,
    gate: &[Pass],
    plans: &Plans,
) -> Result<()> {
    hub::within(&hub::runtime()?, wait(&cfg.hub_wait)?, async {
        let source = hub::Reader::open(cfg).await?;
        verify_all(&source, repo, train, gate, cfg.gate_parallelism, plans).await
    })
}

trait Source {
    async fn read(&self, stream: &str, subject: &str, seq: u64) -> Result<Vec<u8>>;
}

impl Source for hub::Reader {
    async fn read(&self, stream: &str, subject: &str, seq: u64) -> Result<Vec<u8>> {
        self.exact(stream, subject, seq).await
    }
}

async fn verify_all(
    source: &impl Source,
    repo: &str,
    train: &Train,
    gate: &[Pass],
    parallelism: NonZeroUsize,
    plans: &Plans,
) -> Result<()> {
    let proof = Proof::new(
        source,
        repo,
        Target::train(train)?,
        Some(plans),
        train.members.last().and_then(|m| m.issue),
        Contracts::built().ok().context("missing gate contracts")?,
    );
    stream::iter(gate.iter().map(Ok))
        .try_for_each_concurrent(parallelism.get(), |pass| proof.pair(pass))
        .await
}

struct Target<'a> {
    head: &'a str,
    base: &'a str,
    tree: &'a str,
    bounds: &'a [hub::Bound],
    pr: u64,
    train: bool,
}

impl<'a> Target<'a> {
    fn train(train: &'a Train) -> Result<Self> {
        Ok(Self {
            head: &train.tip,
            base: &train.base,
            tree: &train.tree,
            bounds: &train.evidence.hub,
            pr: train.members.last().context("no routing PR")?.pr,
            train: true,
        })
    }
}

struct Proof<'a, S> {
    source: &'a S,
    plans: Option<&'a Plans>,
    repo: &'a str,
    target: Target<'a>,
    schemas: RefCell<Contracts>,
    task: Cell<Option<u64>>,
    triggers: RefCell<BTreeMap<String, String>>,
    revisions: RefCell<BTreeMap<String, u64>>,
    stack: OnceCell<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Build,
    Run,
}
use Kind::{Build, Run};

impl Kind {
    fn event(self) -> (&'static str, &'static str) {
        match self {
            Build => ("builder", "evt.builder.built"),
            Run => ("tester", "evt.tester.verdict"),
        }
    }

    fn record(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Build => (
                "KV_doc_builder",
                "$KV.doc_builder.build.",
                "doc.builder.build.v2",
            ),
            Run => ("KV_doc_tester", "$KV.doc_tester.run.", "doc.tester.run.v2"),
        }
    }
}

fn same(left: &Value, right: &Value, keys: &[&str]) -> bool {
    keys.iter().all(|key| left[*key] == right[*key])
}

fn absent(value: &Value, keys: &[&str]) -> bool {
    keys.iter().all(|key| value.get(*key).is_none())
}

fn no_seat(value: &Value) -> bool {
    absent(value, &["notify", "notify_parts", "ask"])
}

// Only a repository plan can leave tests out. A skipped build step
// must name the trigger or the decision that left it out.
fn step(kind: Kind, repository: bool, row: &Value) -> bool {
    if row.get("changed_paths").is_some() {
        return false;
    }
    let selection = row.get("selection");
    let trigger = row.get("trigger_skip");
    match row["status"].as_str() {
        Some("pass") => {
            trigger.is_none()
                && selection
                    .is_none_or(|s| s == "full" || repository && kind == Build && s != "unrelated")
        }
        Some("skipped") if kind == Build || repository => {
            if row.get("reason").is_some() {
                return kind == Build
                    && selection.is_none()
                    && trigger.is_none()
                    && row["reason"] == "left out by the landed recipe";
            }
            (trigger.is_some() && selection.is_none())
                || (repository && trigger.is_none() && row["selection"] == "unrelated")
        }
        _ => false,
    }
}

impl<'a, S: Source> Proof<'a, S> {
    fn new(
        source: &'a S,
        repo: &'a str,
        target: Target<'a>,
        plans: Option<&'a Plans>,
        task: Option<u64>,
        schemas: Contracts,
    ) -> Self {
        Self {
            source,
            repo,
            target,
            plans,
            task: Cell::new(task),
            schemas: RefCell::new(schemas),
            triggers: RefCell::default(),
            revisions: RefCell::default(),
            stack: OnceCell::new(),
        }
    }

    fn schema(&self, name: &str, body: &Value) -> Result<()> {
        ensure!(
            self.schemas.borrow_mut().check_value(name, body).is_empty(),
            "invalid {name}"
        );
        Ok(())
    }

    fn summary(&self, pass: &Pass, kind: Kind, row: &Value) -> Result<()> {
        // A single is judged on the merge tree. The builder can create
        // its own merge commit. A train checks out the staged tip itself.
        ensure!(
            row["head"] == self.target.head
                && row["base_sha"] == self.target.base
                && row["purpose"] == "gate"
                && no_seat(row)
                && (!self.target.train
                    || row
                        .get("checkout_sha")
                        .is_none_or(|sha| *sha == self.target.head)),
            "incomplete or different gate work"
        );
        self.complete(pass, kind, row)
    }

    fn complete(&self, pass: &Pass, kind: Kind, row: &Value) -> Result<()> {
        let arch = match row["arch"].as_str().context("missing architecture")? {
            "aarch64" => "arm64",
            arch => arch,
        };
        let os = row["platform"].as_str().context("missing platform")?;
        ensure!(
            row["v"] == 1
                && row["repo"] == self.repo
                && row["tree"] == self.target.tree
                && row["unit"] == pass.unit
                && pass.platform == format!("{os}-{arch}")
                && row["status"] == "pass"
                && row["dirty"] != true
                && row["worktree"] != true
                && row.get("tests").is_none_or(|tests| tests["failed"] == 0)
                && row.get("full").is_none_or(
                    |v| v == true || (kind == Run && pass.unit == "repository" && v == false)
                )
                && absent(row, &["without", "replaced", "superseded_by", "for", "set"])
                && row.get("worktree_trigger").is_none_or(|v| v == "full")
                && row.get("times").is_none_or(|v| v == 1)
                && row["recipe_rev"].as_u64().is_some_and(|n| n > 0),
            "incomplete or different gate work"
        );
        let steps = row["steps"].as_array().context("missing gate steps")?;
        let repository = pass.unit == "repository";
        ensure!(
            !steps.is_empty()
                && (repository || steps.iter().any(|s| s["status"] == "pass"))
                && row.get("total_steps").is_none_or(|n| *n == steps.len())
                && steps.iter().all(|s| step(kind, repository, s)),
            "incomplete gate steps"
        );
        match kind {
            Build => ensure!(
                (kept::compile(row)
                    || (row["test"]["release"] == true
                        && absent(&row["test"], &["steps", "times"])))
                    && row["packed"].as_array().is_none_or(Vec::is_empty),
                "wrong gate build"
            ),
            Run => ensure!(
                row["kind"] == "release"
                    && row["tests"]["failed"] == 0
                    && (row["full"] == true || pass.unit == "repository"),
                "wrong gate tests"
            ),
        }
        Ok(())
    }

    async fn event(&self, pass: &Pass, kind: Kind, seq: u64) -> Result<Message> {
        let (service, subject) = kind.event();
        let data = self.source.read(EVENTS, subject, seq).await?;
        crate::receiver::unique::check(&data)?;
        let m = Message::decode(&data, Place::new(EVENTS, seq))
            .ok()
            .context("invalid gate event")?;
        let env = &m.env;
        let about = env.about.as_ref().context("missing gate address")?;
        let host = env
            .sender
            .strip_prefix(service)
            .and_then(|s| s.strip_prefix('.'));
        ensure!(
            env.kind == subject
                && env.from_seat().is_none()
                && (env.sender == service
                    || host.is_some_and(|h| is_host(h) && m.body["host"] == h))
                && about.repo.as_deref() == Some(self.repo)
                && about.pr == Some(self.target.pr)
                && about.head.as_deref() == Some(self.target.head),
            "wrong gate sender or address"
        );
        let schema = match (kind, env.v) {
            (Build, 1) => "evt.builder.built.v1",
            (Build, 2) => "evt.builder.built.v2",
            (Build, 3) => "evt.builder.built.v3",
            (Run, 1) => "evt.tester.verdict.v1",
            _ => anyhow::bail!("unknown gate event version"),
        };
        self.schema(schema, &m.body)?;
        if kind == Build && kept::compile(&m.body) {
            ensure!(
                env.v == 3 && m.body["proof"] == "compiled",
                "wrong kept build event"
            );
        }
        self.summary(pass, kind, &m.body)?;
        Ok(m)
    }

    /// A wildcard or the bucket tail cannot identify the revision of a key.
    async fn document(&self, kind: Kind, key: &Value) -> Result<Value> {
        let (stream, prefix, schema) = kind.record();
        // Require the record at this exact revision to repeat its key.
        let subject = format!("{prefix}{}", key.as_str().context("missing work ID")?);
        let mut bounds = self
            .target
            .bounds
            .iter()
            .filter(|b| b.stream == stream && b.subject == subject);
        let bound = bounds.next().context("unbound gate record")?;
        ensure!(
            bound.after > 0 && bounds.all(|b| b == bound),
            "ambiguous gate record revision"
        );
        let data = self.source.read(stream, &subject, bound.after).await?;
        crate::receiver::unique::check(&data)?;
        let doc: Value = serde_json::from_slice(&data)
            .ok()
            .context("invalid gate record")?;
        if kind == Build && kept::compile(&doc) {
            self.schema("doc.builder.build.v4", &doc)?;
            kept::request(&doc)?;
        } else {
            self.schema(schema, &doc)?;
            if kind == Build {
                ensure!(
                    absent(&doc, &["gate", "proof"])
                        && doc["asked"]["request"]["body"]
                            .get("compile_only")
                            .is_none(),
                    "unexpected compile proof"
                );
            }
        }
        if kind == Build {
            self.schema("build-proof.v1", &doc)?;
        }
        ensure!(doc["id"] == *key, "different gate record");
        Ok(doc)
    }

    async fn record(&self, pass: &Pass, kind: Kind, key: &Value) -> Result<Value> {
        let doc = self.document(kind, key).await?;
        self.statement(pass, kind, &doc)?;
        Ok(doc)
    }

    fn statement(&self, pass: &Pass, kind: Kind, doc: &Value) -> Result<()> {
        self.summary(pass, kind, doc)?;
        self.scope(pass, kind, doc, false)
    }

    fn scope(&self, pass: &Pass, kind: Kind, doc: &Value, producer: bool) -> Result<()> {
        let ready = producer && doc["purpose"] == "ready";
        match kind {
            Build if ready => repository::ready_request(doc)?,
            Build => {
                let request = &doc["asked"]["request"];
                let env = &request["env"];
                let job = &request["body"];
                let stamped: hgl_ai_kit::hub::Envelope = serde_json::from_value(env.clone())
                    .ok()
                    .context("invalid gate envelope")?;
                let about = &env["about"];
                ensure!(
                    stamped.check().is_ok()
                        && env["sender"] == "lander"
                        && env["kind"] == "req.builder.run"
                        && env["v"] == (if kept::compile(doc) { 3 } else { 2 })
                        && absent(env, &["seat", "seat_parts"])
                        && about.get("ask").is_none()
                        && (producer || about["pr"] == self.target.pr)
                        && about["repo"] == self.repo
                        && about["head"] == doc["head"]
                        && job["issue"] == about["pr"]
                        && about["pr"].is_u64()
                        && job["base"] == doc["base_sha"]
                        && job["requester"] == "lander"
                        && job.get("host").is_none_or(|host| *host == doc["host"])
                        && no_seat(job)
                        && same(
                            job,
                            doc,
                            &["purpose", "unit", "repo", "head", "platform", "arch"]
                        )
                        && job.get("steps").is_none()
                        && (job["full"] == true || pass.unit == "repository"),
                    "wrong gate request"
                );
                if !producer {
                    let task = about["issue"].as_u64().unwrap_or(self.target.pr);
                    ensure!(
                        self.task
                            .replace(Some(task))
                            .is_none_or(|prior| prior == task),
                        "different tasks in one train gate"
                    );
                }
            }
            Run => {
                let event = &doc["asked"]["event"];
                ensure!(
                    event["kind"] == "evt.builder.built"
                        && event["worktree_trigger"] == "full"
                        && (ready || no_seat(event))
                        && absent(event, &["steps", "times", "for", "set"])
                        && same(event, doc, &["build", "unit", "purpose"]),
                    "wrong release trigger"
                );
                // Each run, also the original behind reuse, must point at
                // the same build as every other use of this event ID.
                let event_id = event["id"].as_str().context("missing event ID")?;
                let build = event["build"].as_str().context("missing build ID")?;
                let prior = self
                    .triggers
                    .borrow_mut()
                    .insert(event_id.into(), build.into());
                ensure!(
                    prior.is_none_or(|prior| prior == build),
                    "one event names different builds"
                );
            }
        }
        if kind == Build {
            // Builder takes the revision after applying pins and before
            // filtering for the host. All pairs and producers share it.
            let rev = doc["recipe_rev"]
                .as_u64()
                .context("missing build revision")?;
            let prior = self.revisions.borrow_mut().insert(pass.unit.clone(), rev);
            ensure!(
                prior.is_none_or(|old| old == rev),
                "different build revisions for one unit"
            );
        }
        if let Some(plans) = self.plans {
            plans.check(pass, kind, doc, self.target.base)?;
        }
        Ok(())
    }

    async fn work(&self, pass: &Pass, kind: Kind, key: &Value) -> Result<Work> {
        let row = self.record(pass, kind, key).await?;
        let maker = if let Some(reuse) = row.get("reused") {
            let original = self.record(pass, kind, &reuse["from"]).await?;
            ensure!(
                original.get("reused").is_none()
                    && original["host"] == reuse["host"]
                    && row["fingerprint"].as_str().is_some_and(|v| !v.is_empty())
                    && (kind == Run || row["work_key"].as_str().is_some_and(|v| !v.is_empty()))
                    && same(
                        &row,
                        &original,
                        &[
                            "fingerprint",
                            "work_key",
                            "recipe_rev",
                            "full",
                            "packed",
                            "compared",
                            "tests"
                        ]
                    )
                    && same_reuse_plan(kind, pass, &row, &original)
                    && steps(&row).eq(steps(&original)),
                "different work under reuse"
            );
            Some(original)
        } else {
            None
        };
        Ok(Work { row, maker })
    }

    async fn pair(&self, pass: &Pass) -> Result<()> {
        let (built, tested) = futures::try_join!(
            self.event(pass, Build, pass.build),
            self.event(pass, Run, pass.verdict)
        )?;
        let (build, run) = futures::try_join!(
            self.work(pass, Build, &built.body["id"]),
            self.work(pass, Run, &tested.body["id"])
        )?;
        self.agree(&built, &tested, &build.row, &run.row)?;
        self.check_artifact(pass, &build, &run).await
    }

    fn agree(&self, built: &Message, tested: &Message, build: &Value, run: &Value) -> Result<()> {
        if kept::compile(build) || kept::compile(&built.body) {
            ensure!(
                built.env.v == 3
                    && same(&built.body, build, &["compile_only", "proof"])
                    && build["gate"]["event"] == built.env.id,
                "different kept build event"
            );
            let stack = build["compile_only"]["keep"]["stack"]
                .as_str()
                .context("missing stack generation")?;
            ensure!(
                self.stack.get_or_init(|| stack.to_owned()) == stack,
                "different stack generations in one gate"
            );
        }
        let request = &build["asked"]["request"]["env"];
        for (event, record) in [(built, build), (tested, run)] {
            let about = event.env.about.as_ref().context("missing gate address")?;
            ensure!(
                about.ask.as_ref().is_none_or(|ask| request["id"] == *ask)
                    && about.issue.unwrap_or(self.target.pr)
                        == request["about"]["issue"].as_u64().unwrap_or(self.target.pr)
                    && same(
                        &event.body,
                        record,
                        &[
                            "host",
                            "platform",
                            "arch",
                            "recipe_rev",
                            "full",
                            "kind",
                            "build",
                            "builder",
                            "reused",
                            "packed",
                            "compared",
                            "steps",
                            "tests",
                            "test",
                            "checkout_sha"
                        ]
                    ),
                "gate event differs from bound work"
            );
        }
        ensure!(
            tested.body["word"] == "pass"
                && tested.body.get("test_plan").is_none()
                && built.body["test_plan"] == build["test_plan"]
                && run["asked"]["event"]["id"] == built.env.id,
            "different build or verdict"
        );
        Ok(())
    }

    async fn check_artifact(&self, pass: &Pass, build: &Work, run: &Work) -> Result<()> {
        tested_build(&run.row, &build.row)?;
        if let Some(original) = &run.maker {
            if original["build"] == build.row["id"] {
                ensure!(
                    original["asked"]["event"]["id"] == run.row["asked"]["event"]["id"],
                    "wrong original build event"
                );
                tested_build(original, &build.row)?;
            } else {
                let prior = self.work(pass, Build, &original["build"]).await?;
                tested_build(original, &prior.row)?;
                ensure!(
                    prior.producer()["id"] == build.producer()["id"],
                    "different artifact tested"
                );
            }
        }
        Ok(())
    }
}

struct Work {
    row: Value,
    maker: Option<Value>,
}

impl Work {
    fn producer(&self) -> &Value {
        self.maker.as_ref().unwrap_or(&self.row)
    }
}

fn same_reuse_plan(kind: Kind, pass: &Pass, row: &Value, producer: &Value) -> bool {
    if kind == Build && pass.unit == "repository" {
        // A compile without its own gate proves only the build steps.
        return (kept::compile(producer) && producer.get("gate").is_none())
            || repository::test_plan(row) == repository::test_plan(producer);
    }
    row["test_plan"] == producer["test_plan"]
}

fn tested_build(run: &Value, build: &Value) -> Result<()> {
    if kept::compile(build) {
        return kept::admission(build, run);
    }
    ensure!(
        run["build"] == build["id"]
            && run["builder"] == build["host"]
            && run["test_plan"] == build["test_plan"],
        "wrong build tested"
    );
    Ok(())
}

// Restatements can omit timings, never the outcome or the reason for an omission.
fn steps(doc: &Value) -> impl Iterator<Item = [&Value; 5]> {
    doc["steps"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|row| ["name", "status", "selection", "trigger_skip", "reason"].map(|key| &row[key]))
}
