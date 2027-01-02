//! The answer to `req.lander.needs` (contracts/lander/req.lander.needs.v1.schema.json):
//! review forecasts at a retained `doc.rules` revision. It only reads: it takes no lease,
//! writes no document and moves no ref.
use super::*;
use crate::{
    review_facts::{Change, Fact},
    review_judge::need,
    review_policy::PolicyDoc,
};
use serde::Deserialize;

#[derive(Deserialize)]
struct Request {
    rules: u64,
    repo: String,
    authors: Option<Vec<String>>,
    labels: Option<Vec<String>>,
    class: String,
    risk: Option<String>,
}

impl Lander {
    pub(super) async fn review_needs(&self, msg: &Message) -> Reply {
        match self.forecast_needs(msg).await {
            Ok(value) => Reply::value(value),
            Err(e) => Reply::refused(redact(&format!("{e:#}"))),
        }
    }

    async fn forecast_needs(&self, msg: &Message) -> Result<Value> {
        ensure!(
            msg.env.sender == "coordinator",
            "only coordinator may ask for review needs"
        );
        ensure!(
            schema::accepts("req.lander.needs.v1", &msg.body),
            "invalid request for review needs"
        );
        ensure!(
            !self.stopping.load(Ordering::Relaxed),
            "this lander is stopping"
        );
        let req: Request =
            serde_json::from_value(msg.body.clone()).context("invalid request for review needs")?;
        ensure!(hub::is_repo(&req.repo), "invalid repository name");
        let limits = self.settings.current().figures.review();
        let doc = PolicyDoc::read_at(self.hub.as_ref(), Revision(req.rules), &limits)
            .await
            .map_err(anyhow::Error::msg)?
            .with_context(|| format!("retained rules revision {} is unavailable", req.rules))?;
        ensure!(
            doc.revision() == req.rules,
            "retained rules revision {} is unavailable",
            req.rules
        );
        let policy = doc.rows().map_err(|why| anyhow::anyhow!("{why}"))?;
        let change = Change {
            repo: Fact::Known(req.repo),
            labels: req.labels.clone().unwrap_or_default(),
            authors: match req.authors {
                Some(authors) => Fact::Known(authors),
                None => Fact::Unknown("the writers are not known".into()),
            },
            contributors: Fact::Unknown("a forecast has no contributors".into()),
            signers: Fact::Unknown("a forecast has no signers".into()),
            class: Fact::Known(req.class),
            risk: match req.risk {
                Some(risk) => Fact::Known(risk),
                None => Fact::Unknown("the risk is not known".into()),
            },
            last_finding: Fact::Known(None),
        };
        let open = need::forecast(policy, &change, req.labels.as_deref(), &limits)
            .map_err(anyhow::Error::msg)?;
        let value = json!({
            "rules": doc.revision(),
            "open": open,
        });
        let body = Reply::value(value.clone()).body(&msg.env.id);
        ensure!(
            schema::accepts("needs-answer.v1", &body),
            "invalid review needs answer"
        );
        Ok(value)
    }
}

#[cfg(test)]
mod tests;
