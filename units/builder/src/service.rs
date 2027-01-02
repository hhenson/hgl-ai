//! The v2 builder inbox is now the kit's request service. A request is
//! accepted only after the first durable write. A stopped worker leaves
//! enough on the hub to finish publication after a restart.
use crate::{
    admit,
    build::{BuildStatus, ReuseKind, StepStatus, StepSummary, Summary},
    exec::Cancel,
    lane::{Lane, Prepared, Removal, field, gates::Outcome, task_issue},
    rank,
    request::{self, asked_body},
};
use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::STANDARD};
use futures::StreamExt;
use hgl_ai_kit::{
    About, Changed, Ctx, Doc, Draft, Handled, Hub, HubError, Message, Override, Reply, Service,
    Unit, WayOutcome, clock::utc_stamp, hub::Seat, rank::Rank, testing::player::Contracts,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{Arc, Mutex},
};
mod fixed;
mod outputs;
mod packages;
mod record;
mod renewal;
mod restart;
mod result;
mod run;
#[allow(unused_imports)]
use outputs::*;
#[allow(unused_imports)]
pub(crate) use packages::release_units;
#[allow(unused_imports)]
use packages::*;
#[allow(unused_imports)]
pub(crate) use record::documents;
pub use record::records;
#[allow(unused_imports)]
use record::*;
#[allow(unused_imports)]
pub(crate) use record::{saved_host, saved_work};
#[allow(unused_imports)]
use renewal::*;
#[allow(unused_imports)]
use restart::*;
#[allow(unused_imports)]
pub(crate) use result::is_away;
#[allow(unused_imports)]
use result::*;
#[allow(unused_imports)]
use run::*;
mod absent;
mod accepted;
mod admin;
pub(crate) mod alive;
mod authors;
mod gate;
mod reservations;
pub use admin::Admin;
mod beside;
mod budget;
mod cancel;
mod deadline;
pub(crate) use accepted::is_unplaced;
pub(crate) use alive::stand_in;
pub(crate) use deadline::{running_steps, suspend as suspend_budget};
mod fault;
mod gone;
mod handover;
mod ids;
mod inventory;
mod landing;
pub(crate) mod left;
pub(crate) use landing::{CLAIMS, claim_doc};
mod listed;
use listed::listed;
mod offer;
mod owner;
mod programs;
pub(crate) use crate::waits::follow_waits;
#[cfg(test)]
pub(crate) use owner::replace;
pub(crate) use owner::{restore_waits, waits_doc};
mod progress;
use progress::{Row, cut_short, waits_no_more};
mod queue;
pub(crate) use queue::{SETTINGS_FAULT, no_test_slot, test_repo};
use routing::ready;
mod rebuild;
pub(crate) mod replies;
pub(crate) mod resources;
mod routing;
pub(crate) use routing::check_identity;
mod stalls;
pub(crate) mod standby;
pub(crate) use stalls::note_written;
mod superseded;
pub(crate) use superseded::by_author;
#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) use tests::faulty::{Fault, Faulty};
type Bus = Arc<dyn Hub>;

pub(crate) const PREFIX: &str = "doc.builder.build.";
/// What a record says of the plan of a whole repository (hgl-ai#3548).
const PLAN: [&str; 2] = ["compared", "test_plan"];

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
            .read_only(&["artifact", "log", "program"])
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
            "req.builder.run" if m.env.v == 4 => "req.builder.run.v4".into(),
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
                checks.extend(self.jobs.placement_check());
            }
            checks.extend(self.jobs.left_check());
            checks.extend(self.jobs.kept_records_check());
            checks.push(self.jobs.authors_check(ctx.hub.clock().now()));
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
        if deferred_request(m) && m.env.reply.is_some() {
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
        let reply = if deferred_request(m) && reply.state == hgl_ai_kit::State::Accepted {
            match self.jobs.request(ctx.hub.clone(), m).await {
                Ok(reply) => reply,
                Err(error) if is_away(&error) || error.is::<fixed::Verifying>() => {
                    return Ok(false);
                }
                Err(error) => Reply::refused(error.to_string()),
            }
        } else {
            reply
        };
        match self.jobs.replies.answer(&ctx.hub, m, reply).await {
            Err(HubError::Unreachable { .. }) if deferred_request(m) => Ok(false),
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
        self.jobs.tree_override(ctx.hub.clone(), m, ov).await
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

fn deferred_request(m: &Message) -> bool {
    matches!(
        m.env.kind.as_str(),
        "req.builder.artifact" | "req.builder.gate" | "req.builder.program"
    ) || (m.env.kind == "req.builder.run" && m.env.v == 4)
}

#[derive(PartialEq)]
enum Creation {
    New,
    Uncertain,
    Saved,
}

#[derive(Clone)]
pub struct Worker {
    lane: Arc<Lane>,
    #[cfg(all(test, feature = "integration"))]
    missing_input: Option<Arc<tokio::sync::Barrier>>,
    admin: Arc<dyn Admin>,
    verifying: Arc<Mutex<HashMap<String, fixed::Verification>>>,
    history: Arc<listed::Builds>,
    placement_faults: Arc<Mutex<BTreeMap<&'static str, String>>>,
    retirements: Arc<tokio::sync::OnceCell<hgl_ai_kit::Held>>,
    tester_runs: Arc<tokio::sync::OnceCell<hgl_ai_kit::Held>>,
    artifact_claims: Arc<tokio::sync::OnceCell<hgl_ai_kit::Held>>,
    salvages: Arc<tokio::sync::OnceCell<hgl_ai_kit::Held>>,
    active: Arc<Mutex<HashMap<String, Cancel>>>,
    slots: queue::Places,
    authors: authors::Waiting,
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
    /// What the last look at the left places found, and what asks for the next one.
    left_seen: Arc<tokio::sync::watch::Sender<Option<hgl_ai_kit::Check>>>,
    left_look: Arc<tokio::sync::Notify>,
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
    refusals: Arc<stalls::Refusals>,
    cleanup_warnings: Arc<Mutex<[Option<String>; 3]>>,
    /// The builds that this process runs, for the others of this host.
    live: Arc<crate::live::Live>,
    /// The programs of landed main that the turns of authors run.
    programs: Arc<programs::Programs>,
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
            programs: Arc::new(programs::Programs::new(lane.clone())),
            beside: Default::default(),
            finished: Default::default(),
            shows: Default::default(),
            admin: lane.clone(),
            verifying: Default::default(),
            history: Default::default(),
            placement_faults: Default::default(),
            retirements: Default::default(),
            tester_runs: Default::default(),
            artifact_claims: Default::default(),
            pack_access: Default::default(),
            pack_changes: Default::default(),
            lane,
            #[cfg(all(test, feature = "integration"))]
            missing_input: None,
            active: Default::default(),
            slots: queue::Places::new(slots),
            authors: Default::default(),
            reserved: Default::default(),
            replies,
            packs: Default::default(),
            unsubmitted: Default::default(),
            claims_seen: Default::default(),
            left_seen: Default::default(),
            salvages: Default::default(),
            left_look: Default::default(),
            landing_saved: Default::default(),
            saved_landings: Default::default(),
            retry_landing: Default::default(),
            tree_overrides: Default::default(),
            end_scan: Default::default(),
            faults: Default::default(),
            cleanup: Default::default(),
            checkouts: Default::default(),
            kept: Default::default(),
            refusals: Default::default(),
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
        let read = self.history.newest(h).await;
        read.map_err(|error| match listed::Unlisted::of(&error) {
            Some(unlisted) => anyhow::Error::new(error).context(unlisted),
            None => error.into(),
        })
    }
    pub fn with_admin(mut self, admin: Arc<dyn Admin>) -> Self {
        self.admin = admin;
        self
    }
    pub fn with_test_slots(self, tests: BTreeMap<String, u32>) -> Self {
        self.slots.configure(
            self.slots.limit(),
            tests,
            BTreeMap::new(),
            rank::Order::default(),
        );
        self
    }
    /// The record of a build for what was `asked`. Its `rank` is made here, as if asked now.
    /// [`renewal::date`] gives it the time of its request or landing, a move keeps the rank,
    /// and the line adds the priority of the task.
    fn initial(&self, h: &dyn Hub, id: &str, asked: Value) -> Value {
        let b = asked_body(&asked);
        let now = h.clock().now();
        let rank = Rank {
            asked: Some(now),
            ..rank::of(b["purpose"].as_str().unwrap_or_default())
        };
        let mut r = json!({"v":1,"repo":b["repo"],"id":id,"unit":b["unit"],"purpose":b["purpose"],
            "host":self.lane.cfg.host,"platform":self.lane.exec.platform(),"arch":self.lane.arch,
            "executor":self.lane.exec.kind(),"builder_job":true,"started_at":utc_stamp(now),
            "rank":rank,"log_dir":"","steps":[],"status":"queued"});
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
    /// [`Self::stamp`] of the build that `m` asks for. Two asks can come between the same two
    /// events, so an author's build, whose last attempt tells the author, also has the place
    /// of its request.
    async fn stamp_asked(&self, h: &dyn Hub, m: &Message, r: &mut Value) -> Result<()> {
        self.stamp(h, r).await?;
        if superseded::by_author(r) {
            r["admitted"]["req"] = superseded::asked_at(h, m).await?.into();
        }
        Ok(())
    }
    /// The successor may already have scanned the queue before a create,
    /// replacement mark or renumber commits. Finish the submission even
    /// across a fence. Only start_queued decides which owner runs it.
    async fn finish_submission<T, F: Future<Output = Result<T>>>(
        &self,
        h: &dyn Hub,
        id: &str,
        step: impl Fn() -> F,
    ) -> Result<T> {
        loop {
            match step().await {
                Err(error) if is_away(&error) => {
                    self.pause_submission(h, id, &error).await;
                }
                result => return result,
            }
        }
    }

    async fn pause_submission(&self, h: &dyn Hub, id: &str, error: &anyhow::Error) {
        tracing::warn!(%id, %error, "retrying build submission");
        self.result_pause(h).await;
    }

    async fn submit(&self, h: Bus, mut r: Value) -> Result<Reply> {
        let id = field(&r, "id")?.to_owned();
        let mut creation = Creation::New;
        loop {
            match self.submit_once(&h, &mut r, &mut creation).await {
                Err(error) if is_away(&error) => {
                    self.pause_submission(h.as_ref(), &id, &error).await;
                }
                result => return result,
            }
        }
    }
    async fn submit_once(&self, h: &Bus, r: &mut Value, creation: &mut Creation) -> Result<Reply> {
        let hub = h.as_ref();
        let saved = if *creation == Creation::Uncertain {
            let saved = hub.doc_get(&key(field(r, "id")?)).await?;
            if saved.is_none() {
                *creation = Creation::New;
            }
            saved
        } else {
            None
        };
        let creating = if *creation == Creation::New && r["reservation_parent"].is_string() {
            let guard = self.pack_changes.lock().await;
            self.inherit_end(h.as_ref(), r).await?;
            Some(guard)
        } else {
            None
        };
        let id = field(r, "id")?;
        crate::build::check_build_id(id)?;
        let existing = if saved.is_some() {
            saved
        } else if *creation == Creation::Saved {
            // Recheck the record after a failed ID check or wake. It may have moved.
            Some(get(hub, id).await?)
        } else if creating.is_none()
            && let Err(error) = self.check_deadline(hub, r)
        {
            // An earlier acceptance stands even if its reservation has expired.
            Some(hub.doc_get(&key(id)).await?.ok_or(error)?)
        } else {
            let write = h.doc_create(&key(id), r.clone()).await;
            drop(creating);
            match write {
                Ok(_) => {
                    *creation = Creation::Saved;
                    None
                }
                Err(HubError::Conflict { .. }) => {
                    Some(hub.doc_get(&key(id)).await?.ok_or(Withdrawn)?)
                }
                Err(error @ HubError::Unreachable { .. }) => {
                    // Remember the write even if the readback also loses its reply.
                    *creation = Creation::Uncertain;
                    Some(hub.doc_get(&key(id)).await?.ok_or(error)?)
                }
                Err(error) => return Err(error.into()),
            }
        };
        let row = existing.as_ref().map_or(&*r, |d| &d.value);
        if existing.is_some() && (row["id"] != id || !same_build(row, r, &self.lane.cfg.host)) {
            return Err(IdTaken.into());
        }
        if *creation == Creation::Uncertain {
            // A replay can match same_build while carrying a new envelope.
            *creation = if ["asked", "started_at", "admitted"]
                .iter()
                .all(|k| row[*k] == r[*k])
            {
                Creation::Saved
            } else {
                Creation::New
            };
        }
        if row["reservation_parent"].is_string() && row["status"] == "queued" {
            self.reconcile_retry(hub, id).await?;
        }
        // Only now: the ID may have been kept meanwhile, for a build that found no record.
        if !ids::keeps(hub, row).await? {
            ids::withdraw(hub, row).await?;
            return Err(IdTaken.into());
        }
        if row["host"] == self.lane.cfg.host {
            if row["status"] == "queued" {
                self.start_queued(h.clone(), id).await?;
            } else if existing.is_none() || row["status"] == "not-run" {
                publish(hub, row, &self.lane).await?;
            }
        }
        self.end_older(hub, r).await;
        Ok(Reply {
            value: Some(json!({"id":id})),
            repeated: *creation != Creation::Saved,
            ..Reply::accepted()
        })
    }
    /// `why`: the operator's reason, for a build whose builder is gone.
    async fn end(&self, h: &dyn Hub, id: &str, why: Option<&str>) -> Result<Doc> {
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
            self.end_of_gone(h, id, why).await?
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
                match self.end_accepted(h, id, None).await? {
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
                if m.env.v == 4 {
                    self.admit_main(h.as_ref(), m, &mut r).await?;
                }
                if h.host().is_some()
                    && let Some(reply) = self.accept_ready(h.as_ref(), m, None).await?
                {
                    return Ok(reply);
                }
                if h.doc_get(&key(id)).await?.is_some() {
                    return self.submit(h, r).await;
                }
                if let Some(why) = self.barred_here(&r["asked"]["request"]) {
                    bail!(why);
                }
                self.check_deadline(h.as_ref(), &r)?;
                date(h.as_ref(), m, &mut r);
                self.stamp_asked(h.as_ref(), m, &mut r).await?;
                self.note_order(h.as_ref(), m, &mut r).await?;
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
                if let Some(why) = self.no_test_slot_here(&r) {
                    if authors::answerable(&r) {
                        if let Some(by) = self.superseded(h.as_ref(), &r).await? {
                            let reason = superseded::reason(&by);
                            r["superseded_by"] = by.into();
                            not_run(h.as_ref(), &mut r, &reason, Some("ended"));
                        } else {
                            not_run(h.as_ref(), &mut r, &why, None);
                            r["note_owed"] = true.into();
                        }
                        return self.submit(h, r).await;
                    }
                    bail!(why);
                }
                self.submit(h, r).await
            }
            "req.builder.again" => {
                let doc = get(h.as_ref(), field(&m.body, "id")?).await?;
                // Its author has the answer, and asks anew if need be. Before any way to a
                // new build, also one that has no host yet.
                ensure!(
                    m.env.sender != "coordinator" || doc.value["note_owed"] != true,
                    "{}",
                    doc.value["reason"].as_str().unwrap_or("ended for good")
                );
                ensure!(doc.value["purpose"] != "main", "ask for a new main batch");
                // The kit gives a request again with a later time where no answer came back.
                let by_room = doc.value["purpose"] == "ready" || superseded::by_author(&doc.value);
                let first = match h.host().is_some() && by_room {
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
                // A retry is accepted anew, and one that is there already is not.
                if let Some(why) = self.barred_here(&doc.value["asked"]["request"])
                    && h.doc_get(&key(&next_id(m, "again"))).await?.is_none()
                {
                    bail!(why);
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
            "req.builder.program" => match self.replies.taken(h.as_ref(), m) {
                Some(gone) => Ok(gone),
                None => self.read_program(h.as_ref(), m).await,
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
                            let placed = self.place_artifact(h.clone(), &id, issue, asked(&id), m);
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
                        date(h.as_ref(), m, &mut r);
                        // The event service owns retries and must be able to
                        // mark the landing stuck for skip and unskip.
                        let mut created = Creation::New;
                        self.submit_once(&h, &mut r, &mut created).await?;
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
            self.landed_programs(repo);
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
            "tree-remove" => return self.remove_override(h.as_ref(), item, &m.env.id).await,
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
                    false if way == "end" => {
                        let reason = field(&m.body, "reason")?;
                        self.end_accepted(h.as_ref(), id, Some(reason)).await?
                    }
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
                    let reason = field(&m.body, "reason")?;
                    let wished = self.place_wish(h.as_ref(), id, reason).await?;
                    let ended = self.end(h.as_ref(), id, Some(reason)).await;
                    if let Some(wished) = wished {
                        match &ended {
                            Ok(_) => self.end_obeyed(h.as_ref(), id).await,
                            Err(_) => self.unwish_end(h.as_ref(), id, wished).await,
                        }
                    }
                    let ended = ended?;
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
