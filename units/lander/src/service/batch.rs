//! The limit for new work. A saved gate supplies its own membership.
use super::*;
use crate::review_policy::PolicyDoc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Batch {
    /// Individual mode uses the train protocol for a single v5 member.
    Single,
    Host(u32),
    Rules(u32),
    Unavailable,
}

impl Batch {
    async fn rules(hub: &dyn Hub) -> Result<BTreeMap<String, u32>> {
        let Some(doc) = hub.doc_get(PolicyDoc::RULES).await? else {
            return Ok(BTreeMap::new());
        };
        let Some(lander) = doc.value.get("lander") else {
            return Ok(BTreeMap::new());
        };
        ensure!(schema::lander_rules(lander), "invalid lander rules");
        Ok(serde_json::from_value(
            lander.get("batch").cloned().unwrap_or_else(|| json!({})),
        )?)
    }

    pub(super) async fn read(hub: &dyn Hub, repo: &str, host: u32) -> Self {
        match Self::rules(hub).await {
            Ok(rows) => rows
                .get(repo)
                .copied()
                .map_or(Self::Host(host), Self::Rules),
            Err(_) => Self::Unavailable,
        }
    }

    pub(super) async fn for_repo(hub: &dyn Hub, repo: &str, s: &Settings) -> Result<Self> {
        let batch = Self::read(hub, repo, s.figures.batch).await;
        if s.write_v5
            && !s.train_repositories.contains(repo)
            && batch.limit() > 0
            && hub
                .doc_get(PolicyDoc::RULES)
                .await?
                .is_some_and(|d| crate::flow::applies(&d.value, repo))
        {
            return Ok(Self::Single);
        }
        Ok(batch)
    }

    pub(super) fn limit(self) -> usize {
        match self {
            Self::Single => 1,
            Self::Host(n) | Self::Rules(n) => n as usize,
            Self::Unavailable => 0,
        }
    }

    /// A saved gate admits exactly its pinned members, even after a reduction.
    pub(super) fn fits(self, pinned: Option<bool>, planned: usize) -> bool {
        pinned.unwrap_or(planned < self.limit())
    }

    /// A host pause drains the gate as before. A rule holds only new work.
    pub(super) fn allows_train(self, pinned: bool) -> bool {
        self.limit() > 0 || pinned && matches!(self, Self::Rules(0))
    }

    pub(super) fn held(self) -> &'static str {
        match self {
            Self::Single => "waiting for an individual landing",
            Self::Host(_) => "no build yet: new repository gates are held (figures.batch is 0)",
            Self::Rules(_) => "no build yet: new repository gates are held (lander.batch is 0)",
            Self::Unavailable => "no build yet: lander.batch could not be read",
        }
    }

    fn label(self) -> String {
        match self {
            Self::Single => "one member".into(),
            Self::Host(n) => format!("figures.batch {n} (host)"),
            Self::Rules(n) => format!("lander.batch {n} (rules)"),
            Self::Unavailable => "lander.batch unavailable".into(),
        }
    }

    pub(super) fn show(self, body: &mut Value) {
        let summary = body["summary"].as_str().expect("status summary");
        let suffix = format!(". New trains: {}", self.label());
        let room = LINE - suffix.len();
        body["summary"] = json!(format!("{}{suffix}", &summary[..summary.len().min(room)]));
    }

    pub(super) async fn health(hub: &dyn Hub, host: u32) -> Check {
        let Ok(rows) = Self::rules(hub).await else {
            return Check::warn("batch", "new trains held", "cannot read lander.batch");
        };
        let mut lines = vec![format!("default {}", Self::Host(host).label())];
        for (repo, n) in rows {
            if hub::is_repo(&repo) {
                lines.push(format!("{repo} {}", Self::Rules(n).label()));
            }
        }
        Check::ok("batch", lines.join(", "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::hub::memory::MemoryHub;

    #[tokio::test(start_paused = true)]
    async fn live_limits_apply_only_to_the_named_repository() -> Result<()> {
        let (hub, _) = MemoryHub::scripted();
        let rules = hub.connect("rules");
        let lander = hub.connect("lander");
        let read = |repo, host| Batch::read(&lander, repo, host);
        let host = Figures::default().batch;
        assert_eq!(read("demo", host).await, Batch::Host(16));
        let key = PolicyDoc::RULES;
        let mut doc = json!({"lander":{"batch":{"demo":2,"other":0}}});
        let revision = rules.doc_create(key, doc.clone()).await?;
        let limit = read("demo", 0).await;
        assert_eq!(limit, Batch::Rules(2));
        assert!(limit.fits(None, 1));
        assert!(!limit.fits(None, 2));
        assert_eq!(read("other", host).await, Batch::Rules(0));
        let fallback = read("third", 7).await;
        assert_eq!(fallback, Batch::Host(7));
        assert!(fallback.fits(None, 6));
        assert!(!fallback.fits(None, 7));

        let health = serde_json::to_string(&Batch::health(&lander, host).await)?;
        assert!(health.contains("default figures.batch 16 (host)"));
        assert!(health.contains("demo lander.batch 2 (rules)"));
        assert!(health.contains("other lander.batch 0 (rules)"));

        doc["lander"]["batch"] = json!({"demo":64});
        let revision = rules.doc_update(key, doc, revision).await?;
        let raised = read("demo", 1).await;
        assert!(raised.fits(None, 63));
        assert!(!raised.fits(None, 64));
        assert_eq!(read("other", 7).await, Batch::Host(7));
        rules.doc_update(key, json!({}), revision).await?;
        assert_eq!(read("demo", 0).await, Batch::Host(0));
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_rule_holds_new_work_but_keeps_the_saved_members() -> Result<()> {
        let (hub, _) = MemoryHub::scripted();
        let rules = hub.connect("rules");
        let lander = hub.connect("lander");
        let key = PolicyDoc::RULES;
        let revision = rules
            .doc_create(key, json!({"lander":{"batch":{"demo":1}}}))
            .await?;
        let reduced = Batch::read(&lander, "demo", 16).await;
        assert!(reduced.fits(Some(true), 2));
        assert!(!reduced.fits(None, 2));
        rules
            .doc_update(key, json!({"lander":{"batch":{"demo":0}}}), revision)
            .await?;
        let held = Batch::read(&lander, "demo", 16).await;
        assert!(!held.allows_train(false));
        assert!(held.allows_train(true));
        assert!(!held.fits(None, 0));
        assert!(held.fits(Some(true), 2));
        assert!(!held.fits(Some(false), 0));
        assert!(held.held().contains("lander.batch is 0"));
        assert!(!Batch::Host(0).allows_train(true));
        assert!(Batch::Host(0).held().contains("figures.batch is 0"));
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn invalid_limits_hold_new_work_and_warn_in_health() -> Result<()> {
        let (hub, _) = MemoryHub::scripted();
        let rules = hub.connect("rules");
        let lander = hub.connect("lander");
        rules
            .doc_create(PolicyDoc::RULES, json!({"lander":{"batch":{"demo":65}}}))
            .await?;
        assert_eq!(Batch::read(&lander, "demo", 16).await, Batch::Unavailable);
        let health = serde_json::to_string(&Batch::health(&lander, 16).await)?;
        assert!(health.contains("warn") && health.contains("cannot read lander.batch"));
        Ok(())
    }

    #[test]
    fn status_keeps_the_source_within_the_contract_limit() {
        for batch in [Batch::Rules(5), Batch::Host(16)] {
            let mut status = json!({"summary":"a".repeat(LINE)});
            batch.show(&mut status);
            let summary = status["summary"].as_str().unwrap();
            assert_eq!(summary.len(), LINE);
            assert!(summary.ends_with(&batch.label()));
        }
    }
}
