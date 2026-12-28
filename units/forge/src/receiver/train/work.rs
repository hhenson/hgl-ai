//! Prove each cited gate result from immutable hub positions. The final
//! check of the same bounds under lock rejects a change or a new stream.
use super::{Pass, Train};
use crate::receiver::{Config, hub, wait};
use crate::schema::accepts;
use anyhow::{Context, Result, ensure};
use futures::{TryStreamExt, stream};
use hgl_ai_kit::{
    Message, Place,
    hub::{EVENTS, is_host},
};
use serde_json::Value;

#[cfg(test)]
mod tests;

pub(super) fn verify(cfg: &Config, repo: &str, train: &Train, gate: &[Pass]) -> Result<()> {
    hub::within(&hub::runtime()?, wait(&cfg.hub_wait)?, async {
        let source = hub::Reader::open(cfg).await?;
        verify_all(&source, repo, train, gate).await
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

async fn verify_all(source: &impl Source, repo: &str, train: &Train, gate: &[Pass]) -> Result<()> {
    let proof = Proof {
        source,
        repo,
        train,
        pr: train.members.last().context("no routing PR")?.pr,
    };
    stream::iter(gate.iter().map(Ok))
        .try_for_each_concurrent(8, |pass| proof.pair(pass))
        .await
}

struct Proof<'a, S> {
    source: &'a S,
    repo: &'a str,
    train: &'a Train,
    pr: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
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

fn id(value: &Value) -> Result<&str> {
    value
        .as_str()
        .filter(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-'))
        .context("invalid work ID")
}

impl<S: Source> Proof<'_, S> {
    fn summary(&self, pass: &Pass, kind: Kind, row: &Value) -> Result<()> {
        let arch = match row["arch"].as_str().context("missing architecture")? {
            "aarch64" => "arm64",
            arch => arch,
        };
        let os = row["platform"].as_str().context("missing platform")?;
        ensure!(
            row["v"] == 1
                && row["repo"] == self.repo
                && row["head"] == self.train.tip
                && row["base_sha"] == self.train.base
                && row["tree"] == self.train.tree
                && row
                    .get("checkout_sha")
                    .is_none_or(|sha| *sha == self.train.tip)
                && row["unit"] == pass.unit
                && pass.platform == format!("{os}-{arch}")
                && row["purpose"] == "gate"
                && no_seat(row)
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
        ensure!(
            !steps.is_empty()
                && row.get("total_steps").is_none_or(|n| *n == steps.len())
                && steps.iter().all(|step| step.get("changed_paths").is_none()
                    && (step["status"] == "pass" || step["status"] == "skipped")),
            "incomplete gate steps"
        );
        match kind {
            Build => ensure!(
                row["test"]["release"] == true
                    && absent(&row["test"], &["steps", "times"])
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
                && about.pr == Some(self.pr)
                && about.head.as_deref() == Some(&self.train.tip),
            "wrong gate sender or address"
        );
        let schema = match (kind, env.v) {
            (Build, 1) => "evt.builder.built.v1",
            (Build, 2) => "evt.builder.built.v2",
            (Run, 1) => "evt.tester.verdict.v1",
            _ => anyhow::bail!("unknown gate event version"),
        };
        ensure!(accepts(schema, &m.body), "invalid {schema}");
        self.summary(pass, kind, &m.body)?;
        Ok(m)
    }

    /// A wildcard or the bucket tail cannot identify the revision of a key.
    async fn record(&self, pass: &Pass, kind: Kind, key: &Value) -> Result<Value> {
        let (stream, prefix, schema) = kind.record();
        let subject = format!("{prefix}{}", id(key)?);
        let mut bounds = self
            .train
            .evidence
            .hub
            .iter()
            .filter(|b| b.stream == stream && b.subject == subject);
        let bound = bounds.next().context("unbound gate record")?;
        ensure!(
            bound.after > 0 && bounds.all(|b| b == bound),
            "ambiguous gate record revision"
        );
        let data = self.source.read(stream, &subject, bound.after).await?;
        let doc: Value = serde_json::from_slice(&data)
            .ok()
            .context("invalid gate record")?;
        ensure!(accepts(schema, &doc), "invalid {schema}");
        self.summary(pass, kind, &doc)?;
        ensure!(doc["id"] == *key, "different gate record");
        match kind {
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
                        && env["v"] == 2
                        && absent(env, &["seat", "seat_parts"])
                        && about.get("ask").is_none()
                        && about["pr"] == self.pr
                        && about["repo"] == self.repo
                        && about["head"] == self.train.tip
                        && job["issue"] == self.pr
                        && job["base"] == self.train.base
                        && job["requester"] == "lander"
                        && no_seat(job)
                        && same(
                            job,
                            &doc,
                            &["purpose", "unit", "repo", "head", "platform", "arch"]
                        )
                        && job.get("steps").is_none()
                        && (job["full"] == true || pass.unit == "repository"),
                    "wrong gate request"
                );
            }
            Run => {
                let event = &doc["asked"]["event"];
                ensure!(
                    event["kind"] == "evt.builder.built"
                        && event["worktree_trigger"] == "full"
                        && no_seat(event)
                        && absent(event, &["steps", "times", "for", "set"])
                        && same(event, &doc, &["build", "unit", "purpose"]),
                    "wrong release trigger"
                );
            }
        }
        Ok(doc)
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
                            "test_plan",
                            "tests"
                        ]
                    )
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
        let request = &build.row["asked"]["request"]["env"];
        for (event, record) in [(&built, &build.row), (&tested, &run.row)] {
            let about = event.env.about.as_ref().context("missing gate address")?;
            ensure!(
                about.ask.as_ref().is_none_or(|ask| request["id"] == *ask)
                    && about.issue.unwrap_or(self.pr)
                        == request["about"]["issue"].as_u64().unwrap_or(self.pr)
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
                && built.body["test_plan"] == build.row["test_plan"]
                && run.row["asked"]["event"]["id"] == built.env.id,
            "different build or verdict"
        );
        tested_build(&run.row, &build.row)?;
        if let Some(original) = &run.maker {
            if original["build"] == build.row["id"] {
                ensure!(
                    original["asked"]["event"]["id"] == built.env.id,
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

fn tested_build(run: &Value, build: &Value) -> Result<()> {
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
