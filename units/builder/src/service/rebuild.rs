//! A placed build passed but its tester has fenced the automatic run.
//! Only the link on the original build allocates a successor. A lost
//! reply or a restart between the writes resumes that same obligation.
use super::routing::ready::{For, pinned};
use super::*;

const RUNS: &str = "doc.tester.run.";
const RESERVED: &str = "doc.builder.reserved.";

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

/// The build that the fence of `old` makes, once it has a record.
pub(super) async fn linked(h: &dyn Hub, old: &Value) -> Result<String> {
    let id = field(old, "id")?;
    let by = field(&old["replaced"], "by")?;
    let next = h
        .doc_get(&key(by))
        .await?
        .with_context(|| format!("the rebuild {by} of {id} waits for a builder and tester"))?;
    ensure!(is_successor(&next.value, old), "invalid Ready successor");
    Ok(by.to_owned())
}

fn is_successor(next: &Value, old: &Value) -> bool {
    next["id"] == old["replaced"]["by"]
        && next["replaces"] == old["id"]
        && next["asked"] == old["asked"]
}

/// Whether the ID of `r` is kept for the successor of another build.
pub(super) async fn kept_for_another(h: &dyn Hub, r: &Value) -> Result<bool> {
    let holder = h.doc_get(&format!("{RESERVED}{}", field(r, "id")?)).await?;
    Ok(holder.is_some_and(|d| d.value["replaces"] != r["replaces"]))
}

/// The ID of the build that replaces `old` for its fenced `run`, the same one at each try.
/// It is kept before it is looked for, and every other build looks for that note after its
/// record is there. So of two one sees the other.
async fn reserve(h: &dyn Hub, old: &Value, run: &Value) -> Result<String> {
    let (id, fence) = (field(old, "id")?, field(run, "id")?);
    let holder = json!({"replaces":id,"ready_run":fence});
    let ended = run["ended_at"].as_str();
    let time = ended
        .and_then(hgl_ai_kit::clock::parse_stamp)
        .unwrap_or_else(|| h.clock().now())
        .format("%Y%m%d-%H%M%S");
    for n in 0.. {
        let hash = crate::lane::digest(format!("{id}:{fence}:{n}").as_bytes());
        let by = format!("{time}-{:06x}", hash & 0xffffff);
        let name = format!("{RESERVED}{by}");
        match h.doc_create(&name, holder.clone()).await {
            Ok(_) => {}
            Err(HubError::Conflict { .. }) => {
                let kept = h.doc_get(&name).await?;
                if kept.is_none_or(|d| d.value != holder) {
                    continue;
                }
            }
            Err(e) => return Err(e.into()),
        }
        if h.doc_get(&key(&by)).await?.is_none()
            && h.doc_get(&landing::claim_doc(&by)).await?.is_none()
        {
            return Ok(by);
        }
    }
    unreachable!("the numbers do not end")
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
            "retry_of",
            "times",
        ]
        .iter()
        .all(|k| run[k].is_null())
        && run["full"] != false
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

/// `r` runs, or its result counts.
fn serves(r: &Value) -> bool {
    pending(r) || judged(r) && r["replaced"].is_null()
}

impl Worker {
    /// Whether the fence `run` replaces the pass `old`. Before the link everything counts that
    /// can end the ask otherwise. The link is an obligation: after it only a stop, the end of
    /// the task or an answer by another build ends it.
    async fn fenced_pass(&self, h: &dyn Hub, run: &Value, old: &Value) -> Result<bool> {
        let id = field(old, "id")?;
        if !matches_pass(run, old)?
            || pinned(h, &old["asked"]["request"]).await?
            || self.task_over(h, old).await?
            || cancel::reason(h, old).await?.is_some()
            || self.answered(h, run, old).await?
        {
            return Ok(false);
        }
        if work(old) != id {
            let source = get(h, work(old)).await?.value;
            if source["id"] != work(old)
                || source["status"] != "pass"
                || !source["reused"].is_null()
                || ["host", "platform", "arch", "repo", "unit"]
                    .iter()
                    .any(|k| source[k] != old[k])
                // `fresh` asks again for each build that reused it, but for a linked one.
                || old["replaced"].is_null() && overridden(&source)
            {
                return Ok(false);
            }
        }
        let original = field(&old["asked"]["request"]["body"], "id")?;
        Ok(original == id || get(h, original).await?.value["asked"] == old["asked"])
    }

    /// Whether the ask of `old` has another answer, or gets one: a test run of this build that
    /// counts, or another build for it.
    async fn answered(&self, h: &dyn Hub, run: &Value, old: &Value) -> Result<bool> {
        let runs = self.runs.get_or_try_init(|| h.doc_hold(RUNS)).await?;
        if runs.newest().await?.values().any(|d| {
            let r = &d.value;
            r["build"] == old["id"] && r["id"] != run["id"] && r["kind"] == "release" && serves(r)
        }) {
            return Ok(true);
        }
        self.built_since(h, old).await
    }

    /// Whether another build has the ask of `old` now, but for the one that is to replace it.
    pub(super) async fn built_since(&self, h: &dyn Hub, old: &Value) -> Result<bool> {
        let ask = |r: &Value| r["asked"]["request"]["env"]["id"].clone();
        let builds = self.history(h).await?;
        Ok(builds.values().any(|d| {
            let r = &d.value;
            let of = builds.get(&key(work(r)));
            r["id"] != old["id"]
                && r["id"] != old["replaced"]["by"]
                && r["without"].is_null()
                && ask(r) == ask(old)
                && request::same_ask(&r["asked"], &old["asked"])
                && serves(r)
                && !of.is_some_and(|source| overridden(&source.value))
        }))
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
        if old["id"] != id || !self.fenced_pass(hub, run, old).await? {
            return Ok(true);
        }
        if old["replaced"].is_null() {
            let by = reserve(hub, old, run).await?;
            old["replaced"] = json!({"by":by,"ready_run":run["id"]});
            match hub.doc_update(&d.name, old.clone(), d.revision).await {
                Ok(_) => {}
                Err(HubError::Conflict { .. }) => return Ok(false),
                Err(error) => return Err(error.into()),
            }
        }
        if old["replaced"]["ready_run"] != run["id"] || !old["replaced"]["override"].is_null() {
            return Ok(true);
        }
        let by = field(&old["replaced"], "by")?;
        if let Some(next) = hub.doc_get(&key(by)).await? {
            // Another build that took the kept ID withdraws its record.
            ensure!(is_successor(&next.value, old), "unrelated Ready successor");
            if next.value["host"] == self.lane.cfg.host
                && next.value["status"] == "queued"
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
            .choose_ready(hub, request, &Value::Null, For::Recovery, None)
            .await?;
        if choice["host"] != self.lane.cfg.host {
            return Ok(false);
        }
        self.verify_ready(hub, &request["body"], &Value::Null, For::Recovery)
            .await?;
        // All of it again: the choice took its time.
        let current = get(hub, id).await?.value;
        if current["replaced"] != old["replaced"]
            || current["asked"] != old["asked"]
            || work(&current) != work(old)
            || !self.fenced_pass(hub, run, &current).await?
            || !hub
                .doc_get(name)
                .await?
                .is_some_and(|r| r.revision == fence.revision)
        {
            return Ok(false);
        }
        let mut next = self.initial(hub, by, old["asked"].clone());
        next["replaces"] = id.into();
        next["ready_placement"] = choice["reason"].clone();
        self.submit(h.clone(), next).await?;
        Ok(true)
    }

    /// Follow the fences of the testers and the accepted retries of the coordinator.
    pub(super) async fn follow_fences(&self, h: &Bus) {
        if h.host().is_none() {
            return std::future::pending().await;
        }
        tokio::join!(
            self.follow_docs(h, RUNS),
            self.follow_docs(h, later::PLACES)
        );
    }

    /// Work off the fences or the accepted retries under `prefix`, from the start and at each
    /// change, and each one again until nothing is left to do for it.
    async fn follow_docs(&self, h: &Bus, prefix: &str) {
        let fences = prefix == RUNS;
        let clock = h.clock();
        let pause = || self.lane.cfg.waits.pause(clock.as_ref(), |w| w.look_retry);
        loop {
            if let Ok(mut stream) = h.doc_watch_all(prefix).await {
                let mut retry = BTreeSet::new();
                let mut timer = Box::pin(pause());
                loop {
                    let names = tokio::select! {
                        item=stream.next()=>{
                            let Some(Ok(doc))=item else {break};
                            if fences && doc.value["ready_rebuild"]!=true {continue}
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
            pause().await;
        }
    }
}
