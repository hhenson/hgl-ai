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
        record::recover(self.hub.as_ref())
            .await
            .map_err(|_| invalid("could not replay pending forge records"))?;
        for repo in self.repos.values() {
            let api = repo.repo_api(&repo.repo)?;
            // The issue endpoint includes pulls. Re-read each under the
            // delivery lock so a page cannot overwrite a newer observation.
            let rows = repo
                .list("open issues and pulls", &format!("{api}/issues?state=open"))
                .await?;
            for item in rows {
                let number = item["number"]
                    .as_u64()
                    .filter(|n| *n > 0)
                    .ok_or_else(|| invalid("invalid open issue number"))?;
                self.read(self.hub.as_ref(), repo, number, None)
                    .await
                    .map_err(|_| invalid("could not reconcile an open forge record"))?;
            }
        }
        Ok(())
    }

    async fn read(
        &self,
        hub: &dyn Hub,
        repo: &ForgejoForge,
        number: u64,
        request: Option<&str>,
    ) -> std::result::Result<(), StatusCode> {
        let _guard = self.order[number as usize % self.order.len()].lock().await;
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
        if pull && action == "closed" && item["merged"] == true {
            let merged = repo
                .read_merge_fact(number, &self.main_branch)
                .await
                .map_err(|_| fail)?
                .ok_or(fail)?;
            return record::publish(hub, vec![merged], &Value::Null, request).await;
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
        record::publish(hub, facts, &payload, request).await
    }
}
