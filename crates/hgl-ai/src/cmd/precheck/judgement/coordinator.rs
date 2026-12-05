use super::{ConfiguredRunner, Model, Request, Runner, evaluate, resolve_models};
use hgl_ai_bus::Bus;
use hgl_ai_gh::{
    Settings,
    exec::Gh,
    routing::{CheckRequest, Judgement, JudgementResult},
};
use tokio::sync::Notify;

const SHADOW: &str = "precheck.shadow.";

struct RateLimited;

pub(crate) struct Coordinator<R = ConfiguredRunner> {
    models: Vec<Model>,
    shadow: bool,
    runner: R,
    wake: Notify,
}

impl Coordinator {
    pub(crate) fn new(cfg: &hgl_ai_config::Config) -> anyhow::Result<Self> {
        Ok(Self {
            models: resolve_models(cfg)?,
            shadow: cfg.precheck.shadow || cfg.precheck.models.len() != 1,
            wake: Notify::new(),
            runner: ConfiguredRunner::new(cfg),
        })
    }
}

impl<R: Runner> Coordinator<R> {
    #[cfg(all(test, feature = "integration-tests"))]
    pub(super) fn for_test(models: Vec<Model>, shadow: bool, runner: R) -> Self {
        Self {
            models,
            shadow,
            runner,
            wake: Notify::new(),
        }
    }

    async fn evaluate(
        &self,
        gh: &impl Gh,
        bus: &Bus,
        s: &Settings,
        request: &CheckRequest,
    ) -> Result<JudgementResult, RateLimited> {
        let result = evaluate::evaluate_at(
            gh,
            bus,
            s,
            &Request {
                repo: &request.repo,
                pr: request.pr,
                head: &request.head,
                dry_run: false,
            },
            &self.models,
            &self.runner,
            Some((request, self.shadow)),
        )
        .await;
        let error = match result {
            Ok(report) => return Ok(report.routing_result(request, self.shadow)),
            Err(error) => error,
        };
        let github = error.downcast_ref::<hgl_ai_gh::Error>();
        if matches!(github, Some(hgl_ai_gh::Error::RateLimited(_))) {
            return Err(RateLimited);
        }
        let unusable = error.is::<evaluate::UnusableEvidence>()
            || matches!(github, Some(hgl_ai_gh::Error::ResponseTooLarge));
        if error.is::<evaluate::Obsolete>() || unusable {
            return Ok(JudgementResult::Finished(Default::default()));
        }
        tracing::warn!(pr = request.pr, "judgement unavailable for this Ready");
        Ok(JudgementResult::Pending)
    }

    // Run shadow work outside the routing lease. A process dying after a model
    // writes its result reuses that result before acknowledging the request.
    pub(crate) async fn shadow_pass(
        &self,
        gh: &impl Gh,
        bus: &Bus,
        s: &Settings,
    ) -> anyhow::Result<()> {
        if !self.shadow || self.models.is_empty() {
            return Ok(());
        }
        if bus
            .state_get("hold")
            .await?
            .is_some_and(|e| hgl_ai_gh::table::hold_active(&e.value, chrono::Utc::now()))
        {
            return Ok(());
        }
        for key in bus.state_keys(SHADOW).await? {
            let Some(entry) = bus.state_get(&key).await? else {
                continue;
            };
            let request: CheckRequest = serde_json::from_str(&entry.value)
                .map_err(|_| hgl_ai_gh::Error::Invalid("invalid shadow request".into()))?;
            match self.evaluate(gh, bus, s, &request).await {
                Ok(JudgementResult::Finished(_)) => (),
                Ok(JudgementResult::Pending) => continue,
                Err(RateLimited) => {
                    hgl_ai_gh::coord::hold_shadow_on_rate_limit(gh, s, bus).await;
                    return Ok(());
                }
            }
            match bus.state_update(&key, "", entry.revision).await {
                Ok(_) | Err(hgl_ai_bus::BusError::Conflict { .. }) => (),
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    pub(crate) async fn shadow_worker(&self, gh: &impl Gh, bus: &Bus, s: &Settings) {
        loop {
            let unit = hgl_ai_bus::upgrade::work().unit().await;
            if self.shadow_pass(gh, bus, s).await.is_err() {
                tracing::warn!("could not drain shadow pre-checks");
            }
            drop(unit);
            tokio::select! {
                _ = self.wake.notified() => (),
                _ = tokio::time::sleep(s.coord_interval) => (),
            }
        }
    }
}

impl<R: Runner> Judgement for Coordinator<R> {
    fn enforces(&self) -> bool {
        !self.shadow && !self.models.is_empty()
    }
    async fn check(
        &self,
        gh: &impl Gh,
        bus: &Bus,
        s: &Settings,
        request: CheckRequest,
    ) -> hgl_ai_gh::Result<JudgementResult> {
        if self.models.is_empty() {
            return Ok(JudgementResult::Finished(Default::default()));
        }
        if !self.shadow {
            return self
                .evaluate(gh, bus, s, &request)
                .await
                .map_err(|RateLimited| {
                    hgl_ai_gh::Error::RateLimited("reading judgement evidence".into())
                });
        }
        // A retried Ready may name a newer main or edited Ready. The worker
        // acknowledges only the exact request revision it evaluated.
        let key = format!("{SHADOW}{}", request.seq);
        let value = serde_json::to_string(&request).expect("shadow request encodes");
        let (current, revision) = bus.state_last(&key).await?;
        if current.is_none_or(|entry| entry.value != value) {
            bus.state_replace(&key, &value, revision).await?;
        }
        self.wake.notify_one();
        Ok(JudgementResult::Finished(Default::default()))
    }
}
