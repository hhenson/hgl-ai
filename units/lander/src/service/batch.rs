//! The limit for new work. A saved gate supplies its own membership.
use super::*;
use crate::review_policy::PolicyDoc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Batch {
    /// Individual mode uses the train protocol for a single v5 member.
    SingleHost,
    SingleRules,
    SinglePinned,
    Host(u32),
    Rules(u32),
    Unavailable,
}

impl Batch {
    async fn rules(hub: &dyn Hub) -> Result<BTreeMap<String, u32>> {
        let Some(doc) = hub.doc_get(PolicyDoc::RULES).await? else {
            return Ok(BTreeMap::new());
        };
        Self::limits(&doc.value)
    }

    fn limits(doc: &Value) -> Result<BTreeMap<String, u32>> {
        let Some(lander) = doc.get("lander") else {
            return Ok(BTreeMap::new());
        };
        ensure!(schema::lander_rules(lander), "invalid lander rules");
        Ok(serde_json::from_value(
            lander.get("batch").cloned().unwrap_or_else(|| json!({})),
        )?)
    }

    pub(super) async fn read(hub: &dyn Hub, repo: &str, host: u32) -> Self {
        Self::configured(Self::rules(hub).await, repo, host)
    }

    fn configured(rows: Result<BTreeMap<String, u32>>, repo: &str, host: u32) -> Self {
        match rows {
            Ok(rows) => rows
                .get(repo)
                .copied()
                .map_or(Self::Host(host), Self::Rules),
            Err(_) => Self::Unavailable,
        }
    }

    pub(super) fn for_repo(
        doc: Result<Option<hub::Doc>>,
        repo: &str,
        s: &Settings,
    ) -> Result<(Self, bool)> {
        if !s.write_v5 {
            let limits = doc.and_then(|doc| match doc {
                Some(doc) => Self::limits(&doc.value),
                None => Ok(BTreeMap::new()),
            });
            return Ok((Self::configured(limits, repo, s.figures.batch), false));
        }
        // A pause and the destination protocol come from the same read.
        let Some(doc) = doc? else {
            return Ok((Self::Host(s.figures.batch), false));
        };
        let batch = Self::configured(Self::limits(&doc.value), repo, s.figures.batch);
        let flow = crate::flow::applies(&doc.value, repo);
        Ok((
            if flow && !s.train_repositories.contains(repo) {
                batch.individual()
            } else {
                batch
            },
            flow,
        ))
    }

    fn individual(self) -> Self {
        match self {
            Self::Rules(0) => Self::SinglePinned,
            Self::Host(0) | Self::Unavailable => self,
            Self::Host(_) => Self::SingleHost,
            Self::Rules(_) => Self::SingleRules,
            _ => self,
        }
    }

    pub(super) fn single(self) -> bool {
        matches!(
            self,
            Self::SingleHost | Self::SingleRules | Self::SinglePinned
        )
    }

    pub(super) fn host_allows(self, current: u32) -> bool {
        current > 0 || !matches!(self, Self::Host(_) | Self::SingleHost)
    }

    pub(super) fn limit(self) -> usize {
        match self {
            Self::SingleHost | Self::SingleRules => 1,
            Self::Host(n) | Self::Rules(n) => n as usize,
            Self::SinglePinned | Self::Unavailable => 0,
        }
    }

    /// A saved gate admits exactly its pinned members, even after a reduction.
    pub(super) fn fits(self, pinned: Option<bool>, planned: usize) -> bool {
        pinned.unwrap_or(planned < self.limit())
    }

    /// A host pause drains the gate as before. A rule holds only new work.
    pub(super) fn allows_train(self, pinned: bool) -> bool {
        self.limit() > 0 || pinned && matches!(self, Self::Rules(0) | Self::SinglePinned)
    }

    pub(super) fn held(self) -> &'static str {
        match self {
            Self::SingleHost | Self::SingleRules => "waiting for an individual landing",
            Self::Host(_) => "no build yet: new repository gates are held (figures.batch is 0)",
            Self::SinglePinned | Self::Rules(_) => {
                "no build yet: new repository gates are held (lander.batch is 0)"
            }
            Self::Unavailable => "no build yet: lander.batch could not be read",
        }
    }

    fn label(self) -> String {
        match self {
            Self::SingleHost | Self::SingleRules => "one member".into(),
            Self::SinglePinned => "lander.batch 0 (rules)".into(),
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

    #[test]
    fn a_paused_individual_keeps_only_a_rules_pinned_gate() {
        let held = Batch::Rules(0).individual();
        assert!(held.single() && held.allows_train(true));
        assert!(!held.allows_train(false) && !held.fits(None, 0));
        assert!(!Batch::Host(0).individual().allows_train(true));
        let host = Batch::Host(16).individual();
        assert_eq!(host.limit(), 1);
        assert!(!host.host_allows(0));
        assert!(held.host_allows(0) && Batch::Rules(1).individual().host_allows(0));
    }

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
