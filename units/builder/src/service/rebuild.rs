//! A placed build passed but its tester has fenced the automatic run.
//! Only the link on the original build allocates a successor. A lost
//! reply or a restart between the writes resumes that same obligation.
use super::*;

const RUNS: &str = "doc.tester.run.";

fn matches_pass(run: &Value, old: &Value) -> Result<bool> {
    let request = &old["asked"]["request"];
    let (env, b) = (&request["env"], &request["body"]);
    let event = &run["asked"]["event"];
    if !(run["ready_rebuild"] == true
        && run["status"] == "not-run"
        && run["kind"] == "release"
        && run["closed"] != true
        && run["replaced"].is_null()
        && run["reused"].is_null()
        && run["tests"].is_null()
        && run["asked"]["request"].is_null()
        && old["purpose"] == "ready"
        && old["status"] == "pass"
        && old["ready_placement"].is_string()
        && old["gone"] != true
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
        && event["steps"].is_null()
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
        && ready::allows(b, field(old, "platform")?, field(old, "arch")?, true)
        && b["host"].is_null()
        && env["host"].is_null())
    {
        return Ok(false);
    }
    let ask = Message::decode(
        &serde_json::to_vec(request)?,
        hgl_ai_kit::Place::new("REQ", 1),
    )
    .map_err(anyhow::Error::msg)?;
    Ok(request::check(&ask).is_ok())
}

impl Worker {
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
        if old["id"] != id
            || !matches_pass(run, old)?
            || self.task_over(hub, old).await?
            || cancel::reason(hub, old).await?.is_some()
        {
            return Ok(true);
        }
        if work(old) != id {
            let source = get(hub, work(old)).await?.value;
            if source["status"] != "pass"
                || !source["replaced"].is_null()
                || ["host", "platform", "arch"]
                    .iter()
                    .any(|k| source[k] != old[k])
            {
                return Ok(true);
            }
        }
        let original = field(&old["asked"]["request"]["body"], "id")?;
        if original != id && get(hub, original).await?.value["asked"] != old["asked"] {
            return Ok(true);
        }
        if old["replaced"].is_null() {
            let by = free_id(hub, id).await?;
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
            ensure!(
                next.value["replaces"] == id && next.value["asked"] == old["asked"],
                "unrelated Ready successor"
            );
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
        let choice = self.choose_ready(hub, request, &Value::Null).await?;
        if choice["host"] != self.lane.cfg.host {
            return Ok(false);
        }
        self.verify_ready(hub, &request["body"], &Value::Null)
            .await?;
        let current = get(hub, id).await?.value;
        if current["replaced"] != old["replaced"]
            || current["asked"] != old["asked"]
            || !matches_pass(run, &current)?
            || self.task_over(hub, &current).await?
            || cancel::reason(hub, &current).await?.is_some()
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

    pub(super) async fn follow_fences(&self, h: &Bus) {
        if h.host().is_none() {
            return std::future::pending().await;
        }
        let clock = h.clock();
        let pause = || self.lane.cfg.waits.pause(clock.as_ref(), |w| w.look_retry);
        loop {
            if let Ok(mut stream) = h.doc_watch_all(RUNS).await {
                let mut retry = BTreeSet::new();
                let mut timer = Box::pin(pause());
                loop {
                    let names = tokio::select! {
                        item=stream.next()=>{
                            let Some(Ok(doc))=item else {break};
                            if doc.value["ready_rebuild"]!=true {continue}
                            BTreeSet::from([doc.name])
                        }
                        ()=&mut timer=>{
                            timer=Box::pin(pause());
                            std::mem::take(&mut retry)
                        }
                    };
                    for name in names {
                        match self.rebuild_ready(h, &name).await {
                            Ok(true) => {
                                retry.remove(&name);
                            }
                            result => {
                                if let Err(error) = result {
                                    tracing::warn!(%error,%name,"retrying Ready rebuild");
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
