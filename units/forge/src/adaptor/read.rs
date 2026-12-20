//! Current open records at startup and an explicit read of one issue or PR.
use super::{Delivery, ForgejoForge, Ingress, record};
use crate::{MAX_JSON, Result, invalid};
use axum::http::StatusCode;
use hgl_ai_kit::{Changed, Ctx, Hub, Message, Override, Unit, WayOutcome};
use serde_json::{Value, json};
use std::sync::Arc;

pub(super) struct Reader(pub(super) Arc<Ingress>);

#[async_trait::async_trait]
impl Unit for Reader {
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
        match self
            .0
            .read(ctx.hub.as_ref(), repo, number, Some(&req.env.id))
            .await
        {
            Ok(()) => WayOutcome::Done(Changed::default()),
            Err(_) => WayOutcome::Refused("could not read or publish the forge record".into()),
        }
    }
}

impl Ingress {
    pub(super) async fn reconcile(&self) -> Result<()> {
        let hub = self.hub.as_ref();
        for key in hub
            .doc_keys(record::PENDING)
            .await
            .map_err(|_| invalid("could not list pending forge records"))?
        {
            let _guard = self.lock(&key).await;
            record::resume(hub, &key)
                .await
                .map_err(|_| invalid("could not replay pending forge records"))?;
        }
        for repo in self.repos.values() {
            let api = repo.repo_api(&repo.repo)?;
            // The issue endpoint includes pulls. Only take numbers from the list.
            let rows = repo
                .list("open issues and pulls", &format!("{api}/issues?state=open"))
                .await?;
            for item in rows {
                let number = item["number"]
                    .as_u64()
                    .filter(|n| *n > 0)
                    .ok_or_else(|| invalid("invalid open issue number"))?;
                match self.read(hub, repo, number, None).await {
                    Ok(()) => {}
                    Err(StatusCode::PAYLOAD_TOO_LARGE) => {
                        tracing::error!(number, "forge snapshot exceeds the hub message limit")
                    }
                    Err(_) => return Err(invalid("could not reconcile an open forge record")),
                }
            }
        }
        Ok(())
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
        // Leave the webhook path free during startup REST reads. An
        // intervening commit changes the pending revision even after its
        // last acknowledgement. Discard that snapshot and read under lock.
        let revision = async || {
            hub.doc_get(&key)
                .await
                .map(|doc| doc.map(|d| d.revision))
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
        };
        if request.is_none() {
            let before = revision().await?;
            let (facts, payload) = self.snapshot(repo, number).await?;
            let _guard = self.lock(&key).await;
            if before == revision().await? {
                return record::publish(hub, facts, &payload, None).await;
            }
        }
        let _guard = self.lock(&key).await;
        if let Some(id) = request
            && record::completed(hub, &key, id).await?
        {
            return Ok(());
        }
        let (facts, payload) = self.snapshot(repo, number).await?;
        record::publish(hub, facts, &payload, request).await
    }

    async fn snapshot(
        &self,
        repo: &ForgejoForge,
        number: u64,
    ) -> std::result::Result<(Vec<crate::fact::Event>, Value), StatusCode> {
        let fail = StatusCode::BAD_GATEWAY;
        let api = repo.repo_api(&repo.repo).map_err(|_| fail)?;
        let issue = repo
            .get("issue", &format!("{api}/issues/{number}"), MAX_JSON)
            .await
            .map_err(|_| fail)?;
        if issue["number"] != number {
            return Err(fail);
        }
        let pull = issue["pull_request"].is_object();
        let (item, kind, label) = if pull {
            (
                repo.pr_value(&repo.repo, number, MAX_JSON)
                    .await
                    .map_err(|_| fail)?,
                Delivery::PullRequest,
                Delivery::PullLabel,
            )
        } else {
            (issue, Delivery::Issue, Delivery::IssueLabel)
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
        let mut facts = kind
            .normalize(repo, &self.main_branch, &self.review_bot, &payload)
            .await?;
        if action == "opened" {
            facts.extend(
                label
                    .normalize(repo, &self.main_branch, &self.review_bot, &payload)
                    .await?,
            );
        }
        Ok((facts, payload))
    }
}

impl Delivery {
    /// Resolve mutable state under the same lock as publication because
    /// webhooks can arrive out of order. Never read a fork
    /// with the base repository's token or attest an unproved fork push.
    pub(super) async fn current(
        self,
        repo: &ForgejoForge,
        number: u64,
        mut payload: Value,
    ) -> std::result::Result<(Self, Value), StatusCode> {
        let fail = StatusCode::BAD_GATEWAY;
        let api = repo.repo_api(&repo.repo).map_err(|_| fail)?;
        let pull = match self {
            Self::Issue | Self::IssueLabel => false,
            Self::PullRequest | Self::PullLabel | Self::Sync => true,
            Self::Comment { .. } if payload["action"] == "edited" => {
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
                return Ok((self, payload));
            }
            _ => return Ok((self, payload)),
        };
        let item = if pull {
            repo.pr_value(&repo.repo, number, MAX_JSON).await
        } else {
            repo.get("issue", &format!("{api}/issues/{number}"), MAX_JSON)
                .await
        }
        .map_err(|_| fail)?;
        if item["number"] != number || (!pull && item["pull_request"].is_object()) {
            return Err(fail);
        }
        let key = if pull { "pull_request" } else { "issue" };
        let lifecycle = if pull { Self::PullRequest } else { Self::Issue };
        let mut delivery = self;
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
                delivery = lifecycle;
                payload["action"] = json!("closed");
            }
            Some("open") => {
                if matches!(self, Self::Sync) {
                    let signed = &payload[key];
                    let full = repo.full(&repo.repo);
                    let local = |row: &Value| {
                        row["head"]["repo"]["full_name"]
                            .as_str()
                            .is_some_and(|s| s.eq_ignore_ascii_case(&full))
                    };
                    if item["head"]["sha"] == signed["head"]["sha"] && local(signed) && local(&item)
                    {
                        // v2's proof is bounded by the signed revision, not the live one.
                        payload[key]["mergeable"] = item["mergeable"].clone();
                        return Ok((self, payload));
                    }
                    if !item["head"]["sha"]
                        .as_str()
                        .is_some_and(crate::fact::exact_commit)
                    {
                        return Err(fail);
                    }
                    delivery = lifecycle;
                    payload["action"] = json!("opened");
                } else if payload["action"] == "closed" {
                    payload["action"] = json!("opened");
                }
            }
            _ => return Err(fail),
        }
        payload[key] = item;
        Ok((delivery, payload))
    }
}
