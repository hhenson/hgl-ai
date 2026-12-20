use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::STANDARD};
use futures::StreamExt;
use hgl_ai_kit::{
    About, Changed, Ctx, Doc, Draft, Handled, Hub, HubError, Message, Override, Reply, Service,
    Unit, WayOutcome, clock::utc_stamp, testing::player::Contracts,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeSet, HashMap},
    sync::{Arc, Mutex},
};
type Bus = Arc<dyn Hub>;
const PREFIX: &str = "doc.tester.run.";
fn key(id: &str) -> String {
    format!("{PREFIX}{id}")
}
fn judged(r: &Value) -> bool {
    matches!(r["status"].as_str(), Some("pass" | "fail"))
}
fn pending(r: &Value) -> bool {
    matches!(r["status"].as_str(), Some("running" | "queued"))
}
fn work(r: &Value) -> &str {
    r["reused"]["from"]
        .as_str()
        .unwrap_or_else(|| r["id"].as_str().unwrap())
}
async fn get(h: &dyn Hub, id: &str) -> Result<Doc> {
    crate::build::check_build_id(id)?;
    h.doc_get(&key(id)).await?.context("unknown run")
}
fn next_id(m: &Message, part: &str) -> String {
    let hash = crate::lane::digest(format!("{}:{part}", m.env.id).as_bytes());
    format!(
        "{}-{:06x}",
        m.env.time.format("%Y%m%d-%H%M%S"),
        hash & 0xffffff
    )
}

pub struct Tester {
    contracts: Mutex<Contracts>,
    jobs: Worker,
}
impl Tester {
    pub fn new(contracts: Contracts, jobs: Worker) -> Self {
        Self {
            contracts: Mutex::new(contracts),
            jobs,
        }
    }
    pub fn service(hub: Bus) -> Service {
        Service::new("tester", env!("CARGO_PKG_VERSION"), hub)
            .consume(&[
                "evt.builder.built",
                "evt.coordinator.decision",
                "evt.scheduler.tick",
            ])
            .override_versions(&[2])
            .ways(&["end", "fresh"])
    }
    fn check(&self, m: &Message) -> Result<()> {
        let id = match m.env.kind.as_str() {
            "evt.coordinator.decision" => "evt.coordinator.decision.v2".into(),
            "req.tester.override" => "override.tester.v2".into(),
            kind => format!("{kind}.v1"),
        };
        let errors = self.contracts.lock().unwrap().check(&id, &m.to_json());
        ensure!(errors.is_empty(), "{}", errors.join(", "));
        match m.env.kind.as_str() {
            "evt.builder.built"
                if m.body["status"] == "pass"
                    && !m.body["test"].is_null()
                    && matches!(
                        m.body["purpose"].as_str(),
                        Some("ready" | "iterate" | "custom")
                    ) =>
            {
                ensure!(
                    m.env.about.as_ref().and_then(|a| a.ask.as_ref()).is_some(),
                    "missing original ask"
                );
            }
            "evt.coordinator.decision"
                if m.body["state"] == "applied"
                    && matches!(m.body["action"].as_str(), Some("landed" | "closed")) =>
            {
                ensure!(
                    m.env
                        .about
                        .as_ref()
                        .is_some_and(|a| a.repo.is_some() && a.issue.is_some()),
                    "missing decision task"
                );
            }
            _ => {}
        }
        Ok(())
    }
}
#[async_trait]
impl Unit for Tester {
    async fn checks(&self, _: &Ctx) -> Vec<hgl_ai_kit::Check> {
        vec![hgl_ai_kit::Check::ok("tester", &self.jobs.lane.cfg.host)]
    }
    async fn request(&self, ctx: &Ctx, m: &Message) -> Reply {
        if let Err(e) = self.check(m) {
            return Reply::refused(e.to_string());
        }
        self.jobs
            .request(ctx.hub.clone(), m)
            .await
            .unwrap_or_else(|e| Reply::refused(e.to_string()))
    }
    async fn way(&self, ctx: &Ctx, m: &Message, ov: &Override) -> WayOutcome {
        if let Err(e) = self.check(m) {
            return WayOutcome::Refused(e.to_string());
        }
        match self.jobs.way(ctx.hub.clone(), m, ov).await {
            Ok(c) => WayOutcome::Done(c),
            Err(e) => WayOutcome::Refused(e.to_string()),
        }
    }
    async fn handle(&self, ctx: &Ctx, m: &Message) -> Handled {
        if let Err(e) = self.check(m) {
            return Handled::Refused(e.to_string());
        }
        match self.jobs.handle(ctx.hub.clone(), m).await {
            Ok(()) => Handled::Done,
            Err(e) => Handled::Stuck(e.to_string()),
        }
    }
}

async fn acquire<'a>(
    slots: &'a tokio::sync::Semaphore,
    cancel: &Cancel,
) -> Result<tokio::sync::SemaphorePermit<'a>> {
    let stop = Arc::new(tokio::sync::Notify::new());
    let wake = stop.clone();
    let _hook = cancel.hook(move || wake.notify_one());
    tokio::select! {
        biased;
        _=stop.notified()=>bail!("ended"),
        permit=slots.acquire()=>Ok(permit?)
    }
}
pub async fn records(h: &dyn Hub) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    for name in h.doc_keys(PREFIX).await? {
        if let Some(d) = h.doc_get(&name).await? {
            out.push(d.value);
        }
    }
    Ok(out)
}
use crate::{
    build::{BuildStatus, ReuseKind, StepStatus, Summary},
    exec::Cancel,
    lane::{self, Lane, field, task},
    plan,
};
mod admission;
mod progress;
mod publish;

type Active = Arc<Mutex<HashMap<String, (Cancel, tokio::sync::watch::Receiver<bool>)>>>;
#[derive(Clone)]
pub struct Worker {
    lane: Arc<Lane>,
    active: Active,
    slots: Arc<tokio::sync::Semaphore>,
    tasks: Arc<Mutex<HashMap<String, std::sync::Weak<tokio::sync::Semaphore>>>>,
    intake: Arc<tokio::sync::Mutex<()>>,
    serving: Arc<std::sync::atomic::AtomicBool>,
}
fn closed(t: &Value) -> String {
    format!("doc.tester.closed.{}", hex::encode(t.to_string()))
}
impl Worker {
    pub fn new(lane: Lane) -> Self {
        let slots = lane.cfg.resources.concurrency.max(1) as usize;
        Self {
            lane: Arc::new(lane),
            active: Default::default(),
            tasks: Default::default(),
            slots: Arc::new(tokio::sync::Semaphore::new(slots)),
            intake: Default::default(),
            serving: Default::default(),
        }
    }
    pub async fn start(&self, h: Bus) -> Result<()> {
        let launcher = self.lane.launcher.clone();
        tokio::task::spawn_blocking(move || launcher.take_over()).await??;
        let rows = records(h.as_ref()).await?;
        for r in rows.iter().filter(|r| r["host"] == self.lane.cfg.host) {
            let id = field(r, "id")?;
            if r["status"] == "running" {
                self.finish(h.as_ref(), id, Err(anyhow::anyhow!("tester restarted")))
                    .await?;
            } else if !pending(r) {
                publish::settle(h.as_ref(), r).await?;
            }
            if r["replacement"].is_object() {
                self.submit(h.clone(), r["replacement"].clone()).await?;
            }
        }
        self.serving
            .store(true, std::sync::atomic::Ordering::Release);
        for r in records(h.as_ref()).await? {
            if r["host"] == self.lane.cfg.host && r["status"] == "queued" {
                self.dispatch(h.clone(), field(&r, "id")?.into())
            }
        }
        Ok(())
    }
    pub async fn drained(&self) {
        loop {
            let next = self.active.lock().unwrap().values().next().cloned();
            let Some((_, mut done)) = next else { return };
            let _ = done.wait_for(|v| *v).await;
        }
    }
    pub async fn shutdown(&self) {
        self.serving
            .store(false, std::sync::atomic::Ordering::Release);
        for (cancel, _) in self.active.lock().unwrap().values() {
            cancel.cancel()
        }
        self.drained().await;
    }
    async fn submit(&self, h: Bus, r: Value) -> Result<Reply> {
        let _lock = self.intake.lock().await;
        let id = field(&r, "id")?;
        crate::build::check_build_id(id)?;
        let mut reply = Reply {
            value: Some(json!({"id":id})),
            ..Reply::accepted()
        };
        match h.doc_create(&key(id), r.clone()).await {
            Ok(_) => self.dispatch(h, id.into()),
            Err(HubError::Conflict { .. }) => {
                let old = get(h.as_ref(), id).await?.value;
                ensure!(
                    old["asked"] == r["asked"]
                        && old["replaces"] == r["replaces"]
                        && old["retry_of"] == r["retry_of"],
                    "run id is already taken"
                );
                if old["status"] == "queued" {
                    self.dispatch(h, id.into())
                } else if !pending(&old) {
                    publish::settle(h.as_ref(), &old).await?
                }
                reply.repeated = true;
            }
            Err(e) => return Err(e.into()),
        }
        Ok(reply)
    }
    fn dispatch(&self, h: Bus, id: String) {
        let mut active = self.active.lock().unwrap();
        if !self.serving.load(std::sync::atomic::Ordering::Acquire) || active.contains_key(&id) {
            return;
        }
        let cancel = Cancel::default();
        let (tx, rx) = tokio::sync::watch::channel(false);
        active.insert(id.clone(), (cancel.clone(), rx));
        let worker = self.clone();
        tokio::spawn(async move {
            if let Err(e) = worker.run_job(h.clone(), &id, &cancel).await {
                tracing::warn!(%id,%e,"test run needs recovery");
                if let Err(e) = worker.finish(h.as_ref(), &id, Err(e)).await {
                    tracing::error!(%id,%e,"publication needs recovery")
                }
            }
            worker.active.lock().unwrap().remove(&id);
            tx.send_replace(true);
        });
    }
    fn tree_lock(&self, t: &Value) -> Arc<tokio::sync::Semaphore> {
        let mut locks = self.tasks.lock().unwrap();
        locks.retain(|_, w| w.strong_count() != 0);
        let entry = locks.entry(t.to_string()).or_default();
        if let Some(lock) = entry.upgrade() {
            return lock;
        }
        let lock = Arc::new(tokio::sync::Semaphore::new(1));
        *entry = Arc::downgrade(&lock);
        lock
    }
    async fn run_job(&self, h: Bus, id: &str, cancel: &Cancel) -> Result<()> {
        let mut d = get(h.as_ref(), id).await?;
        if d.value["status"] != "queued" {
            return Ok(());
        }
        ensure!(d.value["host"] == self.lane.cfg.host, "wrong test host");
        let _live = self.lane.live.register(id, d.revision.0)?;
        d.value["status"] = "running".into();
        d.value["started_at"] = utc_stamp(h.clock().now()).into();
        d.revision = h.doc_update(&d.name, d.value.clone(), d.revision).await?;
        let r = &d.value;
        publish::started(h.as_ref(), r).await?;
        ensure!(r["kind"] != "rehearsal", "rehearsals retired");
        ensure!(lane::compatible(r), "no tester for this platform");
        if let Some(t) = task(r) {
            ensure!(h.doc_get(&closed(&t)).await?.is_none(), "ended")
        }
        let b = lane::build(h.as_ref(), field(r, "build")?).await?;
        ensure!(
            b["unit"] == r["unit"]
                && b["repo"] == r["repo"]
                && b["head"] == r["head"]
                && b["base_sha"] == r["base_sha"]
                && lane::compatible(&b),
            "different build"
        );
        ensure!(b["replaced"].is_null(), "build replaced");
        if r["kind"] == "release" && r["purpose"] != "nightly" {
            let name = crate::admit::identity(r, &b);
            d.value["fingerprint"] = name.clone().into();
            d.revision = h.doc_update(&d.name, d.value.clone(), d.revision).await?;
            if let Some((leader, how)) =
                admission::admit(h.as_ref(), &d.value, &name, cancel).await?
            {
                let own: Summary = serde_json::from_value(d.value)?;
                let answer = crate::admit::answer(own, &leader, how, h.clock().now());
                return self.finish(h.as_ref(), id, Ok(answer)).await;
            }
        }
        let r = &d.value;
        let lock = task(r).map(|t| self.tree_lock(&t));
        let _tree = match &lock {
            Some(l) => Some(acquire(l, cancel).await?),
            None => None,
        };
        let _slot = acquire(&self.slots, cancel).await?;
        ensure!(!cancel.is_cancelled(), "ended");
        let lane = self.lane.clone();
        let record = r.clone();
        let mut taken = get(h.as_ref(), id).await?;
        taken.value["taking"] = true.into();
        h.doc_update(&taken.name, taken.value, taken.revision)
            .await?;
        let dir = tokio::task::spawn_blocking(move || lane.take(&record)).await??;
        let result = async {
            let job = self.lane.prepare(h.as_ref(), r, dir, cancel).await?;
            let mut updated = get(h.as_ref(), id).await?;
            updated.value["recipe_rev"] = json!(job.meta.recipe_rev);
            updated.value["flakes"] = json!(job.recipe.flakes.unwrap_or_default());
            h.doc_update(&updated.name, updated.value, updated.revision)
                .await?;
            self.execute(h.clone(), r, job, cancel.clone()).await
        }
        .await;
        self.finish(h.as_ref(), id, result).await
    }
    async fn finish(&self, h: &dyn Hub, id: &str, result: Result<Summary>) -> Result<()> {
        let d = get(h, id).await?;
        let mut r = d.value;
        if !pending(&r) {
            return publish::settle(h, &r).await;
        }
        if r["taking"] == true
            && let Some(t) = task(&r)
        {
            let lane = self.lane.clone();
            let id = id.to_owned();
            tokio::task::spawn_blocking(move || lane.free(&t, &id)).await??;
        }
        let cancelled = self
            .active
            .lock()
            .unwrap()
            .get(id)
            .is_some_and(|(c, _)| c.is_cancelled());
        let result = if cancelled {
            Err(anyhow::anyhow!("ended"))
        } else {
            result
        };
        match result {
            Ok(s) => {
                let bounded = crate::summary::bounded(&s);
                let mut summary = serde_json::to_value(&bounded)?;
                summary["tests"] = json!(bounded.tests);
                for k in [
                    "steps",
                    "status",
                    "wall_ms",
                    "tests",
                    "errors_total",
                    "errors",
                    "warnings",
                    "warnings_total",
                    "total_steps",
                    "reused",
                    "reason",
                    "recipe_rev",
                    "not_run_cause",
                ] {
                    if let Some(v) = summary.get(k) {
                        r[k] = v.clone()
                    }
                }
                if s.status == BuildStatus::Fail {
                    r["kept"] = true.into()
                }
                if !judged(&r) {
                    r["reason"] = s
                        .not_run_reason()
                        .unwrap_or_else(|| "tests could not run".into())
                        .into()
                }
            }
            Err(e) => {
                let reason = crate::redact::single_line(&e.to_string(), 240);
                r["status"] = "not-run".into();
                if matches!(reason.as_str(), "ended" | "tester restarted") {
                    r["not_run_cause"] = "ended".into()
                }
                if reason == "no tester for this platform" {
                    r["not_run_cause"] = "no-tester".into()
                }
                r["reason"] = reason.into();
            }
        }
        r["ended_at"] = utc_stamp(h.clock().now()).into();
        h.doc_update(&d.name, r.clone(), d.revision).await?;
        publish::settle(h, &r).await?;
        if task(&r).is_none() && r["status"] == "pass" && r["taking"] == true {
            let logs = self.lane.cfg.root.join("logs");
            if std::fs::write(logs.join(id).join("published"), b"").is_ok() {
                lane::prune_logs(&logs, 100);
            }
        }
        Ok(())
    }
    async fn end(&self, h: &dyn Hub, id: &str) -> Result<Doc> {
        let active = self.active.lock().unwrap().get(id).cloned();
        if let Some((cancel, mut done)) = active {
            cancel.cancel();
            let _ = done.wait_for(|v| *v).await;
        }
        let d = get(h, id).await?;
        ensure!(
            d.value["host"] == self.lane.cfg.host,
            "only the owner can end a run"
        );
        if pending(&d.value) {
            self.finish(h, id, Err(anyhow::anyhow!("ended"))).await?;
            return get(h, id).await;
        }
        Ok(d)
    }
    async fn again(&self, h: Bus, m: &Message, old: &Value, way: &str) -> Result<Reply> {
        let id = next_id(m, way);
        let mut r = plan::repeat(h.as_ref(), &id, old);
        let mut leader = get(h.as_ref(), work(old)).await?;
        if way == "fresh" {
            ensure!(
                judged(old) && old["kind"] == "release",
                "no verdict to replace"
            );
            r["replaces"] = leader.value["id"].clone();
            if leader.value["replaced"].is_null() {
                ensure!(
                    h.doc_get(&key(&id)).await?.is_none(),
                    "replacement id taken"
                );
                leader.value["replaced"] = json!({"by":id,"override":m.env.id});
                leader.value["replacement"] = r.clone();
                h.doc_update(&leader.name, leader.value, leader.revision)
                    .await?;
            } else {
                ensure!(
                    leader.value["replaced"]["override"] == m.env.id,
                    "already replaced"
                );
                r = leader.value["replacement"].clone();
            }
        } else {
            ensure!(
                !pending(old) && (!judged(old) || leader.value["replaced"].is_object()),
                "run is still in force"
            );
            r["retry_of"] = old["id"].clone();
        }
        self.submit(h, r).await
    }
    async fn request(&self, h: Bus, m: &Message) -> Result<Reply> {
        match m.env.kind.as_str() {
            "req.tester.run" => {
                let r = plan::request(h.as_ref(), &self.lane.cfg.host, m).await?;
                self.submit(h, r).await
            }
            "req.tester.again" => {
                let d = get(h.as_ref(), field(&m.body, "id")?).await?;
                self.again(h, m, &d.value, "again").await
            }
            "req.tester.log" => {
                let d = get(h.as_ref(), field(&m.body, "id")?).await?;
                let leader = get(h.as_ref(), work(&d.value)).await?.value;
                ensure!(leader["host"] == self.lane.cfg.host, "wrong log host");
                if leader["gone"] == true {
                    return Ok(Reply::value(
                        json!({"gone":"with-task","task":task(&leader)}),
                    ));
                }
                let bytes = self.lane.log(field(&leader, "id")?, &m.body)?;
                Ok(Reply::value(json!({"data":STANDARD.encode(bytes)})))
            }
            _ => bail!("unknown request"),
        }
    }
    async fn way(&self, h: Bus, m: &Message, ov: &Override) -> Result<Changed> {
        let id = field(&m.body["item"], "id")?;
        let d = get(h.as_ref(), id).await?;
        let mut change = Changed {
            before: Some(d.value.clone()),
            ..Changed::default()
        };
        match ov.way.as_str() {
            "end" => {
                let ended = self.end(h.as_ref(), id).await?;
                change.revision = Some(ended.revision.0);
                change.after = Some(ended.value)
            }
            "fresh" => {
                change.after = self.again(h, m, &d.value, "fresh").await?.value;
                change.set_aside.push("reuse".into());
            }
            _ => bail!("unknown override"),
        }
        Ok(change)
    }
    async fn handle(&self, h: Bus, m: &Message) -> Result<()> {
        let b = &m.body;
        match m.env.kind.as_str() {
            "evt.builder.built" if b["status"] == "pass" && b["test"].is_object() => {
                let id = next_id(m, field(b, "id")?);
                let r = plan::event(h.as_ref(), &self.lane.cfg.host, &id, m, b)?;
                self.submit(h, r).await?;
            }
            "evt.scheduler.tick" if b["schedule"] == "nightly" => {
                let mut newest = std::collections::BTreeMap::new();
                for name in h.doc_keys("doc.builder.build.").await? {
                    let Some(doc) = h.doc_get(&name).await? else {
                        continue;
                    };
                    let build = doc.value;
                    if build["purpose"] != "artifact"
                        || build["status"] != "pass"
                        || !lane::compatible(&build)
                        || !build["replaced"].is_null()
                    {
                        continue;
                    }
                    let k = (
                        field(&build, "repo")?.to_owned(),
                        field(&build, "unit")?.to_owned(),
                    );
                    let stamp = (
                        field(&build, "started_at")?.to_owned(),
                        field(&build, "id")?.to_owned(),
                    );
                    if newest.get(&k).is_none_or(|(s, _)| &stamp > s) {
                        newest.insert(k, (stamp, build));
                    }
                }
                for (_, ((_, build), b)) in newest {
                    let id = next_id(m, &build);
                    let r = plan::event(h.as_ref(), &self.lane.cfg.host, &id, m, &b)?;
                    self.submit(h.clone(), r).await?;
                }
            }
            "evt.coordinator.decision"
                if b["state"] == "applied"
                    && matches!(b["action"].as_str(), Some("landed" | "closed")) =>
            {
                let a = m.env.about.as_ref().context("no task")?;
                let t = json!({"repo":a.repo,"issue":a.issue});
                let _lock = self.intake.lock().await;
                match h.doc_create(&closed(&t), t.clone()).await {
                    Ok(_) | Err(HubError::Conflict { .. }) => {}
                    Err(e) => return Err(e.into()),
                }
                let mut ids = Vec::new();
                for r in records(h.as_ref()).await? {
                    if task(&r).as_ref() == Some(&t)
                        && r["host"] == self.lane.cfg.host
                        && r["gone"] != true
                    {
                        let id = field(&r, "id")?.to_owned();
                        if pending(&r) {
                            self.end(h.as_ref(), &id).await?;
                        }
                        ids.push(id)
                    }
                }
                if !ids.is_empty() {
                    let lane = self.lane.clone();
                    if tokio::task::spawn_blocking(move || lane.remove(&t)).await?? {
                        for id in ids {
                            let mut d = get(h.as_ref(), &id).await?;
                            d.value["gone"] = true.into();
                            d.value["kept"] = false.into();
                            h.doc_update(&d.name, d.value, d.revision).await?;
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::examples::Examples;
    use hgl_ai_kit::testing::player::{Player, UnitToml};

    #[tokio::test(start_paused = true)]
    async fn restart_finishes_only_missing_sends_and_ends_interrupted_runs() {
        let examples = Examples::new();
        let mut p = Player::new(&examples.roots()).unwrap();
        let manifest = UnitToml::load(&examples.manifest()).unwrap();
        let h = p.connect("tester");
        let mut ready = p
            .contracts
            .examples("doc.tester.run.v1")
            .unwrap()
            .0
            .into_iter()
            .find(|e| e.file.ends_with("ready-from-built.json"))
            .unwrap()
            .value;
        ready["sent_end"] = true.into();
        ready["sent_verdict"] = true.into();
        h.doc_create(&key(field(&ready, "id").unwrap()), ready.clone())
            .await
            .unwrap();
        let id = "20261218-221010-eec111";
        let mut interrupted = plan::repeat(h.as_ref(), id, &ready);
        interrupted["status"] = "running".into();
        h.doc_create(&key(id), interrupted).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        for _ in 0..2 {
            let cfg = serde_json::from_value(
                json!({"host":"test-a","root":dir.path(),"tree":"unused","contracts":"unused"}),
            )
            .unwrap();
            let worker = Worker::new(Lane::new(cfg).unwrap());
            worker.start(h.clone()).await.unwrap();
            worker.shutdown().await;
        }
        let events: Vec<_> = p
            .hub
            .stored()
            .iter()
            .filter_map(|s| s.decode().ok())
            .collect();
        assert_eq!(events.len(), 2, "{events:?}");
        let note = events.iter().find(|e| e.env.kind == "note.test").unwrap();
        assert_eq!(
            note.env.about.as_ref().unwrap().ask.as_deref(),
            ready["asked"]["event"]["ask"].as_str()
        );
        let ended = events
            .iter()
            .find(|e| e.env.kind == "evt.tester.not_run")
            .unwrap();
        assert_eq!(ended.body["id"], id);
        assert_eq!(
            get(h.as_ref(), id).await.unwrap().value["status"],
            "not-run"
        );
        let errors = p.check_published(&manifest);
        assert!(errors.is_empty(), "{errors:?}");
    }
}
