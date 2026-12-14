//! Release builds belong to a single publication attempt. Journal both
//! requests before sending either. Never journal a pass: read both protected
//! receipts against the active recipe again before publication.

use hgl_ai_build_client::{Recipe, request, store};
use hgl_ai_bus::Bus;
use hgl_ai_proto::build::{
    BUILD_VERSION, BuildJob, BuildStatus, Platform, RELEASE_BUILD_VERSION, ReceiptCheck,
    ReceiptGeneration, ReceiptTrust, StepSelection, StepStatus, Summary, Trigger, builder_inbox,
    new_build_id, reply_seat,
};
use serde::{Deserialize, Serialize};

use crate::{Error, Result, invalid, release_back::port::BoxFuture};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Requests {
    repo: String,
    commit: String,
    revision: u64,
    stream: String,
    /// Ignore all deliveries preceding the reservation, including any
    /// previous use of a colliding build ID.
    from: u64,
    linux: Request,
    macos: Request,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Request {
    id: String,
    builder: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    Pending(String),
    Failed(String),
    Passed,
}

pub trait Fleet: Send + Sync {
    fn plan<'a>(&'a self, repo: &'a str, commit: &'a str) -> BoxFuture<'a, Result<Requests>>;
    fn check<'a>(
        &'a self,
        requests: &'a Requests,
        repo: &'a str,
        commit: &'a str,
    ) -> BoxFuture<'a, Result<Verdict>>;
}

fn store_error(e: store::StoreError) -> Error {
    match e {
        store::StoreError::Bus(e) => e.into(),
        _ => invalid("invalid release recipe or request"),
    }
}

// On a shared-token hub any client can publish to the builder subject.
fn require_builder_acl(bus: &Bus) -> Result<()> {
    if !bus.uses_nkey() {
        return Err(invalid(
            "release builds need an NKey hub with protected builder receipts",
        ));
    }
    Ok(())
}

fn job(repo: &str, commit: &str, revision: u64, id: &str) -> Result<BuildJob> {
    Ok(BuildJob {
        v: RELEASE_BUILD_VERSION,
        id: id.into(),
        repo: repo.into(),
        head: commit.into(),
        recipe_rev: Some(revision),
        measurement: false,
        worktree_trigger: Some(Trigger::ReleaseTag),
        keep_going: true,
        cold: true,
        worktree: false,
        source: None,
        base: None,
        train_base: Vec::new(),
        issue: 0,
        steps: None,
        full: false,
        at_ready: false,
        verdict: None,
        reply_to: reply_seat(id)?,
        notify: None,
        requester: "release".into(),
    })
}

impl Fleet for Bus {
    fn plan<'a>(&'a self, repo: &'a str, commit: &'a str) -> BoxFuture<'a, Result<Requests>> {
        Box::pin(async move {
            require_builder_acl(self)?;
            hgl_ai_proto::check_head(commit)?;
            let active = store::recipe_get(self, repo, None)
                .await
                .map_err(store_error)?
                .filter(|s| s.recipe.repo == repo)
                .ok_or_else(|| invalid("no active recipe for release"))?;
            let builders = self.builders().await?;
            let (stream, tail) = self.notes_tail().await?;
            let choose = |platform| -> Result<Request> {
                let id = new_build_id();
                let job = job(repo, commit, active.revision, &id)?;
                let needs = request::sdk_needs(&active.recipe, platform, &job);
                let b = request::choose_serving(&builders, platform, None, None, &needs)
                    .ok()
                    .flatten()
                    .ok_or_else(|| invalid(format!("no eligible {platform} release builder")))?;
                Ok(Request {
                    id,
                    builder: b.label,
                })
            };
            Ok(Requests {
                repo: repo.into(),
                commit: commit.into(),
                revision: active.revision,
                stream,
                from: tail.saturating_add(1),
                linux: choose(Platform::Linux)?,
                macos: choose(Platform::Macos)?,
            })
        })
    }

    fn check<'a>(
        &'a self,
        requests: &'a Requests,
        repo: &'a str,
        commit: &'a str,
    ) -> BoxFuture<'a, Result<Verdict>> {
        Box::pin(async move {
            // Definitive evidence errors end the attempt. Transport errors
            // preserve the journal for a retry of the same deliveries.
            match requests.check_hub(self, repo, commit).await {
                Err(Error::Invalid(why)) => Ok(Verdict::Failed(why)),
                result => result,
            }
        })
    }
}

impl Requests {
    async fn check_hub(&self, bus: &Bus, repo: &str, commit: &str) -> Result<Verdict> {
        require_builder_acl(bus)?;
        let (stream, first, _) = bus.notes_window().await?;
        if self.stream != stream || first > self.from {
            return Ok(Verdict::Failed("release build history expired".into()));
        }
        if self.repo != repo || self.commit != commit || self.linux.id == self.macos.id {
            return Ok(Verdict::Failed(
                "release build requests differ from the release".into(),
            ));
        }
        let Some(active) = store::recipe_get(bus, repo, None)
            .await
            .map_err(store_error)?
            .filter(|s| s.revision == self.revision && s.recipe.repo == repo)
        else {
            return Ok(Verdict::Failed("release build recipe changed".into()));
        };
        let linux = self.linux.dispatch(bus, self).await?;
        let macos = self.macos.dispatch(bus, self).await?;
        let a = self.linux.receipt(bus, &linux).await?;
        let b = self.macos.receipt(bus, &macos).await?;
        let verdict = self.judge(&active.recipe, a.as_ref(), b.as_ref());
        if verdict == Verdict::Passed && bus.build_revision(&active.key).await? != self.revision {
            return Ok(Verdict::Failed("release build recipe changed".into()));
        }
        Ok(verdict)
    }

    fn judge(&self, recipe: &Recipe, linux: Option<&Summary>, macos: Option<&Summary>) -> Verdict {
        let mut verdict = Verdict::Passed;
        for (platform, request, receipt) in [
            (Platform::Linux, &self.linux, linux),
            (Platform::Macos, &self.macos, macos),
        ] {
            let Some(s) = receipt else {
                verdict = Verdict::Pending(format!(
                    "waiting for {platform} release build {}",
                    request.id
                ));
                continue;
            };
            if s.v != BUILD_VERSION
                || s.id != request.id
                || s.host != request.builder
                || s.platform != platform
                || s.repo != self.repo
                || s.head.as_ref() != Some(&self.commit)
                || s.checkout_sha.as_ref() != Some(&self.commit)
                || s.recipe_rev != Some(self.revision)
                || !s.builder_job
                || s.worktree
                || s.dirty
                || s.reused.is_some()
                || s.issue.is_some()
                || s.base.is_some()
                || s.base_sha.is_some()
                || s.source_head.is_some()
                || s.requester.as_deref() != Some("release")
                || s.status != BuildStatus::Pass
                || s.tests.failed != 0
                || !complete(recipe, platform, s)
            {
                return Verdict::Failed(format!(
                    "{platform} release build {} lacks a complete matching pass",
                    request.id
                ));
            }
        }
        verdict
    }
}

fn complete(recipe: &Recipe, platform: Platform, s: &Summary) -> bool {
    let Ok(plan) = recipe.plan(platform, None) else {
        return false;
    };
    let trigger = Trigger::ReleaseTag;
    plan.iter()
        .any(|step| step.trigger_skip(&trigger).is_none())
        && plan.len() == s.steps.len()
        && s.total_steps == u32::try_from(plan.len()).ok()
        && plan
            .iter()
            .zip(&s.steps)
            .enumerate()
            .all(|(i, (step, result))| {
                result.name == step.name
                    && result.index == u32::try_from(i + 1).ok()
                    && result.limit.is_none()
                    && result.changed_paths.is_none()
                    && result.trigger_skip == step.trigger_skip(&trigger)
                    && if result.trigger_skip.is_some() {
                        result.status == StepStatus::Skipped
                            && result.exit.is_none()
                            && result.selection.is_none()
                            && result.reason.is_none()
                    } else {
                        result.status == StepStatus::Pass
                            && result.exit == Some(0)
                            && result.selection
                                == step.paths.as_ref().map(|_| StepSelection::ReleaseTag)
                    }
            })
}

struct Delivery {
    job: BuildJob,
    seq: u64,
}

impl Request {
    async fn dispatch(&self, bus: &Bus, plan: &Requests) -> Result<Delivery> {
        let job = job(&plan.repo, &plan.commit, plan.revision, &self.id)?;
        let note = request::note_to(
            bus.note_sender()
                .cloned()
                .ok_or_else(|| invalid("missing release build sender"))?,
            builder_inbox(&self.builder)?,
            &job,
        )
        .map_err(store_error)?;
        job.check(&note)
            .map_err(|_| invalid("invalid release build request"))?;
        let key = format!("release-build-{}", self.id);
        // Recover an acknowledged send even beyond JetStream's duplicate window.
        let seq = match bus
            .retained_note_on(&note.subject(), plan.from, &key)
            .await?
        {
            // A different operator may resume the same journaled job.
            Some(sent)
                if sent.note.kind == note.kind
                    && job.check(&sent.note).is_ok()
                    && serde_json::from_str::<BuildJob>(&sent.note.body)
                        .ok()
                        .as_ref()
                        == Some(&job) =>
            {
                sent.seq
            }
            Some(_) => return Err(invalid("conflicting release build delivery")),
            None => {
                let ack = bus.send_with_id(&note, &key).await?;
                if ack.duplicate || ack.seq < plan.from {
                    return Err(invalid("release build delivery needs reconciliation"));
                }
                ack.seq
            }
        };
        Ok(Delivery { job, seq })
    }

    async fn receipt(&self, bus: &Bus, delivery: &Delivery) -> Result<Option<Summary>> {
        let to = &delivery.job.reply_to;
        let key = ReceiptGeneration::Delivery(delivery.seq).message_id(to);
        // Read the floor first. A builder publishes before acknowledging,
        // so a concurrent finish cannot turn a missing reply into a loss.
        let settled = bus
            .inbox_settled_through(&builder_inbox(&self.builder)?)
            .await?
            .is_some_and(|floor| floor >= delivery.seq);
        let Some(reply) = bus
            .retained_note_on(&to.builder_subject(), delivery.seq, &key)
            .await?
        else {
            if settled || self.lost(bus, delivery).await? {
                return Err(invalid(format!(
                    "release build {} ended without a protected receipt",
                    self.id
                )));
            }
            return Ok(None);
        };
        match bus
            .resolve_build_receipt(&reply, None, Some(&self.id))
            .await?
        {
            ReceiptCheck::Valid(r)
                if r.trust == ReceiptTrust::Builder && delivery.job.check(&reply.note).is_ok() =>
            {
                Ok(Some(r.summary))
            }
            _ => Err(invalid(format!(
                "invalid or displaced release build receipt for {}",
                self.id
            ))),
        }
    }

    // A handoff fences this journaled delivery permanently. Start a fresh
    // pair on retry instead of accepting another builder's generation.
    async fn lost(&self, bus: &Bus, delivery: &Delivery) -> Result<bool> {
        if !request::owns_delivery(bus, &delivery.job, &self.builder, delivery.seq)
            .await
            .map_err(store_error)?
            || store::run_get(bus, &self.id)
                .await
                .map_err(store_error)?
                .as_ref()
                .is_some_and(store::is_orphan_stop)
        {
            return Ok(true);
        }
        #[derive(Deserialize)]
        struct Loss {
            id: String,
            delivery: u64,
        }
        Ok(bus
            .build_get(&format!("completion.loss.{}", self.builder))
            .await?
            .and_then(|row| serde_json::from_slice::<Loss>(&row.value).ok())
            .is_some_and(|loss| loss.id == self.id && loss.delivery == delivery.seq))
    }
}

#[cfg(test)]
mod tests;
