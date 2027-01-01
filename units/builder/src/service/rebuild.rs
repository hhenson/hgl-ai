//! A placed build passed but its tester has fenced the automatic run.
//! Only the link on the original build allocates a successor. A lost
//! reply or a restart between the writes resumes that same obligation.
use super::accepted::Other;
use super::budget::{self, Budget};
use super::routing::ready::{For, pinned};
use super::*;

const RUNS: &str = "doc.tester.run.";

/// What an automatic release run says of its start. Anything else narrows or repeats it.
const EVENT: [&str; 9] = [
    "kind",
    "id",
    "build",
    "purpose",
    "unit",
    "worktree_trigger",
    "notify",
    "notify_parts",
    "ask",
];

/// The result of `r` is replaced for everyone who reused it. The fence of a tester replaces it
/// for one ask only.
pub(super) fn overridden(r: &Value) -> bool {
    r["replaced"].is_object() && r["replaced"]["ready_run"].is_null()
}

/// The fenced run for which `r` is replaced, for its own ask. A `fresh` names none, and a link
/// that says both is no proof of either.
fn fence_of(r: &Value) -> Option<&str> {
    let link = &r["replaced"];
    link["ready_run"]
        .as_str()
        .filter(|_| link["override"].is_null())
}

/// The run whose fence the linked pass `old` names, where there is one.
pub(super) async fn fence(h: &dyn Hub, old: &Value) -> Result<Option<Value>> {
    let Some(id) = fence_of(old) else {
        return Ok(None);
    };
    let run = h.doc_get(&format!("{RUNS}{id}")).await?;
    Ok(run.map(|d| d.value))
}

/// The rebuild that the link of the fenced pass `r` names.
pub(super) fn rebuild_of(r: &Value) -> Option<&str> {
    fence_of(r).and_then(|_| r["replaced"]["by"].as_str())
}

/// Why a build does not start that names a fenced pass without the proof for it.
pub(super) const UNPROVEN: &str = "invalid Ready successor";

/// Whether `next` is the rebuild that the linked pass `old` names: of the target that its ask
/// has, for the asker, on a pair that the ask allows, and in a record that its contract takes.
fn is_successor(next: &Value, old: &Value) -> Result<bool> {
    let on = |k: &str| next[k].as_str().unwrap_or_default();
    let request = &old["asked"]["request"];
    let (env, b) = (&request["env"], &request["body"]);
    if !(next["id"] == old["replaced"]["by"]
        && next["replaces"] == old["id"]
        && next["asked"] == old["asked"]
        && ["repo", "head", "unit", "purpose", "for"]
            .iter()
            .all(|k| next[k] == b[k])
        && (next["issue"].is_null() || next["issue"] == b["issue"])
        && next["notify"] == env["seat"]
        && next["notify_parts"] == env["seat_parts"]
        && next["without"].is_null()
        && next["ready_placement"].is_string()
        && ready::allows(asked_body(&old["asked"]), on("platform"), on("arch"), true))
    {
        return Ok(false);
    }
    let mut contracts = Contracts::built().map_err(anyhow::Error::msg)?;
    Ok(contracts
        .check_value("doc.builder.build.v2", next)
        .is_empty())
}

/// What the rebuild of the pass `old` will be ([`ids::identity`]).
fn holder(old: &Value) -> Value {
    ids::identity(&json!({"asked":old["asked"],"replaces":old["id"]}))
}

/// The ID of the build that replaces `old` for its fenced `run`, the same one at each try.
async fn reserve(h: &dyn Hub, old: &Value, run: &Value) -> Result<String> {
    let (id, fence) = (field(old, "id")?, field(run, "id")?);
    let ended = run["ended_at"].as_str();
    let time = ended
        .and_then(hgl_ai_kit::clock::parse_stamp)
        .unwrap_or_else(|| h.clock().now())
        .format("%Y%m%d-%H%M%S");
    for n in 0.. {
        let hash = crate::lane::digest(format!("{id}:{fence}:{n}").as_bytes());
        let by = format!("{time}-{:06x}", hash & 0xffffff);
        if ids::hold(h, &by, &holder(old)).await? {
            return Ok(by);
        }
    }
    unreachable!("the numbers do not end")
}

/// How often each test runs. Only a count that is absent means one, and `1.0` is one too.
fn once(times: &Value) -> bool {
    times.is_null() || times.as_f64() == Some(1.0)
}

/// Whether the run `run` follows the plan of its build `old`, and says of itself whether that
/// is all of it: a step that its path leaves out is part of the agreed plan.
fn same_plan(run: &Value, old: &Value) -> bool {
    let rows = |r: &Value| {
        let mut rows = r["test_plan"].as_array().cloned();
        if let Some(rows) = &mut rows {
            rows.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        }
        rows
    };
    let plan = rows(old);
    let by_path = (plan.iter().flatten()).any(|row| !row["selection"].is_null());
    plan == rows(run)
        && (plan.is_none() || old["unit"] == "repository")
        && (!by_path || old["compared"].is_string())
        && (run["full"].is_null() || run["full"] == !by_path)
}

fn matches_pass(run: &Value, old: &Value) -> Result<bool> {
    let request = &old["asked"]["request"];
    let (env, b) = (&request["env"], &request["body"]);
    let event = &run["asked"]["event"];
    let full = |v: &Value| v.is_null() || v == "full";
    if !(run["ready_rebuild"] == true
        && run["status"] == "not-run"
        && run["kind"] == "release"
        && run["closed"] != true
        && [
            "replaced",
            "replaces",
            "reused",
            "tests",
            "times",
        ]
        .iter()
        .all(|k| run[k].is_null())
        && same_plan(run, old)
        && budget::is_sound(run, old)
        && [old, b].iter().all(|r| {
            r["test"]["steps"].is_null() && once(&r["test"]["times"]) && run["for"] == r["for"]
        })
        // Its files are on the host that states the pass.
        && (old["reused"]["host"].is_null() || old["reused"]["host"] == old["host"])
        && (run["about"].is_null()
            || ["repo", "issue"].iter().all(|k| run["about"][k] == env["about"][k])
                && [&Value::Null, &old["head"]].contains(&&run["about"]["head"])
                && [&Value::Null, &env["id"]].contains(&&run["about"]["ask"]))
        && full(&run["worktree_trigger"])
        && run["asked"]["request"].is_null()
        && old["purpose"] == "ready"
        && old["status"] == "pass"
        && old["ready_placement"].is_string()
        && old["gone"] != true
        && old["without"].is_null()
        && old["test"]["release"] == true
        && run["build"] == old["id"]
        && run["builder"] == old["host"]
        && [
            "repo",
            "head",
            "platform",
            "arch",
            "unit",
            "host",
            "purpose",
            "base_sha",
            "tree",
            "notify",
            "notify_parts",
        ]
        .iter()
        .all(|k| run[k] == old[k])
        && event["kind"] == "evt.builder.built"
        && event["id"].is_string()
        && event["build"] == old["id"]
        && event["ask"] == env["id"]
        && full(&event["worktree_trigger"])
        && event.as_object().is_some_and(|event| {
            event
                .iter()
                .all(|(k, v)| v.is_null() || EVENT.contains(&k.as_str()))
        })
        && ["purpose", "unit", "notify", "notify_parts"]
            .iter()
            .all(|k| event[k] == old[k])
        && env["kind"] == "req.builder.run"
        && env["v"] == 2
        && env["seat"] == old["notify"]
        && env["seat_parts"] == old["notify_parts"]
        && ["repo", "head", "unit", "purpose"]
            .iter()
            .all(|k| b[k] == old[k])
        && (old["issue"].is_null() || old["issue"] == b["issue"])
        // The checkout, the cleanup and the test go by this one.
        && crate::lane::task_issue(old) == b["issue"].as_u64()
        && ready::allows(b, field(old, "platform")?, field(old, "arch")?, true)
        && b["host"].is_null())
    {
        return Ok(false);
    }
    let ask = Message::decode(
        &serde_json::to_vec(request)?,
        hgl_ai_kit::Place::new("REQ", 1),
    )
    .map_err(anyhow::Error::msg)?;
    if request::check(&ask).is_err() {
        return Ok(false);
    }
    let mut contracts = Contracts::built().map_err(anyhow::Error::msg)?;
    Ok(contracts.check("req.builder.run.v2", request).is_empty()
        && contracts.check_value("doc.tester.run.v2", run).is_empty()
        && contracts
            .check_value("doc.builder.build.v2", old)
            .is_empty())
}

/// What `rows` have for an ask: a result that counts, or work that can still give one.
fn best<'a>(rows: impl Iterator<Item = &'a Value>) -> Other {
    let mut best = Other::None;
    for r in rows {
        if judged(r) && r["replaced"].is_null() {
            return Other::Given;
        }
        if pending(r) {
            best = Other::Pending;
        }
    }
    best
}

/// Whether the record `d` is still as it was read.
async fn is_at(h: &dyn Hub, d: &Doc) -> Result<bool> {
    let now = h.doc_get(&d.name).await?;
    Ok(now.is_some_and(|now| now.revision == d.revision))
}

/// What a fence means for its pass now.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fence {
    Stands,
    /// Something else may answer the ask, or may not. It is looked at again.
    Waits,
    Over,
}

impl Worker {
    /// The build that the fence of `old` makes, once it has a record. Both are proved first,
    /// as the asker does before it follows them.
    pub(super) async fn linked(&self, h: &dyn Hub, old: &Value) -> Result<String> {
        let (id, by) = (field(old, "id")?, field(&old["replaced"], "by")?);
        let next = h
            .doc_get(&key(by))
            .await?
            .with_context(|| format!("the rebuild {by} of {id} waits for a builder and tester"))?;
        ensure!(self.proves(h, old, &next.value).await?, UNPROVEN);
        Ok(by.to_owned())
    }

    /// Whether `next` is the rebuild of the linked pass `old`, by the link and by the fence.
    async fn proves(&self, h: &dyn Hub, old: &Value, next: &Value) -> Result<bool> {
        let Some(run) = fence(h, old).await? else {
            return Ok(false);
        };
        Ok(is_successor(next, old)?
            && run["id"] == old["replaced"]["ready_run"]
            && matches_pass(&run, old)?
            && !Budget::of(&run)?.is_some_and(|b| b.refused_by_host_of(next))
            && self.first_start(h, &run).await?)
    }

    /// Whether the build `r` may start. One that replaces a linked pass is its rebuild or a
    /// retry of that one, with the whole proof for the rebuild: the asker follows no other.
    pub(super) async fn may_replace(&self, h: &dyn Hub, r: &Value) -> Result<bool> {
        let Some(old) = r["replaces"].as_str() else {
            return Ok(true);
        };
        let Some(old) = h.doc_get(&key(old)).await? else {
            return Ok(true);
        };
        let old = old.value;
        if old["id"] != r["replaces"] {
            return Ok(false);
        }
        if old["replaced"]["ready_run"].is_null() {
            return Ok(true);
        }
        // A retry has an ID of its own, and leads back to the rebuild.
        let (mut next, mut seen) = (r.clone(), BTreeSet::new());
        while next["id"] != old["replaced"]["by"] {
            let before = next["again_of"].as_str().map(str::to_owned);
            let Some(before) = before.filter(|id| seen.insert(id.clone())) else {
                return Ok(false);
            };
            let Some(d) = h.doc_get(&key(&before)).await? else {
                return Ok(false);
            };
            // A copy of the rebuild under another ID is not that one.
            if d.value["id"] != before.as_str()
                || ["asked", "replaces"].iter().any(|k| next[k] != d.value[k])
            {
                return Ok(false);
            }
            next = d.value;
        }
        // The retry can be elsewhere than the rebuild.
        let budget = self.budget_for(h, r).await?;
        Ok(!budget.is_some_and(|b| b.refused_by_host_of(r)) && self.proves(h, &old, &next).await?)
    }

    /// Whether each attempt before the fenced `run` was at the same start and gave no result.
    async fn first_start(&self, h: &dyn Hub, run: &Value) -> Result<bool> {
        let mut run = run.clone();
        let mut seen = BTreeSet::new();
        while !run["retry_of"].is_null() {
            let Some(id) = run["retry_of"].as_str().map(str::to_owned) else {
                return Ok(false);
            };
            let Some(d) = h.doc_get(&format!("{RUNS}{id}")).await? else {
                return Ok(false);
            };
            let before = d.value;
            if before["id"] != id.as_str()
                || ["asked", "build", "builder", "host", "kind"]
                    .iter()
                    .any(|k| before[k] != run[k])
                || !matches!(before["status"].as_str(), Some("not-run" | "stopped"))
                || ["replaced", "replaces", "reused"]
                    .iter()
                    .any(|k| !before[k].is_null())
                || !seen.insert(id)
            {
                return Ok(false);
            }
            run = before;
        }
        Ok(true)
    }

    /// Whether the fence `run` replaces the pass `old`. Before the link everything counts that
    /// can end the ask otherwise. The link is an obligation: after it only a stop, the end of
    /// the task or an answer by another build ends it.
    async fn fenced_pass(&self, h: &dyn Hub, run: &Value, old: &Value) -> Result<Fence> {
        let id = field(old, "id")?;
        if !matches_pass(run, old)?
            || !self.first_start(h, run).await?
            || pinned(h, &old["asked"]["request"]).await?
            || self.over(h, old).await?.is_some()
            || !old["replaced"].is_null() && fence_of(old).is_none()
        {
            return Ok(Fence::Over);
        }
        // Another build can answer the ask. No run of the tests on this one can any more: the
        // fence voids the result of each, also where it came first.
        let mut waits = match self.built_since(h, old, None).await? {
            Other::Given => return Ok(Fence::Over),
            Other::Pending => true,
            Other::None => false,
        };
        if work(old) != id {
            let source = get(h, work(old)).await?.value;
            if source["id"] != work(old)
                || source["status"] != "pass"
                || !source["reused"].is_null()
                || ["host", "platform", "arch", "repo", "unit"]
                    .iter()
                    .any(|k| source[k] != old[k])
                // `fresh` asks again for each build that reused it, but for a linked one.
                || old["replaced"]["ready_run"].is_null() && overridden(&source)
            {
                return Ok(Fence::Over);
            }
            // A `fresh` of this build is about to replace the work. Where the work has a
            // rebuild of its own by then, that `fresh` was refused.
            waits |= old["freshening"].is_string() && source["replaced"].is_null();
        }
        let original = field(&old["asked"]["request"]["body"], "id")?;
        if original != id && get(h, original).await?.value["asked"] != old["asked"] {
            return Ok(Fence::Over);
        }
        Ok(match waits {
            true => Fence::Waits,
            false => Fence::Stands,
        })
    }

    /// Whether another build has the ask of `old` now, but for the one that is to replace it.
    /// `retry`: the accepted retry of `old` that asks, itself no other build.
    pub(super) async fn built_since(
        &self,
        h: &dyn Hub,
        old: &Value,
        retry: Option<&Value>,
    ) -> Result<Other> {
        let ask = |r: &Value| r["asked"]["request"]["env"]["id"].clone();
        let builds = self.history(h).await?;
        Ok(best(builds.values().map(|d| &d.value).filter(|r| {
            let of = builds.get(&key(work(r)));
            r["id"] != old["id"]
                && r["id"] != old["replaced"]["by"]
                && retry.is_none_or(|retry| accepted::is_other(r, retry))
                && r["without"].is_null()
                && ask(r) == ask(old)
                && request::same_ask(&r["asked"], &old["asked"])
                && !of.is_some_and(|source| overridden(&source.value))
        })))
    }

    /// True once this watch item needs no further attempt.
    pub(super) async fn rebuild_ready(&self, h: &Bus, name: &str) -> Result<bool> {
        let hub = h.as_ref();
        let Some(fence) = hub.doc_get(name).await? else {
            return Ok(true);
        };
        let run = &fence.value;
        if run["ready_rebuild"] != true || name.strip_prefix(RUNS) != run["id"].as_str() {
            return Ok(true);
        }
        let id = field(run, "build")?;
        let mut d = get(hub, id).await?;
        let old = &mut d.value;
        if old["id"] != id {
            return Ok(true);
        }
        match self.fenced_pass(hub, run, old).await? {
            Fence::Stands => {}
            Fence::Waits => return Ok(false),
            Fence::Over => return Ok(true),
        }
        let budget = Budget::of(run)?;
        if old["replaced"]["ready_run"].is_null() {
            if budget.is_some() {
                if !self.bears_out(hub, run, old).await? {
                    return Ok(true);
                }
                // The read took its time. The link is for the revision of the pass.
                if !is_at(hub, &fence).await?
                    || self.fenced_pass(hub, run, old).await? != Fence::Stands
                {
                    return Ok(false);
                }
            }
            let by = reserve(hub, old, run).await?;
            old["replaced"] = json!({"by":by,"ready_run":run["id"]});
            old.as_object_mut().unwrap().remove("freshening");
            match hub.doc_update(&d.name, old.clone(), d.revision).await {
                Ok(_) => {}
                Err(HubError::Conflict { .. }) => return Ok(false),
                Err(error) => return Err(error.into()),
            }
        }
        if old["replaced"]["ready_run"] != run["id"] {
            return Ok(true);
        }
        let by = field(&old["replaced"], "by")?;
        if let Some(next) = ids::held_build(hub, by, &holder(old)).await? {
            ensure!(
                is_successor(&next, old)? && !budget.is_some_and(|b| b.refused_by_host_of(&next)),
                UNPROVEN
            );
            if next["host"] == self.lane.cfg.host
                && next["status"] == "queued"
                && self.takes_over(hub).await?
            {
                self.start_queued(h.clone(), by).await?;
            }
            return Ok(true);
        }
        if !self.takes_over(hub).await? {
            return Ok(false);
        }
        let request = &old["asked"]["request"];
        let choice = self
            .choose_ready(hub, request, &Value::Null, For::Recovery, budget.as_ref())
            .await?;
        if choice["host"] != self.lane.cfg.host {
            return Ok(false);
        }
        self.verify_ready(
            hub,
            &request["body"],
            &Value::Null,
            For::Recovery,
            budget.as_ref(),
        )
        .await?;
        // All of it again: the choice took its time.
        let current = get(hub, id).await?.value;
        if current["replaced"] != old["replaced"]
            || current["asked"] != old["asked"]
            || work(&current) != work(old)
            || self.fenced_pass(hub, run, &current).await? != Fence::Stands
            || !is_at(hub, &fence).await?
        {
            return Ok(false);
        }
        let mut next = self.initial(hub, by, old["asked"].clone());
        self.stamp(hub, &mut next).await?;
        next["replaces"] = id.into();
        next["ready_placement"] = choice["reason"].clone();
        let mut created = Creation::New;
        self.submit_once(h, &mut next, &mut created).await?;
        Ok(true)
    }

    /// Follow the fences of the testers and the accepted builds for a Ready.
    pub(super) async fn follow_fences(&self, h: &Bus) {
        if h.host().is_none() {
            return std::future::pending().await;
        }
        tokio::join!(self.follow_docs(h, RUNS), self.follow_docs(h, PREFIX));
    }

    pub(super) fn placement_check(&self) -> Option<hgl_ai_kit::Check> {
        let faults = self.placement_faults.lock().unwrap();
        if faults.is_empty() {
            return None;
        }
        let detail = faults
            .iter()
            .map(|(prefix, error)| format!("{prefix} {error}"))
            .collect::<Vec<_>>()
            .join(", ");
        Some(hgl_ai_kit::Check::warn(
            "Ready placement",
            detail,
            "check hub watches and builder access",
        ))
    }

    /// Work off the fences or the accepted builds under `prefix`, from the start and at each
    /// change, and each one again until nothing is left to do for it.
    async fn follow_docs(&self, h: &Bus, prefix: &'static str) {
        let fences = prefix == RUNS;
        let clock = h.clock();
        let pause = || self.lane.cfg.waits.pause(clock.as_ref(), |w| w.look_retry);
        loop {
            let error = match h.doc_watch_all(prefix).await {
                Err(error) => error.to_string(),
                Ok(mut stream) => {
                    self.placement_faults.lock().unwrap().remove(prefix);
                    let mut retry = BTreeSet::new();
                    let mut timer = Box::pin(pause());
                    loop {
                        let names = tokio::select! {
                            item=stream.next()=>{
                                let doc = match item {
                                    Some(Ok(doc)) => doc,
                                    Some(Err(error)) => break error.to_string(),
                                    None => break "unexpected EOF".to_owned(),
                                };
                                let r=&doc.value;
                                let due=match fences {
                                    true=>r["ready_rebuild"]==true,
                                    false=>r["placing"].is_object()
                                        || r["ready_placement"].is_string() && r["status"]=="queued",
                                };
                                if !due {continue}
                                BTreeSet::from([doc.name])
                            }
                            ()=&mut timer=>{
                                timer=Box::pin(pause());
                                std::mem::take(&mut retry)
                            }
                        };
                        for name in names {
                            let done = match fences {
                                true => self.rebuild_ready(h, &name).await,
                                false => self.place_accepted(h, &name).await,
                            };
                            match done {
                                Ok(true) => {
                                    retry.remove(&name);
                                }
                                result => {
                                    if let Err(error) = result {
                                        tracing::warn!(%error,%name,"retrying a Ready placement");
                                    }
                                    retry.insert(name);
                                }
                            }
                        }
                    }
                }
            };
            tracing::warn!(%prefix, %error, "reopening Ready placement watch");
            self.placement_faults.lock().unwrap().insert(prefix, error);
            pause().await;
        }
    }
}
