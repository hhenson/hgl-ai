//! Current open records at startup and an explicit read of one issue or PR.
use super::{Delivery, ForgejoForge, Ingress, record, risk, tiers};
use crate::{Error, MAX_JSON, Result, fact::Event, invalid};
use axum::http::StatusCode;
use hgl_ai_kit::{Changed, Ctx, Hub, HubError, Message, Override, Reply, Unit, WayOutcome};
use serde_json::{Value, json};
use std::sync::Arc;

pub(super) struct Reader(pub(super) Arc<Ingress>);

#[async_trait::async_trait]
impl Unit for Reader {
    async fn checks(&self, ctx: &Ctx) -> Vec<hgl_ai_kit::Check> {
        let mut checks = super::ready::checks(&self.0, ctx.hub.as_ref()).await;
        checks.push(self.0.risk.check());
        checks.push(self.0.pulls.check());
        checks.push(self.0.tiers.check());
        checks
    }

    async fn handle(&self, ctx: &Ctx, msg: &Message) -> hgl_ai_kit::Handled {
        let hub = ctx.hub.as_ref();
        if msg.env.kind == tiers::SUBJECT {
            return tiers::handle(&self.0, hub, msg).await;
        }
        super::ready::handle(&self.0, hub, msg).await
    }

    async fn request(&self, ctx: &Ctx, msg: &Message) -> Reply {
        if msg.env.kind != risk::REQUEST {
            return Reply::refused(format!("{} is not a request of this unit", msg.env.kind));
        }
        risk::answer(&self.0, ctx.hub.as_ref(), msg).await
    }

    async fn way(&self, ctx: &Ctx, req: &Message, ov: &Override) -> WayOutcome {
        let number = ov
            .item
            .extra
            .get("number")
            .and_then(Value::as_u64)
            .filter(|n| *n > 0);
        let repo = self
            .0
            .repos
            .values()
            .find(|r| Some(&r.repo) == ov.item.repo.as_ref());
        let ("read", Some(number), Some(repo)) = (ov.way.as_str(), number, repo) else {
            return WayOutcome::Refused(
                "expected read of a configured repository and positive number".into(),
            );
        };
        let hub = ctx.hub.as_ref();
        let id = &req.env.id;
        let result = self.0.read(hub, repo, number, Some(id)).await;
        // The kit stores either outcome permanently. A lost acknowledgement
        // can mean the snapshot is already committed. Resolve that ambiguity
        // and finish the cursor before letting the kit record an answer.
        let done = match result {
            Ok(()) => true,
            Err(StatusCode::SERVICE_UNAVAILABLE) => {
                let key = record::key(&repo.repo, number);
                self.0.finish_request(hub, &key, id).await.unwrap_or(false)
            }
            Err(_) => false,
        };
        if done {
            WayOutcome::Done(Changed::default())
        } else {
            WayOutcome::Refused("could not read or publish the forge record".into())
        }
    }
}

pub(super) fn transient_lookup(error: &HubError) -> bool {
    matches!(error, HubError::Unreachable { .. } | HubError::NoRoute(_))
}

pub(super) async fn backoff(hub: &dyn Hub) {
    let clock = hub.clock();
    clock
        .until(clock.now() + chrono::Duration::seconds(1))
        .await;
}

impl Ingress {
    // Use the caller's hub (fenced for unskip) for every attempt.
    // Only hold the shared PR stripe while inspecting or advancing the
    // batch. A concurrent webhook must be able to see the locked cursor.
    pub(super) async fn finish_request(
        &self,
        hub: &dyn Hub,
        key: &str,
        id: &str,
    ) -> std::result::Result<bool, StatusCode> {
        loop {
            let outcome = {
                let _guard = self.lock(key).await;
                record::completed(hub, &self.risk, key, id).await
            };
            match outcome {
                Err(StatusCode::SERVICE_UNAVAILABLE) => backoff(hub).await,
                other => return other,
            }
        }
    }

    pub(super) async fn reconcile(&self) -> Result<Vec<(&ForgejoForge, u64)>> {
        let mut deferred = Vec::new();
        let hub = self.hub.as_ref();
        for key in hub
            .doc_keys(record::PENDING)
            .await
            .map_err(|_| invalid("could not list pending forge records"))?
        {
            let _guard = self.lock(&key).await;
            // Start the kit even if a prior unskip lost its lease. Its
            // redelivered override must finish that PR on a fenced hub.
            match record::resume(hub, &self.risk, &key).await {
                Ok(_) | Err(StatusCode::LOCKED) => (),
                Err(_) => return Err(invalid("could not replay pending forge records")),
            }
        }
        for repo in self.repos.values() {
            let api = repo.repo_api(&repo.repo)?;
            // The issue endpoint includes pulls. Only take numbers from the list.
            let path = format!("{api}/issues?state=open");
            let mut retry = false;
            let rows = loop {
                match repo.list("open issues and pulls", &path).await {
                    Err(Error::ListingChanged(_)) => {
                        tracing::warn!(repo=%repo.repo, "open list changed, restarting at page one");
                        if retry {
                            backoff(hub).await;
                        }
                        retry = true;
                    }
                    result => break result?,
                }
            };
            for item in rows {
                let number = item["number"]
                    .as_u64()
                    .filter(|n| *n > 0)
                    .ok_or_else(|| invalid("invalid open issue number"))?;
                if item["pull_request"].is_object() {
                    self.risk.found_open(&repo.repo, number);
                }
                match self.read(hub, repo, number, None).await {
                    Ok(()) => (),
                    Err(StatusCode::LOCKED) => deferred.push((repo, number)),
                    // A provider read (including ref activity for a moved
                    // PR) can fail independently of the open list. Retry
                    // that item from scratch after the workers start.
                    Err(StatusCode::BAD_GATEWAY) => {
                        tracing::warn!(repo=%repo.repo, number, "deferring forge snapshot");
                        deferred.push((repo, number));
                    }
                    Err(StatusCode::PAYLOAD_TOO_LARGE) => {
                        tracing::error!(number, "forge snapshot exceeds the hub message limit")
                    }
                    Err(_) => return Err(invalid("could not reconcile an open forge record")),
                }
            }
        }
        Ok(deferred)
    }

    // Only the identity is deferred. The startup snapshot can itself
    // be stale by the time a prior unskip or provider read recovers.
    pub(super) async fn refresh(&self, repo: &ForgejoForge, number: u64) {
        let hub = self.hub.as_ref();
        let key = record::key(&repo.repo, number);
        loop {
            if record::wait_for_unskip(hub, &key).await.is_ok() {
                match self.read(hub, repo, number, None).await {
                    Ok(()) => return,
                    Err(StatusCode::LOCKED) => continue,
                    Err(StatusCode::PAYLOAD_TOO_LARGE) => {
                        tracing::error!(number, "forge snapshot exceeds the hub message limit");
                        return;
                    }
                    Err(_) => (),
                }
            }
            backoff(hub).await;
        }
    }

    pub(super) async fn lock(&self, key: &str) -> tokio::sync::MutexGuard<'_, ()> {
        // The same stripe protects recovery, reads, and signed deliveries.
        let stripe = key
            .rsplit('.')
            .next()
            .and_then(|s| s.get(..2))
            .and_then(|hex| usize::from_str_radix(hex, 16).ok())
            .unwrap_or_default();
        self.order[stripe % self.order.len()].lock().await
    }

    pub(super) async fn read(
        &self,
        hub: &dyn Hub,
        repo: &ForgejoForge,
        number: u64,
        request: Option<&str>,
    ) -> std::result::Result<(), StatusCode> {
        let key = record::key(&repo.repo, number);
        // Keep the startup issue fetch outside the stripe so ingress can
        // serve that item. A deduplicated hook need not advance the pending
        // revision, so always read the PR and its threads under the lock.
        let fail = StatusCode::BAD_GATEWAY;
        let api = repo.repo_api(&repo.repo).map_err(|_| fail)?;
        let fetch = async || {
            repo.get("issue", &format!("{api}/issues/{number}"), MAX_JSON)
                .await
                .map_err(|_| fail)
        };
        let revision = async || {
            hub.doc_get(&key)
                .await
                .map(|doc| doc.map(|d| d.revision))
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
        };
        let initial = if request.is_none() {
            Some((revision().await?, fetch().await?))
        } else {
            None
        };
        let _guard = self.lock(&key).await;
        if let Some(id) = request
            && record::completed(hub, &self.risk, &key, id).await?
        {
            // A stop can have come before the read of the pull request. It is
            // published once for this request.
            self.pulls.asked(&repo.repo, number, id, hub.clock().now());
            return Ok(());
        }
        let issue = match initial {
            Some((before, row)) if before == revision().await? => row,
            _ => fetch().await?,
        };
        let pull = issue["pull_request"].is_object();
        if pull {
            // Its read waits for this lock, so it follows the snapshot.
            self.pulls.due(&repo.repo, number, hub.clock().now());
        }
        let (facts, payload) = self.snapshot(hub, repo, number, issue).await?;
        record::publish(hub, &self.risk, repo, facts, &payload, request).await?;
        if pull && let Some(id) = request {
            self.risk.read_asked(&repo.repo, number, id);
            self.pulls.asked(&repo.repo, number, id, hub.clock().now());
        }
        Ok(())
    }

    async fn snapshot(
        &self,
        hub: &dyn Hub,
        repo: &ForgejoForge,
        number: u64,
        issue: Value,
    ) -> std::result::Result<(Vec<Event>, Value), StatusCode> {
        let fail = StatusCode::BAD_GATEWAY;
        if issue["number"] != number {
            return Err(fail);
        }
        let pull = issue["pull_request"].is_object();
        let (item, kind) = if pull {
            (
                self.live_pull(hub, repo, number).await?,
                Delivery::PullRequest,
            )
        } else {
            (issue, Delivery::Issue)
        };
        if item["number"] != number {
            return Err(fail);
        }
        let action = match item["state"].as_str() {
            Some("open") => "opened",
            Some("closed") => "closed",
            _ => return Err(fail),
        };
        if pull
            && action == "closed"
            && item["merged"] == true
            && item["base"]["ref"] == self.main_branch
        {
            let merged = repo
                .read_merge_fact(number, &self.main_branch)
                .await
                .map_err(|_| fail)?
                .ok_or(fail)?;
            return Ok((vec![merged], Value::Null));
        }
        let mut payload = json!({"action":action,"number":number,"repository":{"full_name":repo.full(&repo.repo)}});
        payload[if pull { "pull_request" } else { "issue" }] = item;
        let facts = self
            .observations(repo, kind, &payload, None, vec![])
            .await?;
        Ok((facts, payload))
    }

    // Forgejo can open or reopen a labelled item without a separate
    // label delivery. Record both parts of the same REST snapshot in one
    // batch. Only webhook observations are subscription-filtered.
    pub(super) async fn observations(
        &self,
        repo: &ForgejoForge,
        kind: Delivery,
        payload: &Value,
        subscriptions: Option<&[String]>,
        mut facts: Vec<Event>,
    ) -> std::result::Result<Vec<Event>, StatusCode> {
        let normalize = |delivery: Delivery| {
            delivery.normalize(repo, &self.main_branch, &self.review_bot, payload, None)
        };
        let observed = normalize(kind).await?;
        facts.extend(observed.events);
        if matches!(payload["action"].as_str(), Some("opened" | "reopened"))
            && matches!(kind, Delivery::Issue | Delivery::PullRequest)
        {
            let label = if matches!(kind, Delivery::Issue) {
                Delivery::IssueLabel
            } else {
                Delivery::PullLabel
            };
            if subscriptions.is_none_or(|subs| label.in_scope(None, subs)) {
                facts.extend(normalize(label).await?.events);
            }
        }
        super::threads::observe(self, repo, kind, payload, &observed.reviews, &mut facts).await?;
        Ok(facts)
    }

    // All callers hold the PR lock. Save the live head before timeline,
    // label or thread lookups can fail, and never use a signed payload's
    // historical head as the live observation.
    pub(super) async fn live_pull(
        &self,
        hub: &dyn Hub,
        repo: &ForgejoForge,
        number: u64,
    ) -> std::result::Result<Value, StatusCode> {
        Ok(self.tracked_pull(hub, repo, number).await?.0)
    }

    async fn tracked_pull(
        &self,
        hub: &dyn Hub,
        repo: &ForgejoForge,
        number: u64,
    ) -> std::result::Result<(Value, Option<String>), StatusCode> {
        record::resume(hub, &self.risk, &record::key(&repo.repo, number)).await?;
        let item = repo
            .pr_value(&repo.repo, number, MAX_JSON)
            .await
            .map_err(|_| StatusCode::BAD_GATEWAY)?;
        if item["number"] == number
            && item["state"] == "open"
            && let Some(head) = crate::sha_at(&item, "/head/sha")
        {
            let assignment = self.ready.iter().find(|row| row.tracks(repo, &item));
            // A scan or webhook can see the same lagging PR index as
            // Ready. Keep the exact tip and retry the entire snapshot
            // before exposing a head or a thread count for the old tip.
            if let Some(row) = assignment {
                row.recover_claim(hub, repo, number, &item).await?;
                let tip = row
                    .branch_tip(repo)
                    .await
                    .map_err(|_| StatusCode::BAD_GATEWAY)?;
                if head != tip {
                    let branch = record::Observation::Branch {
                        head: &tip,
                        verified_open: true,
                    };
                    record::observe_cursor(hub, repo, number, branch).await?;
                    record::observe_cursor(hub, repo, number, record::Observation::Index(&item))
                        .await?;
                    return Err(StatusCode::BAD_GATEWAY);
                }
            }
            let observation = record::Observation::Snapshot {
                pull: &item,
                assigned: assignment.is_some(),
            };
            let (_, progress) = record::observe_cursor(hub, repo, number, observation).await?;
            return Ok((item, progress.empty_opening));
        }
        Ok((item, None))
    }
}

impl Delivery {
    /// Resolve mutable state under the same lock as publication because
    /// webhooks can arrive out of order. Never read a fork
    /// with the base repository's token or attest an unproved fork push.
    pub(super) async fn current(
        self,
        ingress: &Ingress,
        repo: &ForgejoForge,
        number: u64,
        mut payload: Value,
    ) -> std::result::Result<(Self, Value, Vec<Event>), StatusCode> {
        let fail = StatusCode::BAD_GATEWAY;
        let api = repo.repo_api(&repo.repo).map_err(|_| fail)?;
        let pull = match self {
            Self::Issue | Self::IssueLabel => false,
            Self::PullRequest | Self::PullLabel | Self::Sync => true,
            Self::Comment { .. } if payload["action"] != "deleted" => {
                let id = super::normalize::id(&payload["comment"]["id"])?;
                let row = repo
                    .get(
                        "issue comment",
                        &format!("{api}/issues/comments/{id}"),
                        MAX_JSON,
                    )
                    .await
                    .map_err(|_| fail)?;
                if row["id"] != id {
                    return Err(fail);
                }
                payload["comment"] = row;
                return Ok((self, payload, vec![]));
            }
            _ => return Ok((self, payload, vec![])),
        };
        let (item, empty_opening) = if pull {
            ingress
                .tracked_pull(ingress.hub.as_ref(), repo, number)
                .await?
        } else {
            let issue = repo
                .get("issue", &format!("{api}/issues/{number}"), MAX_JSON)
                .await
                .map_err(|_| fail)?;
            (issue, None)
        };
        if item["number"] != number || (!pull && item["pull_request"].is_object()) {
            return Err(fail);
        }
        let key = if pull { "pull_request" } else { "issue" };
        let lifecycle = if pull { Self::PullRequest } else { Self::Issue };
        if matches!(self, Self::IssueLabel | Self::PullLabel) || payload["action"] == "edited" {
            payload[key] = item;
            return Ok((self, payload, vec![]));
        }
        let mut pushes = vec![];
        if matches!(self, Self::Sync) {
            let full = repo.full(&repo.repo);
            let local = |row: &Value| {
                row["head"]["repo"]["full_name"]
                    .as_str()
                    .is_some_and(|s| s.eq_ignore_ascii_case(&full))
            };
            if local(&payload[key]) && local(&item) {
                let empty_opening = if item["state"] == "closed" {
                    let hub = ingress.hub.as_ref();
                    let saved = record::saved_opening(hub, repo, number).await?;
                    if saved.is_none()
                        && let Some(row) = ingress.ready.iter().find(|row| row.tracks(repo, &item))
                    {
                        row.recover_claim(hub, repo, number, &item).await?
                    } else {
                        saved
                    }
                } else {
                    empty_opening
                };
                // Bound the timeline proof by the signed revision even if
                // the current read has already advanced or closed.
                pushes = self
                    .normalize(
                        repo,
                        &ingress.main_branch,
                        &ingress.review_bot,
                        &payload,
                        empty_opening.as_deref(),
                    )
                    .await?
                    .events;
            }
        }
        match item["state"].as_str() {
            Some("closed") => {
                // Preserve the signed merge SHA for the historical evidence check.
                if pull
                    && payload["action"] == "closed"
                    && payload[key]["merged"] == true
                    && (item["merged"] != true
                        || item["base"]["ref"] != payload[key]["base"]["ref"]
                        || item["merge_commit_sha"] != payload[key]["merge_commit_sha"])
                {
                    return Err(fail);
                }
                payload["action"] = json!("closed");
            }
            Some("open") => {
                if matches!(self, Self::Sync) {
                    if !item["head"]["sha"]
                        .as_str()
                        .is_some_and(crate::fact::exact_commit)
                    {
                        return Err(fail);
                    }
                    payload["action"] = json!("opened");
                } else if payload["action"] == "closed" {
                    payload["action"] = json!("opened");
                }
            }
            _ => return Err(fail),
        }
        payload[key] = item;
        Ok((lifecycle, payload, pushes))
    }
}
