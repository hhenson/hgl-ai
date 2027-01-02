//! Windows artifact service. The build document is both queue and outbox.
use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use hgl_ai_kit::{
    About, Check, Ctx, Draft, Hub, HubError, Message, Place, Reply, Service, State, Unit,
    clock::utc_stamp,
    hub::nats::{MAX_DOC_BYTES, MAX_MESSAGE_BYTES},
    testing::player::Contracts,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, watch};

#[cfg(windows)]
#[path = "service/replies.rs"]
mod replies;
#[cfg(unix)]
use crate::service::replies;

type Bus = Arc<dyn Hub>;
const PREFIX: &str = "doc.builder.build.";

fn checkpoint(host: &str) -> String {
    format!("doc.builder.windows.indexed.{host}")
}

/// Called with intake locked and both services stopped. Older releases
/// never write this marker, so the next upgrade must backfill again.
pub(crate) async fn prepare_rollback(h: &dyn Hub, host: &str) -> Result<()> {
    ensure!(h.host() == Some(host), "wrong builder identity");
    let name = checkpoint(host);
    if let Some(doc) = h.doc_get(&name).await? {
        h.doc_delete(&name, doc.revision).await?;
    }
    Ok(())
}

pub trait Backend: Send + Sync + 'static {
    fn build(&self, id: &str, head: &str, repo: &str, unit: &str) -> Result<Value>;
    fn read(&self, row: &Value, path: &str) -> Result<std::fs::File>;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Standby,
    Active,
    Stopping,
}

struct Site {
    host: String,
    repo: String,
    unit: String,
    contracts: Mutex<Contracts>,
    backend: Arc<dyn Backend>,
    phase: watch::Sender<Phase>,
    stalled: watch::Sender<bool>,
}
struct Intake {
    site: Arc<Site>,
    queue: mpsc::UnboundedSender<String>,
    replies: replies::Replies,
    packs: crate::pieces::Recent<Value>,
    waits: crate::waits::Live,
    // Cleanup follows the lifetime of published reads, including drain.
    _serving: watch::Sender<()>,
}

impl Drop for Intake {
    fn drop(&mut self) {
        self.site.phase.send_replace(Phase::Stopping);
    }
}

pub struct Worker {
    hub: Bus,
    site: Arc<Site>,
    queue: mpsc::UnboundedReceiver<String>,
    waits: crate::waits::Live,
}

fn field<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key].as_str().context("missing field")
}

/// Register health and published reads before waiting for builder.lock.
/// Only the holder starts the worker, which opens admission after recovery.
pub async fn start(
    hub: Bus,
    host: &str,
    repo: &str,
    unit: &str,
    backend: impl Backend,
    boot: hgl_ai_kit::Time,
    waits: crate::waits::Live,
) -> Result<(hgl_ai_kit::Running, Worker)> {
    ensure!(hub.host() == Some(host), "wrong builder identity");
    let (tx, rx) = mpsc::unbounded_channel();
    let (serving, mut closed) = watch::channel(());
    let site = Arc::new(Site {
        host: host.into(),
        repo: repo.into(),
        unit: unit.into(),
        backend: Arc::new(backend),
        contracts: Mutex::new(Contracts::built().map_err(anyhow::Error::msg)?),
        phase: watch::Sender::new(Phase::Standby),
        stalled: watch::Sender::new(false),
    });
    let clock = hub.clock();
    let live = waits.clone();
    let mut stopped = closed.clone();
    tokio::spawn(async move {
        tokio::select! {
            _ = stopped.changed() => {},
            () = crate::waits::follow_waits(clock.as_ref(), &live) => {},
        }
    });
    let replies = replies::Replies::new(waits.clone(), async move {
        let _ = closed.changed().await;
    });
    let intake = Intake {
        site: site.clone(),
        queue: tx,
        _serving: serving,
        replies,
        packs: Default::default(),
        waits: waits.clone(),
    };
    let running = Service::new("builder", env!("CARGO_PKG_VERSION"), hub.clone())
        .boot(boot, Some(host))
        .read_only(&["log", "artifact"])
        // It runs one configured artifact target. Shared work is for the other builders,
        // in standby and drain too (hgl-ai#6346).
        .addressed_only()
        .start(intake)
        .await?;
    Ok((
        running,
        Worker {
            hub,
            site,
            queue: rx,
            waits,
        },
    ))
}

impl Site {
    fn pending(&self) -> String {
        format!("doc.builder.windows.pending.{}.", self.host)
    }

    async fn index(&self, h: &dyn Hub, id: &str) -> Result<()> {
        let name = format!("{}{id}", self.pending());
        match h.doc_create(&name, json!({})).await {
            Ok(_) | Err(HubError::Conflict { .. }) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    async fn retire(&self, h: &dyn Hub, id: &str) -> Result<()> {
        let name = format!("{}{id}", self.pending());
        if let Some(doc) = h.doc_get(&name).await? {
            h.doc_delete(&name, doc.revision).await?;
        }
        Ok(())
    }

    fn activate(&self) {
        self.phase.send_if_modified(|phase| {
            if *phase != Phase::Standby {
                return false;
            }
            *phase = Phase::Active;
            true
        });
    }

    fn contract(&self, m: &Message) -> Result<()> {
        let name = match m.env.kind.as_str() {
            "req.builder.run" => "req.builder.run.v2",
            "req.builder.log" => "req.builder.log.v1",
            "req.builder.artifact" => "req.builder.artifact.v1",
            _ => anyhow::bail!("unsupported Windows request"),
        };
        ensure!(
            self.contracts
                .lock()
                .unwrap()
                .check(name, &m.to_json())
                .is_empty(),
            "invalid request"
        );
        crate::build::check_build_id(field(&m.body, "id")?)?;
        Ok(())
    }

    fn run_request(&self, m: &Message) -> Result<()> {
        self.contract(m)?;
        ensure!(m.env.kind == "req.builder.run", "missing operator request");
        crate::request::check(m)?;
        let b = &m.body;
        ensure!(
            b["purpose"] == "artifact"
                && b["repo"] == self.repo
                && b["unit"] == self.unit
                && self.unit != "release"
                && b["platform"] == "windows"
                && b["arch"] == "x86_64"
                && b["host"].as_str().is_none_or(|host| host == self.host)
                && m.env.host.as_ref().is_none_or(|host| host == &self.host)
                && b["steps"].is_null()
                && b["tree"].is_null()
                && b["base"].is_null(),
            "expected a Windows x64 artifact build for the configured non-release unit"
        );
        Ok(())
    }

    fn verify(&self, key: &str, row: &Value) -> Result<()> {
        let request = Message::decode(
            &serde_json::to_vec(&row["asked"]["request"])?,
            Place::new("requests", 0),
        )
        .map_err(anyhow::Error::msg)?;
        self.run_request(&request)?;
        let id = field(row, "id")?;
        ensure!(
            key == format!("{PREFIX}{id}")
                && row["host"] == self.host
                && ["id", "head", "repo", "unit", "purpose", "platform", "arch"]
                    .iter()
                    .all(|k| row[*k] == request.body[*k]),
            "build differs from operator request"
        );
        Ok(())
    }
}

fn transient(e: &anyhow::Error) -> bool {
    matches!(
        e.downcast_ref::<HubError>(),
        Some(HubError::Unreachable { .. } | HubError::Conflict { .. })
    )
}

#[async_trait]
impl Unit for Intake {
    async fn checks(&self, _: &Ctx) -> Vec<Check> {
        if *self.site.stalled.borrow() {
            vec![Check::warn(
                "Windows recovery",
                "pending work stalled",
                "check the hub",
            )]
        } else if self.admitting() {
            vec![Check::ok("Windows artifact builder", &self.site.host)]
        } else {
            vec![Check::ok(
                "standby",
                "serving published results until takeover",
            )]
        }
    }

    async fn request(&self, _: &Ctx, m: &Message) -> Reply {
        match self.site.contract(m) {
            Err(e) => Reply::refused(e.to_string()),
            Ok(()) => Reply::accepted(), // Do the work where a hub fault can defer delivery.
        }
    }

    async fn answer_or_later(
        &self,
        ctx: &Ctx,
        m: &Message,
        reply: Reply,
    ) -> hgl_ai_kit::hub::Result<bool> {
        let h = &ctx.hub;
        let reply = if reply.state == State::Accepted
            && matches!(
                m.env.kind.as_str(),
                "req.builder.run" | "req.builder.log" | "req.builder.artifact"
            ) {
            if m.env.kind == "req.builder.run" && !self.admitting() {
                return Ok(false);
            }
            match self.dispatch(h, m).await {
                Ok(value) => value,
                Err(e) if transient(&e) || e.is::<mpsc::error::SendError<String>>() => {
                    return Ok(false);
                }
                Err(e) => Reply::refused(e.to_string()),
            }
        } else {
            reply
        };
        match self.replies.answer(h, m, reply).await {
            Err(HubError::Unreachable { .. }) => Ok(false),
            other => other.map(|()| true),
        }
    }
}

impl Intake {
    fn admitting(&self) -> bool {
        *self.site.phase.borrow() == Phase::Active && !self.queue.is_closed()
    }

    async fn dispatch(&self, h: &Bus, m: &Message) -> Result<Reply> {
        let kind = m.env.kind.as_str();
        let b = &m.body;
        let id = field(b, "id")?;
        let key = format!("{PREFIX}{id}");
        if kind != "req.builder.run" {
            let artifact = kind == "req.builder.artifact";
            if artifact && let Some(gone) = self.replies.taken(h.as_ref(), m) {
                return Ok(gone);
            }
            let row = match self
                .packs
                .get(id, self.waits.get().artifact_cache)
                .filter(|_| artifact)
            {
                Some(row) => row,
                None => {
                    let doc = h.doc_get(&key).await?.context("unknown build")?;
                    self.site.verify(&key, &doc.value)?;
                    let row = Arc::new(doc.value);
                    if artifact && row["status"] == "pass" {
                        self.packs
                            .put(id, row.clone(), self.waits.get().artifact_cache);
                    }
                    row
                }
            };
            let steps = row["steps"].as_array().context("no steps")?;
            let mut verify_inventory = false;
            let path = if artifact {
                let path = field(b, "step")?;
                let any_cut = crate::build::check_artifacts_total(&row["steps"])?;
                let rel = path
                    .strip_prefix("artifacts/")
                    .context("unknown artifact")?;
                ensure!(
                    row["status"] == "pass"
                        && !path.contains(['\n', '\r'])
                        && rel.split('/').all(|s| !matches!(s, "" | "." | "..")),
                    "unknown artifact"
                );
                let listed = steps.iter().any(|s| {
                    s["status"] == "pass"
                        && s["artifacts"]
                            .as_array()
                            .is_some_and(|a| a.iter().any(|v| v == path))
                });
                if path != crate::build::ARTIFACT_INVENTORY && !listed {
                    ensure!(any_cut, "unknown artifact");
                    verify_inventory = true;
                }
                path
            } else {
                ensure!(m.env.sender == "operator", "operator log only");
                let selected = match b["step"].as_str() {
                    Some(name) => steps.iter().find(|s| s["name"] == name),
                    None => steps
                        .iter()
                        .find(|s| s["status"] != "pass")
                        .or_else(|| steps.last()),
                };
                field(selected.context("unknown step")?, "log")?
            };
            let backend = self.site.backend.clone();
            let path = path.to_owned();
            let bytes = b["bytes"].as_str().map(str::to_owned);
            let value = tokio::task::spawn_blocking(move || {
                if verify_inventory {
                    use std::io::Read;
                    const MAX_INV: u64 = 64 << 20;
                    let inv = backend
                        .read(&row, crate::build::ARTIFACT_INVENTORY)
                        .context("artifact inventory unavailable")?;
                    let mut raw = Vec::new();
                    inv.take(MAX_INV + 1).read_to_end(&mut raw)?;
                    ensure!(raw.len() as u64 <= MAX_INV, "artifact inventory too large");
                    let text = String::from_utf8(raw).context("invalid artifact inventory")?;
                    ensure!(text.lines().any(|line| line == path), "unknown artifact");
                }
                let file = backend.read(&row, &path).context("output unavailable")?;
                crate::pieces::reply(
                    file,
                    bytes.as_deref(),
                    artifact.then_some(0o755),
                    crate::pieces::MAX,
                )
            })
            .await??;
            return Ok(Reply::value(value));
        }
        self.site.run_request(m)?;
        let asked = json!({"request":m.to_json()});
        let row = json!({"v":1,"id":id,"repo":self.site.repo,"unit":self.site.unit,"purpose":"artifact",
            "host":self.site.host,"platform":"windows","arch":"x86_64","executor":"local",
            "head":b["head"],"started_at":utc_stamp(h.clock().now()),"status":"queued",
            "steps":[],"log_dir":"","asked":asked,"windows_pending":true});
        // Reserve the exact durable fallback, including its event envelope.
        let mut fallback = row.clone();
        bound_inventory(h.as_ref(), &mut fallback)?;
        // Index first. An interrupted create either left a durable build,
        // or the unacknowledged request will be delivered again.
        self.site.index(h.as_ref(), id).await?;
        let pending = match h.doc_create(&key, row).await {
            Ok(_) => true,
            Err(e @ (HubError::Conflict { .. } | HubError::Unreachable { .. })) => {
                let Some(doc) = h.doc_get(&key).await? else {
                    return Err(e.into());
                };
                if doc.value["windows_pending"] != true || doc.value["host"] != self.site.host {
                    self.site.retire(h.as_ref(), id).await?;
                }
                self.site.verify(&key, &doc.value)?;
                ensure!(
                    crate::request::same_ask(&doc.value["asked"], &asked),
                    "build ID in use"
                );
                doc.value["windows_pending"] == true
            }
            Err(e) => return Err(e.into()),
        };
        if pending {
            // A closed queue leaves this ask for redelivery to the new owner.
            self.queue.send(key)?;
        }
        Ok(Reply {
            value: Some(json!({"id":id})),
            ..Reply::accepted()
        })
    }
}

/// What the backend left of a build.
enum Completed {
    Result(Value),
    /// The build ended, but its result is too large to read for the hub.
    TooLarge,
}

fn event(row: &Value) -> Draft {
    let mut body = row.clone();
    let fields = body.as_object_mut().unwrap();
    fields.remove("asked");
    fields.remove("windows_pending");
    let event = if row["status"] == "not-run" {
        Draft::new("evt.builder.not_run", body)
    } else {
        Draft::new("evt.builder.built", body).v(2)
    };
    event
        .id(format!("built-{}", row["id"].as_str().unwrap()))
        .about(About {
            repo: row["repo"].as_str().map(str::to_owned),
            head: row["head"].as_str().map(str::to_owned),
            ..Default::default()
        })
}

fn fits(h: &dyn Hub, row: &Value) -> Result<bool> {
    if serde_json::to_vec(row)?.len() > MAX_DOC_BYTES {
        return Ok(false);
    }
    let (env, body) = event(row).stamp(h.identity(), h.clock().as_ref());
    Ok(serde_json::to_vec(&json!({"env":env,"body":body}))?.len() <= MAX_MESSAGE_BYTES)
}

fn result(h: &dyn Hub, row: &Value, local: &Value) -> Result<Value> {
    let mut out = row.clone();
    out["ended_at"] = utc_stamp(h.clock().now()).into();
    out["status"] = "not-run".into();
    let valid = local["id"] == row["id"]
        && local["head"] == row["head"]
        && local["verified"] == true
        && local["recipe"]["repo"] == row["repo"]
        && local["recipe"]["unit"] == row["unit"]
        && local["recipe"]["rev"].is_u64()
        && local["version"]
            .as_str()
            .is_some_and(|v| crate::check_head(v).is_ok())
        && local["steps"].as_array().is_some_and(|steps| {
            steps.iter().enumerate().all(|(i, s)| {
                s["log"] == format!("step-{i}.log")
                    && s["name"].as_str().is_some_and(crate::recipe::name_ok)
                    && matches!(s["status"].as_str(), Some("pass" | "fail"))
                    && s["artifacts"].is_array()
            })
        });
    if valid && matches!(local["status"].as_str(), Some("pass" | "fail" | "not-run")) {
        out["steps"] = local["steps"].clone();
        out["recipe_rev"] = local["recipe"]["rev"].clone();
        out["base_sha"] = row["head"].clone();
        out["version"] = local["version"].clone();
        out["status"] = local["status"].clone();
        if out["status"] == "pass" {
            if out["steps"].as_array().unwrap().iter().any(|step| {
                step["name"] == "pack"
                    && step["status"] == "pass"
                    && step["artifacts"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|v| v == "artifacts/pack/tests.toml")
            }) {
                out["test"] = json!({"release":true});
            } else {
                out["status"] = "not-run".into();
                out["reason"] = "missing artifacts/pack/tests.toml".into();
            }
        }
        bound_step_artifacts(&mut out["steps"], crate::build::DEFAULT_ARTIFACTS_LISTED);
    }
    if out["status"] == "not-run" && out["reason"].is_null() {
        let cause = local["reason"]
            .as_str()
            .filter(|s| {
                !s.trim().is_empty()
                    && local["id"] == row["id"]
                    && local["head"] == row["head"]
                    && local["verified"] == true
            })
            .unwrap_or("Windows build interrupted or unavailable");
        out["reason"] = crate::build::not_run_reason(cause).into();
    }
    if !fits(h, &out)? {
        bound_inventory(h, &mut out)?;
    }
    Ok(out)
}

fn bound_step_artifacts(steps: &mut Value, limit: usize) {
    if limit == 0 || limit == usize::MAX {
        return;
    }
    for step in steps.as_array_mut().into_iter().flatten() {
        let Some(obj) = step.as_object_mut() else {
            continue;
        };
        let Some(list) = obj.get_mut("artifacts").and_then(Value::as_array_mut) else {
            continue;
        };
        let total = list.len();
        if total > limit {
            list.truncate(limit);
            obj.insert("artifacts_total".into(), json!(total));
        }
    }
}

fn bound_inventory(h: &dyn Hub, row: &mut Value) -> Result<()> {
    row["steps"] = json!([]);
    row["status"] = "not-run".into();
    row["reason"] = "Windows build inventory exceeds hub limits".into();
    row["ended_at"] = utc_stamp(h.clock().now()).into();
    for field in ["test", "recipe_rev", "base_sha", "version"] {
        row.as_object_mut().unwrap().remove(field);
    }
    ensure!(fits(h, row)?, "no room for bounded outcome");
    Ok(())
}

impl Worker {
    /// A stop wins a simultaneous lock grant. Once active, hold builder.lock
    /// through the last publication and shutdown of the hub readers.
    pub(crate) async fn serve<L>(
        self,
        mut service: hgl_ai_kit::Running,
        lock: impl Future<Output = Result<L>>,
        stop: impl Future<Output = ()>,
        progress: impl Fn(),
    ) -> Result<()> {
        tokio::pin!(stop);
        let _lead = tokio::select! {
            biased;
            () = &mut stop => return Ok(service.stop().await?),
            _ = service.wait(|_| false) => return Ok(service.join().await?),
            held = lock => held?,
        };
        // Stop may have arrived between the first poll and the lock grant.
        if futures::poll!(&mut stop).is_ready() {
            return Ok(service.stop().await?);
        }
        let drain = self.handover();
        let mut jobs = tokio::spawn(self.run());
        tokio::select! {
            () = &mut stop => (),
            _ = service.wait(|_| false) => (),
            result = &mut jobs => {
                service.stop().await?;
                return result?;
            }
        }
        drain();
        progress();
        let result = jobs.await?;
        progress();
        service.stop().await?;
        result
    }

    /// Open admission, as [`Self::run`] does after its recovery.
    #[cfg(all(test, unix))]
    pub(crate) fn activate(&self) {
        self.site.activate();
    }

    pub fn handover(&self) -> impl FnOnce() + use<> {
        let site = self.site.clone();
        move || {
            site.phase.send_replace(Phase::Stopping);
        }
    }

    async fn pause(&self) {
        let mut phase = self.site.phase.subscribe();
        let clock = self.hub.clock();
        tokio::select! {
            _=phase.wait_for(|v| *v == Phase::Stopping)=>{},
            ()=self.waits.pause(clock.as_ref(),|w|w.result_retry)=>{},
        }
    }

    // Only the lock holder backfills. Publish the checkpoint after every
    // local pending row is indexed, so an interrupted scan can start over.
    async fn recovery(&self) -> Result<Vec<String>> {
        let h = self.hub.as_ref();
        let ready = checkpoint(&self.site.host);
        if h.doc_get(&ready).await?.is_none() {
            let rows = h.doc_hold(PREFIX).await?.newest().await?;
            for (key, doc) in rows.iter() {
                if *self.site.phase.borrow() == Phase::Stopping {
                    return Ok(Vec::new());
                }
                if doc.value["windows_pending"] == true
                    && doc.value["host"] == self.site.host
                    && let Some(id) = key.strip_prefix(PREFIX)
                {
                    self.site.index(h, id).await?;
                }
            }
            h.doc_create(&ready, json!({})).await?;
        }
        let prefix = self.site.pending();
        let pending = h.doc_hold(&prefix).await?.newest().await?;
        let mut keys = Vec::new();
        for (name, doc) in pending.iter() {
            if *self.site.phase.borrow() == Phase::Stopping {
                break;
            }
            let Some(id) = name.strip_prefix(&prefix) else {
                continue;
            };
            let key = format!("{PREFIX}{id}");
            // Remove reservations without a build before opening admission.
            if h.doc_get(&key).await?.is_none() {
                h.doc_delete(name, doc.revision).await?;
            } else {
                keys.push(key);
            }
        }
        Ok(keys)
    }

    pub async fn run(mut self) -> Result<()> {
        let mut phase = self.site.phase.subscribe();
        let keys = loop {
            if *phase.borrow() == Phase::Stopping {
                return Ok(());
            }
            match self.recovery().await {
                Ok(keys) => break keys,
                Err(e) if transient(&e) => {
                    self.site.stalled.send_replace(true);
                    self.pause().await;
                }
                Err(e) => return Err(e),
            }
        };
        self.site.stalled.send_replace(false);
        self.site.activate();
        let mut keys = keys.into_iter();
        loop {
            if *phase.borrow() == Phase::Stopping {
                break;
            }
            let key = match keys.next() {
                Some(key) => key,
                None => tokio::select! {
                    biased;
                    _=phase.wait_for(|v| *v == Phase::Stopping)=>break,
                    key=self.queue.recv()=>match key {Some(key)=>key,None=>break},
                },
            };
            let mut completed = None;
            loop {
                let result = self.finish(&key, &mut completed).await;
                self.site
                    .stalled
                    .send_replace(result.as_ref().is_err_and(transient));
                match result {
                    Ok(()) => break,
                    Err(e) if transient(&e) => {
                        if *phase.borrow() == Phase::Stopping {
                            break;
                        }
                        self.pause().await;
                    }
                    Err(e) => {
                        tracing::warn!(%key,%e,"invalid Windows build record");
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    async fn finish(&self, key: &str, completed: &mut Option<Completed>) -> Result<()> {
        let h = &self.hub;
        let id = key.strip_prefix(PREFIX).context("bad build key")?;
        let Some(doc) = h.doc_get(key).await? else {
            return self.site.retire(h.as_ref(), id).await;
        };
        let mut row = doc.value;
        if row["windows_pending"] != true || row["host"] != self.site.host {
            return self.site.retire(h.as_ref(), id).await;
        }
        self.site.verify(key, &row)?;
        let mut rev = doc.revision;
        if row["status"] == "queued" {
            if *self.site.phase.borrow() == Phase::Stopping {
                return Ok(());
            }
            row["status"] = "running".into();
            rev = h.doc_update(key, row.clone(), rev).await?;
        }
        if row["status"] == "running" {
            if completed.is_none() {
                if *self.site.phase.borrow() == Phase::Stopping {
                    return Ok(());
                }
                let site = self.site.clone();
                let (id, head) = (
                    field(&row, "id")?.to_owned(),
                    field(&row, "head")?.to_owned(),
                );
                let built = tokio::task::spawn_blocking(move || {
                    site.backend.build(&id, &head, &site.repo, &site.unit)
                })
                .await?;
                *completed = Some(match built {
                    Ok(local) => Completed::Result(local),
                    Err(e) if e.is::<crate::pieces::ManifestTooLarge>() => Completed::TooLarge,
                    // The error can name local paths, so the hub is not told it.
                    Err(_) => Completed::Result(Value::Null),
                });
            }
            match completed.as_ref().unwrap() {
                Completed::Result(local) => row = result(h.as_ref(), &row, local)?,
                Completed::TooLarge => bound_inventory(h.as_ref(), &mut row)?,
            }
            rev = h.doc_update(key, row.clone(), rev).await?;
        } else if !fits(h.as_ref(), &row)? {
            // Older owners could commit the document yet fail the smaller event limit.
            bound_inventory(h.as_ref(), &mut row)?;
            rev = h.doc_update(key, row.clone(), rev).await?;
        }
        ensure!(
            matches!(row["status"].as_str(), Some("pass" | "fail" | "not-run")),
            "invalid pending phase"
        );
        h.publish(event(&row)).await?;
        row.as_object_mut().unwrap().remove("windows_pending");
        h.doc_update(key, row, rev).await?;
        self.site.retire(h.as_ref(), id).await
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use base64::{Engine, engine::general_purpose::STANDARD};
    use hgl_ai_kit::{Answer, hub::memory::MemoryHub};
    use std::{
        fs,
        path::PathBuf,
        sync::atomic::{AtomicUsize, Ordering},
    };
    pub(crate) const HOST: &str = "test-a";
    const ID: &str = "20261218-171920-5d1a08";
    pub(crate) const TESTS: &str = "artifacts/pack/tests.toml";

    #[derive(Clone)]
    pub(crate) struct Fixture(pub PathBuf, pub Arc<AtomicUsize>);
    impl Fixture {
        pub(crate) async fn open(&self, h: &Bus) -> (hgl_ai_kit::Running, Worker) {
            let file = self.0.join("host.toml");
            let waits = if file.is_file() {
                crate::waits::Live::of(file)
            } else {
                crate::waits::Live::default()
            };
            start(
                h.clone(),
                HOST,
                "demo",
                "sample",
                self.clone(),
                h.clock().now(),
                waits,
            )
            .await
            .unwrap()
        }
    }
    impl Backend for Fixture {
        fn build(&self, id: &str, head: &str, _: &str, _: &str) -> Result<Value> {
            self.1.fetch_add(1, Ordering::SeqCst);
            Ok(
                json!({"id":id,"head":head,"verified":true,"version":head,"status":"pass",
                "recipe":{"repo":"demo","unit":"sample","rev":13},
                "steps":[{"name":"pack","status":"pass","log":"step-0.log","artifacts":[TESTS]}],
                "artifacts":[TESTS]}),
            )
        }
        fn read(&self, _: &Value, path: &str) -> Result<fs::File> {
            assert!(matches!(path, TESTS | "step-0.log"));
            Ok(fs::File::open(self.0.join(path))?)
        }
    }

    async fn ask(h: &dyn Hub, kind: &str, body: Value) -> Reply {
        let v = if kind == "run" { 2 } else { 1 };
        let draft = Draft::new(format!("req.builder.{kind}"), body)
            .host(HOST)
            .v(v);
        let until = h.clock().now() + chrono::Duration::minutes(1);
        let Answer::Reply(m) = h.request(draft, until).await.unwrap() else {
            panic!("no {kind} reply")
        };
        Reply::of(&m.body).unwrap().1
    }

    #[tokio::test(start_paused = true)]
    async fn rollback_then_upgrade_recovers_an_unindexed_artifact_once() {
        let (bus, _, h) = hub();
        let operator = bus.connect("operator");
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("artifacts/pack")).unwrap();
        fs::write(dir.path().join(TESTS), vec![42; 65537]).unwrap();
        fs::write(dir.path().join("step-0.log"), "hello").unwrap();
        let backend = Fixture(dir.path().into(), Default::default());
        let (service, current) = backend.open(&h).await;
        assert!(current.recovery().await.unwrap().is_empty());
        service.stop().await.unwrap();
        drop(current);
        let marker = checkpoint(HOST);
        assert!(h.doc_get(&marker).await.unwrap().is_some());
        prepare_rollback(h.as_ref(), HOST).await.unwrap();
        assert!(h.doc_get(&marker).await.unwrap().is_none());
        // The older service has no recovery checkpoint.
        let (service, worker) = backend.open(&h).await;
        let body = request(ID);
        assert_eq!(ask(&operator, "health", json!({})).await.state, State::Done);
        worker.site.activate();
        let accepted = ask(&operator, "run", body.clone()).await;
        assert_eq!(accepted.state, State::Accepted, "{accepted:?}");
        service.stop().await.unwrap();
        // Simulate a previous release with no index and a reservation
        // interrupted before it created its build.
        let prefix = worker.site.pending();
        worker.site.retire(h.as_ref(), ID).await.unwrap();
        worker
            .site
            .index(h.as_ref(), "20261218-171920-5d1a09")
            .await
            .unwrap();
        drop(worker);
        let (service, worker) = backend.open(&h).await;
        let task = tokio::spawn(worker.run());
        bus.until(|m| m.stored().iter().any(|s| s.subject == "evt.builder.built"))
            .await;
        let event = bus
            .stored()
            .into_iter()
            .find(|s| s.subject == "evt.builder.built")
            .unwrap()
            .decode()
            .unwrap();
        let row = h
            .doc_get(&format!("{PREFIX}{ID}"))
            .await
            .unwrap()
            .unwrap()
            .value;
        let mut contracts = Contracts::built().unwrap();
        for (name, v) in [
            ("evt.builder.built.v2", event.to_json()),
            ("doc.builder.build.v2", row),
        ] {
            let problems = contracts.check(name, &v);
            assert!(problems.is_empty(), "{name}: {problems:?}");
            assert_eq!(v.get("body").unwrap_or(&v)["test"]["release"], true);
        }
        assert_eq!(
            ask(&operator, "run", body.clone()).await.state,
            State::Accepted
        );
        let mut other = body;
        other["head"] = "b".repeat(40).into();
        assert_eq!(ask(&operator, "run", other).await.state, State::Refused);
        let read = |step| {
            ask(
                &operator,
                "artifact",
                json!({"id":ID,"step":step,"bytes":"0-99999"}),
            )
        };
        let value = read(TESTS).await.value.unwrap();
        assert_eq!(value["size"], 65537);
        assert_eq!(
            STANDARD.decode(value["data"].as_str().unwrap()).unwrap(),
            vec![42; 65536]
        );
        assert_eq!(read("artifacts/pack/other").await.state, State::Refused);
        assert_eq!(
            ask(&operator, "log", json!({"id":ID,"bytes":"1-3"}))
                .await
                .value
                .unwrap()["data"],
            STANDARD.encode("el")
        );
        // The next piece needs no record.
        let name = format!("{PREFIX}{ID}");
        let doc = h.doc_get(&name).await.unwrap().unwrap();
        h.doc_delete(&name, doc.revision).await.unwrap();
        assert_eq!(read(TESTS).await.value.unwrap()["size"], 65537);
        assert_eq!(read("artifacts/pack/other").await.state, State::Refused);
        service.stop().await.unwrap();
        task.await.unwrap().unwrap();
        assert_eq!(backend.1.load(Ordering::SeqCst), 1);
        assert!(h.doc_keys(&prefix).await.unwrap().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn health_reports_a_stalled_recovery() {
        use crate::service::{Fault, Faulty};
        let (bus, _, h) = hub();
        let dir = tempfile::tempdir().unwrap();
        let backend = Fixture(dir.path().into(), Default::default());
        let faulty = Faulty::at(&h, "hold", PREFIX, Fault::Away, 1);
        let (service, worker) = backend.open(&faulty).await;
        let mut stalled = worker.site.stalled.subscribe();
        let task = tokio::spawn(worker.run());
        stalled.wait_for(|v| *v).await.unwrap();
        let health = ask(&bus.connect("operator"), "health", json!({})).await;
        assert!(
            health
                .value
                .unwrap()
                .to_string()
                .contains("pending work stalled")
        );
        service.stop().await.unwrap();
        task.await.unwrap().unwrap();
    }

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn only_the_first_recovery_reads_unrelated_builds() {
        use crate::service::{Fault, Faulty};
        let (_, _, h) = hub();
        let dir = tempfile::tempdir().unwrap();
        let backend = Fixture(dir.path().into(), Default::default());
        let other = format!("{PREFIX}{ID}");
        h.doc_create(&other, json!({"host":"other","status":"pass"}))
            .await
            .unwrap();
        let reads = Arc::new(AtomicUsize::new(0));
        for _ in 0..2 {
            let count = reads.clone();
            let h = Faulty::picked(&h, move |call, name, _| {
                if matches!(call, "keys" | "hold") && name == PREFIX {
                    count.fetch_add(1, Ordering::SeqCst);
                }
                Fault::No
            });
            let (service, worker) = backend.open(&h).await;
            let mut phase = worker.site.phase.subscribe();
            let task = tokio::spawn(worker.run());
            phase.wait_for(|p| *p == Phase::Active).await.unwrap();
            service.stop().await.unwrap();
            task.await.unwrap().unwrap();
        }
        assert_eq!(reads.load(Ordering::SeqCst), 1);
    }

    fn hub() -> (MemoryHub, hgl_ai_kit::ScriptedClock, Bus) {
        let (bus, clock) = MemoryHub::scripted();
        bus.rights(&toml::from_str(include_str!("../../../contracts/common/hub.toml")).unwrap());
        bus.rights(&toml::from_str(include_str!("../../../contracts/builder/hub.toml")).unwrap());
        let h: Bus = Arc::new(bus.connect("builder.test-a"));
        (bus, clock, h)
    }

    fn request(id: &str) -> Value {
        json!({"id":id,"head":"a".repeat(40),"repo":"demo","unit":"sample",
            "purpose":"artifact","platform":"windows","arch":"x86_64"})
    }

    async fn chunk(h: &dyn Hub, id: &str, range: &str, taken: Option<&str>) -> Value {
        let mut body = json!({"id":ID,"step":TESTS,"bytes":range});
        if let Some(previous) = taken {
            body["taken"] = previous.into();
        }
        let draft = Draft::new("req.builder.artifact", body).host(HOST).id(id);
        let Answer::Reply(m) = h
            .request(draft, h.clock().now() + chrono::Duration::minutes(1))
            .await
            .unwrap()
        else {
            panic!("no chunk")
        };
        let reply = Reply::of(&m.body).unwrap().1;
        assert_eq!(reply.state, State::Done, "{reply:?}");
        reply.value.unwrap()
    }

    fn kept(bus: &MemoryHub) -> Vec<String> {
        let last: std::collections::BTreeMap<_, _> = bus
            .replies()
            .into_iter()
            .map(|(_, m)| Reply::of(&m.body).unwrap())
            .collect();
        last.into_iter()
            .filter_map(|(id, reply)| reply.value?.get("size").is_some().then_some(id))
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn standby_stop_precedes_takeover() {
        let (bus, _, h) = hub();
        let dir = tempfile::tempdir().unwrap();
        let backend = Fixture(dir.path().into(), Default::default());
        let (service, worker) = backend.open(&h).await;
        let stop = tokio::sync::Notify::new();
        let grant = tokio::sync::Notify::new();
        let lock = async {
            grant.notified().await;
            anyhow::bail!("stopped standby tried to take the lock")
        };
        let serving = worker.serve::<()>(service, lock, stop.notified(), || {});
        tokio::pin!(serving);
        assert!(futures::poll!(&mut serving).is_pending());
        let operator = bus.connect("operator");
        let health = ask(&operator, "health", json!({})).await;
        assert!(health.value.unwrap().to_string().contains("standby"));
        stop.notify_one();
        grant.notify_one();
        serving.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn stop_during_lock_grant_exits_as_standby() {
        let (_, _, h) = hub();
        let dir = tempfile::tempdir().unwrap();
        let backend = Fixture(dir.path().into(), Default::default());
        let (service, worker) = backend.open(&h).await;
        let stop = tokio::sync::Notify::new();
        let lock = tokio::sync::Mutex::new(());
        let grant = async {
            let guard = lock.lock().await;
            stop.notify_one();
            Ok(guard)
        };
        let checkpoints = std::cell::Cell::new(0);
        worker
            .serve(service, grant, stop.notified(), || {
                checkpoints.set(checkpoints.get() + 1);
            })
            .await
            .unwrap();
        assert_eq!(checkpoints.get(), 0);
        assert!(lock.try_lock().is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn stop_holds_leadership_until_the_last_result() {
        let (bus, _, h) = hub();
        let dir = tempfile::tempdir().unwrap();
        let backend = Fixture(dir.path().into(), Default::default());
        let (service, worker) = backend.open(&h).await;
        let mut phase = worker.site.phase.subscribe();
        let stop = tokio::sync::Notify::new();
        let lock = tokio::sync::Mutex::new(());
        let checkpoints = std::cell::Cell::new(0);
        let serving = worker.serve(
            service,
            async { Ok(lock.lock().await) },
            stop.notified(),
            || {
                checkpoints.set(checkpoints.get() + 1);
            },
        );
        let blocked = bus.gate("publish:evt.builder.built");
        let (result, ()) = tokio::join!(serving, async {
            phase.wait_for(|p| *p == Phase::Active).await.unwrap();
            let operator = bus.connect("operator");
            assert_eq!(
                ask(&operator, "run", request(ID)).await.state,
                State::Accepted
            );
            blocked.reached().await;
            stop.notify_one();
            phase.wait_for(|p| *p == Phase::Stopping).await.unwrap();
            assert!(lock.try_lock().is_err());
            assert_eq!(checkpoints.get(), 1);
            blocked.open();
        });
        result.unwrap();
        assert_eq!(checkpoints.get(), 2);
        assert!(lock.try_lock().is_ok());
        assert_eq!(
            bus.stored()
                .iter()
                .filter(|s| s.subject == "evt.builder.built")
                .count(),
            1
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stopping_during_recovery_never_opens_admission() {
        let (bus, _, h) = hub();
        let dir = tempfile::tempdir().unwrap();
        let backend = Fixture(dir.path().into(), Default::default());
        let (mut service, worker) = backend.open(&h).await;
        let held = bus.gate(&format!("newest:{PREFIX}"));
        let drain = worker.handover();
        let task = tokio::spawn(worker.run());
        held.reached().await;
        drain();
        held.open();
        task.await.unwrap().unwrap();
        let operator = bus.connect("operator");
        assert!(
            ask(&operator, "health", json!({}))
                .await
                .value
                .unwrap()
                .to_string()
                .contains("standby")
        );
        tokio::select! {
            reply = ask(&operator, "run", request(ID)) => panic!("unexpected reply {reply:?}"),
            _ = service.wait(|s| !s.deferred.is_empty()) => {}
        }
        assert!(h.doc_get(&format!("{PREFIX}{ID}")).await.unwrap().is_none());
        service.stop().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn drain_serves_pieces_but_leaves_the_queue_to_the_next_owner() {
        let (bus, clock, h) = hub();
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("artifacts/pack")).unwrap();
        fs::write(dir.path().join(TESTS), vec![42; 65537]).unwrap();
        let backend = Fixture(dir.path().into(), Default::default());
        let operator = bus.connect("operator");
        let (service, worker) = backend.open(&h).await;
        assert!(
            ask(&operator, "health", json!({}))
                .await
                .value
                .unwrap()
                .to_string()
                .contains("standby")
        );
        let blocked = bus.gate("publish:evt.builder.built");
        let drain = worker.handover();
        worker.site.activate();
        assert_eq!(
            ask(&operator, "run", request(ID)).await.state,
            State::Accepted
        );
        let task = tokio::spawn(worker.run());
        blocked.reached().await;
        let next = "20261218-171920-5d1a09";
        assert_eq!(
            ask(&operator, "run", request(next)).await.state,
            State::Accepted
        );
        drain();
        blocked.open();
        task.await.unwrap().unwrap();
        assert_eq!(backend.1.load(Ordering::SeqCst), 1);
        assert_eq!(
            h.doc_get(&format!("{PREFIX}{next}"))
                .await
                .unwrap()
                .unwrap()
                .value["status"],
            "queued"
        );
        // Keep the standby from consuming requests until the old owner has
        // served two chunks.
        let up = bus.gate("publish:evt.builder.up");
        let config = dir.path().join("host.toml");
        fs::write(&config, "[builder.waits]\nreread='1s'\nreply_kept='2m'\n").unwrap();
        let ((service, worker), ()) = tokio::join!(backend.open(&h), async {
            up.reached().await;
            let first = chunk(&operator, "piece1", "0-65536", None).await;
            assert_eq!(first["size"], 65537);
            let last = chunk(&operator, "piece2", "65536-65537", Some("piece1")).await;
            assert_eq!(last["data"], STANDARD.encode([42]));
            bus.until(|m| kept(m) == ["piece2"]).await;
            service.stop().await.unwrap();
            up.open();
        });
        let mut changes = worker.waits.changes();
        assert_eq!(worker.waits.get().reply_kept.as_secs(), 120);
        let task = tokio::spawn(worker.run());
        bus.until(|m| {
            m.stored()
                .iter()
                .filter(|s| s.subject == "evt.builder.built")
                .count()
                == 2
        })
        .await;
        fs::write(
            &config,
            "[builder.waits]\nreply_kept='2m'\nresult_retry='3s'\n",
        )
        .unwrap();
        clock.advance(chrono::Duration::seconds(90));
        changes.changed().await.unwrap();
        assert_eq!(changes.borrow().in_force.result_retry.as_secs(), 3);
        service.stop().await.unwrap();
        task.await.unwrap().unwrap();
        assert_eq!(backend.1.load(Ordering::SeqCst), 2);
    }

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn ambiguous_admission_and_outbox_writes_resume_the_same_build() {
        use crate::service::{Fault, Faulty};
        let (bus, clock, h) = hub();
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("artifacts/pack")).unwrap();
        fs::write(dir.path().join(TESTS), [42]).unwrap();
        let backend = Fixture(dir.path().into(), Default::default());
        let operator = bus.connect("operator");
        let key = format!("{PREFIX}{ID}");
        let (sent, mut seen) = mpsc::unbounded_channel();
        let faults = Mutex::new(std::collections::VecDeque::from([
            ("create", Fault::Lost),
            ("get", Fault::Away),
            ("put", Fault::Lost),
            ("put", Fault::Away),
            ("publish", Fault::Lost),
            ("get", Fault::No),
            ("get", Fault::Away),
        ]));
        let faulty = Faulty::picked(&h, move |call, name, _| {
            let mut todo = faults.lock().unwrap();
            if (name == key || name == "evt.builder.built")
                && todo.front().is_some_and(|(c, _)| *c == call)
            {
                let (name, fault) = todo.pop_front().unwrap();
                sent.send(name).unwrap();
                return fault;
            }
            Fault::No
        });
        let (mut service, mut worker) = backend.open(&faulty).await;
        worker.site.activate();
        let (reply, ()) = tokio::join!(ask(&operator, "run", request(ID)), async {
            service.wait(|s| !s.deferred.is_empty()).await;
            clock.advance(chrono::Duration::seconds(30));
        });
        assert_eq!(reply.state, State::Accepted, "{reply:?}");
        assert_eq!(seen.recv().await, Some("create"));
        assert_eq!(seen.recv().await, Some("get"));
        // Consume the queued notification. Startup reads the same durable row.
        assert!(worker.queue.try_recv().is_ok());
        let task = tokio::spawn(worker.run());
        for call in ["put", "put", "publish"] {
            assert_eq!(seen.recv().await, Some(call));
            clock.advance(chrono::Duration::seconds(15));
        }
        assert_eq!(seen.recv().await, Some("get"));
        let (piece, ()) = tokio::join!(chunk(&operator, "after-retry", "0-1", None), async {
            service.wait(|s| s.deferred.len() >= 2).await;
            clock.advance(chrono::Duration::seconds(30));
        });
        assert_eq!(piece["size"], 1);
        assert_eq!(backend.1.load(Ordering::SeqCst), 1);
        assert_eq!(
            bus.stored()
                .iter()
                .filter(|s| s.subject == "evt.builder.built")
                .count(),
            1
        );
        service.stop().await.unwrap();
        task.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn an_oversized_result_is_told_apart_from_a_missing_one() {
        const MISSING: &str = "20261218-171920-5d1a09";
        struct Unreadable;
        impl Backend for Unreadable {
            fn build(&self, id: &str, _: &str, _: &str, _: &str) -> Result<Value> {
                if id == ID {
                    return Err(crate::pieces::ManifestTooLarge.into());
                }
                anyhow::bail!("backend detail")
            }
            fn read(&self, _: &Value, _: &str) -> Result<fs::File> {
                anyhow::bail!("backend detail")
            }
        }
        let (bus, _, h) = hub();
        let waits = crate::waits::Live::default();
        let now = h.clock().now();
        let (service, worker) = start(h.clone(), HOST, "demo", "sample", Unreadable, now, waits)
            .await
            .unwrap();
        worker.site.activate();
        let operator = bus.connect("operator");
        for id in [ID, MISSING] {
            let reply = ask(&operator, "run", request(id)).await;
            assert_eq!(reply.state, State::Accepted, "{reply:?}");
        }
        let task = tokio::spawn(worker.run());
        bus.until(|m| {
            m.stored()
                .iter()
                .filter(|s| s.subject == "evt.builder.not_run")
                .count()
                == 2
        })
        .await;
        service.stop().await.unwrap();
        task.await.unwrap().unwrap();
        for (id, reason) in [
            (ID, "Windows build inventory exceeds hub limits"),
            (MISSING, "Windows build interrupted or unavailable"),
        ] {
            let doc = h.doc_get(&format!("{PREFIX}{id}")).await.unwrap().unwrap();
            assert_eq!(doc.value["status"], "not-run");
            assert_eq!(doc.value["reason"], reason);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn bounded_outcomes_keep_valid_logs_and_refuse_changed_asks() {
        let (bus, _, h) = hub();
        let dir = tempfile::tempdir().unwrap();
        let backend = Fixture(dir.path().into(), Default::default());
        let (service, worker) = backend.open(&h).await;
        worker.site.activate();
        let operator = bus.connect("operator");
        let mut release = request(ID);
        release["unit"] = "release".into();
        assert_eq!(ask(&operator, "run", release).await.state, State::Refused);
        assert_eq!(
            ask(&operator, "run", request(ID)).await.state,
            State::Accepted
        );
        let key = format!("{PREFIX}{ID}");
        let doc = h.doc_get(&key).await.unwrap().unwrap();
        let mut row = doc.value;
        // The saved ask only counts against the document. The exact fallback
        // fits at the limit, and one more byte must fail admission.
        let mut fallback = row.clone();
        bound_inventory(h.as_ref(), &mut fallback).unwrap();
        fallback["asked"]["padding"] = "".into();
        let room = MAX_DOC_BYTES - serde_json::to_vec(&fallback).unwrap().len();
        fallback["asked"]["padding"] = "x".repeat(room).into();
        bound_inventory(h.as_ref(), &mut fallback).unwrap();
        fallback["asked"]["padding"] = "x".repeat(room + 1).into();
        assert!(bound_inventory(h.as_ref(), &mut fallback).is_err());
        let mut local = backend
            .build(ID, row["head"].as_str().unwrap(), "demo", "sample")
            .unwrap();
        local["version"] = "c".repeat(40).into();
        local["status"] = "not-run".into();
        local["reason"] = format!(
            "unstaged dependency password=EXAMPLE_MARKER {}",
            "x".repeat(1024)
        )
        .into();
        let out = result(h.as_ref(), &row, &local).unwrap();
        assert_eq!(out["steps"], local["steps"]);
        assert_eq!(out["version"], local["version"]);
        let reason = out["reason"].as_str().unwrap();
        assert!(
            reason.contains("unstaged dependency")
                && !reason.contains("EXAMPLE_MARKER")
                && reason.len() <= 240
        );
        local["steps"][0]["artifacts"] = json!(vec!["a".repeat(120); 10000]);
        let cut = result(h.as_ref(), &row, &local).unwrap();
        assert_eq!(
            cut["steps"][0]["artifacts"].as_array().unwrap().len(),
            crate::build::DEFAULT_ARTIFACTS_LISTED
        );
        assert_eq!(cut["steps"][0]["artifacts_total"], 10000);
        assert!(fits(h.as_ref(), &cut).unwrap());
        local["steps"][0]["artifacts"] = json!(vec!["a".repeat(100_000); 20]);
        let small = result(h.as_ref(), &row, &local).unwrap();
        assert_eq!(small["status"], "not-run");
        assert_eq!(small["steps"], json!([]));
        assert!(small["reason"].as_str().unwrap().contains("limits"));
        assert!(fits(h.as_ref(), &small).unwrap());
        for result in [out, small] {
            let (env, body) = event(&result).stamp(h.identity(), h.clock().as_ref());
            let issues = Contracts::built()
                .unwrap()
                .check("evt.builder.not_run.v1", &json!({"env":env,"body":body}));
            assert!(issues.is_empty(), "{issues:?}");
        }
        row["head"] = "b".repeat(40).into();
        h.doc_update(&key, row, doc.revision).await.unwrap();
        assert!(worker.finish(&key, &mut None).await.is_err());
        assert_eq!(backend.1.load(Ordering::SeqCst), 1);
        service.stop().await.unwrap();
    }

    /// hgl-ai#8916: Windows hub cuts long step artifact lists while keeping test handoff
    /// when `tests.toml` is past the cut, and serves `@artifacts.txt` and cut paths.
    #[tokio::test(start_paused = true)]
    async fn windows_hub_cuts_step_artifacts_and_serves_inventory() {
        let dir = tempfile::tempdir().unwrap();
        let pack_dir = dir.path().join("artifacts/pack");
        std::fs::create_dir_all(&pack_dir).unwrap();
        let mut paths: Vec<String> = (0..25)
            .map(|i| {
                let name = format!("f{i:02}.txt");
                std::fs::write(pack_dir.join(&name), format!("body-{i}")).unwrap();
                format!("artifacts/pack/{name}")
            })
            .collect();
        std::fs::write(pack_dir.join("tests.toml"), b"repo = 'demo'\n").unwrap();
        paths.push(TESTS.into());
        std::fs::write(
            dir.path().join("artifacts/@artifacts.txt"),
            format!("{}\n", paths.join("\n")),
        )
        .unwrap();

        struct CutBackend {
            root: std::path::PathBuf,
            paths: Vec<String>,
        }
        impl Backend for CutBackend {
            fn build(&self, id: &str, head: &str, repo: &str, unit: &str) -> Result<Value> {
                Ok(json!({
                    "id": id, "head": head, "verified": true, "version": "a".repeat(40),
                    "status": "pass", "log": "build.log",
                    "recipe": {"repo": repo, "unit": unit, "rev": 1},
                    "steps": [{"name": "pack", "status": "pass", "log": "step-0.log", "artifacts": self.paths}],
                    "artifacts": self.paths,
                }))
            }
            fn read(&self, _row: &Value, path: &str) -> Result<std::fs::File> {
                Ok(std::fs::File::open(self.root.join(path))?)
            }
        }

        let (bus, _, h) = hub();
        let operator = bus.connect("operator");
        let (service, worker) = start(
            h.clone(),
            HOST,
            "demo",
            "sample",
            CutBackend {
                root: dir.path().to_owned(),
                paths: paths.clone(),
            },
            h.clock().now(),
            crate::waits::Live::default(),
        )
        .await
        .unwrap();
        worker.site.activate();
        let reply = ask(
            &operator,
            "run",
            json!({
                "id": ID, "repo": "demo", "unit": "sample", "purpose": "artifact",
                "head": "a".repeat(40), "platform": "windows", "arch": "x86_64"
            }),
        )
        .await;
        assert_eq!(reply.state, State::Accepted, "{reply:?}");
        let key = format!("{PREFIX}{ID}");
        worker.finish(&key, &mut None).await.unwrap();
        let saved = h.doc_get(&key).await.unwrap().unwrap().value;
        assert_eq!(saved["status"], "pass");
        assert_eq!(saved["test"], json!({"release": true}));
        assert_eq!(
            saved["steps"][0]["artifacts"].as_array().unwrap().len(),
            crate::build::DEFAULT_ARTIFACTS_LISTED
        );
        assert_eq!(saved["steps"][0]["artifacts_total"], 26);

        // Serve @artifacts.txt and a path past the cut (tests.toml).
        let inv = ask(
            &operator,
            "artifact",
            json!({"id": ID, "step": crate::build::ARTIFACT_INVENTORY}),
        )
        .await;
        assert_eq!(inv.state, State::Done, "{inv:?}");
        let decoded = STANDARD
            .decode(inv.value.unwrap()["data"].as_str().unwrap())
            .unwrap();
        assert_eq!(String::from_utf8(decoded).unwrap().lines().count(), 26);
        let past = ask(&operator, "artifact", json!({"id": ID, "step": TESTS})).await;
        assert_eq!(past.state, State::Done, "{past:?}");
        let decoded = STANDARD
            .decode(past.value.unwrap()["data"].as_str().unwrap())
            .unwrap();
        assert_eq!(decoded, b"repo = 'demo'\n");
        let missing = ask(
            &operator,
            "artifact",
            json!({"id": ID, "step": "artifacts/pack/nonexistent"}),
        )
        .await;
        assert_eq!(missing.state, State::Refused, "{missing:?}");

        service.stop().await.unwrap();
    }
}
