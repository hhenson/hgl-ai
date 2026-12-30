//! The v2 builder inbox is now the kit's request service. A request is
//! accepted only after the first durable write. A stopped worker leaves
//! enough on the hub to finish publication after a restart.
use crate::{
    admit,
    build::{BuildStatus, ReuseKind, StepStatus, StepSummary, Summary},
    exec::Cancel,
    lane::{Lane, Prepared, Removal, field, gates::Outcome, task_issue},
    request::{self, asked_body},
    turn::Turn,
};
use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::STANDARD};
use futures::StreamExt;
use hgl_ai_kit::{
    About, Changed, Ctx, Doc, Draft, Handled, Hub, HubError, Message, Override, Reply, Service,
    Unit, WayOutcome, clock::utc_stamp, hub::Seat, testing::player::Contracts,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{Arc, Mutex},
};
mod absent;
mod accepted;
mod admin;
pub(crate) mod alive;
mod gate;
mod reservations;
pub use admin::Admin;
mod beside;
mod cancel;
mod deadline;
pub(crate) use accepted::is_unplaced;
pub(crate) use alive::stand_in;
mod fault;
mod gone;
mod handover;
mod ids;
mod inventory;
mod landing;
pub(crate) use landing::{CLAIMS, claim_doc};
mod owner;
pub(crate) use crate::waits::follow_waits;
#[cfg(test)]
pub(crate) use owner::replace;
pub(crate) use owner::{restore_waits, waits_doc};
mod progress;
use progress::{Row, cut_short, waits_no_more};
mod queue;
use routing::ready;
mod rebuild;
pub(crate) mod replies;
pub(crate) mod resources;
mod routing;
pub(crate) use routing::check_identity;
mod stalls;
pub(crate) mod standby;
pub(crate) use stalls::note_written;
#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) use tests::faulty::{Fault, Faulty};
type Bus = Arc<dyn Hub>;
pub(crate) const PREFIX: &str = "doc.builder.build.";
/// What a record says of the plan of a whole repository (hgl-ai#3548).
const PLAN: [&str; 2] = ["compared", "test_plan"];
fn key(id: &str) -> String {
    format!("{PREFIX}{id}")
}
fn judged(r: &Value) -> bool {
    matches!(r["status"].as_str(), Some("pass" | "fail"))
}
fn retryable_result(r: &Value) -> bool {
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

fn ready_passes(r: &Value) -> Vec<StepSummary> {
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
fn unstamped(r: &Value) -> Result<bool> {
    Ok(r["status"] == "pass"
        && crate::lane::stamped(field(r, "repo")?, field(r, "purpose")?)
        && !r["stamp"].is_string()
        && r["replaced"].is_null())
}
fn turn(r: &Value) -> Turn {
    Turn::of(r["purpose"].as_str().unwrap_or_default())
}
fn pending(r: &Value) -> bool {
    matches!(r["status"].as_str(), Some("running" | "queued"))
}
const MISSING_INPUT: &str = "release input unavailable";
/// No package of `unit` at `version` is here for a release.
#[derive(Debug, thiserror::Error)]
#[error("{}", MISSING_INPUT)]
struct MissingInput {
    unit: String,
    version: String,
}

// It ended before any builder had it: the platform has none, or none is up.
fn unplaced(r: &Value) -> bool {
    r["status"] == "not-run" && (r["not_run_cause"] == "no-builder" || r["away"].is_string())
}

// No work exists to bind these retries to the reporting host. Reapply
// the original ask, including any host, tree or artifact constraint.
fn place_retry(r: &Value) -> bool {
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
fn retry_of(r: &mut Value, old: &Value) {
    if old["landing"].is_number() {
        r["landing"] = old["landing"].clone();
        r["retry_of"] = old.get("retry_of").unwrap_or(&old["id"]).clone();
    }
}
/// What the retry `r` of `old`, which `m` asks for, takes over from it.
fn repeats(r: &mut Value, m: &Message, old: &Value) {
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
fn work(r: &Value) -> &str {
    r["reused"]["from"]
        .as_str()
        .unwrap_or_else(|| r["id"].as_str().unwrap())
}
/// Another build has the ID.
#[derive(Debug, thiserror::Error)]
#[error("build id is already taken")]
struct IdTaken;
/// A build that had left the queue is in it again: a release whose input was replaced, or
/// one that waited for a place when the last was given.
#[derive(Debug, thiserror::Error)]
#[error("the build is queued again")]
struct QueuedAgain;
/// The builders that had the build `r` before a peer took it over, the first one first.
fn former_hosts(r: &Value) -> impl Iterator<Item = &str> {
    let moves = r["moved"].as_array().into_iter().flatten();
    moves.filter_map(|m| m["from"].as_str())
}
/// Whether the builder of `host` had the build `r` before.
fn had(r: &Value, host: &str) -> bool {
    former_hosts(r).any(|from| from == host)
}
/// Whether `old` is the build that `r` asks for, on `host` or moved from there.
fn same_build(old: &Value, r: &Value, host: &str) -> bool {
    (old["host"] == host || had(old, host))
        && request::same_ask(&old["asked"], &r["asked"])
        && old["without"] == r["without"]
        && old["replaces"] == r["replaces"]
}
/// What a start submits only after it has looked at every record: until then a release
/// could pack a producer that this start replaces.
#[derive(Default)]
struct Later {
    /// Each replacement, after the ID of the record that saved it.
    replacements: Vec<(String, Value)>,
    /// The builds whose `fresh` is to be settled, once the replacements have their last IDs.
    fresh: Vec<String>,
    /// The queued builds of the unit `release`.
    releases: Vec<String>,
}
async fn get(h: &dyn Hub, id: &str) -> Result<Doc> {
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
fn of_own_task(m: &Message, r: &Value) -> Result<()> {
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
fn next_id(m: &Message, part: &str) -> String {
    let hash = crate::lane::digest(format!("{}:{part}", m.env.id).as_bytes());
    format!(
        "{}-{:06x}",
        m.env.time.format("%Y%m%d-%H%M%S"),
        hash & 0xffffff
    )
}

/// An ID that no build has now, for the replacement of `old`.
async fn free_id(h: &dyn Hub, old: &str) -> Result<String> {
    let mut n = 0;
    loop {
        let hash = crate::lane::digest(format!("{old}:stamp:{n}").as_bytes());
        let time = h.clock().now().format("%Y%m%d-%H%M%S");
        let id = format!("{time}-{:06x}", hash & 0xffffff);
        if h.doc_get(&key(&id)).await?.is_none() && !ids::is_kept(h, &id).await? {
            return Ok(id);
        }
        n += 1;
    }
}

fn first_doc(m: &Message) -> String {
    format!("doc.builder.first-asked.{}", m.env.id)
}
/// `m` with the time of its first delivery, once that is saved.
async fn first_asked(h: &dyn Hub, m: &Message) -> Result<Option<Message>> {
    let Some(first) = h.doc_get(&first_doc(m)).await? else {
        return Ok(None);
    };
    let mut m = m.clone();
    m.env.time = hgl_ai_kit::clock::parse_stamp(field(&first.value, "time")?)
        .context("bad time of the first request")?;
    Ok(Some(m))
}
/// `m` with the time of its first delivery, from which [`next_id`] makes the IDs of its
/// builds. Sent again outside the hub's deduplication, it has a later time. `made`: the
/// build that a builder from before this record made for it, whose ID has the time.
async fn as_first_asked(h: &dyn Hub, m: &Message, made: Option<&str>) -> Result<Message> {
    loop {
        if let Some(first) = first_asked(h, m).await? {
            return Ok(first);
        }
        let time = match made {
            Some(made) => {
                crate::build::check_build_id(made)?;
                format!("{}T{}Z", &made[..8], &made[9..15])
            }
            None => utc_stamp(m.env.time),
        };
        match h.doc_create(&first_doc(m), json!({"time":time})).await {
            Ok(_) | Err(HubError::Conflict { .. }) => {}
            Err(e) => return Err(e.into()),
        }
    }
}
/// The replacement of the work of `old` that the `fresh` `m` itself has made.
async fn replacement_by(h: &dyn Hub, m: &Message, old: &Value) -> Result<Option<String>> {
    let leader = get(h, work(old)).await?.value;
    let replaced = &leader["replaced"];
    let own = replaced["override"] == m.env.id.as_str();
    let by = replaced["by"].as_str().filter(|_| own);
    Ok(by.map(str::to_owned))
}
/// Say of the work `leader` that `r`, as `by`, replaces it for the `fresh` `m`.
async fn replace_work(
    h: &dyn Hub,
    m: &Message,
    mut leader: Doc,
    by: &str,
    r: &Value,
) -> Result<()> {
    loop {
        let replaced = &leader.value["replaced"];
        if !replaced.is_null() {
            ensure!(
                replaced["override"] == m.env.id,
                "already replaced by {0}; name that build, and see `hgl-ai build status {0}`",
                replaced["by"].as_str().unwrap_or("another")
            );
            return Ok(());
        }
        leader.value["replaced"] = json!({"by":by,"override":m.env.id});
        leader.value["replacement"] = r.clone();
        let written = h.doc_update(&leader.name, leader.value, leader.revision);
        match written.await {
            Ok(_) => return Ok(()),
            // `validate_local` may have corrected `package_present` in this record.
            Err(HubError::Conflict { .. }) => {
                leader = h.doc_get(&leader.name).await?.context("unknown build")?;
            }
            Err(e) => return Err(e.into()),
        }
    }
}
/// The `fresh` that replaces, or may yet, the build `r`, which borrowed its result. As long as
/// it has not replaced the work itself, only `freshening` says so: no asker, tester or reader
/// goes by that, and `replaced` is never taken back.
fn fresh_of(r: &Value) -> Option<&str> {
    if work(r) == r["id"] {
        return None;
    }
    let replaced = r["replaced"]["override"].as_str();
    r["freshening"].as_str().or(replaced)
}
/// Whether the replacement that `source` has saved has a record of its own under the ID that
/// `source` names. Until then that can be the ID of another build, and gives way to a new one.
async fn is_submitted(h: &dyn Hub, source: &Value) -> Result<bool> {
    let (by, r) = (field(&source["replaced"], "by")?, &source["replacement"]);
    let Some(d) = h.doc_get(&key(by)).await? else {
        return Ok(false);
    };
    Ok(d.value["id"] == by
        && same_build(&d.value, r, field(source, "host")?)
        && ids::keeps(h, &d.value).await?)
}
/// Settle the `fresh` of the build `id` by the work itself: it replaces both or neither. The
/// build is told of its replacement only once that is submitted, and keeps the note till then.
async fn settle_fresh(h: &dyn Hub, id: &str) -> Result<()> {
    loop {
        let mut d = get(h, id).await?;
        let Some(fresh) = fresh_of(&d.value).map(str::to_owned) else {
            return Ok(());
        };
        let source = get(h, work(&d.value)).await?.value;
        let of = &source["replaced"];
        let noted = d.value["freshening"].is_string();
        if of["override"] == fresh {
            let replaced = json!({"by":of["by"],"override":fresh});
            if !noted && d.value["replaced"] == replaced || !is_submitted(h, &source).await? {
                return Ok(());
            }
            d.value["replaced"] = replaced;
        } else if !noted {
            return Ok(());
        }
        d.value.as_object_mut().unwrap().remove("freshening");
        match h.doc_update(&d.name, d.value, d.revision).await {
            Ok(_) => return Ok(()),
            Err(HubError::Conflict { .. }) => {}
            Err(e) => return Err(e.into()),
        }
    }
}
fn check_unjudged(id: &str, r: &Value) -> Result<()> {
    ensure!(
        !judged(r),
        "already built; `hgl-ai build override fresh {id} --reason TEXT` builds it again"
    );
    Ok(())
}

#[derive(Clone)]
pub struct Builder {
    contracts: Arc<Mutex<Contracts>>,
    jobs: Worker,
}
impl Builder {
    pub fn new(contracts: Contracts, jobs: Worker) -> Self {
        Self {
            contracts: Arc::new(Mutex::new(contracts)),
            jobs,
        }
    }
    pub fn service(hub: Bus) -> Service {
        Service::new("builder", env!("CARGO_PKG_VERSION"), hub)
            // The forge's are what a decision names as the end of a task. The builder looks
            // at them there, and does nothing when one comes.
            .consume(&[
                "evt.lander.landed",
                "evt.coordinator.decision",
                "evt.forge.issue",
                "evt.forge.pr",
            ])
            .read_only(&["artifact", "log"])
            // `units/deploy` still sends v2.
            .override_versions(&[2, 3])
            .ways(&[
                "end",
                "fresh",
                "without",
                "recipe",
                "tree-remove",
                "settle",
                "retire",
                "resume",
            ])
    }
    fn check(&self, m: &Message) -> Result<()> {
        let id = match m.env.kind.as_str() {
            "evt.coordinator.decision" => "evt.coordinator.decision.v2".into(),
            "req.builder.run" if m.env.v == 3 => "req.builder.run.v3".into(),
            "req.builder.run" | "req.builder.again" => format!("{}.v2", m.env.kind),
            "req.builder.override" => format!("override.builder.v{}", m.env.v),
            kind => format!("{kind}.v1"),
        };
        let errors = self.contracts.lock().unwrap().check(&id, &m.to_json());
        ensure!(errors.is_empty(), "{}", errors.join(", "));
        match m.env.kind.as_str() {
            "req.builder.run" => request::check(m)?,
            "evt.lander.landed" => {
                let a = m.env.about.as_ref().context("missing landing change")?;
                ensure!(
                    a.repo.is_some() && a.pr.is_some(),
                    "missing landing repository or PR"
                );
                let head = a.head.as_deref().context("missing landing head")?;
                crate::check_head(head)?;
                ensure!(head.bytes().any(|b| b != b'0'), "zero landing head");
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
impl Unit for Builder {
    async fn checks(&self, ctx: &Ctx) -> Vec<hgl_ai_kit::Check> {
        use hgl_ai_kit::Check;
        let lane = &self.jobs.lane;
        if self.jobs.shutdown.is_cancelled() || !lane.available() {
            vec![Check::fail(
                "executor",
                "executor unavailable",
                "check builder service and connection",
            )]
        } else {
            let mut checks = vec![Check::ok("executor", &lane.cfg.host)];
            if ctx.hub.host().is_some() {
                checks.push(self.jobs.claims_check());
            }
            checks
        }
    }
    async fn request_host(
        &self,
        ctx: &Ctx,
        m: &Message,
    ) -> hgl_ai_kit::hub::Result<Option<String>> {
        // Bad asks must reach request() for a refusal. A hub read failure,
        // however, must leave the shared delivery unclaimed for retry.
        if self.check(m).is_err() {
            return Ok(None);
        }
        match self.jobs.route(ctx.hub.as_ref(), m).await {
            Ok(host) => Ok(host),
            Err(e) => match e.downcast::<HubError>() {
                Ok(err) => Err(err),
                Err(_) => Ok(None),
            },
        }
    }
    async fn request(&self, ctx: &Ctx, m: &Message) -> Reply {
        if let Err(e) = self.check(m) {
            return Reply::refused(e.to_string());
        }
        if matches!(
            m.env.kind.as_str(),
            "req.builder.artifact" | "req.builder.gate"
        ) && m.env.reply.is_some()
        {
            // Serve through answer(), where a hub fault can leave the delivery unsettled.
            return Reply::accepted();
        }
        self.jobs
            .request(ctx.hub.clone(), m)
            .await
            .unwrap_or_else(|e| Reply::refused(e.to_string()))
    }
    async fn answer_or_later(
        &self,
        ctx: &Ctx,
        m: &Message,
        reply: Reply,
    ) -> hgl_ai_kit::hub::Result<bool> {
        let reply = if matches!(
            m.env.kind.as_str(),
            "req.builder.artifact" | "req.builder.gate"
        ) && reply.state == hgl_ai_kit::State::Accepted
        {
            match self.jobs.request(ctx.hub.clone(), m).await {
                Ok(reply) => reply,
                Err(error) if is_away(&error) => return Ok(false),
                Err(error) => Reply::refused(error.to_string()),
            }
        } else {
            reply
        };
        match self.jobs.replies.answer(&ctx.hub, m, reply).await {
            Err(HubError::Unreachable { .. })
                if matches!(
                    m.env.kind.as_str(),
                    "req.builder.artifact" | "req.builder.gate"
                ) =>
            {
                Ok(false)
            }
            result => result.map(|()| true),
        }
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
    async fn way_or_later(&self, ctx: &Ctx, m: &Message, ov: &Override) -> Option<WayOutcome> {
        if !matches!(ov.way.as_str(), "tree-remove" | "recipe") {
            return Some(self.way(ctx, m, ov).await);
        }
        if let Err(error) = self.check(m) {
            return Some(WayOutcome::Refused(error.to_string()));
        }
        self.jobs.tree_override(ctx.hub.clone(), m, ov)
    }
    async fn handle(&self, ctx: &Ctx, m: &Message) -> Handled {
        if let Err(e) = self.check(m) {
            return Handled::Refused(e.to_string());
        }
        match self.jobs.deliver(ctx.hub.clone(), m).await {
            Ok(()) => Handled::Done,
            Err(e) => Handled::Stuck(e.to_string()),
        }
    }
}

struct ArtifactPack {
    summary: Summary,
    compiled: bool,
    renew_after: tokio::sync::Mutex<Option<hgl_ai_kit::Time>>,
}

#[derive(Clone)]
pub struct Worker {
    lane: Arc<Lane>,
    #[cfg(all(test, feature = "integration"))]
    missing_input: Option<Arc<tokio::sync::Barrier>>,
    admin: Arc<dyn Admin>,
    history: Arc<tokio::sync::OnceCell<hgl_ai_kit::Held>>,
    artifact_claims: Arc<tokio::sync::OnceCell<hgl_ai_kit::Held>>,
    active: Arc<Mutex<HashMap<String, Cancel>>>,
    slots: queue::Places,
    /// From taking the checkout through its verified release, even across
    /// cancellation of the async job and publication of its result.
    reserved: Arc<Mutex<BTreeMap<String, queue::Hold>>>,
    replies: replies::Replies,
    /// The builds whose pieces were asked for last, by the ID that was asked for.
    packs: Arc<crate::pieces::Recent<ArtifactPack>>,
    pack_access: Arc<tokio::sync::RwLock<()>>,
    pack_changes: Arc<tokio::sync::Mutex<()>>,
    unsubmitted: Arc<Mutex<BTreeSet<String>>>,
    /// What the last look at the ages of the claims found.
    claims_seen: Arc<tokio::sync::watch::Sender<Option<hgl_ai_kit::Check>>>,
    landing_saved: Arc<tokio::sync::Notify>,
    saved_landings: Arc<Mutex<BTreeSet<String>>>,
    retry_landing: Arc<tokio::sync::Notify>,
    tree_overrides: Arc<Mutex<HashMap<String, admin::Pending>>>,
    end_scan: Arc<tokio::sync::Mutex<Option<landing::EndScan>>>,
    /// A build has met a fault of main to tell.
    faults: Arc<tokio::sync::Notify>,
    cleanup: Arc<tokio::sync::Mutex<()>>,
    /// Shared by the threads that work on a checkout for no build. See
    /// [`Worker::on_checkout`].
    checkouts: Arc<tokio::sync::RwLock<()>>,
    kept: Arc<owner::Kept>,
    cleanup_warnings: Arc<Mutex<[Option<String>; 3]>>,
    /// The builds that this process runs, for the others of this host.
    live: Arc<crate::live::Live>,
    beside: Arc<beside::Known>,
    admits: Arc<tokio::sync::watch::Sender<bool>>,
    signs: Arc<tokio::sync::Mutex<alive::Signs>>,
    /// Held while the recipes here are shared, which no sign waits for.
    sharing: Arc<tokio::sync::Mutex<()>>,
    /// Held from the note of a `fresh` on a build that borrowed its result until the work
    /// itself is replaced, and while such a note that a former start left is settled.
    marking: Arc<tokio::sync::Mutex<()>>,
    /// A stop has come: no queued build starts any more. Requests are still answered.
    closing: Cancel,
    shutdown: Cancel,
    /// A second stop: the builds that run end as not run.
    ending: Cancel,
    /// A successor owns the lane: its records are no longer this worker's to write.
    fenced: Cancel,
    /// Another builder of this host may take work: only the builds whose files this one
    /// holds are still its own.
    handed: Arc<std::sync::atomic::AtomicBool>,
    /// How many builds are between the queue and their start. See [`Worker::claim_as`].
    claiming: Arc<tokio::sync::watch::Sender<usize>>,
    /// The revision of the owner document that this worker wrote, 0 before it did. The
    /// pending records that it took have it as `owner`.
    generation: Arc<std::sync::atomic::AtomicU64>,
    /// The connection of `start`, for work that outlives a delivery. The kit fences the
    /// hub that it gives a handler for `unskip` as soon as the handler returns.
    own: Arc<Mutex<Option<Bus>>>,
    /// Changes when a build has left `active`.
    finished: Arc<tokio::sync::watch::Sender<()>>,
    /// The epoch of this start once it has taken over: what it shows from then on is its own.
    shows: Arc<tokio::sync::watch::Sender<Option<i64>>>,
}
impl Worker {
    pub fn new(lane: Lane) -> Self {
        let slots = lane
            .cfg
            .resources
            .slots
            .unwrap_or(lane.cfg.resources.concurrency.max(1)) as usize;
        let lane = Arc::new(lane);
        let shutdown = Cancel::default();
        let stop = shutdown.clone();
        let replies =
            replies::Replies::new(
                lane.cfg.waits.clone(),
                async move { cancelled(&stop).await },
            );
        Self {
            live: Arc::new(crate::live::Live::new(&lane.cfg.root)),
            beside: Default::default(),
            finished: Default::default(),
            shows: Default::default(),
            admin: lane.clone(),
            history: Default::default(),
            artifact_claims: Default::default(),
            pack_access: Default::default(),
            pack_changes: Default::default(),
            lane,
            #[cfg(all(test, feature = "integration"))]
            missing_input: None,
            active: Default::default(),
            slots: queue::Places::new(slots),
            reserved: Default::default(),
            replies,
            packs: Default::default(),
            unsubmitted: Default::default(),
            claims_seen: Default::default(),
            landing_saved: Default::default(),
            saved_landings: Default::default(),
            retry_landing: Default::default(),
            tree_overrides: Default::default(),
            end_scan: Default::default(),
            faults: Default::default(),
            cleanup: Default::default(),
            checkouts: Default::default(),
            kept: Default::default(),
            cleanup_warnings: Default::default(),
            admits: Default::default(),
            signs: Default::default(),
            sharing: Default::default(),
            marking: Default::default(),
            closing: Cancel::default(),
            shutdown,
            ending: Cancel::default(),
            fenced: Cancel::default(),
            handed: Default::default(),
            claiming: Default::default(),
            generation: Default::default(),
            own: Default::default(),
        }
    }
    /// Every build record as the hub has it now, from a held copy (hgl-ai#6650). Usually this
    /// reads only the records written since the last look, and none one by one. The first look,
    /// and one that cannot go on in the same bucket, reads them all in one stream. A change
    /// copies the map while a caller still has the last one.
    async fn history(&self, h: &dyn Hub) -> Result<hgl_ai_kit::HeldDocs> {
        let held = self.history.get_or_try_init(|| h.doc_hold(PREFIX)).await?;
        Ok(held.newest().await?)
    }
    pub fn with_admin(mut self, admin: Arc<dyn Admin>) -> Self {
        self.admin = admin;
        self
    }
    fn initial(&self, h: &dyn Hub, id: &str, asked: Value) -> Value {
        let b = asked_body(&asked);
        let mut r = json!({"v":1,"repo":b["repo"],"id":id,"unit":b["unit"],"purpose":b["purpose"],
            "host":self.lane.cfg.host,"platform":self.lane.exec.platform(),"arch":self.lane.arch,
            "executor":self.lane.exec.kind(),"builder_job":true,"started_at":utc_stamp(h.clock().now()),
            "log_dir":"","steps":[],"status":"queued"});
        for k in ["head", "base", "issue", "for", "notify", "requester"] {
            if !b[k].is_null() && b[k] != 0 && b[k] != "" {
                r[k] = b[k].clone();
            }
        }
        if matches!(b["purpose"].as_str(), Some("iterate" | "custom" | "ready")) {
            // The bridge's stamp: a control seat's name, or a worker's or topic's parts.
            let env = &asked["request"]["env"];
            for (k, stamp) in [("notify", "seat"), ("notify_parts", "seat_parts")] {
                if !env[stamp].is_null() {
                    r[k] = env[stamp].clone();
                }
            }
        }
        if b["compile_only"].is_object() {
            r["compile_only"] = b["compile_only"].clone();
        }
        r["asked"] = asked;
        r
    }
    /// Note in `r`, a build that is new here, how far EVT is. The end of a task is an event,
    /// and no clock but the hub's tells which of the two came first. A build that was accepted
    /// before keeps what its record says, so its request is answered without this.
    async fn stamp(&self, h: &dyn Hub, r: &mut Value) -> Result<()> {
        let evt = h.stream_state(landing::EVT).await?;
        r["admitted"] = json!({"evt":evt.created,"seen":evt.last});
        Ok(())
    }
    async fn submit(&self, h: Bus, mut r: Value) -> Result<Reply> {
        let creating = if r["reservation_parent"].is_string() {
            let guard = self.pack_changes.lock().await;
            self.inherit_end(h.as_ref(), &mut r).await?;
            Some(guard)
        } else {
            None
        };
        let id = field(&r, "id")?;
        crate::build::check_build_id(id)?;
        let mut reply = Reply {
            value: Some(json!({"id":id})),
            ..Reply::accepted()
        };
        // Placement and stamping may have outlasted the reservation. A retry
        // of a previously accepted ID must still get its original answer.
        let existing = if creating.is_none()
            && let Err(error) = self.check_deadline(h.as_ref(), &r)
        {
            Some(h.doc_get(&key(id)).await?.ok_or(error)?)
        } else {
            match h.doc_create(&key(id), r.clone()).await {
                Ok(_) => None,
                Err(HubError::Conflict { .. }) => Some(get(h.as_ref(), id).await?),
                Err(e) => return Err(e.into()),
            }
        };
        drop(creating);
        if existing.is_none() && r["reservation_parent"].is_string() {
            // Creation committed. A transient outage must not turn the
            // queued retry into a refusal before we dispatch it.
            self.insist(h.as_ref(), id, || self.reconcile_retry(h.as_ref(), id))
                .await?;
        }
        // Only now: the ID may have been kept meanwhile, for a build that found no record.
        if !ids::keeps(h.as_ref(), &r).await? {
            ids::withdraw(h.as_ref(), &r).await?;
            return Err(IdTaken.into());
        }
        match existing {
            None => match r["status"] == "queued" {
                true => self.start_queued(h, id).await?,
                false => publish(h.as_ref(), &r, &self.lane).await?,
            },
            Some(old) => {
                if !same_build(&old.value, &r, &self.lane.cfg.host) {
                    return Err(IdTaken.into());
                }
                if old.value["host"] != self.lane.cfg.host {
                    // A peer has it since. It was accepted all the same.
                } else if old.value["status"] == "queued" {
                    self.start_queued(h, id).await?;
                } else if old.value["status"] == "not-run" {
                    publish(h.as_ref(), &old.value, &self.lane).await?;
                }
                reply.repeated = true;
            }
        }
        Ok(reply)
    }
    /// Start a build whose queued record is on the hub, or wake the successor for it.
    /// A successor that came after this look at the owner finds the record in the queue.
    /// One that came before may have missed it, so without the wake the caller must not
    /// accept the build: the same request again gets here again.
    async fn start_queued(&self, h: Bus, id: &str) -> Result<()> {
        if self.leads(h.as_ref()).await? {
            self.dispatch(h, id.into());
        } else {
            self.wake_successor(h.as_ref()).await?;
        }
        Ok(())
    }
    /// Run the queued build `id` on the worker's own connection. `h` is the caller's, and
    /// serves only a worker that was never started.
    fn dispatch(&self, h: Bus, id: String) {
        // Looked at again once that process has let it go.
        if self.held_beside(&id) {
            return;
        }
        let h = self.own.lock().unwrap().clone().unwrap_or(h);
        let cancel = Cancel::default();
        let mut active = self.active.lock().unwrap();
        // Looked at with `active` held: see `Worker::claimed`. The build stays queued for the
        // next start.
        if self.shutdown.is_cancelled() || active.contains_key(&id) {
            return;
        }
        active.insert(id.clone(), cancel.clone());
        // Before the job runs: the hub can hold it up behind one that was asked later.
        let asked = self.slots.number();
        let worker = self.clone();
        tokio::spawn(async move {
            let _active = deadline::Active(&worker, &id);
            let result = worker.supervise(h.clone(), &id, &cancel, asked).await;
            let mut lost = worker.lost(h.as_ref(), &id).await;
            if !lost {
                if let Err(error) = result {
                    if let Some(why) = error.downcast_ref::<deadline::Interrupted>() {
                        tracing::error!(%id, %why, "builder job interrupted");
                        let ended = worker
                            .insist(h.as_ref(), &id, || worker.interrupted(h.as_ref(), &id, why));
                        if let Err(e) = ended.await {
                            tracing::error!(%id,%e,"publication needs recovery");
                        }
                        worker.release_after_stop(h.clone(), id.clone());
                    } else {
                        tracing::error!(%id,%error,"publication needs recovery");
                    }
                }
                let ended =
                    worker.insist(h.as_ref(), &id, || worker.artifact_ended(h.as_ref(), &id));
                if let Err(e) = ended.await {
                    tracing::error!(%id,%e,"landing needs recovery");
                }
                // A successor can have taken the build since, and ended it.
                lost = worker.lost(h.as_ref(), &id).await;
            }
            if lost {
                tracing::warn!(%id, "build left to the successor");
                worker.leave(h.as_ref(), &id).await;
                worker.forget_moved(h.as_ref(), &id).await;
            } else if worker.handed_over() {
                // Before the build's file is let go.
                worker.end_obeyed(h.as_ref(), &id).await;
            }
        });
    }
    /// Give back a tree that a fenced build still has. Its record is the successor's, and
    /// may say nothing of the tree. A successor with the same tree finds it there, by the
    /// build that tree names as the user. One on another machine does not, so this worker
    /// goes on trying.
    async fn leave(&self, h: &dyn Hub, id: &str) {
        if !self.lane.holds(id) && !self.reserved.lock().unwrap().contains_key(id) {
            return;
        }
        let mut told = false;
        // An attempt reached its limit, and its writer still has the tree. Another one
        // would only wait for that writer.
        let mut expired = false;
        loop {
            expired &= self.slots.writing(id);
            let unproven = expired
                || match self.release_owned(h, id).await {
                    Ok(Outcome::Freed | Outcome::Lent) => return,
                    Ok(Outcome::Kept) => {
                        tracing::warn!(%id, "a command may still write in the tree of a lost build");
                        true
                    }
                    Err(e) => {
                        tracing::error!(%id,%e,"cannot give back the tree of a lost build");
                        expired = e.is::<deadline::Expired>() && self.slots.writing(id);
                        expired
                    }
                };
            if !told {
                match self.wake_successor(h).await {
                    Ok(()) => told = true,
                    Err(e) => tracing::error!(%id,%e,"cannot tell the successor of the tree"),
                }
            }
            // The new owner of a remote root has the same tree, and lets this worker do
            // nothing there any more. The checkout is its to free. That does not end a writer
            // that has expired here, and the exit must not wait for it either.
            if told && self.lane.exec.superseded() {
                if expired {
                    self.slots.leave_writer(id);
                }
                return;
            }
            // Such a command or writer may never end. A stop does not wait for it: the next
            // start here finds the tree. The writer keeps its hold and the build's file.
            let may_stop = unproven && told;
            tokio::select! {
                () = cancelled(&self.shutdown), if may_stop => {
                    self.slots.leave_writer(id);
                    return;
                }
                () = self.slots.writer_done(id), if expired => expired = false,
                () = self.kept_pause(h) => {}
            }
        }
    }
    /// Save the record of a build that this worker still owns. A successor's claim of
    /// the record has a later revision, so a write under way at the takeover fails.
    async fn save(&self, h: &dyn Hub, d: &mut Doc) -> Result<()> {
        ensure!(!self.fenced.is_cancelled(), "successor took over");
        let write = h.doc_update(&d.name, d.value.clone(), d.revision).await;
        d.revision = match write {
            Err(HubError::Conflict { .. })
                if d.value["compile_only"]["keep"].is_object()
                    && (d.value["reservation_ended"].is_null()
                        || d.value["proof"] == "compiled")
                    && self.merge_end(h, d).await? =>
            {
                h.doc_update(&d.name, d.value.clone(), d.revision).await?
            }
            other => other?,
        };
        Ok(())
    }
    /// [`Self::save`], where the write counts also if only its answer was lost: the record
    /// then says just this. Whoever takes a build over writes something else.
    async fn save_sure(&self, h: &dyn Hub, d: &mut Doc) -> Result<()> {
        let Err(error) = self.save(h, d).await else {
            return Ok(());
        };
        if is_away(&error)
            && let Ok(Some(now)) = h.doc_get(&d.name).await
            && now.value == d.value
        {
            d.revision = now.revision;
            return Ok(());
        }
        Err(error)
    }
    /// Do `step` again while the hub does not take it, as with its storage full: a build
    /// that has ended is not left `running` (hgl-ai#3940). `step` may have taken effect
    /// before, so it reads what the hub has first.
    async fn insist<T, F: Future<Output = Result<T>>>(
        &self,
        h: &dyn Hub,
        id: &str,
        step: impl Fn() -> F,
    ) -> Result<T> {
        loop {
            match step().await {
                Err(e) if is_away(&e) => {
                    ensure!(!self.fenced.is_cancelled(), "successor took over");
                    tracing::warn!(%id, %e, "tried again until the hub takes it");
                }
                result => return result,
            }
            tokio::select! {
                () = self.result_pause(h) => {}
                () = cancelled(&self.fenced) => bail!("successor took over"),
            }
        }
    }
    pub async fn result_pause(&self, h: &dyn Hub) {
        let waits = &self.lane.cfg.waits;
        waits.pause(h.clock().as_ref(), |w| w.result_retry).await;
    }
    /// End the build with the result in `d`, however long the hub does not take it.
    async fn conclude(&self, h: &dyn Hub, d: Doc, why: Option<&str>) -> Result<()> {
        let id = field(&d.value, "id")?;
        let first = std::sync::atomic::AtomicBool::new(true);
        self.insist(h, id, || async {
            if !first.swap(false, std::sync::atomic::Ordering::Relaxed) {
                let now = get(h, id).await?;
                // A peer's result is its own to tell.
                ensure!(
                    now.value["host"] == self.lane.cfg.host,
                    "another builder has this build now"
                );
                // The write took effect, and its answer was lost.
                if !pending(&now.value) {
                    self.keep(h, &now.value).await;
                    return publish(h, &now.value, &self.lane).await;
                }
            }
            self.finish(h, d.clone(), why).await
        })
        .await
    }
    // Only reuse successful stronger checks across purposes. A failed
    // change check must never stand in for an artifact build on main.
    async fn successful_work(
        &self,
        h: &dyn Hub,
        proof: &Value,
        compared: Option<&str>,
    ) -> Result<Option<Summary>> {
        let leader = get(h, work(proof)).await?.value;
        // Neither a restatement nor its producer may defer work across purposes.
        for record in [proof, &leader] {
            for key in ["steps", "test_plan"] {
                if record[key]
                    .as_array()
                    .is_some_and(|rows| rows.iter().any(|row| row.get("left_for").is_some()))
                {
                    return Ok(None);
                }
            }
        }
        // A Ready pass saved before #6137 can point to an iterate build.
        if leader["status"] != "pass"
            || leader["purpose"] == "iterate"
            || leader["host"] != self.lane.cfg.host
            || !leader["replaced"].is_null()
            || leader["removed"] == true
            || !leader["without"].is_null()
            || compared.is_some_and(|base| {
                proof["compared"] != base
                    || leader["compared"] != base
                    || (leader["purpose"] != "ready" && leader["base_sha"] != base)
            })
            || !self
                .lane
                .cfg
                .root
                .join("artifacts")
                .join(work(proof))
                .is_dir()
        {
            return Ok(None);
        }
        Ok(Some(serde_json::from_value(leader)?))
    }
    async fn ready_gate(&self, h: &dyn Hub, r: &Value) -> Result<Option<(Summary, Value)>> {
        let b = asked_body(&r["asked"]);
        // A request without a key needs no program: reading the installed one can fail.
        if self
            .lane
            .ready_input(b, field(r, "base")?, &Value::Null)
            .is_none()
        {
            return Ok(None);
        }
        let history = self.history(h).await?;
        let rows = history.values().map(|doc| &doc.value);
        let landed = self.landed_checks(rows.clone());
        let (lane, repo) = (self.lane.clone(), field(r, "repo")?.to_owned());
        let checks = tokio::task::spawn_blocking(move || lane.checks_choice(&repo, &landed));
        let base = field(r, "base")?;
        let Some(k) = self.lane.ready_key(b, base, &checks.await??) else {
            return Ok(None);
        };
        let compared = (b["unit"] == crate::unit::REPOSITORY).then_some(base);
        for proof in rows.rev() {
            if proof["purpose"] == "ready"
                && proof["ready_key"] == k
                && proof["status"] == "pass"
                && (b["recipe_rev"].is_null() || b["recipe_rev"] == proof["recipe_rev"])
                && let Some(leader) = self.successful_work(h, proof, compared).await?
            {
                let own: Summary = serde_json::from_value(r.clone())?;
                let mut answer = admit::answer(own, &leader, ReuseKind::Pass, h.clock().now());
                answer.base_sha = Some(base.into());
                return Ok(Some((answer, proof.clone())));
            }
        }
        Ok(None)
    }
    async fn landed_work(&self, h: &dyn Hub, r: &Value) -> Result<Option<Summary>> {
        let b = asked_body(&r["asked"]);
        if r["purpose"] != "artifact"
            || r["unit"] == "release"
            || b["cold"] == true
            || b["measurement"] == true
            || !r["without"].is_null()
            || !r["replaces"].is_null()
        {
            return Ok(None);
        }
        let history = self.history(h).await?;
        for doc in history.values().rev() {
            let gate = &doc.value;
            if gate["purpose"] == "gate"
                && gate["status"] == "pass"
                && gate["work_key"] == r["work_key"]
                && let Some(leader) = self.successful_work(h, gate, None).await?
            {
                return Ok(Some(leader));
            }
        }
        Ok(None)
    }
    async fn run_job(&self, h: Bus, id: &str, cancel: &Cancel, asked: u64) -> Result<()> {
        loop {
            match self.run_queued(h.clone(), id, cancel, asked).await {
                Err(error) if error.is::<QueuedAgain>() => deadline::queued(),
                result => return result,
            }
        }
    }
    /// The build `d` could not be prepared, for `error`. If `fresh` took the input of a
    /// release after its last look in the queue, the release is queued again. Gives the
    /// error that ends this attempt. `claim`: as for [`Self::queue_again`].
    async fn not_prepared(
        &self,
        h: &dyn Hub,
        d: &mut Doc,
        waiting: Value,
        claim: Option<&str>,
        error: anyhow::Error,
    ) -> Result<anyhow::Error> {
        if error.is::<crate::lane::gates::Returned>() {
            self.returned(field(&d.value, "id")?, Outcome::Freed);
            return self.put_back(h, d, waiting, claim).await;
        }
        let Some(missing) = error.downcast_ref::<MissingInput>() else {
            self.save_openings(h, d).await;
            return Ok(error);
        };
        #[cfg(all(test, feature = "integration"))]
        if let Some(barrier) = &self.missing_input {
            barrier.wait().await;
            barrier.wait().await;
        }
        // The new build can end at any time. One list of the records shows it either as
        // still to come or as a package.
        let history = self.history(h).await?;
        let rows = values(&history);
        let here = self.package(&rows, &d.value, &missing.unit, &missing.version);
        if here.is_none() && self.replaced_among(h, &d.value, &rows).await?.is_none() {
            self.save_openings(h, d).await;
            return Ok(error);
        }
        self.queue_again(h, d, waiting, claim).await
    }
    /// Whether `fresh` replaced a package that the release `r` has chosen, and it can choose
    /// another one, now or once a new build ends.
    async fn repacks(&self, h: &dyn Hub, r: &Value) -> Result<bool> {
        let Some(packed) = r["packed"].as_array().filter(|_| r["unit"] == "release") else {
            return Ok(false);
        };
        let (os, arch) = (self.lane.exec.platform(), self.lane.arch.as_str());
        let host = &self.lane.cfg.host;
        let history = self.history(h).await?;
        let rows = values(&history);
        let mut replaced = false;
        for p in packed {
            let (unit, version) = (field(p, "unit")?, field(p, "version")?);
            let stands = rows.iter().any(|v| {
                v["unit"] == unit
                    && p["build"] == work(v)
                    && package_available(rows.iter().copied(), v, r, host, os.as_str(), arch)
            });
            if stands {
                continue;
            }
            if self.package(&rows, r, unit, version).is_some() {
                return Ok(true);
            }
            replaced = true;
        }
        Ok(replaced && self.replaced_among(h, r, &rows).await?.is_some())
    }
    /// Free the checkout of the build `d` and queue it again as `waiting`, its record from
    /// the claim of its place: the packages of a release are then chosen anew. `claim` is the document of
    /// the inputs that it leads, which are no longer its own. Gives the error that ends this
    /// attempt.
    async fn queue_again(
        &self,
        h: &dyn Hub,
        d: &mut Doc,
        waiting: Value,
        claim: Option<&str>,
    ) -> Result<anyhow::Error> {
        self.phase(h, d, "cleanup").await?;
        ensure!(
            self.free_owned(h, field(&d.value, "id")?).await?,
            "an earlier command may still run in the checkout"
        );
        self.put_back(h, d, waiting, claim).await
    }
    /// [`Self::queue_again`] for a build that has no checkout any more. It asks tree nothing.
    async fn put_back(
        &self,
        h: &dyn Hub,
        d: &mut Doc,
        mut waiting: Value,
        claim: Option<&str>,
    ) -> Result<anyhow::Error> {
        let id = field(&d.value, "id")?;
        // Before the record: a follower reads the claim again once the record changes.
        if let Some(name) = claim {
            while let Some(led) = h.doc_get(name).await?
                && led.value["id"] == id
            {
                match h.doc_delete(name, led.revision).await {
                    Ok(()) => break,
                    Err(HubError::Conflict { .. }) => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        deadline::clear(&mut waiting);
        waiting["status"] = "queued".into();
        if !d.value["gate_place"].is_null() {
            waiting["gate_place"] = d.value["gate_place"].clone();
        }
        if !d.value["openings"].is_null() {
            waiting["openings"] = d.value["openings"].clone();
        }
        if let Some(end) = d.value.get("reservation_ended") {
            waiting["reservation_ended"] = end.clone();
        }
        d.value = waiting;
        self.save(h, d).await?;
        Ok(QueuedAgain.into())
    }
    /// Why the build `r` must not begin, if it was stopped or its task is over.
    async fn stopped(&self, h: &dyn Hub, r: &mut Value) -> Result<Option<String>> {
        if let Some(reason) = cancel::reason(h, r).await? {
            return Ok(Some(reason));
        }
        // The cleanup of the task can have looked for its builds here just before this one
        // moved here. A later cleanup finds it.
        if (!r["moved"].is_null() || r["ready_placement"].is_string())
            && self.task_over(h, r).await?
        {
            r["not_run_cause"] = "ended".into();
            return Ok(Some(absent::TASK_OVER.into()));
        }
        // However it came into the queue.
        if !self.may_replace(h, r).await? {
            return Ok(Some(rebuild::UNPROVEN.into()));
        }
        Ok(None)
    }
    async fn run_queued(&self, h: Bus, id: &str, cancel: &Cancel, asked: u64) -> Result<()> {
        let Some((mut d, end_asked)) = self.take_queued(h.as_ref(), id, cancel).await? else {
            return Ok(());
        };
        // Its submission stopped before it could look.
        if !ids::keeps(h.as_ref(), &d.value).await? {
            return ids::withdraw(h.as_ref(), &d.value).await;
        }
        if end_asked {
            // Its end was asked for while another builder had it, which gave it back. The
            // record first: whoever finds the wish ends the build.
            self.conclude(h.as_ref(), d, Some("ended")).await?;
            return self
                .insist(h.as_ref(), id, || self.forget_end(h.as_ref(), id))
                .await;
        }
        if let Some(reason) = self.stopped(h.as_ref(), &mut d.value).await? {
            return self.conclude(h.as_ref(), d, Some(&reason)).await;
        }
        let claimed = self.claim_as(h.as_ref(), &mut d, cancel, asked).await?;
        let Some((main_guard, slot)) = claimed else {
            return Ok(());
        };
        // The wait for its turn can have been long, and not every stop reaches this build:
        // one can name only the build that it replaces.
        if let Some(reason) = self.stopped(h.as_ref(), &mut d.value).await? {
            return self.conclude(h.as_ref(), d, Some(&reason)).await;
        }
        // Only a build that has begun: a queued one stays for the next builder.
        let stop = cancel.clone();
        let _ending = self.ending.hook(move || stop.cancel());
        let r = &mut d.value;
        let b = asked_body(&r["asked"]);
        if !ready::allows(
            b,
            self.lane.exec.platform().as_str(),
            &self.lane.arch,
            r["ready_placement"].is_string(),
        ) || b["host"].as_str().is_some_and(|a| a != self.lane.cfg.host)
        {
            unsupported(h.as_ref(), r);
            return self.conclude(h.as_ref(), d, None).await;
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
        if r["purpose"] == "gate"
            && r["replaces"].is_null()
            && r["compile_only"].is_null()
            && let Some((summary, proof)) = self.ready_gate(h.as_ref(), r).await?
        {
            r["fingerprint"] = proof["fingerprint"].clone();
            r["work_key"] = proof["work_key"].clone();
            for k in PLAN {
                if !proof[k].is_null() {
                    r[k] = proof[k].clone();
                }
            }
            return self.complete(h.as_ref(), d, summary, cancel).await;
        }
        // Until preparation identifies the recipe, use the history across recipes.
        let history = self.history(h.as_ref()).await?;
        let rows = || history.values().map(|doc| &doc.value);
        deadline::usual(progress::median(rows(), r, false));
        let choose_main = r["purpose"] == "ready"
            && r["ready_main"].is_null()
            && r["resolved"]["main"].is_null()
            && self.lane.cfg.waits.get().ready_mode.get(field(r, "repo")?)
                == Some(&crate::waits::ReadyMode::Merged);
        // Both kinds of merge can establish a detached primary checkout
        // on a host where no author works on this task.
        if r["purpose"] == "gate" || choose_main || r["ready_main"].is_string() {
            r["gate_place"] = rows()
                .any(|old| {
                    old["host"] == r["host"]
                        && old["repo"] == r["repo"]
                        && task_issue(old) == task_issue(r)
                        && old["gate_place"] == true
                        && old["gone"] != true
                })
                .into();
        }
        if !choose_main && r["purpose"] == "ready" && r["ready_main"].is_null() {
            r["ready_main"] = false.into();
        }
        // What a successor takes, if this build has to wait past a handover.
        let mut waiting = r.clone();
        // Persist intent before tree make. If its reply or the process is
        // lost, recovery looks up this build's user with tree list.
        r["taking_tree"] = true.into();
        self.save(h.as_ref(), &mut d).await?;
        let r = &mut d.value;
        // One choice of the checks program for the whole build.
        let mut landed = if r["repo"] == crate::unit::HOME {
            self.landed_checks(rows())
        } else {
            Vec::new()
        };
        drop(history);
        self.reserve_checkout(id, main_guard);
        // Pin both the live policy and its input once, after winning a slot.
        // A follower, a requeued build and a replacement host inherit the choice.
        if choose_main {
            let (lane, input, stop) = (self.lane.clone(), r.clone(), cancel.clone());
            let pin = self
                .blocking(self.writing(r)?, move || lane.ready_main(&input, &stop))
                .await??;
            if !pin.is_string() {
                // A Batch tip stays on the head-only path.
                waiting.as_object_mut().unwrap().remove("gate_place");
                r.as_object_mut().unwrap().remove("gate_place");
            }
            waiting["ready_main"] = pin.clone();
            r["ready_main"] = pin;
            self.save_sure(h.as_ref(), &mut d).await?;
        }
        let r = &d.value;
        let prepared = self.prepare(h.as_ref(), r, &landed, cancel).await;
        self.note_opening(h.as_ref(), &mut d).await;
        let mut job = match prepared {
            Ok(job) => job,
            Err(error) => {
                let error = self.not_prepared(h.as_ref(), &mut d, waiting, None, error);
                return Err(error.await?);
            }
        };
        let r = &mut d.value;
        let mut tree_key = job.tree_key.clone();
        if let Some(whole) = &job.whole
            && crate::lane::compile::kept_repository(asked_body(&r["asked"]))
            && let Some(host) = self
                .checked_compile_host(h.as_ref(), r, &job.recipe, &whole.steps)
                .await?
        {
            r["checked_base"] = job.checked_base.clone().into();
            r["recipe_rev"] = job.meta.recipe_rev.into();
            self.phase(h.as_ref(), &mut d, "cleanup").await?;
            ensure!(
                self.free_owned(h.as_ref(), id).await?,
                "checkout still in use"
            );
            drop(slot);
            return self
                .queue_compile_on(h.as_ref(), &mut d, &host, cancel)
                .await;
        }
        if r["unit"] == "release" {
            r["packed"] = job.packed.clone();
        }
        if matches!(field(r, "purpose")?, "release" | "artifact") {
            r["version"] = job.version.clone().into();
        }
        if let Some(stamp) = &job.stamp {
            r["stamp"] = stamp.clone().into();
        }
        if let Some(files) = &job.files {
            r["files"] = json!(files);
        }
        r["recipe_rev"] = job.meta.recipe_rev.into();
        deadline::progress(h.as_ref(), r, "admission");
        if let Some(base) = &job.meta.base {
            r["base"] = base.clone().into();
        }
        if let Some(base) = &job.meta.base_sha {
            r["base_sha"] = base.clone().into();
        }
        r["work_key"] = job.work_key.clone().into();
        r["checked_base"] = job.checked_base.clone().into();
        if r["purpose"] == "gate" || r["ready_main"].is_string() {
            r["gate_place"] = (!tree_key.ends_with("=gate")).into();
        }
        if let Some(k) = job.ready_key.as_ref() {
            r["ready_key"] = k.clone().into();
        }
        if let Some(whole) = &job.whole {
            if job.gate_plan.is_none() {
                r["test_plan"] = whole.test_plan.clone();
            }
            if let Some(base) = &whole.compared {
                r["compared"] = base.clone().into();
            }
        }
        if let Some(plan) = &job.gate_plan {
            r["gate_plan"] = plan.clone();
        }
        r["planned"] = json!(job.recipe.steps.iter().map(|s| &s.name).collect::<Vec<_>>());
        let name = job.identity.key();
        r["fingerprint"] = name.clone().into();
        self.save_sure(h.as_ref(), &mut d).await?;
        let r = &mut d.value;
        // A follower holds no execution permit. In particular, it can
        // wait for a fresh build queued behind it on a single-slot lane.
        // A leader keeps its own: with the checkout it would hold up a gate.
        let mut slot = Some(slot);
        let mut released = false;
        let mut suspended = None;
        let mut freed = true;
        let mut passed = Vec::new();
        let answer = if let Some(leader) = self.landed_work(h.as_ref(), r).await? {
            Some((leader, ReuseKind::Pass))
        } else {
            let input = r.clone();
            let admitted = admit_while(
                Some(self),
                h.as_ref(),
                &input,
                &name,
                cancel,
                &self.shutdown,
                async {
                    self.phase(h.as_ref(), &mut d, "cleanup").await?;
                    ensure!(
                        self.free(h.as_ref(), &tree_key, &d.value).await?,
                        "an earlier command may still run in the checkout"
                    );
                    self.phase(h.as_ref(), &mut d, "admission").await?;
                    drop(slot.take());
                    suspended = deadline::suspend(h.as_ref());
                    released = true;
                    Ok(())
                },
            )
            .await?;
            let r = &d.value;
            match admitted {
                Admitted::Lead(steps) => {
                    passed = steps;
                    None
                }
                Admitted::Answer(leader, how) => {
                    deadline::resume(h.as_ref(), suspended.take());
                    // The leader packed the same builds, and one can be replaced since.
                    if self.repacks(h.as_ref(), r).await? {
                        let again = self.queue_again(h.as_ref(), &mut d, waiting, None);
                        return Err(again.await?);
                    }
                    Some((*leader, how))
                }
                Admitted::Successor => {
                    // The tree is free. Queue the build as it was claimed.
                    deadline::clear(&mut waiting);
                    waiting["status"] = "queued".into();
                    waiting["gate_place"] = r["gate_place"].clone();
                    if !r["openings"].is_null() {
                        waiting["openings"] = r["openings"].clone();
                    }
                    if let Some(end) = d.value.get("reservation_ended") {
                        waiting["reservation_ended"] = end.clone();
                    }
                    d.value = waiting;
                    return self.save(h.as_ref(), &mut d).await;
                }
            }
        };
        let r = &d.value;
        let summary = if let Some((leader, how)) = answer {
            let mut own = crate::driver::start(
                &job.meta,
                self.lane.exec.as_ref(),
                &job.opts.log_dir,
                BuildStatus::Running,
            );
            own.started_at = field(r, "started_at")?.into();
            let mut answer = admit::answer(own, &leader, how, h.clock().now());
            answer.base_sha = job.meta.base_sha.clone();
            answer.checkout_sha = Some(job.checkout.clone());
            answer.tree = Some(job.tree.clone());
            answer
        } else {
            // If a leader did not run, take a new checkout and verify
            // the inputs again before acting on its vacated claim.
            let _slot = match slot.take() {
                Some(slot) => slot,
                None => {
                    let mut row = Row::of(&mut d);
                    let both = self
                        .wait_for_build(
                            h.as_ref(),
                            &mut row,
                            asked,
                            cancel,
                            self.none_starts(),
                            None,
                        )
                        .await?;
                    // A stop can have come as the place was given, or comes in the next lines.
                    let both = both.filter(|_| !self.starts_none());
                    if both.is_some() {
                        deadline::resume(h.as_ref(), suspended.take());
                    }
                    self.settle_done(h.as_ref(), id, &mut row).await?;
                    waits_no_more(&mut d.value);
                    let Some(both) = both.filter(|_| !self.starts_none()) else {
                        // Its limit must not end a build that is the next builder's.
                        deadline::queued();
                        // No place is given here any more. The next start takes it from the
                        // queue. What closed the places can be a hub that is away. The
                        // checkout went with the place, so a fault of tree must not end it.
                        // This job ends with it: here it would never start.
                        let again = self.insist(h.as_ref(), id, || async {
                            if get(h.as_ref(), id).await?.value["status"] == "queued" {
                                // An earlier try took effect, and its answer was lost.
                                return anyhow::Ok(());
                            }
                            let (mut d, claim) = (d.clone(), Some(name.as_str()));
                            let again = self.put_back(h.as_ref(), &mut d, waiting.clone(), claim);
                            again.await.map(drop)
                        });
                        return again.await;
                    };
                    self.reserve_checkout(id, both.0);
                    both.1
                }
            };
            if released {
                self.phase(h.as_ref(), &mut d, "prepare").await?;
                let r = &d.value;
                // The files of a program can have gone in the meantime. Then another one
                // judges, and the inputs are no longer the same.
                landed.retain(|program| self.lane.has_checks(program));
                let prepared = self.prepare(h.as_ref(), r, &landed, cancel).await;
                self.note_opening(h.as_ref(), &mut d).await;
                let r = &d.value;
                job = match prepared {
                    Ok(job) => job,
                    Err(error) => {
                        let claim = Some(name.as_str());
                        let error = self.not_prepared(h.as_ref(), &mut d, waiting, claim, error);
                        return Err(error.await?);
                    }
                };
                // `fresh` replaced a package, and the new one is here already.
                if r["unit"] == "release" && r["packed"] != job.packed {
                    let claim = Some(name.as_str());
                    let again = self.queue_again(h.as_ref(), &mut d, waiting, claim);
                    return Err(again.await?);
                }
                ensure!(
                    job.identity.key() == name,
                    "build inputs changed while waiting"
                );
                tree_key = job.tree_key.clone();
            }
            job.opts.prior_passes = passed;
            let r = &d.value;
            if let Some(offer) = self.lane.share_gate(r, &job) {
                self.slots.share(r, offer);
            }
            let result = self.execute(h.clone(), &mut d, job, cancel.clone()).await;
            // It is on the disk, whatever becomes of the result.
            if self.lane.has_met(id) {
                self.faults.notify_one();
            }
            let result = result?;
            self.phase(h.as_ref(), &mut d, "cleanup").await?;
            freed = self.free(h.as_ref(), &tree_key, &d.value).await?;
            released = true;
            result
        };
        if !released {
            // Immediate reuse still needs its slot to start cleanup during a takeover.
            self.phase(h.as_ref(), &mut d, "cleanup").await?;
            freed = self.free(h.as_ref(), &tree_key, &d.value).await?;
        }
        drop(slot);
        if freed {
            d.value.as_object_mut().unwrap().remove("taking_tree");
        }
        self.complete(h.as_ref(), d, summary, cancel).await
    }
    async fn complete(
        &self,
        h: &dyn Hub,
        mut d: Doc,
        summary: Summary,
        cancel: &Cancel,
    ) -> Result<()> {
        let r = &mut d.value;
        // While it ran this was the count of the steps to run.
        r.as_object_mut().unwrap().remove("total_steps");
        let mut portable = crate::summary::bounded(&summary);
        portable.started_at = field(r, "started_at")?.to_owned();
        portable.ended_at = Some(utc_stamp(h.clock().now()));
        portable.tests = Default::default();
        let portable = serde_json::to_value(portable)?;
        r.as_object_mut()
            .unwrap()
            .extend(portable.as_object().unwrap().clone());
        r.as_object_mut().unwrap().remove("admission");
        if cancel.is_cancelled() {
            return self.conclude(h, d, Some("ended")).await;
        }
        if h.host().is_some() && r["status"] == "pass" && r["purpose"] == "artifact" {
            r["package_present"] = self.has_package(work(r)).into();
        }
        if r["status"] == "pass"
            && let Some(t) = request::handoff(asked_body(&r["asked"]))
        {
            r["test"] = t;
        }
        if !judged(r) && r["reason"].is_null() {
            r["reason"] = summary
                .not_run_reason()
                .unwrap_or_else(|| "build stopped".into())
                .into();
        }
        self.conclude(h, d, None).await
    }
    /// The programs of `units/checks` that passed as landed and are here, the newest last.
    fn landed_checks<'a>(
        &self,
        rows: impl Iterator<Item = &'a Value> + Clone,
    ) -> Vec<crate::lane::Landed> {
        let home = json!({"repo":crate::unit::HOME});
        let (os, arch) = (self.lane.exec.platform(), self.lane.arch.as_str());
        let host = &self.lane.cfg.host;
        let here = |r: &&Value| package_available(rows.clone(), r, &home, host, os.as_str(), arch);
        let mut found: Vec<_> = rows.clone().filter(here).collect();
        // The ids begin with the time of the ask.
        found.sort_by_key(|r| r["id"].as_str());
        let landed = found.into_iter();
        landed
            .filter_map(|r| self.lane.landed_checks(r, work(r)))
            .collect()
    }
    async fn prepare(
        &self,
        h: &dyn Hub,
        r: &Value,
        landed: &[crate::lane::Landed],
        cancel: &Cancel,
    ) -> Result<Prepared> {
        let reader = self
            .reserved
            .lock()
            .unwrap()
            .get(field(r, "id")?)
            .is_some_and(queue::Hold::reader);
        self.free_kept(h, Some(&owner::place(r))).await;
        let lane = self.lane.clone();
        let (input, landed, cancel) = (r.clone(), landed.to_vec(), cancel.clone());
        let writing = self.writing(r)?;
        let job = self
            .blocking(writing, move || {
                lane.prepare_as(&input, &landed, &cancel, reader)
            })
            .await??;
        if r["unit"] == "release" {
            return self.prepare_packages(h, r, job).await;
        }
        Ok(job)
    }
    /// Note in the build's record which opening of its task's place it was given here, and how
    /// far EVT was by then: only an event after that can be the end of this opening. The next
    /// write of the record saves it. The place of a build that ends before that may be left to
    /// the operator.
    async fn note_opening(&self, h: &dyn Hub, d: &mut Doc) {
        let id = d.value["id"].as_str().unwrap_or_default().to_owned();
        let host = self.lane.cfg.host.as_str();
        let Some(opening) = self.lane.opening_of(&id) else {
            return;
        };
        // The first look proves the most.
        if d.value["openings"][host]["id"] == opening {
            return;
        }
        let state = self.insist(h, &id, || async { Ok(h.stream_state(landing::EVT).await?) });
        match state.await {
            Ok(evt) => {
                d.value["openings"][host] = json!({"id":opening,"evt":evt.created,"seen":evt.last});
            }
            Err(error) => {
                tracing::warn!(%id, %error, "the opening of the build's place is not known");
            }
        }
    }
    /// Save the openings of a build that ends with an error, and so writes `d` no more. An
    /// answer that is lost does not count as a write of somebody else.
    async fn save_openings(&self, h: &dyn Hub, d: &Doc) {
        let (id, openings) = (
            d.value["id"].as_str().unwrap_or_default(),
            &d.value["openings"],
        );
        if openings.is_null() {
            return;
        }
        let saved = self.insist(h, id, || async {
            let mut now = get(h, id).await?;
            if now.value["openings"] == *openings {
                return Ok(());
            }
            ensure!(now.revision == d.revision, "the build has another owner");
            now.value["openings"] = openings.clone();
            h.doc_update(&now.name, now.value, now.revision).await?;
            Ok(())
        });
        if let Err(error) = saved.await {
            tracing::warn!(%id, %error, "the opening of the build's place is not saved");
        }
    }
    fn reserve_checkout(&self, id: &str, checkout: Option<queue::Hold>) {
        if let Some(held) = checkout {
            self.reserved.lock().unwrap().insert(id.into(), held);
        }
    }
    fn returned(&self, id: &str, outcome: Outcome) -> bool {
        if outcome != Outcome::Kept {
            self.reserved.lock().unwrap().remove(id);
        }
        outcome == Outcome::Freed
    }
    fn writing(&self, r: &Value) -> Result<queue::Hold> {
        self.slots
            .writer(field(r, "id")?, Some(queue::tree(r)))
            .context("build already has a writer")
    }
    async fn free(&self, h: &dyn Hub, key: &str, r: &Value) -> Result<bool> {
        let lane = self.lane.clone();
        let tree = key.to_owned();
        let user = field(r, "id")?.to_owned();
        let freed = self
            .blocking(self.writing(r)?, move || lane.release(&tree, &user))
            .await??;
        let id = field(r, "id")?;
        let returned = self.returned(id, freed);
        self.retire_lender(h, id).await;
        Ok(returned)
    }
    pub async fn drained(&self) {
        let mut finished = self.finished.subscribe();
        while !self.active.lock().unwrap().is_empty() {
            finished.changed().await.expect("the sender lives in self");
        }
    }
    /// After the last build: a successor runs already, and has only the shared file to
    /// learn these peaks from. A next start finds them in the hub's records too.
    pub async fn share_peaks(&self, h: &dyn Hub) {
        let share = async || {
            let lane = self.lane.clone();
            let share = move || lane.pool().is_none_or(|p| p.share_peaks());
            tokio::task::spawn_blocking(share).await.unwrap_or(true)
        };
        if !share().await {
            self.kept_pause(h).await;
            share().await;
        }
    }
    /// What [`Worker::start`] does with the former builds, for a test without its task.
    pub async fn reconcile_runs(&self, h: Bus) -> Result<()> {
        self.settle_runs(h.clone()).await?;
        self.free_kept(h.as_ref(), None).await;
        self.look_at_landings(h.as_ref()).await;
        Ok(())
    }
    /// Settle the builds that a former start left. This asks tree nothing.
    async fn settle_runs(&self, h: Bus) -> Result<()> {
        let history = self.history(h.as_ref()).await?;
        // Before any build starts, so that its steps reserve what former ones used.
        if let Some(pool) = self.lane.pool() {
            pool.learn(history.values().map(|doc| &doc.value), &self.lane.cfg.host);
        }
        if h.host().is_some() {
            self.share_placements(h.as_ref(), None).await?;
        }
        let mut later = Later::default();
        for (name, d) in history.iter() {
            let id = name.strip_prefix(PREFIX).unwrap_or(name);
            if d.value["host"] != self.lane.cfg.host || self.held_beside(id) {
                continue;
            }
            if let Err(error) = self.reconcile_run(&h, d.as_ref().clone(), &mut later).await {
                self.pass_over(h.as_ref(), id, error).await?;
            }
        }
        drop(history);
        self.forget_ends(h.as_ref()).await?;
        self.submit_later(&h, later).await?;
        if h.host().is_some() {
            self.resume_artifacts(h.clone(), true).await?;
            // Recovery may have finished a build without waking its peers.
            owner::replace(h.as_ref(), landing::WAKE, json!({})).await?;
        }
        Ok(())
    }
    async fn submit_later(&self, h: &Bus, mut later: Later) -> Result<()> {
        // A release packs the others' new work.
        later
            .replacements
            .sort_by_key(|(_, r)| r["unit"] == "release");
        for (old, r) in later.replacements {
            if let Err(error) = self.submit_replacement(h, &old, r).await {
                self.pass_over(h.as_ref(), &old, error).await?;
            }
        }
        for id in later.fresh {
            let _marking = self.marking.lock().await;
            if let Err(error) = settle_fresh(h.as_ref(), &id).await {
                self.pass_over(h.as_ref(), &id, error).await?;
            }
        }
        for id in later.releases {
            self.dispatch(h.clone(), id);
        }
        Ok(())
    }
    /// One record that cannot be settled must not keep the others waiting.
    async fn pass_over(&self, h: &dyn Hub, id: &str, error: anyhow::Error) -> Result<()> {
        if is_away(&error) {
            return Err(error);
        }
        ensure!(self.leads(h).await?, "successor took over");
        tracing::error!(%id, %error,
            "cannot settle a build of a former start; if it is pending, \
             `hgl-ai build override end {id} --reason TEXT` ends it");
        Ok(())
    }
    /// Settle the build `d` of this host, which a former start left.
    async fn reconcile_run(&self, h: &Bus, d: Doc, later: &mut Later) -> Result<()> {
        let id = field(&d.value, "id")?;
        if accepted::is_unplaced(&d.value) {
            // The watch places it.
            return Ok(());
        }
        if h.host().is_some()
            && d.value["status"] == "pass"
            && d.value["purpose"] == "artifact"
            && d.value["package_present"] != self.has_package(work(&d.value))
        {
            self.refresh_presence(h.as_ref(), id).await?;
        }
        let id = id.to_owned();
        if fresh_of(&d.value).is_some() {
            later.fresh.push(id.clone());
        }
        let r = &d.value["replacement"];
        let replaced = &d.value["replaced"];
        let next = replaced["by"].as_str().filter(|_| r.is_object());
        if let Some(next) = next {
            let saved = h.doc_get(&key(next)).await?;
            // Another build can have taken the ID since.
            if saved.is_none_or(|s| !same_build(&s.value, r, &self.lane.cfg.host)) {
                later.replacements.push((id.clone(), r.clone()));
            }
        }
        let d = self.claim_record(h.as_ref(), d).await?;
        if d.value["status"] == "queued" {
            if d.value["unit"] == "release" {
                later.releases.push(id);
            } else {
                self.dispatch(h.clone(), id);
            }
        } else {
            // Before its result can be published, as deploy acts on that.
            let needs_stamp = unstamped(&d.value)?;
            if needs_stamp {
                let replacement = self.replace_unstamped(h.as_ref(), &id).await?;
                if let Some(r) = replacement {
                    later.replacements.push((id.clone(), r));
                }
            }
            if needs_stamp || pending(&d.value) || d.value["published"] != true {
                self.recover(h.as_ref(), &id, None).await?;
            } else {
                self.keep(h.as_ref(), &d.value).await;
            }
        }
        Ok(())
    }
    /// A builder from before the commit stamp left this pass, whose program deploy could
    /// never verify (hgl-ai#3507). Replace it as `fresh` does, so that deploy refuses it
    /// from now on. The one write also saves the new build, which a restart then submits.
    async fn replace_unstamped(&self, h: &dyn Hub, id: &str) -> Result<Option<Value>> {
        loop {
            let mut d = get(h, id).await?;
            let old = &d.value;
            if !unstamped(old)? {
                return Ok(None);
            }
            let by = free_id(h, id).await?;
            let mut r = self.initial(h, &by, old["asked"].clone());
            retry_of(&mut r, old);
            if !old["without"].is_null() {
                r["without"] = old["without"].clone();
            }
            d.value["replaced"] = json!({"by":by});
            d.value["replacement"] = r.clone();
            match h.doc_update(&d.name, d.value, d.revision).await {
                Ok(_) => {
                    tracing::info!(%id, %by, "replaced an artifact without a commit stamp");
                    return Ok(Some(r));
                }
                Err(HubError::Conflict { .. }) => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }
    /// Submit the replacement `r` that the record of `old` has saved. Its ID is not
    /// reserved: where another build has it, the record gets another one first.
    async fn submit_replacement(&self, h: &Bus, old: &str, mut r: Value) -> Result<Reply> {
        loop {
            match self.submit(h.clone(), r.clone()).await {
                Err(error) if error.is::<IdTaken>() => {
                    r = self.renumber(h.as_ref(), old, r, error).await?;
                }
                result => return result,
            }
        }
    }
    /// Save the replacement `r` of `old` under a free ID, as its own is `taken`.
    async fn renumber(
        &self,
        h: &dyn Hub,
        old: &str,
        mut r: Value,
        taken: anyhow::Error,
    ) -> Result<Value> {
        let was = r["id"].clone();
        loop {
            let mut d = get(h, old).await?;
            if d.value["replaced"]["by"] != was {
                return Err(taken);
            }
            let by = free_id(h, old).await?;
            r["id"] = by.clone().into();
            // It keeps the override: the same `fresh` again finds its build by that.
            d.value["replaced"]["by"] = by.clone().into();
            d.value["replacement"] = r.clone();
            match h.doc_update(&d.name, d.value, d.revision).await {
                Ok(_) => {
                    tracing::info!(%old, %by, "another build has the ID of a replacement");
                    return Ok(r);
                }
                Err(HubError::Conflict { .. }) => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }
    async fn recover(&self, h: &dyn Hub, id: &str, error: Option<&anyhow::Error>) -> Result<()> {
        let mut d = get(h, id).await?;
        ensure!(d.value["host"] == self.lane.cfg.host, "different builder");
        if pending(&d.value) {
            self.check_owner(&d.value)?;
            // Without an error it is a former start's build. Its checkout is kept, and the
            // caller frees it after.
            if error.is_some() && !d.value["taking_tree"].is_null() {
                match self.free_owned(h, id).await {
                    Ok(true) => {
                        d.value.as_object_mut().unwrap().remove("taking_tree");
                    }
                    Ok(false) => {}
                    // The build ends all the same, and the checkout is kept: it is tried
                    // again (`waits.kept_retry`).
                    Err(error) => tracing::warn!(%id, %error, "cannot free a checkout yet"),
                }
            }
            // The hub may not have taken the last progress of the build.
            if let Some(crate::lane::Unsupervised(last)) = error.and_then(|e| e.downcast_ref())
                && !last.steps.is_empty()
            {
                d.value["steps"] = json!(crate::summary::portable(last).steps);
            }
            cut_short(&mut d.value);
            // Checkout can be the first time we see the requested steps.
            if let Some(error) = error {
                if let Some(conflict) = error.downcast_ref::<crate::lane::ready::Conflict>() {
                    d.value["conflict"] = conflict.0.clone();
                }
                if error.is::<crate::lane::InvalidSteps>() || error.is::<crate::lane::WrongTarget>()
                {
                    d.value["not_run_cause"] = "invalid-request".into();
                }
                self.finish(h, d, Some(&error.to_string())).await
            } else {
                self.finish(h, d, Some("builder restarted")).await
            }
        } else {
            self.keep(h, &d.value).await;
            publish(h, &d.value, &self.lane).await
        }
    }
    async fn finish(&self, h: &dyn Hub, mut d: Doc, why: Option<&str>) -> Result<()> {
        deadline::clear(&mut d.value);
        let stop = cancel::reason(h, &d.value).await?;
        if let Some(reason) = stop.as_deref().or(why) {
            let r = &mut d.value;
            r["status"] = "not-run".into();
            r["reason"] = crate::build::not_run_reason(reason).into();
            r["ended_at"] = utc_stamp(h.clock().now()).into();
            if stop.is_some() || matches!(reason, "ended" | "builder restarted") {
                r.as_object_mut().unwrap().remove("conflict");
                r["not_run_cause"] = "ended".into();
            }
        }
        if d.value["status"] != "pass" {
            // Only of a build that passed, and a stop can come after the pass.
            d.value.as_object_mut().unwrap().remove("cxx_cache_unsaved");
        }
        if !judged(&d.value)
            && let Some(test) = asked_body(&d.value["asked"]).get("test").cloned()
        {
            d.value["test"] = test;
        }
        // The successor's claim may still be to come, so the revision alone does not do.
        ensure!(!self.fenced.is_cancelled(), "successor took over");
        self.store_result(h, &mut d).await?;
        // The row has ended now, whether or not its result can be published.
        self.keep(h, &d.value).await;
        publish(h, &d.value, &self.lane).await
    }
    async fn end(&self, h: &dyn Hub, id: &str) -> Result<Doc> {
        let d = get(h, id).await?;
        let d = if unplaced(&d.value) {
            // Maybe the end of an earlier delivery, by any builder that stopped after it.
            self.publish_ended(h, id).await?
        } else if d.value["host"] == self.lane.cfg.host {
            let (d, lost) = self.stop(h, id).await?;
            if lost {
                // No job tells the landing. Not in `end_lost`: `remove` gets there too, with
                // `cleanup` held, which this takes.
                let told = self.insist(h, id, || self.artifact_ended(h, id));
                if let Err(e) = told.await {
                    tracing::error!(%id,%e,"landing needs recovery");
                }
            }
            d
        } else {
            self.end_of_gone(h, id).await?
        };
        check_unjudged(id, &d.value)?;
        Ok(d)
    }
    // Cleanup needs a terminal record even if the build won the race with cancellation.
    /// The record, and whether this wrote its end because no job here had the build.
    async fn stop(&self, h: &dyn Hub, id: &str) -> Result<(Doc, bool)> {
        let mut updates = h.doc_watch(&key(id)).await?;
        let mut finished = self.finished.subscribe();
        loop {
            let cancel = self.active.lock().unwrap().get(id).cloned();
            if let Some(cancel) = &cancel {
                cancel.cancel();
            }
            let d = get(h, id).await?;
            ensure!(d.value["host"] == self.lane.cfg.host, "different builder");
            if !pending(&d.value) {
                return Ok((d, false));
            }
            ensure!(!self.fenced.is_cancelled(), "successor took over");
            if accepted::is_unplaced(&d.value) {
                match self.end_accepted(h, id).await? {
                    Some(ended) => return Ok((ended, false)),
                    None => continue,
                }
            }
            if cancel.is_none() {
                // Nothing here writes its end: its last write has failed, or no job had it.
                match self.end_lost(h, id).await? {
                    Some(ended) => return Ok((ended, true)),
                    // A job may have started since.
                    None => continue,
                }
            }
            tokio::select! {
                doc = updates.next() => {
                    let doc = doc.context("builder unavailable")??;
                    if !pending(&doc.value) {
                        return Ok((doc, false));
                    }
                }
                _ = finished.changed() => {}
                _ = cancelled(&self.fenced) => bail!("successor took over"),
            }
        }
    }
}

/// Whether the hub did not take or answer it, so that nothing is known against it.
pub(crate) fn is_away(e: &anyhow::Error) -> bool {
    matches!(e.downcast_ref(), Some(HubError::Unreachable { .. }))
}

/// Wait for a cancel that may have come already.
async fn cancelled(cancel: &Cancel) {
    let stop = Arc::new(tokio::sync::Notify::new());
    let wake = stop.clone();
    let _hook = cancel.hook(move || wake.notify_one());
    stop.notified().await;
}

/// How a build stands to the others of its fingerprint.
#[derive(Debug)]
enum Admitted {
    /// It does the work itself.
    Lead(Vec<StepSummary>),
    /// Another build's result answers it.
    Answer(Box<Summary>, ReuseKind),
    /// The service stops, and the build it waits for is left to the successor.
    /// Its tree was released.
    Successor,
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
    let running = Cancel::default();
    match admit_while(None, h, r, name, cancel, &running, async { Ok(()) }).await? {
        Admitted::Lead(_) => Ok(None),
        Admitted::Answer(leader, how) => Ok(Some((*leader, how))),
        Admitted::Successor => bail!("left to a successor"),
    }
}

async fn admit_while(
    worker: Option<&Worker>,
    h: &dyn Hub,
    r: &Value,
    name: &str,
    cancel: &Cancel,
    shutdown: &Cancel,
    release: impl std::future::Future<Output = Result<()>>,
) -> Result<Admitted> {
    let mut release = Some(release);
    let b = asked_body(&r["asked"]);
    if (b["measurement"] == true || b["cold"] == true) && r["replaces"].is_null() {
        return Ok(Admitted::Lead(Vec::new()));
    }
    let id = field(r, "id")?;
    // A build that a peer took over from here does other work now: the host is one of its
    // inputs.
    let here = r["host"].as_str().unwrap_or_default();
    let moved = |other: &Value| other["host"] != here && had(other, here);
    let mut attached = None;
    let stopped = Arc::new(tokio::sync::Notify::new());
    let wake = stopped.clone();
    let _hook = cancel.hook(move || wake.notify_one());
    loop {
        ensure!(!cancel.is_cancelled(), "ended");
        let mut claim = json!({"id":id});
        let mut passed = Vec::new();
        let write = if let Some(current) = h.doc_get(name).await? {
            let leader = field(&current.value, "id")?;
            if leader == id {
                let passed =
                    serde_json::from_value(current.value["passed"].clone()).unwrap_or_default();
                return Ok(Admitted::Lead(passed));
            }
            let mut d = get(h, leader).await?;
            let mut seen = std::collections::BTreeSet::new();
            while let Some(next) = d.value["replaced"]["by"].as_str()
                && next != id
                && d.value["replaced"]["ready_run"].is_null()
            {
                crate::build::check_build_id(next)?;
                ensure!(seen.insert(next.to_owned()), "invalid replacement chain");
                if let Some(free) = release.take() {
                    free.await?;
                }
                let mut watch = h.doc_watch(&key(next)).await?;
                tokio::select! {
                    biased;
                    _=stopped.notified()=>bail!("ended"),
                    v=watch.next()=>d=v.context("replacement disappeared")??,
                    _=cancelled(shutdown)=>match h.doc_get(&key(next)).await? {
                        Some(written)=>d=written,
                        None=>return Ok(Admitted::Successor)
                    }
                }
            }
            if pending(&d.value)
                && !moved(&d.value)
                && (d.value["fingerprint"].is_null() || d.value["fingerprint"] == name)
            {
                // Give the leader priority before releasing the follower's place.
                let _priority = match worker {
                    Some(worker) if turn(r) == Turn::Gate && turn(&d.value) != Turn::Gate => {
                        Some(worker.attach_gate(field(&d.value, "id")?))
                    }
                    _ => None,
                };
                if let Some(free) = release.take() {
                    free.await?;
                }
                attached = Some(d.name.clone());
                let mut watch = h.doc_watch(&d.name).await?;
                // With other inputs than before, as a release that is queued again, it may
                // lead this work no more: read the claim again.
                let inputs = d.value["fingerprint"].clone();
                while pending(&d.value) && d.value["fingerprint"] == inputs && !moved(&d.value) {
                    // A running leader ends by itself. A queued one starts only
                    // under the successor, which waits for this build to let go.
                    // One read decides both: a stop after it still wakes the wait.
                    let stopping = shutdown.is_cancelled();
                    if stopping && d.value["status"] == "queued" {
                        return Ok(Admitted::Successor);
                    }
                    tokio::select! {
                        v=watch.next()=>d=v.context("work record disappeared")??,
                        _=stopped.notified()=>bail!("ended"),
                        _=cancelled(shutdown), if !stopping=>{
                            d=h.doc_get(&d.name).await?.context("work record disappeared")?;
                        }
                    }
                }
                continue;
            }
            if d.value["fingerprint"] == name
                && d.value["replaced"].is_null()
                && r["replaces"].is_null()
                && d.value["removed"] != true
            {
                if retryable_result(&d.value) {
                    if r["purpose"] == "ready" && !pending(&d.value) {
                        passed = ready_passes(&d.value);
                        if !passed.is_empty() {
                            claim["passed"] = json!(passed);
                        }
                    }
                } else if judged(&d.value) {
                    let how = if attached.as_ref() == Some(&d.name) {
                        ReuseKind::Attached
                    } else {
                        ReuseKind::Pass
                    };
                    return Ok(Admitted::Answer(serde_json::from_value(d.value)?, how));
                }
            }
            h.doc_update(name, claim, current.revision).await
        } else {
            h.doc_create(name, claim).await
        };
        match write {
            Ok(_) => return Ok(Admitted::Lead(passed)),
            Err(HubError::Conflict { .. }) => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

// Unsupported requests have a durable answer but consume no queue or tree slot.
fn unsupported(h: &dyn Hub, r: &mut Value) {
    let b = asked_body(&r["asked"]);
    let os = b.get("platform").unwrap_or(&r["platform"]).clone();
    let cpu = b["arch"]
        .as_str()
        .unwrap_or(if os == "macos" { "aarch64" } else { "x86_64" })
        .to_owned();
    r["platform"] = os;
    r["arch"] = cpu.into();
    not_run(h, r, "no eligible builder", Some("no-builder"));
}

fn not_run(h: &dyn Hub, r: &mut Value, reason: &str, cause: Option<&str>) {
    if let Some(test) = asked_body(&r["asked"]).get("test").cloned() {
        r["test"] = test;
    }
    r["status"] = "not-run".into();
    if let Some(cause) = cause {
        r["not_run_cause"] = cause.into();
    }
    r["reason"] = crate::build::not_run_reason(reason).into();
    r["ended_at"] = utc_stamp(h.clock().now()).into();
}

/// v2's publication settlement. An event precedes its note. The immutable
/// publication ids survive a lost ack between either send and the last CAS.
fn change(r: &Value) -> About {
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
async fn publish(h: &dyn Hub, r: &Value, lane: &Arc<Lane>) -> Result<()> {
    if r["published"] == true {
        return Ok(());
    }
    let id = field(r, "id")?;
    // A build that ran has looked before. One that ended without a builder has not.
    if !judged(r) && !ids::keeps(h, r).await? {
        ids::withdraw(h, r).await?;
        return Err(IdTaken.into());
    }
    let mut body = r.clone();
    for k in [
        "gate_plan",
        "gate",
        "pack_digest",
        "reservation_ended",
        "reservation_parent",
        "transfer_until",
        "pack_bytes",
        "reservation_failed",
        "prune_pending",
    ] {
        body.as_object_mut().unwrap().remove(k);
    }
    if !judged(r) {
        body.as_object_mut().unwrap().remove("compile_only");
    }
    let about = change(r);
    for k in [
        "taking_tree",
        "openings",
        "admitted",
        "ready_key",
        "ready_main",
        "ready_placement",
        "work_key",
        "checked_base",
        "gate_place",
        "planned",
        "retry_of",
        "automatic_retry",
        "moved",
        "resolved",
        "asked",
        "published",
        "artifact_source",
        "away",
        "package_present",
        "landing",
        "landing_seq",
        "superseded_by",
        "starting_unit",
        "fingerprint",
        "replaced",
        "replacement",
        "stamp",
        "files",
        "removed",
        "gone",
    ] {
        body.as_object_mut().unwrap().remove(k);
    }
    let event = if judged(r) {
        "evt.builder.built"
    } else {
        for k in PLAN {
            body.as_object_mut().unwrap().remove(k);
        }
        "evt.builder.not_run"
    };
    // Two seats can have one written name, so a worker or topic goes by its parts only.
    let parts = &r["notify_parts"];
    let seat = match r["notify"].as_str() {
        Some(name) => Some(Seat::Control { name: name.into() }),
        None if parts.is_null() => None,
        None => Some(serde_json::from_value(parts.clone())?),
    };
    // v1 of a result has no parts and no plan. A reader of v1 would take the result for
    // unasked, or a step that the plan left out for one that ran.
    let v = if judged(r) && r["compile_only"].is_object() {
        3
    } else if judged(r) && r["purpose"] == "ready" && r["base_sha"].is_string() {
        4
    } else if judged(r) && (!parts.is_null() || PLAN.iter().any(|k| !r[*k].is_null())) {
        2
    } else {
        1
    };
    let mut draft = Draft::new(event, body.clone())
        .v(v)
        .id(format!("result-{id}"));
    if about != About::default() {
        draft = draft.about(about.clone());
    }
    h.publish(draft).await?;
    if judged(r)
        && let Some(seat) = seat
        && (r["test"].is_null() || (r["status"] == "fail" && matches!(seat, Seat::Worker { .. })))
    {
        if body["status"] == "fail"
            && body["host"] == lane.cfg.host
            && matches!(seat, Seat::Worker { .. })
        {
            let lane = Arc::clone(lane);
            let id = id.to_owned();
            body = tokio::task::spawn_blocking(move || {
                if let Ok(location) = lane.log_location(&id) {
                    crate::log::attach_failure(&location, &id, &lane.cfg.host, &mut body);
                }
                body
            })
            .await?;
        }
        let note = Draft::new("note.build", body)
            .id(format!("build-{id}"))
            .about(about);
        match &seat {
            Seat::Control { name } => h.send_note(name, note).await?,
            _ => h.send_note_to(&seat, note).await?,
        };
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

/// Every build record, for a command that looks once: one stream with the values. A running
/// builder has [`Worker::history`].
pub async fn records(h: &dyn Hub) -> Result<Vec<Value>> {
    match h.doc_hold(PREFIX).await {
        Ok(held) => {
            let docs = held.newest().await?;
            return Ok(docs.values().map(|doc| doc.value.clone()).collect());
        }
        // The relay of a turn gives one document at a time.
        Err(HubError::Invalid(_)) => {}
        Err(e) => return Err(e.into()),
    }
    let mut out = Vec::new();
    for name in h.doc_keys(PREFIX).await? {
        if let Some(d) = h.doc_get(&name).await? {
            out.push(d.value);
        }
    }
    Ok(out)
}
/// The records of [`Worker::history`], in the order of their IDs.
fn values(history: &hgl_ai_kit::HeldDocs) -> Vec<&Value> {
    history.values().map(|doc| &doc.value).collect()
}
pub(crate) fn release_units<'a>(list: &'a Value, os: &str, arch: &str) -> Result<Vec<&'a str>> {
    let mut seen = BTreeSet::new();
    let mut units = Vec::new();
    for release in list["release"].as_array().context("missing release list")? {
        for platform in release["platform"].as_array().into_iter().flatten() {
            let (name, cpu) = field(platform, "name")?
                .split_once('-')
                .context("bad platform")?;
            let cpu = if cpu == "arm64" { "aarch64" } else { cpu };
            if (name, cpu) != (os, arch) {
                continue;
            }
            for unit in platform["units"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                if unit != "release" && seen.insert(unit) {
                    ensure!(crate::recipe::unit_ok(unit), "invalid release unit");
                    units.push(unit);
                }
            }
        }
    }
    Ok(units)
}

// The passer can inspect saved records on all hosts. The destination
// additionally checks the actual directory before accepting the input.
fn package_available<'a>(
    mut rows: impl Iterator<Item = &'a Value>,
    v: &Value,
    target: &Value,
    host: &str,
    os: &str,
    arch: &str,
) -> bool {
    let usable = |r: &Value| {
        r["repo"] == target["repo"]
            && r["unit"] == v["unit"]
            && r["host"] == host
            && r["platform"] == os
            && r["arch"] == arch
            && r["status"] == "pass"
            && r["without"].is_null()
            && r["replaced"].is_null()
            && r["removed"] != true
    };
    v["purpose"] == "artifact"
        && usable(v)
        && work(v) != target["id"]
        && (v["id"] == work(v) || rows.any(|w| w["id"] == work(v) && usable(w)))
}

impl Worker {
    /// The newest package of `unit` at `version` that is here for the release `r`.
    fn package<'a>(
        &self,
        rows: &[&'a Value],
        r: &Value,
        unit: &str,
        version: &str,
    ) -> Option<&'a Value> {
        let (os, arch) = (self.lane.exec.platform(), self.lane.arch.as_str());
        let host = &self.lane.cfg.host;
        rows.iter().copied().rev().find(|v| {
            v["unit"] == unit
                && v["version"] == version
                && package_available(rows.iter().copied(), v, r, host, os.as_str(), arch)
                && self.has_package(work(v))
        })
    }
    async fn prepare_packages(
        &self,
        h: &dyn Hub,
        r: &Value,
        mut job: Prepared,
    ) -> Result<Prepared> {
        self.refresh_inputs(h, r).await?;
        let history = self.history(h).await?;
        let (worker, input) = (self.clone(), r.clone());
        self.blocking(self.writing(r)?, move || {
            worker.resolve_packages(&values(&history), &mut job, &input)?;
            Ok(job)
        })
        .await?
    }
    fn resolve_packages(&self, rows: &[&Value], job: &mut Prepared, r: &Value) -> Result<()> {
        let list = self
            .lane
            .git(&job.ws.src, &["show", "HEAD:units/release/release.toml"])?;
        let list: Value = toml::from_str(&list)?;
        let mut packed = Vec::new();
        let mut builds = BTreeSet::new();
        let os = self.lane.exec.platform().as_str();
        let arch = self.lane.arch.as_str();
        for unit in release_units(&list, os, arch)? {
            let version = self.lane.version(&job.ws.src, &crate::unit::dir(unit))?;
            let Some(found) = self.package(rows, r, unit, &version) else {
                let unit = unit.to_owned();
                return Err(MissingInput { unit, version }.into());
            };
            ensure!(
                self.lane
                    .cfg
                    .root
                    .join("artifacts")
                    .join(work(found))
                    .is_dir(),
                "artifact missing"
            );
            ensure!(builds.insert(work(found)), "duplicate release build");
            packed.push(json!({"unit":unit,"version":version,"platform":os,"arch":arch,"build":work(found)}));
        }
        job.packed = Value::Array(packed);
        job.identity.include_packages(&job.packed);
        job.opts
            .env
            .push(("HGL_AI_PACKED".into(), job.packed.to_string()));
        let root = self.lane.cfg.root.join("artifacts");
        let artifacts = self.lane.inputs(&job.ws, &root, builds)?;
        job.opts.env.push(("HGL_AI_ARTIFACTS".into(), artifacts));
        Ok(())
    }
    async fn read(&self, h: &dyn Hub, m: &Message) -> Result<Reply> {
        if m.env.kind == "req.builder.log" {
            let d = get(h, field(&m.body, "id")?).await?;
            of_own_task(m, &d.value)?;
            let owner = get(h, work(&d.value)).await?;
            ensure!(
                owner.value["host"] == self.lane.cfg.host,
                "different builder"
            );
        }
        let local = m.body["local"] == true
            && h.host() == Some(self.lane.cfg.host.as_str())
            && m.env.host.as_deref() == h.host()
            && m.env.sender.strip_prefix("tester.") == h.host();
        self.local_read_until(h, &m.env.kind, &m.body, local, m.env.until)
            .await
    }
    /// What the build `id` packed here. The artifacts of a passed build never change, so
    /// only the first piece of a build asks the hub (hgl-ai#6604). Once they are removed,
    /// the files say so.
    async fn pack(&self, h: &dyn Hub, id: &str) -> Result<Arc<ArtifactPack>> {
        if let Some(pack) = self.packs.get(id, self.lane.cfg.waits.get().artifact_cache) {
            return Ok(pack);
        }
        if let Some(reason) = self.owner_away(h, id).await? {
            bail!(reason);
        }
        let d = get(h, id).await?;
        let leader = get(h, work(&d.value)).await?;
        ensure!(
            leader.value["host"] == self.lane.cfg.host,
            "different builder"
        );
        ensure!(
            d.value["status"] == "pass" && leader.value["removed"] != true,
            "no artifacts"
        );
        let pack = Arc::new(ArtifactPack {
            compiled: leader.value["proof"] == "compiled",
            summary: serde_json::from_value(leader.value)?,
            renew_after: Default::default(),
        });
        self.packs
            .put(id, pack.clone(), self.lane.cfg.waits.get().artifact_cache);
        Ok(pack)
    }
    #[cfg(test)]
    async fn local_read(&self, h: &dyn Hub, kind: &str, b: &Value, local: bool) -> Result<Reply> {
        self.local_read_until(h, kind, b, local, None).await
    }
    async fn local_read_until(
        &self,
        h: &dyn Hub,
        kind: &str,
        b: &Value,
        local: bool,
        until: Option<hgl_ai_kit::Time>,
    ) -> Result<Reply> {
        if kind == "req.builder.artifact" {
            let root = self.lane.cfg.root.clone();
            let reader = self.pack_access.clone().read_owned().await;
            let pack = self.pack(h, field(b, "id")?).await?;
            let step = b["step"].as_str().context("no path")?.to_owned();
            let bytes = b["bytes"].as_str().map(str::to_owned);
            let large = b["large"] == true;
            #[cfg(test)]
            let before_read = self
                .lane
                .cfg
                .script
                .as_ref()
                .and_then(|script| script.artifact_read.lock().unwrap().take());
            let transfer = (pack.compiled && bytes.is_some()).then(|| pack.clone());
            let (value, _reader) = tokio::task::spawn_blocking(move || {
                let value = crate::log::artifact(
                    &root,
                    &pack.summary,
                    &step,
                    bytes.as_deref(),
                    local,
                    large,
                    #[cfg(test)]
                    before_read,
                )?;
                Ok::<_, anyhow::Error>((value, reader))
            })
            .await??;
            // Keep the read guard until the next piece or local open is
            // protected durably, before returning an offer to the tester.
            if let Some(pack) = transfer {
                let clock = h.clock();
                let deadline =
                    until.unwrap_or_else(|| clock.now() + self.lane.cfg.waits.get().reply_kept);
                // Bound even a stalled write or a wait behind another reader.
                // The tester asks for a refused piece again with a new ID.
                let held = tokio::select! {
                    biased;
                    () = clock.until(deadline) => false,
                    result = self.hold_transfer(h, &pack, deadline) => result?,
                };
                if !held {
                    return Ok(Reply::refused(
                        "transfer deadline passed, ask again with a new id",
                    ));
                }
            }
            return Ok(Reply::value(value));
        }
        let d = get(h, field(b, "id")?).await?;
        let leader = get(h, work(&d.value)).await?;
        let id = field(&leader.value, "id")?;
        let step = b["step"].as_str();
        let bytes = b["bytes"].as_str();
        let gone = || -> Result<Reply> {
            let issue = task_issue(&leader.value).context("log unavailable")?;
            Ok(Reply::value(
                json!({"gone":"with-task","task":{"repo":leader.value["repo"],"issue":issue}}),
            ))
        };
        if leader.value["gone"] == true {
            return gone();
        }
        ensure!(
            !step.is_some_and(|s| s.starts_with("artifacts/")),
            "request an artifact separately"
        );
        let lane = self.lane.clone();
        let log_id = id.to_owned();
        let dir = match tokio::task::spawn_blocking(move || lane.log_dir(&log_id)).await? {
            Ok(dir) => dir,
            Err(_) if get(h, id).await?.value["gone"] == true => return gone(),
            Err(e) => return Err(e),
        };
        let id = id.to_owned();
        let host = self.lane.cfg.host.clone();
        let step = step.map(str::to_owned);
        let bytes = bytes.map(str::to_owned);
        let has_task = task_issue(&leader.value).is_some();
        let value = tokio::task::spawn_blocking(move || {
            match crate::log::saved_redacted(&dir, &id, &host, step.as_deref(), bytes.as_deref()) {
                Ok(data) => Ok(Some(json!({"data":STANDARD.encode(data)}))),
                Err(_) if !dir.exists() && has_task => Ok(None),
                Err(e) => Err(anyhow::anyhow!("{e}")),
            }
        })
        .await??;
        match value {
            Some(value) => Ok(Reply::value(value)),
            None => gone(),
        }
    }
    async fn again(&self, h: Bus, m: &Message, old: &Value, way: &str) -> Result<Reply> {
        let made = match way {
            "fresh" => replacement_by(h.as_ref(), m, old).await?,
            _ => None,
        };
        let id = made.unwrap_or_else(|| next_id(m, way));
        self.again_as(h, m, old, way, id).await
    }
    async fn again_as(
        &self,
        h: Bus,
        m: &Message,
        old: &Value,
        way: &str,
        id: String,
    ) -> Result<Reply> {
        // One revision decides whether another build may start: a fence of the tester can come
        // at any time, and is no leave for that. Only a placed Ready gets one.
        let now = match old["ready_placement"].is_string() {
            true => Some(get(h.as_ref(), field(old, "id")?).await?),
            false => None,
        };
        let old = now.as_ref().map_or(old, |d| &d.value);
        if old["replaced"]["ready_run"].is_string() {
            // Its rebuild answers the ask. A `fresh` build of the work would be a second one.
            ensure!(
                way == "again",
                "already replaced by {0}; name that build, and see `hgl-ai build status {0}`",
                field(&old["replaced"], "by")?
            );
            let by = self.linked(h.as_ref(), old).await?;
            return Ok(Reply {
                value: Some(json!({"id":by})),
                ..Reply::accepted()
            });
        }
        let mut r = self.initial(h.as_ref(), &id, old["asked"].clone());
        if r["compile_only"]["keep"].is_object() {
            r["reservation_parent"] = old["id"].clone();
        }
        ensure!(
            way != "without" || r["compile_only"].is_null(),
            "cannot omit a compile-only step"
        );
        let leader = match &now {
            Some(d) if work(old) == old["id"] => d.clone(),
            _ => get(h.as_ref(), work(old)).await?,
        };
        let anew = way == "again" && self.placed_anew(h.as_ref(), old).await?;
        ensure!(
            leader.value["host"] == self.lane.cfg.host || anew,
            "the builder of {} has this work; if it will not come back, ask for a new build",
            field(&leader.value, "host")?
        );
        if way == "without" {
            r["without"] = field(&m.body, "value")?.into();
        } else if !old["without"].is_null() {
            r["without"] = old["without"].clone();
        }
        if way == "again" {
            if m.env.sender == "coordinator"
                && let Some(reason) = cancel::reason(h.as_ref(), old).await?
            {
                bail!(reason);
            }
            repeats(&mut r, m, old);
        } else if way == "fresh" {
            r["replaces"] = leader.value["id"].clone();
        }
        // Only this build itself, saved by an earlier delivery, was looked at before.
        let saved = h.doc_get(&key(&id)).await?;
        let known = saved.is_some_and(|s| same_build(&s.value, &r, &self.lane.cfg.host));
        if !known {
            self.stamp(h.as_ref(), &mut r).await?;
        }
        if known {
            // Submitted again as it is.
        } else if old["ready_placement"].is_string() && m.env.kind != "req.builder.again" {
            let b = asked_body(&r["asked"]);
            self.verify_ready(h.as_ref(), b, &Value::Null, ready::For::Same)
                .await?;
            r["ready_placement"] = "fresh build on the original artifact host".into();
        } else {
            // Only a new placement elects a host. A pass to the saved host
            // says nothing about which builders can serve the original ask.
            let retry = (anew && m.env.kind == "req.builder.again").then_some(m);
            self.validate_local(h.as_ref(), &r["asked"], r["without"].as_str(), retry)
                .await?;
        }
        match way {
            "fresh" => {
                ensure!(
                    judged(old),
                    "no result to replace; `hgl-ai build again {}` asks for one",
                    field(old, "id")?
                );
                let _marking = self.marking.lock().await;
                let replaced = &leader.value["replaced"];
                let borrowed = work(old) != old["id"]
                    && old["ready_placement"].is_string()
                    && (replaced.is_null() || replaced["override"] == m.env.id);
                let replaces = async {
                    if borrowed {
                        self.note_fresh(h.as_ref(), m, old).await?;
                    }
                    replace_work(h.as_ref(), m, leader, &id, &r).await
                };
                if let Err(error) = replaces.await {
                    // Each of the two writes can have taken effect. A refusal leaves neither,
                    // and otherwise the note stays until the replacement is submitted.
                    let took = self.insist(h.as_ref(), &id, || async {
                        settle_fresh(h.as_ref(), field(old, "id")?).await?;
                        let work = get(h.as_ref(), work(old)).await?.value;
                        Ok(work["replaced"]["override"] == m.env.id)
                    });
                    if !took.await? {
                        return Err(error);
                    }
                }
            }
            "without" => {
                ensure!(!pending(old), "build still pending");
                ensure!(
                    old["purpose"] == "artifact" && old["without"].is_null(),
                    "requires a complete artifact build"
                );
                let step = field(&m.body, "value")?;
                ensure!(
                    step == "pack"
                        || old["planned"].as_array().map_or_else(
                            || old["steps"]
                                .as_array()
                                .is_some_and(|rows| rows.iter().any(|s| s["name"] == step)
                                    || rows.is_empty() && !judged(old)),
                            |rows| rows.iter().any(|s| s == step)
                        ),
                    "unknown step"
                );
            }
            _ => ensure!(
                !pending(old)
                    && (!judged(old)
                        || rebuild::overridden(old)
                        || rebuild::overridden(&leader.value)),
                "build is still in force; `hgl-ai build override fresh {} --reason TEXT` replaces it",
                field(old, "id")?
            ),
        }
        if way == "fresh" {
            let of = field(&r, "replaces")?.to_owned();
            let reply = self.submit_replacement(&h, &of, r).await;
            // Now, as the ID was not reserved and could change.
            let old = field(old, "id")?;
            self.insist(h.as_ref(), old, || settle_fresh(h.as_ref(), old))
                .await?;
            return reply;
        }
        self.submit(h, r).await
    }
    /// `fresh` of the placed Ready `old`, which borrowed its result: its own record says first
    /// that this one is about to answer it, so that the fence of its tester cannot too.
    async fn note_fresh(&self, h: &dyn Hub, m: &Message, old: &Value) -> Result<()> {
        loop {
            let mut d = get(h, field(old, "id")?).await?;
            let replaced = &d.value["replaced"];
            let now = replaced["by"].as_str().unwrap_or("another");
            ensure!(
                replaced.is_null() || replaced["override"] == m.env.id,
                "already replaced by {now}; name that build, and see `hgl-ai build status {now}`"
            );
            if !replaced.is_null() || d.value["freshening"] == m.env.id {
                return Ok(());
            }
            // In the place of one that stopped before it replaced the work.
            d.value["freshening"] = m.env.id.clone().into();
            match h.doc_update(&d.name, d.value, d.revision).await {
                Ok(_) => return Ok(()),
                Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
    /// The rebuild that the fence of the placed Ready `id` has linked. Without one the record
    /// gets a new revision. A fence that read the former one looks again, and finds that the
    /// work is replaced.
    async fn linked_or_kept(&self, h: &dyn Hub, id: &str) -> Result<Option<String>> {
        loop {
            let d = get(h, id).await?;
            if let Some(by) = rebuild::rebuild_of(&d.value) {
                return Ok(Some(by.to_owned()));
            }
            match h.doc_update(&d.name, d.value, d.revision).await {
                Ok(_) => return Ok(None),
                Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
    /// After `fresh` of `old`: ask again for each other request whose answer was the result
    /// that is now replaced, where its asker has asked nothing since (hgl-ai#3847). Each
    /// takes over the new result. Gives the new builds, and the old ones that still need
    /// `again`.
    async fn answer_again(
        &self,
        h: &Bus,
        m: &Message,
        old: &Value,
    ) -> Result<(Vec<String>, Vec<String>)> {
        let history = self.history(h.as_ref()).await?;
        let mut rows = values(&history);
        let next = |r: &Value| next_id(m, &format!("fresh-{}", r["id"]));
        // After a redelivery these are there already.
        let mut own: BTreeSet<_> = rows.iter().map(|r| next(r)).collect();
        own.extend(replacement_by(h.as_ref(), m, old).await?);
        rows.retain(|r| {
            r["asked"]["request"].is_object()
                && r["id"].as_str().is_some_and(|id| !own.contains(id))
        });
        // The ids begin with the time of the ask.
        rows.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
        let mut last = BTreeMap::new();
        for r in rows {
            let of = [
                "repo",
                "unit",
                "purpose",
                "platform",
                "arch",
                "notify",
                "notify_parts",
            ];
            let asker = (task_issue(r), of.map(|k| r[k].to_string()));
            last.insert(asker, r);
        }
        let (mut answers, mut left) = (Vec::new(), Vec::new());
        last.retain(|_, r| {
            work(r) == work(old) && r["id"] != old["id"] && judged(r) && r["gone"] != true
        });
        for r in last.into_values() {
            let id = field(r, "id")?;
            // Its tester's fence has a rebuild under way, which uses no former result.
            if r["ready_placement"].is_string()
                && let Some(by) = self.linked_or_kept(h.as_ref(), id).await?
            {
                answers.push(by);
                continue;
            }
            if r["host"] != self.lane.cfg.host {
                left.push(id.to_owned());
                continue;
            }
            let by = next(r);
            let again = self.again_as(h.clone(), m, r, "again", by.clone());
            match again.await {
                Ok(_) => answers.push(by),
                Err(error) => {
                    tracing::warn!(%id, %error, "a build is not answered again");
                    left.push(id.to_owned());
                }
            }
        }
        Ok((answers, left))
    }
    /// Whether this host has the build `r`, and it is of the task.
    fn of_task_here(&self, r: &Value, repo: &str, issue: u64) -> bool {
        r["repo"] == repo && task_issue(r) == Some(issue) && r["host"] == self.lane.cfg.host
    }
    /// Stop what `end`, told by the decision `by`, ends here of the task, and remove its place
    /// and outputs. Why the place and the outputs stay, if nothing proves that the place is
    /// the one that ended.
    async fn remove(
        &self,
        h: &dyn Hub,
        repo: &str,
        issue: u64,
        end: &landing::Ending,
        by: String,
    ) -> Result<Option<&'static str>> {
        let history = self.history(h).await?;
        // Before the stops: each writes the record, which can be all that dates a build.
        let over: BTreeSet<String> = landing::docs_of(&history, repo, issue)
            .into_iter()
            .filter(|doc| end.ends(doc) == Some(true))
            .filter_map(|doc| doc.value["id"].as_str().map(str::to_owned))
            .collect();
        for id in &over {
            let r = &history[&key(id)].value;
            if !pending(r) || !self.of_task_here(r, repo, issue) {
                continue;
            }
            // The caller tries again.
            ensure!(
                !self.not_followed_yet(id),
                "another process of this host still runs the build {id}"
            );
            self.stop(h, id).await?;
        }
        drop(history);
        let host = &self.lane.cfg.host;
        // Also of a build that has moved to another host since.
        let history = self.history(h).await?;
        let docs = landing::docs_of(&history, repo, issue);
        let (openings, unproven) = landing::openings(&docs, host, end, &over);
        drop(docs);
        drop(history);
        let place = format!("{host}={repo}={issue}");
        match self.remove_openings(h, place, openings, end, by).await? {
            Removal::Void => return Ok(Some(landing::REMADE)),
            Removal::Other if unproven => {
                return Ok(Some(
                    "no build has on record that the place was opened before the end",
                ));
            }
            Removal::Gone | Removal::Other => {}
        }
        self.drop_task_outputs(h, repo, issue, end, &over).await?;
        Ok(None)
    }
    /// Try each of the openings until the place is gone. An opening holds within one EVT, and
    /// the checkouts can be a long wait away, so each removal asks for EVT on its own.
    async fn remove_openings(
        &self,
        h: &dyn Hub,
        place: String,
        openings: Vec<String>,
        end: &landing::Ending,
        by: String,
    ) -> Result<Removal> {
        let lane = self.lane.clone();
        let (ask, mut asks) =
            tokio::sync::mpsc::unbounded_channel::<tokio::sync::oneshot::Sender<bool>>();
        let removal = self.on_checkout(move || {
            for opening in &openings {
                // Nobody answers once the caller is gone. Then nothing is removed.
                let holds = || {
                    let (tell, told) = tokio::sync::oneshot::channel();
                    ask.send(tell).ok().context("the cleanup has ended")?;
                    told.blocking_recv().context("EVT is not known")
                };
                let removed = lane.remove_opening(&place, opening, &by, holds)?;
                if removed != Removal::Other {
                    return Ok(removed);
                }
            }
            Ok(Removal::Other)
        });
        tokio::pin!(removal);
        loop {
            tokio::select! {
                removed = &mut removal => return removed,
                Some(tell) = asks.recv() => {
                    let holds = landing::evt_made(h).await? == end.evt;
                    let _ = tell.send(holds);
                }
            }
        }
    }
    /// Of the builds that `end` ends, `over` among them, and of none that was asked for since.
    async fn drop_task_outputs(
        &self,
        h: &dyn Hub,
        repo: &str,
        issue: u64,
        end: &landing::Ending,
        over: &BTreeSet<String>,
    ) -> Result<()> {
        let history = self.history(h).await?;
        for doc in history.values() {
            let r = &doc.value;
            if !self.of_task_here(r, repo, issue) {
                continue;
            }
            let id = field(r, "id")?;
            if !over.contains(id) && end.ends(doc) != Some(true) {
                continue;
            }
            let retained = history.values().any(|v| {
                let v = &v.value;
                v["purpose"] == "artifact" && v["status"] == "pass" && work(v) == id
            });
            self.mark_gone(h, id, retained).await?;
        }
        Ok(())
    }
    async fn mark_gone(&self, h: &dyn Hub, id: &str, retained: bool) -> Result<()> {
        crate::build::check_build_id(id)?;
        let _access = self.pack_access.write().await;
        let _changes = self.pack_changes.lock().await;
        let deferred = !retained && self.protected(h, id).await?;
        let retained = retained || deferred;
        if !retained {
            let path = self.lane.cfg.root.join("artifacts").join(id);
            if path.exists() {
                std::fs::remove_dir_all(path)?;
            }
        }
        // Publishing the final result can still advance the same record.
        loop {
            let mut d = get(h, id).await?;
            d.value["gone"] = true.into();
            if deferred {
                d.value["prune_pending"] = true.into();
            } else {
                d.value.as_object_mut().unwrap().remove("prune_pending");
            }
            if !retained {
                d.value["removed"] = true.into();
                // Thousands of names, which nobody can fetch any more, and each builder
                // holds all records.
                if d.value["unit"].as_str().is_some_and(crate::unit::is_area) {
                    for step in d.value["steps"].as_array_mut().into_iter().flatten() {
                        if let Some(step) = step.as_object_mut() {
                            step.remove("artifacts");
                        }
                    }
                }
            }
            match h.doc_update(&d.name, d.value, d.revision).await {
                Ok(_) => break,
                Err(HubError::Conflict { .. }) => continue,
                Err(e) => return Err(e.into()),
            }
        }
        self.lane.forget_log(id)
    }
}

impl Worker {
    async fn request(&self, h: Bus, m: &Message) -> Result<Reply> {
        self.check_identity(h.as_ref())?;
        match m.env.kind.as_str() {
            "req.builder.gate" => self.gate(h.as_ref(), m).await,
            "req.builder.release-pack" => self.release_pack(h.as_ref(), m).await,
            "req.builder.cancel" => self.cancel_work(h.as_ref(), m).await,
            "req.builder.run" => {
                let id = field(&m.body, "id")?;
                let asked = json!({"request":m.to_json()});
                crate::build::check_build_id(id)?;
                let mut r = self.initial(h.as_ref(), id, asked);
                if h.host().is_some()
                    && let Some(reply) = self.accept_ready(h.as_ref(), m, None).await?
                {
                    return Ok(reply);
                }
                if h.doc_get(&key(id)).await?.is_some() {
                    return self.submit(h, r).await;
                }
                self.check_deadline(h.as_ref(), &r)?;
                self.stamp(h.as_ref(), &mut r).await?;
                if h.host().is_some() {
                    self.admit_request(h.as_ref(), m, &mut r).await?;
                    if !pending(&r) {
                        return self.submit(h, r).await;
                    }
                }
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
                // The kit gives a request again with a later time where no answer came back.
                let first = match h.host().is_some() && doc.value["purpose"] == "ready" {
                    true => Some(as_first_asked(h.as_ref(), m, None).await?),
                    false => None,
                };
                let m = first.as_ref().unwrap_or(m);
                let fenced = doc.value["replaced"]["ready_run"].is_string();
                if !fenced {
                    let old = &doc.value;
                    if let Some(reply) = self.accept_ready(h.as_ref(), m, Some(old)).await? {
                        return Ok(reply);
                    }
                    if !self.placed_anew(h.as_ref(), old).await? {
                        self.owner_here(h.as_ref(), m).await?;
                    }
                }
                self.again(h, m, &doc.value, "again").await
            }
            "req.builder.log" => {
                self.owner_here(h.as_ref(), m).await?;
                self.read(h.as_ref(), m).await
            }
            "req.builder.artifact" => match self.replies.taken(h.as_ref(), m) {
                Some(gone) => Ok(gone),
                None => self.read(h.as_ref(), m).await,
            },
            _ => bail!("unknown request"),
        }
    }
    /// Persist the join before acknowledging the event. The owner uses its own
    /// hub for removal, including after an unskip closes the delivery's hub.
    async fn deliver(&self, h: Bus, m: &Message) -> Result<()> {
        self.check_identity(h.as_ref())?;
        let b = &m.body;
        if m.env.kind == "evt.lander.landed" {
            let main = field(&b["merge"], "resulting_main")?;
            let change = m.env.about.as_ref().context("missing landing")?;
            let repo = change.repo.as_deref().context("no repository")?;
            let issue = change.issue.or(change.pr).context("no landing task")?;
            let mut builds = Vec::new();
            let mut units: Vec<_> = b["units"].as_array().context("no units")?.iter().collect();
            if h.host().is_some() {
                // Register all producers before their release, in either delivery order.
                units.sort_by_key(|u| u["unit"] == "release");
            }
            for unit in units {
                let name = field(unit, "unit")?;
                // Older landings name them. They run nowhere, so there is no artifact.
                if crate::unit::is_area(name) {
                    continue;
                }
                for platform in unit["platforms"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    let (os, arch) = platform.split_once('-').context("bad platform")?;
                    let mut id = next_id(m, &format!("{name}-{platform}"));
                    let asked = |id: &str| {
                        let arch = if arch == "arm64" { "aarch64" } else { arch };
                        let body = json!({"repo":repo,"id":id,"unit":name,"head":main,
                            "purpose":"artifact","platform":os,"arch":arch});
                        json!({"event":{"kind":m.env.kind,"id":m.env.id,"body":body}})
                    };
                    if h.host().is_some() {
                        // An ID that is held for another build stays that one's, so another
                        // delivery comes to the same one again.
                        for n in 1.. {
                            let placed =
                                self.place_artifact(h.clone(), &id, issue, asked(&id), m.place.seq);
                            match placed.await {
                                Err(error) if error.is::<IdTaken>() => {
                                    id = next_id(m, &format!("{name}-{platform}-{n}"));
                                }
                                done => {
                                    done?;
                                    break;
                                }
                            }
                        }
                    } else {
                        let asked = asked(&id);
                        let mut r = self.initial(h.as_ref(), &id, asked);
                        r["landing"] = issue.into();
                        r["landing_seq"] = m.place.seq.into();
                        self.submit(h.clone(), r).await?;
                    }
                    builds.push(id);
                }
            }
            if let Some(part) = self.landing_part(h.as_ref(), m, builds).await? {
                self.queue_landing(h.as_ref(), repo, issue, part).await?;
                if change.issue.is_none() {
                    // The end can be on record under the issue, and wait for this.
                    self.retry_landing.notify_one();
                }
            }
        } else if landing::is_end_decision(m) {
            let task = m.env.about.as_ref().context("no task")?;
            let repo = task.repo.as_deref().context("missing repo")?;
            let issue = task.issue.context("no issue")?;
            let (end, _) = self.end_part(h.as_ref(), m, repo, issue).await?;
            self.queue_landing(h.as_ref(), repo, issue, end).await?;
        }
        Ok(())
    }
    async fn way(&self, h: Bus, m: &Message, ov: &Override) -> Result<Changed> {
        self.check_identity(h.as_ref())?;
        let item = &m.body["item"];
        let mut change = Changed::default();
        match ov.way.as_str() {
            "tree-remove" => {
                let _lock = self.cleanup.lock().await;
                let history = self.history(h.as_ref()).await?;
                let changed = self.remove_override(item).await?;
                if let [_, repo, number] =
                    field(item, "id")?.split('=').collect::<Vec<_>>().as_slice()
                {
                    let issue = number.parse::<u64>()?;
                    if self.finish_salvage(h.as_ref(), repo, issue).await? {
                        return Ok(changed);
                    }
                    for doc in history.values() {
                        let row = &doc.value;
                        // A build that waits for another's result has freed its
                        // tree. It still writes its answer at the revision it read.
                        if !self.of_task_here(row, repo, issue)
                            || row["gone"] == true
                            || pending(row)
                        {
                            continue;
                        }
                        self.mark_gone(h.as_ref(), field(row, "id")?, true).await?;
                    }
                }
                return Ok(changed);
            }
            "settle" => return self.set_aside(h.as_ref(), m, item).await,
            "retire" | "resume" => {
                let host = field(item, "id")?;
                return self.set_control(h.as_ref(), m, &ov.way, host).await;
            }
            "recipe" => {
                ensure!(
                    item.get("host").is_none() || item["host"] == self.lane.cfg.host,
                    "different recipe host"
                );
                if let Some(here) = h.host() {
                    ensure!(
                        m.env.host.as_deref() == Some(here),
                        "address recipe activation to a builder host"
                    );
                }
                let unit = field(item, "id")?.to_owned();
                let repo = match item.get("repo") {
                    Some(repo) => repo.as_str().context("invalid repository")?.to_owned(),
                    None => crate::unit::HOME.into(),
                };
                let admin = self.admin.clone();
                let (of, name) = (repo.clone(), unit.clone());
                let guard = self
                    .slots
                    .try_activation()
                    .context("another recipe activation is still running")?;
                self.on_checkout(move || {
                    let _guard = guard;
                    admin.refresh(&of, &name)
                })
                .await?;
                if h.host().is_some() {
                    self.share_placements(h.as_ref(), Some(&unit)).await?;
                }
                change.after = Some(json!({"repo":repo,"unit":unit}));
            }
            way => {
                let id = field(item, "id")?;
                let unclaimed = way == "end" && h.doc_get(&key(id)).await?.is_none();
                let ended = match unclaimed {
                    true => self.end_claim(&h, id).await?,
                    false if way == "end" => self.end_accepted(h.as_ref(), id).await?,
                    false => None,
                };
                if let Some(ended) = ended
                    && !pending(&ended.value)
                {
                    // Its builder may have built it meanwhile.
                    check_unjudged(id, &ended.value)?;
                    change.revision = Some(ended.revision.0);
                    change.after = Some(ended.value);
                    return Ok(change);
                }
                let d = get(h.as_ref(), id).await?;
                change.before = Some(d.value.clone());
                if way == "end" {
                    let ended = self.end(h.as_ref(), id).await?;
                    change.revision = Some(ended.revision.0);
                    change.after = Some(ended.value);
                } else {
                    let made = match way {
                        "fresh" => replacement_by(h.as_ref(), m, &d.value).await?,
                        _ => None,
                    };
                    let m = &as_first_asked(h.as_ref(), m, made.as_deref()).await?;
                    change.after = self.again(h.clone(), m, &d.value, way).await?.value;
                    if way == "fresh"
                        && let Some(after) = &mut change.after
                    {
                        // The replacement is made, so this does not fail the override.
                        match self.answer_again(&h, m, &d.value).await {
                            Ok((answers, left)) => {
                                after["answers"] = answers.into();
                                after["again"] = left.into();
                            }
                            Err(error) => {
                                tracing::warn!(%id, %error, "who had the old result is not known");
                            }
                        }
                    }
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
