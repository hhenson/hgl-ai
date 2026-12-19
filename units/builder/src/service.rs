//! The v2 builder inbox is now the kit's request service. A request is
//! accepted only after the first durable write. A stopped worker leaves
//! enough on the hub to finish publication after a restart.
use crate::{
    admit,
    build::{BuildStatus, ReuseKind, Summary},
    exec::Cancel,
    lane::{Lane, Prepared, field},
    request::{self, asked_body},
};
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
    collections::HashMap,
    sync::{Arc, Mutex},
};
mod landing;
mod owner;
#[cfg(test)]
mod tests;
type Bus = Arc<dyn Hub>;
const PREFIX: &str = "doc.builder.build.";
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
    h.doc_get(&key(id)).await?.context("unknown build")
}
fn next_id(m: &Message, part: &str) -> String {
    let hash = crate::lane::digest(format!("{}:{part}", m.env.id).as_bytes());
    format!(
        "{}-{:06x}",
        m.env.time.format("%Y%m%d-%H%M%S"),
        hash & 0xffffff
    )
}

#[async_trait]
pub trait Jobs: Send + Sync + 'static {
    async fn request(&self, hub: Bus, msg: &Message) -> Result<Reply>;
    async fn handle(&self, hub: Bus, msg: &Message) -> Result<()>;
    async fn way(&self, hub: Bus, msg: &Message, ov: &Override) -> Result<Changed>;
}

pub struct Builder<J> {
    contracts: Mutex<Contracts>,
    jobs: J,
}
impl<J: Jobs> Builder<J> {
    pub fn new(contracts: Contracts, jobs: J) -> Self {
        Self {
            contracts: Mutex::new(contracts),
            jobs,
        }
    }
    pub fn service(hub: Bus) -> Service {
        Service::new("builder", env!("CARGO_PKG_VERSION"), hub)
            .consume(&["evt.lander.landed", "evt.coordinator.decision"])
            .ways(&["end", "fresh", "without", "recipe", "tree-remove"])
    }
    fn check(&self, m: &Message) -> Result<()> {
        let id = match m.env.kind.as_str() {
            "evt.coordinator.decision" => "evt.coordinator.decision.v2".into(),
            "req.builder.override" => "override.builder.v1".into(),
            kind => format!("{kind}.v1"),
        };
        let errors = self.contracts.lock().unwrap().check(&id, &m.to_json());
        ensure!(errors.is_empty(), "{}", errors.join(", "));
        if m.env.kind == "req.builder.run" {
            request::check(m)?;
        }
        Ok(())
    }
}
#[async_trait]
impl<J: Jobs> Unit for Builder<J> {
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

#[derive(Clone)]
pub struct Worker {
    lane: Arc<Lane>,
    active: Arc<Mutex<HashMap<String, Cancel>>>,
    slots: Arc<tokio::sync::Semaphore>,
    main_tree: Arc<tokio::sync::Semaphore>,
    cleanup: Arc<tokio::sync::Mutex<()>>,
    finished: Arc<tokio::sync::Notify>,
}
impl Worker {
    pub fn new(lane: Lane) -> Self {
        let slots = lane.cfg.resources.concurrency.max(1) as usize;
        Self {
            finished: Default::default(),
            lane: Arc::new(lane),
            active: Default::default(),
            slots: Arc::new(tokio::sync::Semaphore::new(slots)),
            main_tree: Arc::new(tokio::sync::Semaphore::new(1)),
            cleanup: Default::default(),
        }
    }
    fn initial(&self, h: &dyn Hub, id: &str, asked: Value) -> Value {
        let b = asked_body(&asked);
        let mut r = json!({"v":1,"repo":b["repo"],"id":id,"unit":b["unit"],"purpose":b["purpose"],
            "host":self.lane.cfg.host,"platform":self.lane.exec.platform(),"arch":self.lane.arch,
            "executor":self.lane.exec.kind(),"builder_job":true,"started_at":utc_stamp(h.clock().now()),
            "log_dir":"","steps":[],"status":"queued"});
        for k in ["head", "base", "issue", "for", "notify", "requester"] {
            if !b[k].is_null() {
                r[k] = b[k].clone();
            }
        }
        if let Some(seat) = asked["request"]["env"]["seat"].as_str() {
            r["notify"] = seat.into();
        }
        r["asked"] = asked;
        r
    }
    async fn submit(&self, h: Bus, r: Value) -> Result<Reply> {
        let id = field(&r, "id")?;
        crate::build::check_build_id(id)?;
        let mut reply = Reply {
            value: Some(json!({"id":id})),
            ..Reply::accepted()
        };
        match h.doc_create(&key(id), r.clone()).await {
            Ok(_) => self.dispatch(h, id.into()),
            Err(HubError::Conflict { .. }) => {
                let old = get(h.as_ref(), id).await?;
                ensure!(
                    request::same_ask(&old.value["asked"], &r["asked"])
                        && old.value["without"] == r["without"]
                        && old.value["replaces"] == r["replaces"],
                    "build id is already taken"
                );
                if old.value["status"] == "queued" {
                    self.dispatch(h, id.into());
                }
                reply.repeated = true;
            }
            Err(e) => return Err(e.into()),
        }
        Ok(reply)
    }
    fn dispatch(&self, h: Bus, id: String) {
        let cancel = Cancel::default();
        let mut active = self.active.lock().unwrap();
        if active.contains_key(&id) {
            return;
        }
        active.insert(id.clone(), cancel.clone());
        let worker = self.clone();
        tokio::spawn(async move {
            if let Err(error) = worker.run_job(h.clone(), &id, &cancel).await {
                tracing::warn!(%id,%error,"builder could not finish");
                if let Err(e) = worker.recover(h.as_ref(), &id, &error.to_string()).await {
                    tracing::error!(%id,%e,"publication needs recovery");
                }
            }

            if let Err(e) = worker.artifact_ended(h.as_ref(), &id).await {
                tracing::error!(%id,%e,"landing needs recovery");
            }
            worker.active.lock().unwrap().remove(&id);
            worker.finished.notify_one();
        });
    }
    async fn run_job(&self, h: Bus, id: &str, cancel: &Cancel) -> Result<()> {
        let mut d = get(h.as_ref(), id).await?;
        if d.value["status"] != "queued" {
            return Ok(());
        }
        let r = &mut d.value;
        // An end request must be able to stop a queued build even when
        // every execution slot is occupied.
        // Every unit of a landing uses the repository's one main tree.
        // Wait for siblings outside the execution slots.
        let mut main_guard = if matches!(r["purpose"].as_str(), Some("artifact" | "release")) {
            Some(acquire(&self.main_tree, cancel).await?)
        } else {
            None
        };
        let permit = acquire(&self.slots, cancel).await?;
        ensure!(
            r["status"] == "queued" && r["host"] == self.lane.cfg.host,
            "not this lane's queued work"
        );
        r["status"] = "running".into();
        d.revision = h.doc_update(&d.name, r.clone(), d.revision).await?;
        let b = asked_body(&r["asked"]);
        if h.doc_get(&format!("doc.builder.control.{}", self.lane.cfg.host))
            .await?
            .is_some_and(|d| d.value["state"] != "active")
            || b["platform"]
                .as_str()
                .is_some_and(|p| p != self.lane.exec.platform().as_str())
            || b["arch"].as_str().is_some_and(|a| a != self.lane.arch)
            || b["host"].as_str().is_some_and(|a| a != self.lane.cfg.host)
        {
            if !b["platform"].is_null() {
                r["platform"] = b["platform"].clone();
            }
            let b = asked_body(&r["asked"]);
            if let Some(a) = b["arch"].as_str() {
                r["arch"] = a.into();
            }
            r["not_run_cause"] = "no-builder".into();
            return finish(h.as_ref(), d, Some("no eligible builder")).await;
        }
        ensure!(!cancel.is_cancelled(), "ended");
        if let Some(id) = r["for"].as_str() {
            let named = get(h.as_ref(), id).await?;
            let source = get(h.as_ref(), work(&named.value)).await?;
            ensure!(
                named.value["unit"] == r["unit"]
                    && named.value["repo"] == r["repo"]
                    && named.value["status"] == "pass"
                    && source.value["removed"] != true
                    && source.value["host"] == self.lane.cfg.host,
                "no matching artifact"
            );
            r["artifact_source"] = source.value["id"].clone();
        }
        // Persist intent before tree make. If its reply or the process is
        // lost, recovery looks up this build's user with tree list.
        r["taking_tree"] = true.into();
        d.revision = h.doc_update(&d.name, r.clone(), d.revision).await?;
        let mut job = self.prepare(h.as_ref(), r).await?;
        let mut tree_key = job.tree_key.clone();
        if r["unit"] == "release" {
            r["packed"] = job.packed.clone();
        }
        if matches!(field(r, "purpose")?, "release" | "artifact") {
            r["version"] = job.version.clone().into();
        }
        r["recipe_rev"] = job.meta.recipe_rev.into();
        if let Some(base) = &job.meta.base_sha {
            r["base_sha"] = base.clone().into();
        }
        let name = job.identity.key();
        r["fingerprint"] = name.clone().into();
        d.revision = h.doc_update(&d.name, r.clone(), d.revision).await?;
        // A follower holds no execution permit. In particular, it can
        // wait for a fresh build queued behind it on a single-slot lane.
        drop(permit);
        let mut released = false;
        let answer = admit_while(h.as_ref(), r, &name, cancel, async {
            self.free(&tree_key, id).await?;
            drop(main_guard.take());
            released = true;
            Ok(())
        })
        .await?;
        let summary = if let Some((leader, how)) = answer {
            let own = crate::driver::start(
                &job.meta,
                self.lane.exec.as_ref(),
                &job.opts.log_dir,
                BuildStatus::Running,
            );
            let mut answer = admit::answer(own, &leader, how, h.clock().now());
            answer.base_sha = job.meta.base_sha.clone();
            answer.checkout_sha = Some(job.checkout.clone());
            answer.tree = Some(job.tree.clone());
            answer
        } else {
            // If a leader did not run, take a new checkout and verify
            // the inputs again before acting on its vacated claim.
            let _retaken =
                if released && matches!(r["purpose"].as_str(), Some("artifact" | "release")) {
                    Some(acquire(&self.main_tree, cancel).await?)
                } else {
                    None
                };
            let _permit = acquire(&self.slots, cancel).await?;
            if released {
                job = self.prepare(h.as_ref(), r).await?;
                ensure!(
                    job.identity.key() == name,
                    "build inputs changed while waiting"
                );
                tree_key = job.tree_key.clone();
            }
            let result = self.execute(h.clone(), r, job, cancel.clone()).await?;
            self.free(&tree_key, id).await?;
            released = true;
            result
        };
        if !released {
            self.free(&tree_key, id).await?;
        }
        r.as_object_mut().unwrap().remove("taking_tree");
        let mut portable = crate::summary::bounded(&summary);
        portable.tests = Default::default();
        let portable = serde_json::to_value(portable)?;
        r.as_object_mut()
            .unwrap()
            .extend(portable.as_object().unwrap().clone());
        if cancel.is_cancelled() {
            return finish(h.as_ref(), d, Some("ended")).await;
        }
        if r["status"] == "pass"
            && let Some(t) = request::handoff(asked_body(&r["asked"]))
        {
            r["test"] = t;
        }
        if !judged(r) && r["reason"].is_null() {
            r["reason"] = "build stopped".into();
        }
        finish(h.as_ref(), d, None).await
    }
    async fn prepare(&self, h: &dyn Hub, r: &Value) -> Result<Prepared> {
        let lane = self.lane.clone();
        let input = r.clone();
        let mut job =
            tokio::task::spawn_blocking(move || lane.prepare(&input, Value::Null)).await??;
        if r["unit"] == "release" {
            self.resolve_packages(h, &mut job, r).await?;
        }
        Ok(job)
    }
    async fn free(&self, key: &str, id: &str) -> Result<()> {
        let lane = self.lane.clone();
        let tree = key.to_owned();
        let user = id.to_owned();
        tokio::task::spawn_blocking(move || lane.free(&tree, &user)).await?
    }
    async fn execute(&self, h: Bus, r: &Value, job: Prepared, cancel: Cancel) -> Result<Summary> {
        let lane = self.lane.clone();
        let usual = usual_ms(h.as_ref(), r).await?;
        let id = field(r, "id")?.to_string();
        let runtime = tokio::runtime::Handle::current();
        let task = r.get("issue").map(|n| json!({"repo":r["repo"],"issue":n}));
        lane.remember_log(&id, &job.opts.log_dir)?;
        tokio::task::spawn_blocking(move||{
            let total=job.recipe.steps.len()+usize::from(!job.recipe.steps.iter().any(|s|s.name=="pack"));
            let mut last=Value::Null;
            let mut seq=0;
            let mut progress=|s:&Summary|{
                let n=s.steps.iter().filter(|row|row.status!=crate::build::StepStatus::Running).count();
                let step=s.steps.iter().find(|row|row.status==crate::build::StepStatus::Running);
                let state=json!([n,step.map(|s|&s.name)]);
                if last==state{return}
                last=state;
                let mut fields=vec![json!({"name":"steps","value":n,"total":total})];
                if let Some(step)=step{fields.push(json!({"name":"step","value":step.name}));}
                fields.push(json!({"name":"elapsed_s","value":s.wall_ms/1000,"unit":"s"}));
                if let Some(ms)=usual{fields.push(json!({"name":"usual_s","value":ms/1000,"unit":"s"}));}
                let mut body=json!({"work":{"kind":"build","id":id},"platform":lane.platform(),"fields":fields});
                if let Some(t)=&task{body["task"]=t.clone();}
                let p=Draft::new("evt.builder.progress",body).id(format!("progress-{id}-{seq}"));
                seq+=1;
                if runtime.block_on(h.publish(p)).is_err(){cancel.cancel();}
            };

            lane.execute_job(&job,&cancel,&mut progress)
        }).await?
    }
    pub async fn drained(&self) {
        while !self.active.lock().unwrap().is_empty() {
            self.finished.notified().await;
        }
    }
    pub async fn reconcile_runs(&self, h: Bus) -> Result<()> {
        for name in h.doc_keys(PREFIX).await? {
            let Some(d) = h.doc_get(&name).await? else {
                continue;
            };
            if d.value["host"] != self.lane.cfg.host {
                continue;
            }
            let id = field(&d.value, "id")?;
            if let Some(next) = d.value["replaced"]["by"].as_str()
                && h.doc_get(&key(next)).await?.is_none()
            {
                self.submit(h.clone(), d.value["replacement"].clone())
                    .await?;
            }
            if d.value["status"] == "queued" {
                self.dispatch(h.clone(), id.into());
            } else {
                self.recover(h.as_ref(), id, "builder restarted").await?;
            }
        }
        self.resume_landings(h.as_ref()).await
    }
    async fn recover(&self, h: &dyn Hub, id: &str, why: &str) -> Result<()> {
        let mut d = get(h, id).await?;
        if pending(&d.value) {
            if d.value
                .as_object_mut()
                .unwrap()
                .remove("taking_tree")
                .is_some()
            {
                let lane = self.lane.clone();
                let user = id.to_owned();
                tokio::task::spawn_blocking(move || lane.free_owned(&user)).await??;
            }
            finish(h, d, Some(why)).await
        } else {
            publish(h, &d.value).await
        }
    }
    async fn end(&self, h: &dyn Hub, id: &str) -> Result<Doc> {
        let mut updates = h.doc_watch(&key(id)).await?;
        let d = get(h, id).await?;
        ensure!(d.value["host"] == self.lane.cfg.host, "different builder");
        if !pending(&d.value) {
            ensure!(!judged(&d.value), "already built");
            return Ok(d);
        }
        let cancel = self
            .active
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .context("builder unavailable")?;
        cancel.cancel();
        while let Some(doc) = updates.next().await {
            let d = doc?;
            if !pending(&d.value) {
                ensure!(!judged(&d.value), "already built");
                return Ok(d);
            }
        }
        bail!("builder unavailable")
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

/// One revision arbitrates the decision for a fingerprint. Follow only
/// the work record, even when the statement that led here was reused.
#[cfg(test)]
async fn admit_work(
    h: &dyn Hub,
    r: &Value,
    name: &str,
    cancel: &Cancel,
) -> Result<Option<(Summary, ReuseKind)>> {
    admit_while(h, r, name, cancel, async { Ok(()) }).await
}

async fn admit_while(
    h: &dyn Hub,
    r: &Value,
    name: &str,
    cancel: &Cancel,
    release: impl std::future::Future<Output = Result<()>>,
) -> Result<Option<(Summary, ReuseKind)>> {
    let mut release = Some(release);
    let b = asked_body(&r["asked"]);
    if (b["measurement"] == true || b["cold"] == true) && r["replaces"].is_null() {
        return Ok(None);
    }
    let id = field(r, "id")?;
    let mut attached = None;
    let stopped = Arc::new(tokio::sync::Notify::new());
    let wake = stopped.clone();
    let _hook = cancel.hook(move || wake.notify_one());
    loop {
        ensure!(!cancel.is_cancelled(), "ended");
        let claim = json!({"id":id});
        let write = if let Some(current) = h.doc_get(name).await? {
            let leader = field(&current.value, "id")?;
            if leader == id {
                return Ok(None);
            }
            let mut d = get(h, leader).await?;
            let mut seen = std::collections::BTreeSet::new();
            while let Some(next) = d.value["replaced"]["by"].as_str()
                && next != id
            {
                crate::build::check_build_id(next)?;
                ensure!(seen.insert(next.to_owned()), "invalid replacement chain");
                if let Some(free) = release.take() {
                    free.await?;
                }
                let mut watch = h.doc_watch(&key(next)).await?;
                tokio::select! {
                    v=watch.next()=>d=v.context("replacement disappeared")??,
                    _=stopped.notified()=>bail!("ended")
                }
            }
            if pending(&d.value)
                && (d.value["fingerprint"].is_null() || d.value["fingerprint"] == name)
            {
                if let Some(free) = release.take() {
                    free.await?;
                }
                attached = Some(d.name.clone());
                let mut watch = h.doc_watch(&d.name).await?;
                while pending(&d.value) {
                    tokio::select! {
                        v=watch.next()=>d=v.context("work record disappeared")??,
                        _=stopped.notified()=>bail!("ended")
                    }
                }
                continue;
            }
            if judged(&d.value)
                && d.value["fingerprint"] == name
                && d.value["replaced"].is_null()
                && r["replaces"].is_null()
                && d.value["removed"] != true
            {
                let how = if attached.as_ref() == Some(&d.name) {
                    ReuseKind::Attached
                } else {
                    ReuseKind::Pass
                };
                return Ok(Some((serde_json::from_value(d.value)?, how)));
            }
            h.doc_update(name, claim, current.revision).await
        } else {
            h.doc_create(name, claim).await
        };
        match write {
            Ok(_) => return Ok(None),
            Err(HubError::Conflict { .. }) => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

async fn finish(h: &dyn Hub, mut d: Doc, why: Option<&str>) -> Result<()> {
    if let Some(reason) = why {
        let r = &mut d.value;
        r["status"] = "not-run".into();
        r["reason"] = crate::redact::single_line(reason, 240).into();
        r["ended_at"] = utc_stamp(h.clock().now()).into();
        if matches!(reason, "ended" | "builder restarted") {
            r["not_run_cause"] = "ended".into();
        }
    }
    h.doc_update(&d.name, d.value.clone(), d.revision).await?;
    publish(h, &d.value).await
}

/// v2's publication settlement. An event precedes its note. The immutable
/// publication ids survive a lost ack between either send and the last CAS.
async fn publish(h: &dyn Hub, r: &Value) -> Result<()> {
    if r["published"] == true {
        return Ok(());
    }
    let id = field(r, "id")?;
    let mut body = r.clone();
    let env = &r["asked"]["request"]["env"];
    let mut about: About = serde_json::from_value(env["about"].clone()).unwrap_or_default();
    if let Some(ask) = env["id"].as_str() {
        about.ask = Some(ask.into());
    }
    for k in [
        "asked",
        "published",
        "artifact_source",
        "landing",
        "fingerprint",
        "replaced",
        "replacement",
        "removed",
        "gone",
    ] {
        body.as_object_mut().unwrap().remove(k);
    }
    let event = if judged(r) {
        "evt.builder.built"
    } else {
        "evt.builder.not_run"
    };
    let mut draft = Draft::new(event, body.clone()).id(format!("result-{id}"));
    if about != About::default() {
        draft = draft.about(about.clone());
    }
    h.publish(draft).await?;
    if judged(r)
        && r["test"].is_null()
        && let Some(seat) = r["notify"].as_str()
    {
        h.send_note(
            seat,
            Draft::new("note.build", body)
                .id(format!("build-{id}"))
                .about(about),
        )
        .await?;
    }
    loop {
        let mut latest = get(h, id).await?;
        if latest.value["published"] == true {
            return Ok(());
        }
        latest.value["published"] = true.into();
        match h
            .doc_update(&latest.name, latest.value, latest.revision)
            .await
        {
            Ok(_) => return Ok(()),
            Err(HubError::Conflict { .. }) => continue,
            Err(e) => return Err(e.into()),
        }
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
async fn usual_ms(h: &dyn Hub, r: &Value) -> Result<Option<u64>> {
    let rows = records(h).await?;
    let mut times: Vec<_> = rows
        .iter()
        .filter(|v| {
            v["unit"] == r["unit"]
                && v["repo"] == r["repo"]
                && v["platform"] == r["platform"]
                && v["arch"] == r["arch"]
                && v["recipe_rev"] == r["recipe_rev"]
                && v["status"] == "pass"
                && v["reused"].is_null()
                && v["replaced"].is_null()
                && v["without"].is_null()
        })
        .filter_map(|v| v["wall_ms"].as_u64())
        .collect();
    times.sort_unstable();
    Ok(times.get(times.len() / 2).copied())
}
impl Worker {
    async fn resolve_packages(&self, h: &dyn Hub, job: &mut Prepared, r: &Value) -> Result<()> {
        let list = self
            .lane
            .git(&job.ws.src, &["show", "HEAD:units/release/release.toml"])?;
        let list: Value = toml::from_str(&list)?;
        let rows = records(h).await?;
        let mut packed = Vec::new();
        for release in list["release"].as_array().context("missing release list")? {
            for platform in release["platform"].as_array().into_iter().flatten() {
                let (os, arch) = field(platform, "name")?
                    .split_once('-')
                    .context("bad platform")?;
                let arch = if arch == "arm64" { "aarch64" } else { arch };
                for unit in platform["units"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    if unit == "release" {
                        continue;
                    }
                    ensure!(crate::recipe::name_ok(unit), "invalid release unit");
                    let version = self.lane.git(
                        &job.ws.src,
                        &[
                            "log",
                            "-1",
                            "--format=%H",
                            "HEAD",
                            "--",
                            &format!("units/{unit}"),
                        ],
                    )?;
                    let found = rows
                        .iter()
                        .rev()
                        .find(|v| {
                            v["repo"] == r["repo"]
                                && v["unit"] == unit
                                && v["version"] == version
                                && v["platform"] == os
                                && v["arch"] == arch
                                && v["purpose"] == "artifact"
                                && v["status"] == "pass"
                                && v["without"].is_null()
                                && v["removed"] != true
                                && rows.iter().any(|w| {
                                    w["id"] == work(v)
                                        && w["replaced"].is_null()
                                        && w["removed"] != true
                                })
                        })
                        .context("release input unavailable")?;
                    ensure!(
                        self.lane
                            .cfg
                            .root
                            .join("artifacts")
                            .join(work(found))
                            .is_dir(),
                        "artifact missing"
                    );
                    packed.push(json!({"unit":unit,"version":version,"platform":os,"arch":arch,"build":work(found)}));
                }
            }
        }
        job.packed = Value::Array(packed);
        job.identity.include_packages(&job.packed);
        job.opts
            .env
            .push(("HGL_AI_PACKED".into(), job.packed.to_string()));
        job.opts.env.push((
            "HGL_AI_ARTIFACTS".into(),
            self.lane.cfg.root.join("artifacts").display().to_string(),
        ));
        Ok(())
    }
    async fn read(&self, h: &dyn Hub, m: &Message) -> Result<Reply> {
        let d = get(h, field(&m.body, "id")?).await?;
        let owner = get(h, work(&d.value)).await?;
        ensure!(
            owner.value["host"] == self.lane.cfg.host,
            "different builder"
        );
        self.local_read(h, &m.env.kind, &m.body).await
    }
    async fn local_read(&self, h: &dyn Hub, kind: &str, b: &Value) -> Result<Reply> {
        let d = get(h, field(b, "id")?).await?;
        let leader = get(h, work(&d.value)).await?;
        let id = field(&leader.value, "id")?;
        let step = b["step"].as_str();
        let bytes = b["bytes"].as_str();
        if kind == "req.builder.artifact" {
            ensure!(
                d.value["status"] == "pass" && leader.value["removed"] != true,
                "no artifacts"
            );
            return Ok(Reply::value(crate::log::artifact(
                &self.lane.cfg.root.join("artifacts").join(id),
                &serde_json::from_value(leader.value.clone())?,
                step.context("no path")?,
                bytes,
            )?));
        }
        if leader.value["gone"] == true {
            return Ok(Reply::value(
                json!({"gone":"with-task","task":{"repo":leader.value["repo"],"issue":leader.value["issue"]}}),
            ));
        }
        ensure!(
            !step.is_some_and(|s| s.starts_with("artifacts/")),
            "request an artifact separately"
        );
        let log = self.lane.log_dir(id)?;
        let summary = crate::store::read_status(&log).context("log unavailable")?;
        let data =
            crate::log::read_redacted(&log, &summary, step, bytes).map_err(anyhow::Error::msg)?;
        Ok(Reply::value(json!({"data":STANDARD.encode(data)})))
    }
    async fn again(&self, h: Bus, m: &Message, old: &Value, way: &str) -> Result<Reply> {
        let id = next_id(m, way);
        let mut r = self.initial(h.as_ref(), &id, old["asked"].clone());
        let mut leader = get(h.as_ref(), work(old)).await?;
        if !old["without"].is_null() {
            r["without"] = old["without"].clone();
        }
        match way {
            "fresh" => {
                ensure!(judged(old), "no result to replace");
                r["replaces"] = leader.value["id"].clone();
                if leader.value["replaced"].is_null() {
                    leader.value["replaced"] = json!({"by":id,"override":m.env.id});
                    leader.value["replacement"] = r.clone();
                    h.doc_update(&leader.name, leader.value, leader.revision)
                        .await?;
                } else {
                    ensure!(
                        leader.value["replaced"]["override"] == m.env.id,
                        "already replaced"
                    );
                }
            }
            "without" => {
                ensure!(
                    old["purpose"] == "artifact" && old["without"].is_null(),
                    "requires a complete artifact build"
                );
                let step = field(&m.body, "value")?;
                ensure!(
                    old["steps"]
                        .as_array()
                        .is_some_and(|rows| rows.iter().any(|s| s["name"] == step)),
                    "unknown step"
                );
                r["without"] = step.into();
            }
            _ => ensure!(
                !pending(old) && (!judged(old) || leader.value["replaced"].is_object()),
                "build is still in force"
            ),
        }
        self.submit(h, r).await
    }
    async fn remove(&self, h: &dyn Hub, repo: &str, issue: u64) -> Result<()> {
        let rows = records(h).await?;
        let own = |r: &&Value| {
            r["repo"] == repo && r["issue"] == issue && r["host"] == self.lane.cfg.host
        };
        for r in rows.iter().filter(own).filter(|v| pending(v)) {
            self.end(h, field(r, "id")?).await?;
        }
        let place = format!("{}={repo}={issue}", self.lane.cfg.host);
        self.lane.tree("remove", &[&place], None)?;
        let rows = records(h).await?;
        for r in rows.iter().filter(own) {
            let id = field(r, "id")?;
            let retained = rows
                .iter()
                .any(|v| v["purpose"] == "artifact" && v["status"] == "pass" && work(v) == id);
            let mut d = get(h, id).await?;
            d.value["gone"] = true.into();
            if !retained {
                d.value["removed"] = true.into();
                let path = self.lane.cfg.root.join("artifacts").join(id);
                if path.exists() {
                    std::fs::remove_dir_all(path)?;
                }
            }
            h.doc_update(&d.name, d.value, d.revision).await?;
        }
        Ok(())
    }
}

#[async_trait]
impl Jobs for Worker {
    async fn request(&self, h: Bus, m: &Message) -> Result<Reply> {
        match m.env.kind.as_str() {
            "req.builder.run" => {
                let id = field(&m.body, "id")?;
                let r = self.initial(h.as_ref(), id, json!({"request":m.to_json()}));
                if let Some(tree) = m.body["tree"].as_str() {
                    ensure!(
                        tree.split('=').next() == Some(&self.lane.cfg.host),
                        "foreign builder tree"
                    );
                }
                self.submit(h, r).await
            }
            "req.builder.again" => {
                let doc = get(h.as_ref(), field(&m.body, "id")?).await?;
                self.again(h, m, &doc.value, "again").await
            }
            "req.builder.log" | "req.builder.artifact" => self.read(h.as_ref(), m).await,
            _ => bail!("unknown request"),
        }
    }
    async fn handle(&self, h: Bus, m: &Message) -> Result<()> {
        let b = &m.body;
        if m.env.kind == "evt.lander.landed" {
            let main = field(&b["merge"], "resulting_main")?;
            let repo = m
                .env
                .about
                .as_ref()
                .and_then(|a| a.repo.as_deref())
                .context("no repository")?;
            let mut builds = Vec::new();
            for unit in b["units"].as_array().context("no units")? {
                let name = field(unit, "unit")?;
                for platform in unit["platforms"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    let (os, arch) = platform.split_once('-').context("bad platform")?;
                    let id = next_id(m, &format!("{name}-{platform}"));
                    let body = json!({"repo":repo,"id":id,"unit":name,"head":main,"purpose":"artifact","platform":os,"arch":if arch=="arm64"{"aarch64"}else{arch}});
                    let mut r = self.initial(
                        h.as_ref(),
                        &id,
                        json!({"event":{"kind":m.env.kind,"id":m.env.id,"body":body}}),
                    );
                    r["landing"] = m.place.seq.into();
                    self.submit(h.clone(), r).await?;
                    builds.push(id);
                }
            }
            let pr = m.env.about.as_ref().and_then(|a| a.pr);
            self.record_landing(
                h.as_ref(),
                m.place.seq,
                json!({"repo":repo,"pr":pr,"builds":builds}),
            )
            .await?;
        } else if b["state"] == "applied"
            && matches!(b["action"].as_str(), Some("landed" | "closed"))
        {
            let task = m.env.about.as_ref().context("no task")?;
            let repo = task.repo.as_deref().context("missing repo")?;
            let issue = task.issue.context("no issue")?;
            if b["action"] == "landed"
                && let Some(trigger) = b["trigger"].as_u64().filter(|&seq| seq > 0)
            {
                self.record_landing(
                    h.as_ref(),
                    trigger,
                    json!({"task":{"repo":repo,"issue":issue}}),
                )
                .await?;
            } else {
                self.remove(h.as_ref(), repo, issue).await?;
            }
        }
        Ok(())
    }
    async fn way(&self, h: Bus, m: &Message, ov: &Override) -> Result<Changed> {
        let item = &m.body["item"];
        let mut change = Changed::default();
        match ov.way.as_str() {
            "tree-remove" => {
                ensure!(item["host"] == self.lane.cfg.host, "different host");
                self.remove(
                    h.as_ref(),
                    field(item, "repo")?,
                    item["issue"].as_u64().context("no task")?,
                )
                .await?;
                change.before = Some(item.clone());
                change.after = Some(Value::Null);
            }
            "recipe" => {
                let unit = field(item, "id")?;
                let lane = self.lane.clone();
                let unit = unit.to_owned();
                let name = unit.clone();
                tokio::task::spawn_blocking(move || lane.refresh_recipe(&name)).await??;
                change.after = Some(json!({"unit":unit}));
            }
            way => {
                let id = field(item, "id")?;
                let d = get(h.as_ref(), id).await?;
                change.before = Some(d.value.clone());
                if way == "end" {
                    let ended = self.end(h.as_ref(), id).await?;
                    change.revision = Some(ended.revision.0);
                    change.after = Some(ended.value);
                } else {
                    change.after = self.again(h, m, &d.value, way).await?.value;
                    change.set_aside.push(if way == "fresh" {
                        "reuse".into()
                    } else {
                        field(&m.body, "value")?.into()
                    });
                }
            }
        }
        Ok(change)
    }
}
