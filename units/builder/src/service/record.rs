use super::*;

pub(super) fn key(id: &str) -> String {
    format!("{PREFIX}{id}")
}

pub(super) fn judged(r: &Value) -> bool {
    matches!(r["status"].as_str(), Some("pass" | "fail"))
}

pub(super) fn retryable_result(r: &Value) -> bool {
    if r["reservation_failed"] == true {
        return true;
    }
    if r["status"] == "not-run"
        && (r["not_run_cause"] == "ended" || r["reason"] == "executor lost supervision")
    {
        return true;
    }
    let Some(steps) = r["steps"].as_array() else {
        return false;
    };
    // Older results identify fail-fast by why the scheduler skipped pending work.
    let legacy_fail_fast = r["status"] == "fail"
        && r["reason"].is_null()
        && steps.iter().any(|failed| {
            failed["status"] == "fail"
                && failed["limit"].is_null()
                && failed["exit"].as_i64().is_some_and(|exit| exit != 0)
                && failed["name"].as_str().is_some_and(|name| {
                    let reason = format!("{name} did not pass");
                    steps.iter().any(|skipped| {
                        skipped["status"] == "skipped"
                            && (skipped["reason"] == reason.as_str()
                                || (r["purpose"] == "gate"
                                    && skipped["reason"] == "earlier failure"))
                    })
                })
        });
    steps.iter().any(|step| {
        step["limit"] == "time"
            || (step["status"] == "stopped"
                && step["reason"] != crate::build::FAIL_FAST_STOP
                && !(legacy_fail_fast && step["reason"].is_null()))
    })
}

pub(super) fn ready_passes(r: &Value) -> Vec<StepSummary> {
    let Some(id) = r["id"].as_str() else {
        return Vec::new();
    };
    r["steps"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|step| step["status"] == "pass")
        .filter_map(|step| serde_json::from_value::<StepSummary>(step.clone()).ok())
        .filter(|step| {
            step.errors == 0 && step.warnings == 0 && step.first_attempt.is_none() && !step.flaky
        })
        .map(|step| {
            let mut pass = StepSummary::new(step.name, StepStatus::Pass);
            pass.index = step.index;
            pass.exit = step.exit;
            pass.selection = step.selection;
            pass.changed_paths = step.changed_paths;
            pass.test_counts = step.test_counts;
            pass.cargo_pack_empty = step.cargo_pack_empty;
            pass.reason = step.reason.or_else(|| Some(format!("passed in {id}")));
            pass
        })
        .collect()
}

pub(super) fn unstamped(r: &Value) -> Result<bool> {
    Ok(r["status"] == "pass"
        && crate::lane::stamped(field(r, "repo")?, field(r, "purpose")?)
        && !r["stamp"].is_string()
        && r["replaced"].is_null())
}

pub(super) fn turn(r: &Value) -> Turn {
    Turn::of(r["purpose"].as_str().unwrap_or_default())
}

pub(super) fn pending(r: &Value) -> bool {
    matches!(r["status"].as_str(), Some("running" | "queued"))
}

pub(super) const MISSING_INPUT: &str = "release input unavailable";

/// No package of `unit` at `version` is here for a release.
#[derive(Debug, thiserror::Error)]
#[error("{}", MISSING_INPUT)]
pub(super) struct MissingInput {
    pub(super) unit: String,
    pub(super) version: String,
}

// It ended before any builder had it: the platform has none, or none is up.
pub(super) fn unplaced(r: &Value) -> bool {
    r["status"] == "not-run" && (r["not_run_cause"] == "no-builder" || r["away"].is_string())
}

// No work exists to bind these retries to the reporting host. Reapply
// the original ask, including any host, tree or artifact constraint.
pub(super) fn place_retry(r: &Value) -> bool {
    let b = asked_body(&r["asked"]);
    unplaced(r)
        || (r["status"] == "not-run"
            && r["unit"] == "release"
            && r["reason"] == MISSING_INPUT
            && b["host"].is_null()
            && b["tree"].is_null()
            && b["for"].is_null()
            && r["replaces"].is_null())
}

// Another attempt at the same landed build.
pub(super) fn retry_of(r: &mut Value, old: &Value) {
    if old["landing"].is_number() {
        r["landing"] = old["landing"].clone();
        r["retry_of"] = old.get("retry_of").unwrap_or(&old["id"]).clone();
    }
}

/// What the retry `r` of `old`, which `m` asks for, takes over from it.
pub(super) fn repeats(r: &mut Value, m: &Message, old: &Value) {
    if m.env.sender == "coordinator" {
        r["automatic_retry"] = true.into();
    }
    if old["purpose"] == "ready" {
        r["again_of"] = old["id"].clone();
    }
    if old["replaces"].is_string() {
        r["replaces"] = old["replaces"].clone();
    }
    retry_of(r, old);
}

pub(super) fn work(r: &Value) -> &str {
    r["reused"]["from"]
        .as_str()
        .unwrap_or_else(|| r["id"].as_str().unwrap())
}

/// The builders that had the build `r` before a peer took it over, the first one first.
pub(super) fn former_hosts(r: &Value) -> impl Iterator<Item = &str> {
    let moves = r["moved"].as_array().into_iter().flatten();
    moves.filter_map(|m| m["from"].as_str())
}

/// Whether the builder of `host` had the build `r` before.
pub(super) fn had(r: &Value, host: &str) -> bool {
    former_hosts(r).any(|from| from == host)
}

/// Whether `old` is the build that `r` asks for, on `host` or moved from there.
pub(super) fn same_build(old: &Value, r: &Value, host: &str) -> bool {
    (old["host"] == host || had(old, host))
        && request::same_ask(&old["asked"], &r["asked"])
        && old["without"] == r["without"]
        && old["replaces"] == r["replaces"]
}

pub(super) async fn get(h: &dyn Hub, id: &str) -> Result<Doc> {
    crate::build::check_build_id(id)?;
    h.doc_get(&key(id)).await?.context("unknown build")
}

pub(crate) async fn saved_work(h: &dyn Hub, id: &str) -> Result<Doc> {
    let row = get(h, id).await?;
    match row.value["reused"]["from"].as_str() {
        Some(source) if source != id => get(h, source).await,
        _ => Ok(row),
    }
}

pub(crate) async fn saved_host(h: &dyn Hub, id: &str, follow: bool) -> Result<String> {
    let row = if follow {
        saved_work(h, id).await?
    } else {
        get(h, id).await?
    };
    Ok(field(&row.value, "host")?.to_owned())
}

/// A worker reads the logs of its own task alone (hgl-ai#4334). `r` is the record that the
/// request names, not the work that it reuses. Every other asker is served.
pub(super) fn of_own_task(m: &Message, r: &Value) -> Result<()> {
    let sender = m.env.sender.as_str();
    if sender != "bridge" && !sender.starts_with("bridge.") {
        return Ok(());
    }
    if let Some(Seat::Worker { repo, issue, .. }) = m.env.from_seat() {
        ensure!(
            r["repo"] == repo.as_str() && task_issue(r) == Some(issue),
            "this build is not of your task {repo}#{issue}, and a worker reads the logs of its \
             own task alone; read a reused result under the ID of the task's own build"
        );
    }
    Ok(())
}

/// v2's publication settlement. An event precedes its note. The immutable
/// publication ids survive a lost ack between either send and the last CAS.
pub(super) fn change(r: &Value) -> About {
    let env = &r["asked"]["request"]["env"];
    let mut about: About = serde_json::from_value(env["about"].clone()).unwrap_or_default();
    if about.repo.is_none() {
        about.repo = r["repo"].as_str().map(str::to_owned);
    }
    if about.head.is_none() {
        about.head = r["head"].as_str().map(str::to_owned);
    }
    if let Some(ask) = env["id"].as_str() {
        about.ask = Some(ask.into());
    }
    about
}

/// Every build record, for a command that looks once: one stream with the values. A running
/// builder has [`Worker::history`].
pub async fn records(h: &dyn Hub) -> Result<Vec<Value>> {
    documents(h, PREFIX).await
}

/// The value of every document under `prefix`, as [`records`] reads the builds.
pub(crate) async fn documents(h: &dyn Hub, prefix: &str) -> Result<Vec<Value>> {
    match h.doc_hold(prefix).await {
        Ok(held) => {
            let docs = held.newest().await?;
            return Ok(docs.values().map(|doc| doc.value.clone()).collect());
        }
        // The relay of a turn gives one document at a time.
        Err(HubError::Invalid(_)) => {}
        Err(e) => return Err(e.into()),
    }
    let mut out = Vec::new();
    for name in h.doc_keys(prefix).await? {
        if let Some(d) = h.doc_get(&name).await? {
            out.push(d.value);
        }
    }
    Ok(out)
}

/// The records of [`Worker::history`], in the order of their IDs.
pub(super) fn values(history: &hgl_ai_kit::HeldDocs) -> Vec<&Value> {
    history.values().map(|doc| &doc.value).collect()
}
