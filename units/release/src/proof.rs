//! The proof of the cut on one platform (hgl-ai#4352): a release build of it and the whole
//! tests of that build, by the records of the builder and the tester, or the commit status
//! that the list names. The records decide: an event only says that one has changed. Work
//! that was replaced proves nothing, also where a record only states it.

use std::{
    collections::{BTreeMap, BTreeSet},
    hash::{DefaultHasher, Hash as _, Hasher as _},
    sync::{Mutex, PoisonError},
};

use anyhow::{Result, ensure};
use chrono::Duration;
use hgl_ai_kit::{Draft, Hub, HubError, Time, hub::Revision, key_token};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    ask::{Status, ask},
    list::Entry,
    run::{Proof, ProofState},
    schema,
};

/// What is built: the repository whole, or in one with `units/` the rest beside them, which
/// is what GitHub's workflows publish. The units follow with hgl-ai#4358.
const UNIT: &str = "repository";
const BUILD: &str = "doc.builder.build";
const RUN: &str = "doc.tester.run";

pub fn is_platform(s: &str) -> bool {
    s.split_once('-').is_some_and(|(os, arch)| {
        matches!(os, "linux" | "macos" | "windows") && matches!(arch, "x86_64" | "arm64")
    })
}

/// Each platform that the cut is proven on: those of the gate, then those that the list
/// adds. A commit status that the list names stands in for the build there.
pub fn wanted(r: &Entry, gate: &[String]) -> Vec<Proof> {
    let row = |platform: &str, status: Option<String>| Proof {
        platform: platform.to_owned(),
        state: ProofState::Open,
        build: None,
        run: None,
        status,
        integration: None,
        url: None,
    };
    let listed = |platform: &str| r.proof.iter().find(|p| p.platform == platform);
    let of_gate = gate
        .iter()
        .map(|p| row(p, listed(p).and_then(|l| l.status.clone())));
    let added = r.proof.iter().filter(|p| !gate.contains(&p.platform));
    let added = added.map(|p| row(&p.platform, p.status.clone()));
    of_gate.chain(added).collect()
}

/// A new id for a build that this unit asks for.
pub fn new_build(now: Time, repo: &str, commit: &str, platform: &str) -> String {
    let mut hash = DefaultHasher::new();
    (repo, commit, platform, now.timestamp_nanos_opt()).hash(&mut hash);
    let hash = hash.finish() & 0xff_ffff;
    format!("{}-{hash:06x}", now.format("%Y%m%d-%H%M%S"))
}

/// Ask the builder for the release build of the row. The same id is the same build, so
/// asking again after a restart starts no second one.
pub async fn ask_build(
    hub: &dyn Hub,
    repo: &str,
    commit: &str,
    proof: &Proof,
    wait: Duration,
) -> Result<()> {
    let (os, arch) = proof.platform.split_once('-').unwrap_or_default();
    let body = json!({
        "id": proof.build, "repo": repo, "head": commit, "purpose": "release", "unit": UNIT,
        "platform": os, "arch": if arch == "arm64" { "aarch64" } else { arch },
    });
    ask(
        hub,
        "builder",
        Draft::new("req.builder.run", body).v(2),
        wait,
    )
    .await?;
    Ok(())
}

/// Whether the builder has a record of the row's build.
pub async fn is_asked(hub: &dyn Hub, proof: &Proof) -> Result<bool> {
    let Some(id) = &proof.build else {
        return Ok(false);
    };
    Ok(hub.doc_get(&format!("{BUILD}.{id}")).await?.is_some())
}

/// What the records say of a row, beside its state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Judged {
    /// The builder has no record of the build.
    NotAsked,
    /// The work under it was replaced for another asker: only a new build proves anything.
    AskAnew(String),
    /// Its state, and why it is that.
    Is(String),
}

/// Read the records of the row's build and of its tests, and set its state by them. Where
/// `build again`, `test again` or a fresh attempt made another one, the row goes on with
/// that: the records say what they are of, so no event has to have been seen.
pub async fn judge(
    hub: &dyn Hub,
    records: &Records,
    repo: &str,
    commit: &str,
    proof: &mut Proof,
) -> Result<Judged> {
    let platform = proof.platform.clone();
    let ours = |d: &Value| {
        d["repo"] == repo
            && is_release(d)
            && d["head"] == commit
            && platform_of(d) == platform
            && d["asked"]["request"]["env"]["sender"] == "release"
    };
    loop {
        proof.state = ProofState::Open;
        let Some(id) = proof.build.clone() else {
            return Ok(Judged::NotAsked);
        };
        let Some(build) = record(hub, BUILD, &id).await? else {
            return Ok(Judged::NotAsked);
        };
        ensure!(
            ours(&build),
            "the build {id} is not the one that was asked for"
        );
        let judged = match replaced(&build) {
            Some(by) => {
                proof.state = ProofState::Replaced;
                Judged::Is(format!("the build {id} was replaced by {by}"))
            }
            None => of_build(hub, records, &id, &build, proof).await?,
        };
        if matches!(proof.state, ProofState::Open | ProofState::Passed) {
            return Ok(judged);
        }
        // Another build of the same request may answer for it.
        let asked = first_ask(&build).unwrap_or_default();
        let now = in_force(records.all(hub, BUILD, asked, ours).await?);
        match now.as_ref().map(id_of).filter(|now| *now != id) {
            Some(now) => (proof.build, proof.run) = (Some(now.to_owned()), None),
            None => return Ok(judged),
        }
    }
}

/// Which runs of tests are of which build, by what the tester said of each that ended. It spares
/// the unit the records of every other run: those stay, of all repositories.
const TESTS: &str = "doc.release.tests.";
/// The builds of a repository that are kept there. Of one that is not, all records are read.
const MOST: usize = 64;

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
struct Tests {
    builds: BTreeMap<String, BTreeSet<String>>,
}

async fn tests(hub: &dyn Hub, repo: &str) -> Result<(String, Tests, Option<Revision>)> {
    let key = format!("{TESTS}{}", key_token(repo).map_err(anyhow::Error::msg)?);
    let doc = hub.doc_get(&key).await?;
    let revision = doc.as_ref().map(|doc| doc.revision);
    // One that cannot be read names none: then the records are read.
    let tests = doc.and_then(|doc| serde_json::from_value(doc.value).ok());
    Ok((key, tests.unwrap_or_default(), revision))
}

/// Keep that the run is one of the tests of the build.
pub async fn tested(hub: &dyn Hub, repo: &str, build: &str, run: &str) -> Result<()> {
    loop {
        let (key, mut tests, revision) = tests(hub, repo).await?;
        let runs = tests.builds.entry(build.to_owned()).or_default();
        if !runs.insert(run.to_owned()) {
            return Ok(());
        }
        // An id begins with its time, so the first is the oldest.
        while tests.builds.len() > MOST {
            tests.builds.pop_first();
        }
        let written = match revision {
            None => hub.doc_create(&key, json!(tests)).await,
            Some(revision) => hub.doc_update(&key, json!(tests), revision).await,
        };
        match written {
            Ok(_) => return Ok(()),
            Err(HubError::Conflict { .. }) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

/// The records of the runs that the tester named for the build.
async fn named(hub: &dyn Hub, repo: &str, build: &str) -> Result<Vec<Value>> {
    let (_, tests, _) = tests(hub, repo).await?;
    let mut found = Vec::new();
    for id in tests.builds.get(build).into_iter().flatten() {
        let doc = hub.doc_get(&format!("{RUN}.{id}")).await?;
        if let Some(doc) = doc.filter(|doc| is_whole(&doc.value) && doc.value["build"] == build) {
            found.push(checked(RUN, id, doc.value)?);
        }
    }
    Ok(found)
}

/// Whether it is a run of every test of a release.
fn is_whole(run: &Value) -> bool {
    run["kind"] == "release" && is_release(run)
}

/// The state of a row by its build, which is in force, and by the tests of that.
async fn of_build(
    hub: &dyn Hub,
    records: &Records,
    id: &str,
    build: &Value,
    proof: &mut Proof,
) -> Result<Judged> {
    if let Some((state, judged)) = ended(hub, build, None).await? {
        proof.state = state;
        return Ok(judged);
    }
    // A pass that the tester named and that nothing took the place of stands. Else another run
    // can answer for it that has not ended, and of which only the records say so.
    let repo = build["repo"].as_str().unwrap_or_default();
    let named = in_force(named(hub, repo, id).await?);
    if let Some(run) = named.filter(|run| replaced(run).is_none()) {
        let mut tried = proof.clone();
        let judged = of_run(hub, id, build, &run, &mut tried).await?;
        if tried.state == ProofState::Passed {
            *proof = tried;
            return Ok(judged);
        }
    }
    let run = in_force(records.all(hub, RUN, id, is_whole).await?);
    let Some(run) = run.filter(|run| replaced(run).is_none()) else {
        proof.run = None;
        let why = format!("the tests of the build {id} have not ended");
        return Ok(Judged::Is(why));
    };
    of_run(hub, id, build, &run, proof).await
}

/// The state of a row by the run of tests that is in force for its build.
async fn of_run(
    hub: &dyn Hub,
    id: &str,
    build: &Value,
    run: &Value,
    proof: &mut Proof,
) -> Result<Judged> {
    let run_id = id_of(run);
    proof.run = Some(run_id.to_owned());
    if !tested_build(run, build) {
        proof.state = ProofState::Failed;
        let why = format!("the run {run_id} did not test the build {id}");
        return Ok(Judged::Is(why));
    }
    let (state, judged) = match ended(hub, build, Some(run)).await? {
        Some(end) => end,
        None => (
            ProofState::Passed,
            Judged::Is(format!("the run {run_id} passed")),
        ),
    };
    proof.state = state;
    Ok(judged)
}

fn same_target(a: &Value, b: &Value) -> bool {
    a["repo"] == b["repo"] && a["unit"] == b["unit"] && platform_of(a) == platform_of(b)
}

fn tested_build(run: &Value, build: &Value) -> bool {
    let event = &run["asked"]["event"];
    run["kind"] == "release"
        && same_target(run, build)
        && run["head"] == build["head"]
        && run["tree"] == build["tree"]
        && run["base_sha"] == build["base_sha"]
        && run["test_plan"] == build["test_plan"]
        && run["purpose"] == build["purpose"]
        && run["build"] == build["id"]
        && (run["version"].is_null() || run["version"] == build["version"])
        && event["build"] == run["build"]
        && event["purpose"] == run["purpose"]
        && event["unit"] == run["unit"]
}

fn replaced(d: &Value) -> Option<&str> {
    d["replaced"]["by"].as_str()
}

/// What each record is of, by its key: a test run of its build, a build of the first request
/// for it. Neither changes, so the records of other work are read once.
#[derive(Default)]
pub struct Records(Mutex<BTreeMap<String, String>>);

impl Records {
    /// The records of the kind that are of `of` and that `wanted` takes.
    async fn all(
        &self,
        hub: &dyn Hub,
        kind: &str,
        of: &str,
        wanted: impl Fn(&Value) -> bool,
    ) -> Result<Vec<Value>> {
        let prefix = format!("{kind}.");
        let keys = hub.doc_keys(&prefix).await?;
        let known = || self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let there: BTreeSet<_> = keys.iter().collect();
        known().retain(|key, _| !key.starts_with(&prefix) || there.contains(key));
        let mut found = Vec::new();
        for key in &keys {
            if known().get(key).is_some_and(|its| its != of) {
                continue;
            }
            let Some(doc) = hub.doc_get(key).await? else {
                continue;
            };
            let its = match kind {
                BUILD => first_ask(&doc.value),
                _ => doc.value["build"].as_str(),
            };
            let its = its.unwrap_or_default().to_owned();
            let is_of = its == of;
            known().insert(key.clone(), its);
            // Only what is of this proof has to match its contract.
            if is_of && wanted(&doc.value) {
                found.push(checked(kind, &key[prefix.len()..], doc.value)?);
            }
        }
        Ok(found)
    }
}

/// The id of the request that a build began with. `build again` and `fresh` keep it.
fn first_ask(build: &Value) -> Option<&str> {
    build["asked"]["request"]["body"]["id"].as_str()
}

/// The record that is in force: none that another took the place of, by `replaced.by`, by the
/// work that the other `replaces`, which can be of a record outside of these, or as a retry of
/// it. Of what is left, one that was not run stands back for any other, and one that was
/// replaced for one that was not. Then one that replaces work goes first. Only what is still
/// level goes by the ids, which are of the clocks of several hosts.
fn in_force(records: Vec<Value>) -> Option<Value> {
    let ids: BTreeSet<_> = records.iter().map(id_of).collect();
    let named = |key: &str| -> BTreeSet<_> {
        let all = records.iter().filter_map(|d| d[key].as_str());
        all.collect()
    };
    let (replaces, retried) = (named("replaces"), named("retry_of"));
    let over = |d: &Value| {
        replaced(d).is_some_and(|by| ids.contains(by))
            || replaces.contains(producer(d))
            || retried.contains(id_of(d))
    };
    let rank = |d: &Value| {
        let state = match d["status"].as_str() {
            Some("not-run" | "stopped") => 0,
            _ if replaced(d).is_some() => 1,
            _ => 2,
        };
        (state, d["replaces"].is_string())
    };
    let left = records.iter().filter(|d| !over(d));
    let best = left.max_by(|a, b| (rank(a), id_of(a)).cmp(&(rank(b), id_of(b))));
    best.cloned()
}

fn id_of(d: &Value) -> &str {
    d["id"].as_str().unwrap_or_default()
}

/// The execution that did the work. Reuse points directly to the original.
fn producer(d: &Value) -> &str {
    d["reused"]["from"].as_str().unwrap_or(id_of(d))
}

/// Whether an event is of a release of a whole repository, as this unit asks for them.
pub fn is_release(body: &Value) -> bool {
    body["purpose"] == "release" && body["unit"] == UNIT
}

/// The platform of a record or an event, by the names that the list uses.
pub fn platform_of(d: &Value) -> String {
    let word = |key: &str| d[key].as_str().unwrap_or_default();
    let arch = match word("arch") {
        "aarch64" => "arm64",
        arch => arch,
    };
    format!("{}-{arch}", word("platform"))
}

async fn record(hub: &dyn Hub, kind: &str, id: &str) -> Result<Option<Value>> {
    let doc = hub.doc_get(&format!("{kind}.{id}")).await?;
    doc.map(|doc| checked(kind, id, doc.value)).transpose()
}

/// The record, if it matches its contract.
fn checked(kind: &str, id: &str, value: Value) -> Result<Value> {
    let mut versions = ["v2", "v1"].iter();
    let good = versions.any(|v| schema::accepts(&format!("{kind}.{v}"), &value));
    ensure!(
        good && value["id"] == id,
        "{kind}.{id} does not match its contract"
    );
    Ok(value)
}

/// The end of a build or a run that is no pass, or its way there. `None`: it passed whole,
/// and so did the work that it states.
async fn ended(
    hub: &dyn Hub,
    build: &Value,
    run: Option<&Value>,
) -> Result<Option<(ProofState, Judged)>> {
    let (kind, d) = run.map_or((BUILD, build), |run| (RUN, run));
    let id = id_of(d);
    let what = match kind {
        BUILD => "build",
        _ => "test run",
    };
    let reason = d["reason"].as_str().unwrap_or("no reason is given");
    let (state, why) = match d["status"].as_str().unwrap_or_default() {
        "pass" => match whole(kind, d) {
            Ok(()) => return maker(hub, kind, d, build).await,
            Err(why) => {
                let why = format!("the {what} {id} is no release pass: {why}");
                (ProofState::Failed, why)
            }
        },
        "fail" => {
            let rows = d["steps"].as_array().into_iter().flatten();
            let failed: Vec<_> = rows
                .filter(|row| row["status"] == "fail")
                .filter_map(|row| row["name"].as_str())
                .collect();
            let why = match failed.is_empty() {
                true => format!("the {what} {id} failed: {reason}"),
                false => format!("the {what} {id} failed at {}", failed.join(", ")),
            };
            (ProofState::Failed, why)
        }
        "not-run" | "stopped" => {
            let why = format!("the {what} {id} was not run: {reason}");
            (ProofState::NotRun, why)
        }
        _ => (ProofState::Open, format!("the {what} {id} has not ended")),
    };
    Ok(Some((state, Judged::Is(why))))
}

/// Whether a pass is one of everything. A step that was left out by the changed paths, or
/// because nobody knew them, makes it no release pass (hgl-ai#4295).
fn whole(kind: &str, d: &Value) -> Result<(), String> {
    if let Some(step) = d["without"].as_str() {
        return Err(format!("the step {step} was left out"));
    }
    if d["dirty"] == true || d["worktree"] == true {
        return Err("it was not made from the commit alone".into());
    }
    if kind == RUN && d["full"] == false {
        return Err("it did not run every test".into());
    }
    if d["tests"]["failed"].as_u64().is_some_and(|n| n > 0) {
        return Err("tests failed".into());
    }
    let none = Vec::new();
    let rows = d["steps"].as_array().unwrap_or(&none);
    if !rows.iter().any(|row| row["status"] == "pass") {
        return Err("no step ran".into());
    }
    let total = d["total_steps"].as_u64();
    if total.is_some_and(|n| n != rows.len() as u64) {
        return Err("the step count does not match total_steps".into());
    }
    for row in rows {
        let name = row["name"].as_str().unwrap_or_default();
        let by_trigger = matches!(
            row["trigger_skip"].as_str(),
            Some("main-only" | "trigger-mismatch")
        );
        let chosen = &row["selection"];
        let by_paths = row.get("changed_paths").is_some()
            || !(chosen.is_null() || chosen == "full" || chosen == "release-tag");
        let good = match row["status"].as_str() {
            _ if by_paths => return Err(format!("changed paths chose the step {name}")),
            Some("pass") => row["trigger_skip"].is_null(),
            // Its recipe says that a release does not run it, or that this platform does not.
            Some("skipped") => {
                kind == BUILD
                    && (by_trigger
                        || (row["trigger_skip"].is_null()
                            && row["reason"] == "left out by the landed recipe"))
            }
            _ => false,
        };
        if !good {
            return Err(format!("the step {name} was not run"));
        }
    }
    Ok(())
}

fn compatible_versions(a: &Value, b: &Value) -> bool {
    a["version"].is_null() || b["version"].is_null() || a["version"] == b["version"]
}

/// The builder admits the same inputs and plan across different requested heads.
fn same_build(a: &Value, b: &Value) -> bool {
    same_target(a, b)
        && compatible_versions(a, b)
        && a["tree"].is_string()
        && a["tree"] == b["tree"]
        && a["fingerprint"].is_string()
        && a["fingerprint"] == b["fingerprint"]
}

fn original(kind: &str, made: &Value) -> bool {
    made["reused"].is_null()
        && replaced(made).is_none()
        && made["status"] == "pass"
        && whole(kind, made).is_ok()
}

/// Test admission also depends on the build that supplied the artifacts. A saved
/// verdict can outlive either that build or the original whose work it states.
async fn same_tests(hub: &dyn Hub, run: &Value, made: &Value, build: &Value) -> Result<bool> {
    let unknown = |r: &Value| {
        r["version"].is_null() && matches!(r["purpose"].as_str(), Some("artifact" | "release"))
    };
    if unknown(run)
        || unknown(made)
        || !compatible_versions(run, made)
        || !run["fingerprint"].is_string()
        || run["fingerprint"] != made["fingerprint"]
    {
        return Ok(false);
    }
    let Some(id) = made["build"].as_str() else {
        return Ok(false);
    };
    let Some(source) = record(hub, BUILD, id).await? else {
        return Ok(false);
    };
    // Tester admission keys on the execution that supplied the artifacts.
    // Independent builds can have identical inputs and still produce different files.
    if producer(build) != producer(&source)
        || !tested_build(made, &source)
        || !same_build(build, &source)
        || source["test_plan"] != build["test_plan"]
        || replaced(&source).is_some()
        || source["status"] != "pass"
        || whole(BUILD, &source).is_err()
    {
        return Ok(false);
    }
    let Some(from) = source["reused"]["from"].as_str() else {
        return Ok(true);
    };
    let Some(leader) = record(hub, BUILD, from).await? else {
        return Ok(false);
    };
    let valid = original(BUILD, &leader) && same_build(&source, &leader);
    Ok(valid && compatible_versions(build, &leader))
}

/// Where a result states the work of another: why that work proves nothing.
async fn maker(
    hub: &dyn Hub,
    kind: &str,
    d: &Value,
    build: &Value,
) -> Result<Option<(ProofState, Judged)>> {
    let Some(from) = d["reused"]["from"].as_str() else {
        return Ok(None);
    };
    let gone = |why: String| Ok(Some((ProofState::Replaced, Judged::AskAnew(why))));
    let Some(made) = record(hub, kind, from).await? else {
        return gone(format!("the record of the work of {from} is gone"));
    };
    if replaced(&made).is_some() {
        return gone(format!("the work of {from} was replaced"));
    }
    let good = original(kind, &made)
        && match kind {
            BUILD => same_build(d, &made),
            _ => same_tests(hub, d, &made, build).await?,
        };
    let why = format!("the work of {from}, which it states, is no release pass");
    Ok((!good).then_some((ProofState::Failed, Judged::Is(why))))
}

/// Set the row's state by the statuses of the cut. `late`: it has been missing for longer
/// than `status_wait`. The words say why it is what it is.
pub fn by_status(proof: &mut Proof, statuses: &[Status], by: &[String], late: bool) -> String {
    let name = proof.status.clone().unwrap_or_default();
    let found = statuses.iter().find(|s| s.context == name);
    let missing = |why: String| match late {
        true => (ProofState::NotRun, why),
        false => (ProofState::Open, why),
    };
    let (state, why) = match found {
        None => missing(format!("the cut has no commit status `{name}`")),
        Some(s) if !by.contains(&s.by) => missing(format!(
            "the commit status `{name}` is of {}, whom `status_by` does not name",
            s.by
        )),
        Some(s) => match s.state.as_str() {
            "success" => (
                ProofState::Passed,
                format!("the commit status `{name}` is there"),
            ),
            "pending" => missing(format!("the commit status `{name}` is pending")),
            other => (
                ProofState::Failed,
                format!("the commit status `{name}` is {other}"),
            ),
        },
    };
    proof.state = state;
    proof.url = found.and_then(|s| s.url.clone());
    why
}
