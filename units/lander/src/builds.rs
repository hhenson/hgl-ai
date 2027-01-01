//! The exact gate pass and the work behind both statements.
pub(crate) mod kept;
mod repository;
mod targets;
mod train;
use crate::evidence::Target;
use crate::git::full_head;
use crate::schema::accepts;
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{Hub, Message, Revision, hub};
pub use repository::Change;
pub(crate) use repository::changes_recipe;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
pub(crate) use train::one_build;

const BUILD: &str = "doc.builder.build";
const RUN: &str = "doc.tester.run";

pub struct Want<'a> {
    pub target: Target<'a>,
    pub unit: &'a str,
    pub platform: &'a str,
    pub tree: &'a str,
    pub build_recipe: u64,
    pub test_recipe: u64,
    /// Candidate release inputs on this platform, by unit and version.
    pub packed: &'a BTreeMap<String, String>,
    /// Of the unit `repository`, which has no pass without it.
    pub change: Option<&'a Change>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DispatchPass {
    pub build: u64,
    pub verdict: u64,
    pub records: BTreeMap<String, Revision>,
    /// Of a unit train: the build that each event behind the tests names.
    pub(crate) triggers: BTreeMap<String, String>,
    /// The build was compiled ahead and its tests were admitted later.
    pub(crate) kept: bool,
}

fn string(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}
pub fn platform(b: &Value) -> String {
    let arch = match string(&b["arch"]) {
        "aarch64" => "arm64",
        a => a,
    };
    format!("{}-{arch}", string(&b["platform"]))
}
fn check_tested_build(run: &Value, build: &Value) -> Result<()> {
    ensure!(
        run["kind"] == "release"
            && run["build"] == build["id"]
            && run["head"].is_string()
            && (run["purpose"] == "ready" || run["base_sha"].is_string())
            && ["purpose", "unit", "head", "base_sha"]
                .iter()
                .all(|k| run[*k] == build[*k])
            && (run["builder"].is_null() || run["builder"] == build["host"])
            && (run["tree"].is_null() || build["tree"].is_null() || run["tree"] == build["tree"])
            && platform(run) == platform(build),
        "wrong release tests {}",
        string(&run["id"])
    );
    if run["purpose"] == "ready" {
        targets::ready_run(run, build)?;
    }
    repository::plan_agrees(run, build)
}

pub(crate) fn valid_id(id: &str) -> bool {
    let b = id.as_bytes();
    b.len() == 22
        && b.iter().enumerate().all(|(i, c)| match i {
            8 | 15 => *c == b'-',
            0..=14 => c.is_ascii_digit(),
            _ => c.is_ascii_hexdigit() && !c.is_ascii_uppercase(),
        })
}

// Of every unit but `repository`, whose rows `repository::step` reads.
// The tester filters night-only steps before recording the release plan.
// Every remaining test row must pass. Only the builder records omissions.
fn full_step(kind: &str, r: &Value) -> bool {
    if r.get("changed_paths").is_some() {
        return false;
    }
    match string(&r["status"]) {
        "pass" => r.get("trigger_skip").is_none() && r.get("selection").is_none_or(|v| v == "full"),
        "skipped" if kind == BUILD => {
            r.get("selection").is_none()
                && match r.get("trigger_skip") {
                    Some(_) => r.get("reason").is_none(),
                    None => r["reason"] == "left out by the landed recipe",
                }
        }
        _ => false,
    }
}

fn complete(kind: &str, d: &Value) -> bool {
    let planned = repository::planned(d);
    d["v"] == 1
        && full_head(string(&d["head"]))
        && ["base_sha", "tree", "checkout_sha", "source_head"]
            .iter()
            .all(|k| d[*k].is_null() || full_head(string(&d[*k])))
        && d["status"] == "pass"
        && d["dirty"] != true
        && d["worktree"] != true
        && d["without"].is_null()
        && d["replaced"].is_null()
        && d.get("worktree_trigger").is_none_or(|s| s == "full")
        // The plan of the tests says which it must be (`plan_agrees`).
        && d.get("full")
            .is_none_or(|s| s == true || (planned && kind == RUN && s == false))
        && d.get("times").is_none_or(|s| s == 1)
        && d.get("set").is_none()
        && d.get("for").is_none()
        && d.get("tests").is_none_or(|tests| tests["failed"] == 0)
        && d["recipe_rev"].as_u64().is_some_and(|n| n > 0)
        // Check each statement and producer, even if reuse dropped the marker.
        && ["steps", "test_plan"]
            .iter()
            .filter_map(|key| d[*key].as_array())
            .flatten()
            .all(|row| row.get("left_for").is_none())
        && d["steps"].as_array().is_some_and(|rows| {
            (rows.iter().any(|r| r["status"] == "pass")
                || (planned && repository::may_be_empty(kind, d)))
                && d["total_steps"]
                    .as_u64()
                    .is_none_or(|n| n == rows.len() as u64)
                && rows.iter().all(|r| {
                    if planned {
                        repository::step(kind, r)
                    } else {
                        full_step(kind, r)
                    }
                })
        })
}

// Reuse preserves the actual work, including skipped lines. Timing and
// other measurements need not be copied into a restatement.
fn steps(d: &Value) -> impl Iterator<Item = [&Value; 5]> {
    d["steps"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| ["name", "status", "selection", "trigger_skip", "reason"].map(|k| &r[k]))
}

fn build_plan(job: &Value, d: &Value) -> bool {
    if job.get("steps").is_some() {
        return false;
    }
    let full = match string(&d["purpose"]) {
        // `false` lets the builder of `repository` leave out steps by path.
        "gate" | "ready" => job
            .get("full")
            .is_none_or(|v| v == true || (v == false && repository::planned(d))),
        // An artifact uses Trigger::Full even with full=false.
        "artifact" | "release" => job.get("full").is_none_or(|v| v == false),
        _ => false,
    };
    full && [job, d].iter().all(|v| {
        v.get("test").is_none_or(|test| {
            test["release"] == true && test.get("steps").is_none() && test.get("times").is_none()
        })
    })
}

fn check_build_scope(d: &Value) -> Result<()> {
    let asked = &d["asked"];
    let request = &asked["request"];
    let job = if request.is_object() {
        &request["body"]
    } else {
        &asked["event"]["body"]
    };
    let gate = d["purpose"] == "gate";
    if gate {
        targets::build(d, job)?;
    }
    ensure!(accepts("doc.builder.build.v2", d), "invalid build document");
    ensure!(
        ["repo", "unit", "purpose", "head"]
            .iter()
            .all(|k| job[k] == d[k])
            && ["platform", "arch"]
                .iter()
                .all(|k| job.get(k).is_none_or(|x| x == &d[k]))
            && build_plan(job, d),
        "wrong build scope"
    );
    if !gate {
        targets::build(d, job)?;
    }
    if d["purpose"] == "artifact" || d["purpose"] == "release" {
        if let Some(event) = asked.get("event") {
            ensure!(
                d["purpose"] == "artifact" && event["kind"] == "evt.lander.landed",
                "wrong build event"
            );
        } else {
            let sender = if d["purpose"] == "release" {
                "release"
            } else {
                "operator"
            };
            let env: hub::Envelope = serde_json::from_value(request["env"].clone())?;
            ensure!(
                env.check().is_ok()
                    && env.sender == sender
                    && env.kind == "req.builder.run"
                    && env.v == 2
                    && env.about.is_none_or(|a| {
                        a.repo.as_deref() == job["repo"].as_str()
                            && a.head.as_deref() == job["head"].as_str()
                    }),
                "wrong {} request",
                string(&d["purpose"])
            );
        }
    }
    if gate {
        let env = &request["env"];
        let target = &env["about"];
        ensure!(
            env["sender"] == "lander"
                && env["kind"] == "req.builder.run"
                && env["v"] == 2
                && job["base"] == d["base_sha"]
                && target["pr"] == job["issue"]
                && target["repo"] == d["repo"]
                && target["head"] == d["head"],
            "wrong gate request"
        );
    }
    Ok(())
}

fn check_run_scope(d: &Value, unit_train: bool) -> Result<()> {
    let ask = &d["asked"]["event"];
    ensure!(
        accepts("doc.tester.run.v2", d)
            || (!unit_train
                && d.get("notify_parts").is_none()
                && ask.get("notify_parts").is_none()
                && accepts("doc.tester.run.v1", d)),
        "invalid run document"
    );
    ensure!(
        d["kind"] == "release"
            && (d["purpose"] == "ready" || (targets::absent(d) && targets::absent(ask)))
            && (d["full"] == true || (d["full"] == false && repository::planned(d)))
            && ask["kind"] == "evt.builder.built"
            && ask["worktree_trigger"] == "full"
            && ["steps", "times", "for", "set"]
                .iter()
                .all(|k| ask.get(k).is_none())
            && ["build", "unit", "purpose"].iter().all(|k| ask[k] == d[k]),
        "wrong release tests"
    );
    Ok(())
}

struct Work {
    record: Value,
    original: Value,
}

// The builder packs work(found), so a package can name the producing
// gate or Ready build. Scan once per release, only when a reverse lookup
// is needed. These are candidates; work() rereads both records for proof.
async fn landed_artifacts(h: &dyn Hub, w: &Want<'_>) -> Result<BTreeMap<String, String>> {
    let prefix = format!("{BUILD}.");
    let mut by_work = BTreeMap::new();
    for key in h.doc_keys(&prefix).await? {
        let Some(doc) = h.doc_get(&key).await? else {
            continue;
        };
        let d = &doc.value;
        if d["purpose"] == "artifact"
            && let Some(from) = d["reused"]["from"].as_str()
            && let Some(id) = key.strip_prefix(&prefix)
            && d["id"] == id
            && d["repo"] == w.target.repo
            && platform(d) == w.platform
            && w.packed
                .get(string(&d["unit"]))
                .is_some_and(|v| d["version"] == *v)
            && d["head"] == d["base_sha"]
            && complete(BUILD, d)
            && check_build_scope(d).is_ok()
        {
            by_work.insert(from.to_owned(), id.to_owned());
        }
    }
    Ok(by_work)
}

impl DispatchPass {
    async fn read(&mut self, h: &dyn Hub, kind: &str, id: &str, unit_train: bool) -> Result<Value> {
        ensure!(valid_id(id), "invalid work id");
        let key = format!("{kind}.{id}");
        let d = h.doc_get(&key).await?.context("missing work record")?;
        if let Some(revision) = self.records.get(&key) {
            ensure!(*revision == d.revision, "work changed during gate");
            return Ok(d.value);
        }
        ensure!(
            d.value["id"] == id && complete(kind, &d.value),
            "incomplete or replaced {kind} {id}"
        );
        if kind == RUN {
            check_run_scope(&d.value, unit_train)?;
        } else {
            check_build_scope(&d.value)?;
        }
        self.records.insert(key, d.revision);
        Ok(d.value)
    }

    /// The producing record may be for another head. The statement must be
    /// for this exact gate, and it must name the producer directly.
    async fn work(&mut self, h: &dyn Hub, kind: &str, id: &str, unit_train: bool) -> Result<Work> {
        let record = self.read(h, kind, id, unit_train).await?;
        let original = if record["reused"].is_null() {
            record.clone()
        } else {
            let from = string(&record["reused"]["from"]);
            let maker = self.read(h, kind, from, unit_train).await?;
            ensure!(
                maker["reused"].is_null()
                    && record["reused"]["host"] == maker["host"]
                    && steps(&maker).eq(steps(&record))
                    && maker["tests"] == record["tests"]
                    && [
                        "repo",
                        "unit",
                        "recipe_rev",
                        "full",
                        "kind",
                        "packed",
                        "tree"
                    ]
                    .iter()
                    .all(|k| maker[k] == record[k])
                    && platform(&maker) == platform(&record)
                    && (kind != BUILD
                        || maker["tree"].is_string()
                        || (maker["head"] == record["head"]
                            && maker["base_sha"] == record["base_sha"])),
                "different work under restatement"
            );
            maker
        };
        Ok(Work { record, original })
    }

    async fn packed_inputs(&mut self, h: &dyn Hub, w: &Want<'_>, build: &Value) -> Result<()> {
        if w.unit != "release" {
            ensure!(
                build["packed"].is_null() && w.packed.is_empty(),
                "unexpected packed inputs"
            );
            return Ok(());
        }
        let mut expected = w.packed.clone();
        let mut ids = BTreeSet::from([string(&build["id"])]);
        let mut artifacts = None;
        for row in build["packed"]
            .as_array()
            .context("missing packed inputs")?
        {
            let unit = string(&row["unit"]);
            let id = string(&row["build"]);
            let version = expected
                .remove(unit)
                .context("unknown or duplicate packed unit")?;
            ensure!(
                ids.insert(id)
                    && row["version"] == version
                    && platform(row) == w.platform
                    && row["without"].is_null(),
                "wrong packed input"
            );
            let named = self.work(h, BUILD, id, false).await?;
            let artifact =
                if named.record["purpose"] == "artifact" && named.record["version"] == version {
                    named
                } else {
                    let index = match &artifacts {
                        Some(index) => index,
                        None => artifacts.insert(landed_artifacts(h, w).await?),
                    };
                    let statement = index
                        .get(id)
                        .context("missing landed artifact for packed work")?;
                    let found = self.work(h, BUILD, statement, false).await?;
                    ensure!(found.original["id"] == id, "packed work changed");
                    found
                };
            let input = artifact.record;
            // The unit version is the last change to its directory. It can
            // predate the main commit at which the artifact was built.
            ensure!(
                input["repo"] == w.target.repo
                    && input["purpose"] == "artifact"
                    && input["unit"] == unit
                    && input["head"].is_string()
                    && input["base_sha"] == input["head"]
                    && input["host"] == artifact.original["host"]
                    && build.get("host").is_none_or(|host| host == &input["host"])
                    && input["version"] == version
                    && platform(&input) == w.platform,
                "wrong artifact"
            );
        }
        ensure!(expected.is_empty(), "missing packed unit");
        Ok(())
    }
}

/// The host in `<unit>.<host>`.
fn service_host<'a>(sender: &'a str, unit: &str) -> Option<&'a str> {
    let host = sender.strip_prefix(unit)?.strip_prefix('.')?;
    hub::is_host(host).then_some(host)
}

/// Whether a hub identity is `unit`'s: `<unit>.<host>`, or the bare name of a
/// unit with one identity. Statements from both stand (hgl-ai#3839).
pub fn is_service(sender: &str, unit: &str) -> bool {
    sender == unit || service_host(sender, unit).is_some()
}

/// `unit` made this statement, on the host that it states where the identity
/// names one.
fn stated_by(m: &Message, unit: &str) -> bool {
    m.env.sender == unit || service_host(&m.env.sender, unit).is_some_and(|h| m.body["host"] == h)
}

impl Want<'_> {
    fn matches(&self, m: &Message) -> bool {
        let b = &m.body;
        let t = &self.target;
        m.place.stream == hub::EVENTS
            && m.place.seq > 0
            && m.env.check().is_ok()
            && m.env.from_seat().is_none()
            && targets::absent(b)
            && m.env.about.as_ref().is_some_and(|a| {
                a.repo.as_deref() == Some(t.repo)
                    && a.pr == Some(t.pr)
                    && a.head.as_deref() == Some(t.head)
                    && a.issue.unwrap_or(t.pr) == t.issue
            })
            && b["unit"] == self.unit
            && b["repo"] == t.repo
            && b["purpose"] == "gate"
            && b["head"] == t.head
            && b["base_sha"] == t.main
            && platform(b) == self.platform
            && (b["tree"].is_null() || b["tree"] == self.tree)
    }

    /// Call at check and again at dispatch. Neither an event alone nor
    /// the document of a later restatement establishes a pass.
    pub async fn verdict_state(
        &self,
        h: &dyn Hub,
        built: &Message,
        tested: &Message,
    ) -> Result<DispatchPass> {
        Ok(self.judge(h, built, tested, false).await?.0)
    }

    /// The same, for one pair of a unit train that sent these `jobs` (`train.rs`).
    pub(crate) async fn train_verdict(
        &self,
        h: &dyn Hub,
        built: &Message,
        tested: &Message,
        jobs: &crate::journal::TrainJobs,
    ) -> Result<DispatchPass> {
        let (pass, found) = self.judge(h, built, tested, true).await?;
        let triggers = self.check_train(jobs, [built, tested], &found)?;
        Ok(DispatchPass { triggers, ..pass })
    }

    async fn judge(
        &self,
        h: &dyn Hub,
        built: &Message,
        tested: &Message,
        unit_train: bool,
    ) -> Result<(DispatchPass, train::Found)> {
        let (b, v) = (&built.body, &tested.body);
        ensure!(
            stated_by(built, "builder")
                && built.env.kind == "evt.builder.built"
                && match built.env.v {
                    1 => accepts("evt.builder.built.v1", b),
                    2 => accepts("evt.builder.built.v2", b),
                    _ => false,
                }
                && self.matches(built)
                && complete(BUILD, b)
                && b["recipe_rev"] == self.build_recipe
                && b["test"]["release"] == true,
            "missing build"
        );
        ensure!(
            stated_by(tested, "tester")
                && tested.env.kind == "evt.tester.verdict"
                && tested.env.v == 1
                && accepts("evt.tester.verdict.v1", v)
                && tested.place.seq > built.place.seq
                && self.matches(tested)
                && complete(RUN, v)
                && v["recipe_rev"] == self.test_recipe
                && v["word"] == "pass",
            "missing verdict"
        );
        check_tested_build(v, b)?;
        let mut pass = DispatchPass {
            build: built.place.seq,
            verdict: tested.place.seq,
            ..Default::default()
        };
        let build = pass.work(h, BUILD, string(&b["id"]), unit_train).await?;
        let run = pass.work(h, RUN, string(&v["id"]), unit_train).await?;
        let request = &build.record["asked"]["request"]["env"];
        let about = &request["about"];
        ensure!(
            [built, tested].iter().all(|m| m
                .env
                .about
                .as_ref()
                .and_then(|a| a.ask.as_deref())
                .is_none_or(|id| request["id"] == id))
                && about["pr"] == self.target.pr
                && about
                    .get("issue")
                    .map_or(Some(self.target.pr), Value::as_u64)
                    == Some(self.target.issue)
                && run.record["asked"]["event"]["id"] == built.env.id,
            "different gate or trigger"
        );
        for (event, doc) in [(b, &build.record), (v, &run.record)] {
            ensure!(
                [
                    "repo",
                    "unit",
                    "purpose",
                    "head",
                    "base_sha",
                    "platform",
                    "arch",
                    "tree",
                    "host",
                    "recipe_rev",
                    "reused",
                    "packed",
                    "full",
                    "kind",
                    "build",
                    "builder",
                    "steps",
                    "tests",
                    "compared"
                ]
                .iter()
                .all(|k| event[k] == doc[k]),
                "event differs from record"
            );
        }
        // A verdict states no plan. Its record can hold the build's.
        ensure!(
            b["test_plan"] == build.record["test_plan"] && v["test_plan"].is_null(),
            "event differs from record"
        );
        repository::same_plan(&run.record, &build.record)?;
        pass.packed_inputs(h, self, b).await?;
        let mut builds = vec![&build.record];
        if build.original["id"] != build.record["id"] {
            builds.push(&build.original);
        }
        let tested_id = string(&run.original["build"]);
        let mut prior = None;
        if tested_id == b["id"] {
            check_tested_build(&run.original, &build.record)?;
        } else {
            let prior = prior.insert(pass.work(h, BUILD, tested_id, unit_train).await?);
            check_tested_build(&run.original, &prior.record)?;
            ensure!(
                prior.original["id"] == build.original["id"],
                "different artifact tested"
            );
            if prior.record["id"] != build.original["id"] {
                builds.push(&prior.record);
            }
        }
        repository::check(self, &builds, &run.record)?;
        Ok((pass, train::Found { build, run, prior }))
    }
}

#[cfg(test)]
mod tests;
