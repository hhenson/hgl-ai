//! Current open records at startup and an explicit read of one issue or PR.
use super::{
    Delivery, ForgejoForge, Ingress, decisions, find, landings, live, receipts, record, risk, sync,
    sync::Origin,
    tiers,
    turns::{Turn, Turns},
    write,
};
use crate::{
    Error, MAX_JSON, Result,
    fact::{Event, ForgeFact},
    invalid,
};
use axum::http::StatusCode;
use hgl_ai_kit::{Changed, Ctx, Hub, HubError, Message, Override, Reply, Unit, WayOutcome};
use serde_json::{Value, json};
use std::{collections::BTreeSet, sync::Arc};

pub(super) struct Reader(pub(super) Arc<Ingress>);

#[async_trait::async_trait]
impl Unit for Reader {
    async fn checks(&self, ctx: &Ctx) -> Vec<hgl_ai_kit::Check> {
        let mut checks = super::ready::checks(&self.0, ctx.hub.as_ref()).await;
        checks.push(self.0.comparison.check());
        checks.push(self.0.rules.check(&self.0.subscriptions));
        checks.push(self.0.rows.followed().check());
        checks.push(self.0.docs.risk.check());
        checks.push(self.0.docs.review.check());
        checks.push(self.0.pulls.check());
        checks.extend(self.0.snapshots.checks());
        checks.push(self.0.tiers.check());
        checks.push(self.0.landings.check());
        checks.push(self.0.decisions.check());
        checks.push(self.0.writes.check());
        checks.push(self.0.receipts.check());
        checks.push(self.0.find.check(ctx.hub.clock().now()));
        checks
    }

    async fn handle(&self, ctx: &Ctx, msg: &Message) -> hgl_ai_kit::Handled {
        let hub = ctx.hub.as_ref();
        if msg.env.kind == tiers::SUBJECT {
            return tiers::handle(&self.0, hub, msg).await;
        }
        if msg.env.kind == landings::SUBJECT {
            return landings::handle(&self.0, hub, msg).await;
        }
        if [decisions::DECIDED, decisions::ANSWER].contains(&msg.env.kind.as_str()) {
            return decisions::handle(&self.0, hub, msg).await;
        }
        if matches!(
            msg.env.kind.as_str(),
            receipts::SUBJECT | receipts::BLOCKED | receipts::DONE
        ) {
            return receipts::handle(&self.0, hub, msg).await;
        }
        super::ready::handle(&self.0, hub, msg).await
    }

    async fn request(&self, ctx: &Ctx, msg: &Message) -> Reply {
        if msg.env.kind == find::REQUEST {
            return self.0.find.answer(ctx.hub.clock().as_ref(), msg).await;
        }
        if msg.env.kind == live::REQUEST {
            return live::answer(&self.0, ctx.hub.as_ref(), msg).await;
        }
        if msg.env.kind == write::KIND {
            return write::answer(&self.0, ctx.hub.as_ref(), msg).await;
        }
        if risk::Kind::of(&msg.env.kind).is_none() {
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
        // Whatever becomes of this read: the copy reads the item itself.
        self.0.changed(&repo.repo, number);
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
                let done = self.0.finish_request(hub, &key, id).await.unwrap_or(false);
                while done && self.0.asked(hub, repo, number, id).await.is_err() {
                    backoff(hub).await;
                }
                done
            }
            Err(status) => {
                return WayOutcome::Refused(format!(
                    "could not read {}#{number} on the forge or state it: {}. Repair what the \
                     health check names and ask again with a new request",
                    repo.repo,
                    cause(status)
                ));
            }
        };
        if done {
            WayOutcome::Done(Changed::default())
        } else {
            WayOutcome::Refused("could not read or publish the forge record".into())
        }
    }
}

/// Why an explicit read did not end, for the operator.
fn cause(status: StatusCode) -> &'static str {
    match status {
        StatusCode::LOCKED => "an unskip of it has yet to finish",
        StatusCode::NOT_FOUND => "it is not on the forge",
        StatusCode::PAYLOAD_TOO_LARGE => "it is larger than a message of the hub: shorten it there",
        sync::NO_PUSH => "the activity feed has no push of its branch",
        StatusCode::BAD_GATEWAY => "the forge gave no usable answer",
        _ => "its record on the hub is not usable",
    }
}

pub(super) fn transient_lookup(error: &HubError) -> bool {
    matches!(error, HubError::Unreachable { .. } | HubError::NoRoute(_))
}

pub(super) async fn backoff(hub: &dyn Hub) {
    pause(hub, 1).await;
}

pub(super) async fn pause(hub: &dyn Hub, seconds: i64) {
    let clock = hub.clock();
    clock
        .until(clock.now() + chrono::Duration::seconds(seconds))
        .await;
}

/// Items to read again, each at most once. An entry stays from the time
/// it is asked for until its read begins, so a change on the forge after
/// that always leaves another.
pub(super) type Deferred = Turns<(String, u64)>;

type Item = (String, u64);
#[derive(Default)]
pub(super) struct Snapshots(
    std::sync::Mutex<std::collections::BTreeMap<Item, (String, hgl_ai_kit::Time)>>,
);

impl Snapshots {
    pub(super) fn checks(&self) -> Vec<hgl_ai_kit::Check> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .map(|((repo, number), (why, at))| {
                hgl_ai_kit::Check::warn(
                    format!("snapshot-{repo}-{number}"),
                    format!("{repo}#{number}: {why}, retry at {at}"),
                    "check forge access and the hub",
                )
            })
            .collect()
    }

    fn failed(&self, item: Item, why: String, at: hgl_ai_kit::Time) {
        let mut items = self.0.lock().unwrap();
        if items.get(&item).is_none_or(|old| old.0 != why) {
            tracing::warn!(repo=%item.0, number=item.1,%why,%at,"deferring forge snapshot");
        }
        items.insert(item, (why, at));
    }
}

// A snapshot spans several helpers that normally return only a webhook status.
// Scope the diagnostic to this attempt, including concurrent reads of the same item.
tokio::task_local! {
    static PROVIDER: std::cell::RefCell<Option<String>>;
}

pub(super) fn provider_error(error: Error) -> StatusCode {
    remember(&error);
    StatusCode::BAD_GATEWAY
}

pub(super) fn remember(error: &Error) {
    let _ = PROVIDER
        .try_with(|reason| reason.replace(Some(hgl_ai_kit::redact::redact(&error.to_string()))));
}

impl Ingress {
    async fn snapshot_attempt(
        &self,
        hub: &dyn Hub,
        repo: &ForgejoForge,
        number: u64,
        delay: i64,
    ) -> std::result::Result<(), StatusCode> {
        PROVIDER
            .scope(Default::default(), async {
                let result = self.read(hub, repo, number, None).await;
                let item = (repo.repo.clone(), number);
                match result {
                    Err(status)
                        if !matches!(
                            status,
                            StatusCode::NOT_FOUND | StatusCode::PAYLOAD_TOO_LARGE
                        ) =>
                    {
                        let why = PROVIDER
                            .with(|r| r.take())
                            .unwrap_or_else(|| cause(status).to_owned());
                        self.snapshots.failed(
                            item,
                            why,
                            hub.clock().now() + chrono::Duration::seconds(delay),
                        );
                    }
                    Err(StatusCode::NOT_FOUND) => (),
                    _ => {
                        self.snapshots.0.lock().unwrap().remove(&item);
                    }
                }
                result
            })
            .await
    }

    pub(super) fn defer(&self, repo: &ForgejoForge, number: u64) {
        self.deferred.put((repo.repo.clone(), number), ());
    }

    /// Refresh each deferred item, independently of the others.
    pub(super) async fn refreshes(&self) {
        use futures::stream::{FuturesUnordered, StreamExt};
        let mut running = FuturesUnordered::new();
        loop {
            tokio::select! {
                (name, number) = self.deferred.next() => {
                    if let Some(repo) = self.repos.values().find(|r| r.repo == name) {
                        running.push(self.refresh(repo, number));
                    }
                }
                Some(()) = running.next() => (),
            }
        }
    }

    // Use the caller's hub (fenced for unskip) for every attempt.
    // Only hold the shared PR stripe while inspecting or advancing the
    // batch. A concurrent webhook must be able to see the locked cursor.
    pub(super) async fn finish_request(
        &self,
        hub: &dyn Hub,
        key: &str,
        id: &str,
    ) -> std::result::Result<bool, StatusCode> {
        self.finish_request_in(hub, key, &[key], id).await
    }

    /// As [`record::completed_in`].
    pub(super) async fn finish_request_in(
        &self,
        hub: &dyn Hub,
        key: &str,
        keys: &[&str],
        id: &str,
    ) -> std::result::Result<bool, StatusCode> {
        loop {
            let outcome = {
                let _guard = self.lock(key).await;
                record::completed_in(hub, &self.docs, key, keys, id).await
            };
            match outcome {
                Err(StatusCode::SERVICE_UNAVAILABLE) => backoff(hub).await,
                other => return other,
            }
        }
    }

    pub(super) async fn reconcile(&self) -> Result<Vec<(&ForgejoForge, u64)>> {
        let mut deferred = Vec::new();
        let hub = &super::later::ServiceHub::startup(self);
        for key in self.outstanding(record::PENDING).await? {
            let _guard = self.lock(&key).await;
            // Start the kit even if a prior unskip lost its lease. Its
            // redelivered override must finish that PR on a fenced hub.
            let Some(doc) = self.get(&key).await?.filter(|d| !d.value.is_null()) else {
                self.retire(&key).await?;
                continue;
            };
            match record::resume_doc(hub, &self.docs, &key, doc).await {
                Ok(_) | Err(StatusCode::LOCKED) => (),
                Err(status) => return Err(hub.failure(format!("could not replay {key}: {status}"))),
            }
        }
        let tracked = record::tracked(self).await?;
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
            let listed = rows
                .iter()
                .map(|item| item["number"].as_u64().filter(|n| *n > 0))
                .collect::<Option<BTreeSet<_>>>()
                .ok_or_else(|| invalid("invalid open issue number"))?;
            self.landings.listed(&repo.repo, &listed);
            for item in &rows {
                if item["pull_request"].is_object()
                    && let Some(number) = item["number"].as_u64()
                {
                    self.docs.found_open(&repo.repo, number);
                }
            }
            let mut missed = tracked
                .iter()
                .filter(|(name, _)| *name == repo.repo)
                .map(|(_, number)| *number)
                .collect::<BTreeSet<_>>();
            missed.extend(
                self.unpublished_bindings(hub, repo)
                    .await
                    .map_err(|err| hub.failure(err))?,
            );
            missed.retain(|number| !listed.contains(number));
            for number in listed.into_iter().chain(missed) {
                // One that is still to be closed after its landing is read then.
                if self.landings.holds(&repo.repo, number) {
                    continue;
                }
                match self.snapshot_attempt(hub, repo, number, 0).await {
                    Ok(()) => (),
                    Err(StatusCode::NOT_FOUND) => {
                        self.untrack_gone(hub, repo, number)
                            .await
                            .map_err(|_| hub.failure("could not drop a tracked forge record"))?;
                    }
                    Err(StatusCode::LOCKED) => deferred.push((repo, number)),
                    // A provider read (including ref activity for a moved
                    // PR) can fail independently of the open list. Retry
                    // that item from scratch after the workers start.
                    Err(StatusCode::BAD_GATEWAY | sync::NO_PUSH) => {
                        deferred.push((repo, number));
                    }
                    Err(StatusCode::PAYLOAD_TOO_LARGE) => {
                        tracing::error!(number, "forge snapshot exceeds the hub message limit")
                    }
                    Err(_) => return Err(hub.failure("could not reconcile a forge record")),
                }
            }
        }
        Ok(deferred)
    }

    // The create claim can name a PR that closed before any of its facts
    // were published. Nothing else on the hub then knows its number. If the
    // answer to the create was lost too, only the forge has it.
    async fn unpublished_bindings(&self, hub: &dyn Hub, repo: &ForgejoForge) -> Result<Vec<u64>> {
        let mut found = Vec::new();
        let mut pulls = None;
        for claim in self.claims.of(repo) {
            let unreadable = || invalid("could not read a forge binding");
            let mut prs = claim.bound(hub).await.map_err(|_| unreadable())?;
            if claim.is_lost(hub).await.map_err(|_| unreadable())? {
                if pulls.is_none() {
                    let path = format!("{}/pulls?state=all", repo.repo_api(&repo.repo)?);
                    let all = repo.list("pull requests by claim", &path).await;
                    // Its Ready looks for an open one again. Do not hold up the rest.
                    pulls = Some(all.unwrap_or_else(|_| {
                        tracing::warn!(repo=%repo.repo, "could not look for a lost pull request");
                        Vec::new()
                    }));
                }
                let pulls = pulls.as_deref().unwrap_or_default();
                prs.extend(claim.lost(hub, pulls).await.map_err(|_| unreadable())?);
            }
            for pr in prs {
                let closed = record::closed(hub, &repo.repo, pr).await;
                if !closed.map_err(|_| unreadable())? {
                    found.push(pr);
                }
            }
        }
        Ok(found)
    }

    // A deleted item has no event in v1. Never retry it.
    async fn untrack_gone(
        &self,
        hub: &dyn Hub,
        repo: &ForgejoForge,
        number: u64,
    ) -> std::result::Result<(), StatusCode> {
        tracing::warn!(repo=%repo.repo, number, "tracked forge item is gone");
        self.landings.closed(&repo.repo, number);
        let _guard = self.lock(&record::key(&repo.repo, number)).await;
        record::untrack(hub, &repo.repo, number).await?;
        self.snapshots
            .0
            .lock()
            .unwrap()
            .remove(&(repo.repo.clone(), number));
        Ok(())
    }

    // Only the identity is deferred. The startup snapshot can itself
    // be stale by the time a prior unskip or provider read recovers.
    pub(super) async fn refresh(&self, repo: &ForgejoForge, number: u64) {
        let hub = self.hub.as_ref();
        let key = record::key(&repo.repo, number);
        let item = (repo.repo.clone(), number);
        let mut delay = 1;
        loop {
            let failed = |why: &str| {
                self.snapshots.failed(
                    item.clone(),
                    why.to_owned(),
                    hub.clock().now() + chrono::Duration::seconds(delay),
                )
            };
            if record::wait_for_unskip(hub, &key).await.is_ok() {
                self.deferred.items().remove(&item);
                let result = self.snapshot_attempt(hub, repo, number, delay).await;
                match result {
                    Ok(()) => return,
                    Err(StatusCode::NOT_FOUND) => {
                        if self.untrack_gone(hub, repo, number).await.is_ok() {
                            return;
                        }
                        failed("could not untrack the deleted item on the hub");
                    }
                    Err(StatusCode::PAYLOAD_TOO_LARGE) => {
                        tracing::error!(number, "forge snapshot exceeds the hub message limit");
                        return;
                    }
                    Err(_) => (),
                }
                // A delivery refused since this read began has its own
                // refresh, which supersedes a retry of this one.
                match self.deferred.items().entry(item.clone()) {
                    std::collections::btree_map::Entry::Occupied(_) => return,
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        entry.insert(Turn::taken(()))
                    }
                };
                if result == Err(StatusCode::LOCKED) {
                    continue;
                }
            } else {
                failed("could not check unskip progress on the hub");
            }
            pause(hub, delay).await;
            delay = (delay * 2).min(self.pulls.retry_cap());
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
        let fetch = async || -> std::result::Result<Value, StatusCode> {
            repo.get_opt("issue", &format!("{api}/issues/{number}"), MAX_JSON)
                .await
                .map_err(provider_error)?
                .ok_or(StatusCode::NOT_FOUND)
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
            && record::completed(hub, &self.docs, &key, id).await?
        {
            return self.asked(hub, repo, number, id).await;
        }
        let issue = match initial {
            Some((before, row)) if before == revision().await? => row,
            _ => fetch().await?,
        };
        if issue["number"] == number && issue["state"] == "closed" {
            self.landings.closed(&repo.repo, number);
        }
        let pull = issue["pull_request"].is_object();
        if pull {
            // Its read waits for this lock, so it follows the snapshot.
            self.pulls.due(&repo.repo, number, hub.clock().now());
        }
        let (mut facts, payload) = self.snapshot(hub, repo, number, issue).await?;
        // The operator's own read states it all the same.
        let opened = |fact: &Event| matches!(fact.forge, ForgeFact::IssueOpened { .. });
        if request.is_none()
            && facts.iter().any(opened)
            && landings::left_open(self, repo, number)
                .await
                .map_err(provider_error)?
        {
            facts.retain(|fact| !opened(fact));
        }
        record::publish(hub, &self.docs, repo, facts, &payload, request).await?;
        if pull && let Some(id) = request {
            self.docs.read_asked(&repo.repo, number, id);
            self.pulls.asked(&repo.repo, number, id, hub.clock().now());
        }
        Ok(())
    }

    // An earlier try published the snapshot of this explicit `read`. A stop or a
    // failure can have come before the reads that follow it. Only a pull request
    // has those, and its cursor is there by now. Err: the hub is away.
    async fn asked(
        &self,
        hub: &dyn Hub,
        repo: &ForgejoForge,
        number: u64,
        id: &str,
    ) -> std::result::Result<(), StatusCode> {
        let pull = match record::published(hub, repo, number).await {
            Ok(cursor) => cursor.is_some(),
            Err(StatusCode::SERVICE_UNAVAILABLE) => return Err(StatusCode::SERVICE_UNAVAILABLE),
            Err(status) => {
                tracing::warn!(repo=%repo.repo, number, %status, "could not repeat an explicit read");
                false
            }
        };
        if pull {
            self.docs.read_asked(&repo.repo, number, id);
            // It is published once for this request.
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
        let comments = issue["comments"].clone();
        let (mut item, kind) = if pull {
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
                .map_err(provider_error)?
                .ok_or(fail)?;
            return Ok((vec![merged], Value::Null));
        }
        // The issue's row counts the comments of a pull request too.
        item["comments"] = comments;
        let mut payload = json!({"action":action,"number":number,"repository":{"full_name":repo.full(&repo.repo)}});
        payload[if pull { "pull_request" } else { "issue" }] = item;
        let mut facts = self
            .observations(repo, kind, &payload, None, vec![])
            .await?;
        if pull && action == "opened" {
            let moved = self.moved_base(repo, number, &payload["pull_request"]);
            facts.extend(moved.map_err(|_| fail)?);
        }
        Ok((facts, payload))
    }

    // The base can have changed while no webhook was heard, and a bare opening
    // replaces no comparison (hgl-ai#3744). This is the edit that the webhook
    // states, so the recorder drops it if that one was published.
    fn moved_base(
        &self,
        repo: &ForgejoForge,
        number: u64,
        pull: &Value,
    ) -> std::result::Result<Option<Event>, StatusCode> {
        if pull["base"]["ref"]
            .as_str()
            .is_none_or(|base| base == self.main_branch)
        {
            return Ok(None);
        }
        let revision = super::normalize::pull_revision(pull)?;
        let mut edit = ForgeFact::PullRequestEdited { revision }
            .into_event(&repo.repo, Some(number), crate::sha_at(pull, "/head/sha"))
            .map_err(|_| StatusCode::BAD_GATEWAY)?;
        edit.base_changed = Some(true);
        Ok(Some(edit))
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
        let origin = Origin::default();
        let normalize = |delivery: Delivery| {
            delivery.normalize(repo, &self.main_branch, &self.review_bot, payload, &origin)
        };
        let observed = normalize(kind).await?;
        facts.extend(observed.events);
        if matches!(payload["action"].as_str(), Some("opened" | "reopened"))
            && matches!(kind, Delivery::Issue | Delivery::PullRequest)
        {
            // Before the labels, which can start the work on the issue.
            match self.comments(repo, kind, payload, subscriptions).await {
                Ok(comments) => facts.extend(comments),
                // The forge need not send this delivery again. Record it, and
                // read the item again for its comments.
                Err(_) if subscriptions.is_some() => {
                    let number = kind.number(payload)?;
                    tracing::warn!(repo=%repo.repo, number, "deferring the comments");
                    self.defer(repo, number);
                }
                Err(status) => return Err(status),
            }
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

    // The comments that the item has already, oldest first (hgl-ai#4079). A
    // webhook brings each later one, so only a read or a reopening asks for
    // them: a closed item is in no scan. Inline review comments are not listed.
    async fn comments(
        &self,
        repo: &ForgejoForge,
        kind: Delivery,
        payload: &Value,
        subscriptions: Option<&[String]>,
    ) -> std::result::Result<Vec<Event>, StatusCode> {
        let fail = StatusCode::BAD_GATEWAY;
        let pull = matches!(kind, Delivery::PullRequest);
        let item = &payload[if pull { "pull_request" } else { "issue" }];
        let wanted = subscriptions.is_none_or(|subs| {
            payload["action"] == "reopened" && Delivery::Comment { pull }.in_scope(None, subs)
        });
        // Forgejo always gives the count.
        if !wanted || item["comments"].as_u64().is_none_or(|count| count == 0) {
            return Ok(vec![]);
        }
        let number = kind.number(payload)?;
        let api = repo.repo_api(&repo.repo).map_err(|_| fail)?;
        let path = format!("{api}/issues/{number}/comments");
        let mut rows = repo
            .list("issue comments", &path)
            .await
            .map_err(provider_error)?;
        rows.sort_by_key(|row| row["id"].as_u64());
        let mut events = Vec::new();
        for row in &rows {
            let found = super::normalize::existing_comment(repo, number, pull, row);
            events.extend(found.map_err(|_| fail)?);
        }
        Ok(events)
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
    ) -> std::result::Result<(Value, Origin), StatusCode> {
        record::resume(hub, &self.docs, &record::key(&repo.repo, number)).await?;
        let item = repo
            .pr_value(&repo.repo, number, MAX_JSON)
            .await
            .map_err(provider_error)?;
        if item["number"] == number
            && item["state"] == "open"
            && let Some(head) = crate::sha_at(&item, "/head/sha")
        {
            self.anchors.put((repo.repo.clone(), number));
            let claims = self.claims.tracking(repo, &item);
            // A scan or webhook can see the same lagging PR index as
            // Ready. Keep the exact tip and retry the entire snapshot
            // before exposing a head or a thread count for the old tip.
            for claim in &claims {
                claim.recover(hub, repo, number, &item).await?;
            }
            // They all name this branch.
            if let Some(claim) = claims.first() {
                let tip = claim
                    .branch_tip(repo)
                    .await
                    .map_err(|_| StatusCode::BAD_GATEWAY)?;
                if head != tip {
                    tracing::info!(repo=%repo.repo, number, "the pull request is not at its branch's tip yet");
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
                assigned: !claims.is_empty(),
            };
            let (_, progress) = record::observe_cursor(hub, repo, number, observation).await?;
            return Ok((item, progress.origin()));
        }
        Ok((item, Origin::default()))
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
            Self::Comment { pull } if payload["action"] != "deleted" => {
                let id = super::normalize::id(&payload["comment"]["id"])?;
                let row = repo
                    .get_unless_empty(
                        "issue comment",
                        &format!("{api}/issues/comments/{id}"),
                        MAX_JSON,
                    )
                    .await
                    .map_err(|_| fail)?;
                let row = match row {
                    Some(row) => row,
                    // Forgejo sends an inline review comment as a comment on
                    // the PR, but this endpoint has a body for plain ones only.
                    None if pull => super::threads::inline_comment(repo, number, id)
                        .await
                        .map_err(|_| fail)?
                        .ok_or(fail)?,
                    None => return Err(fail),
                };
                if row["id"] != id {
                    return Err(fail);
                }
                payload["comment"] = row;
                return Ok((self, payload, vec![]));
            }
            _ => return Ok((self, payload, vec![])),
        };
        let (item, mut origin) = if pull {
            ingress
                .tracked_pull(ingress.hub.as_ref(), repo, number)
                .await?
        } else {
            let issue = repo
                .get("issue", &format!("{api}/issues/{number}"), MAX_JSON)
                .await
                .map_err(|_| fail)?;
            (issue, Origin::default())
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
                if item["state"] == "closed" {
                    let hub = ingress.hub.as_ref();
                    origin = record::saved_origin(hub, repo, number).await?;
                    for claim in ingress.claims.tracking_closed(repo, &item) {
                        if origin.empty.is_none() {
                            origin.empty = claim.recover(hub, repo, number, &item).await?;
                        }
                    }
                }
                // Bound the timeline proof by the signed revision even if
                // the current read has already advanced or closed.
                pushes = self
                    .normalize(
                        repo,
                        &ingress.main_branch,
                        &ingress.review_bot,
                        &payload,
                        &origin,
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
