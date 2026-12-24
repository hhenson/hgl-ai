//! The proof of the cut on one platform (hgl-ai#4352): a release build of it and the whole
//! tests of that build, by the records of the builder and the tester, or the commit status
//! that the list names. The records decide: an event only says that one has changed. Work
//! that was replaced proves nothing, also where a record only states it.

use std::hash::{DefaultHasher, Hash as _, Hasher as _};

use anyhow::{Result, ensure};
use chrono::Duration;
use hgl_ai_kit::{Draft, Hub, Time};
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
/// `build again`, `test again` or a fresh attempt made a later one, the row goes on with
/// that: the records name it, so no event has to have been seen.
pub async fn judge(hub: &dyn Hub, repo: &str, commit: &str, proof: &mut Proof) -> Result<Judged> {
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
            None => of_build(hub, &id, &build, proof).await?,
        };
        if matches!(proof.state, ProofState::Open | ProofState::Passed) {
            return Ok(judged);
        }
        // One that a later build answers for. Each is later than the one before, so this ends.
        let later = after(hub, BUILD, &id, ours).await?;
        match later.last().and_then(|d| d["id"].as_str()) {
            Some(later) => (proof.build, proof.run) = (Some(later.to_owned()), None),
            None => return Ok(judged),
        }
    }
}

/// The state of a row by its build, which is in force, and by the tests of that.
async fn of_build(hub: &dyn Hub, id: &str, build: &Value, proof: &mut Proof) -> Result<Judged> {
    if let Some((state, judged)) = ended(hub, BUILD, id, build).await? {
        proof.state = state;
        return Ok(judged);
    }
    let of_it = |d: &Value| d["build"] == id && d["kind"] == "release" && is_release(d);
    let runs = after(hub, RUN, id, of_it).await?;
    // The newest one that nothing has replaced.
    let run = runs.iter().rfind(|run| replaced(run).is_none());
    let Some((run, run_id)) = run.and_then(|run| Some((run, run["id"].as_str()?))) else {
        proof.run = None;
        let why = format!("the tests of the build {id} have not ended");
        return Ok(Judged::Is(why));
    };
    proof.run = Some(run_id.to_owned());
    if run["head"] != build["head"] || platform_of(run) != platform_of(build) {
        proof.state = ProofState::Failed;
        let why = format!("the run {run_id} did not test the build {id}");
        return Ok(Judged::Is(why));
    }
    let (state, judged) = match ended(hub, RUN, run_id, run).await? {
        Some(end) => end,
        None => (
            ProofState::Passed,
            Judged::Is(format!("the run {run_id} passed")),
        ),
    };
    proof.state = state;
    Ok(judged)
}

fn replaced(d: &Value) -> Option<&str> {
    d["replaced"]["by"].as_str()
}

/// The records of the kind that were made after the build `id` and that `wanted` takes, the
/// oldest first. An id begins with its time. The clock of another host may be behind, so a
/// run is looked for from the day before.
async fn after(
    hub: &dyn Hub,
    kind: &str,
    id: &str,
    wanted: impl Fn(&Value) -> bool,
) -> Result<Vec<Value>> {
    let from = match kind {
        BUILD => id.to_owned(),
        _ => {
            let day = chrono::NaiveDate::parse_from_str(id.get(..8).unwrap_or_default(), "%Y%m%d");
            let before = day?.pred_opt().unwrap_or_default();
            before.format("%Y%m%d").to_string()
        }
    };
    let prefix = format!("{kind}.");
    let mut found = Vec::new();
    for key in hub.doc_keys(&prefix).await? {
        let Some(other) = key.strip_prefix(&prefix).filter(|other| **other > *from) else {
            continue;
        };
        let doc = hub.doc_get(&key).await?;
        // Only what is of this proof has to match its contract.
        if doc.is_some_and(|doc| wanted(&doc.value))
            && let Some(value) = record(hub, kind, other).await?
        {
            found.push(value);
        }
    }
    found.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    Ok(found)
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
    let Some(doc) = hub.doc_get(&format!("{kind}.{id}")).await? else {
        return Ok(None);
    };
    let good = ["v2", "v1"]
        .iter()
        .any(|v| schema::accepts(&format!("{kind}.{v}"), &doc.value));
    ensure!(
        good && doc.value["id"] == id,
        "{kind}.{id} does not match its contract"
    );
    Ok(Some(doc.value))
}

/// The end of a build or a run that is no pass, or its way there. `None`: it passed whole,
/// and so did the work that it states.
async fn ended(
    hub: &dyn Hub,
    kind: &str,
    id: &str,
    d: &Value,
) -> Result<Option<(ProofState, Judged)>> {
    let what = match kind {
        BUILD => "build",
        _ => "test run",
    };
    let reason = d["reason"].as_str().unwrap_or("no reason is given");
    let (state, why) = match d["status"].as_str().unwrap_or_default() {
        "pass" => match whole(kind, d) {
            Ok(()) => return maker(hub, kind, d).await,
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

/// Where a result states the work of another: why that work proves nothing.
async fn maker(hub: &dyn Hub, kind: &str, d: &Value) -> Result<Option<(ProofState, Judged)>> {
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
    let good = made["status"] == "pass" && whole(kind, &made).is_ok();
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
