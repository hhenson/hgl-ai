//! A failed event can narrow a train only with the exact work behind it.
//! Never interpret the text of a log or a refusal as a work identifier.
use super::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct TrainFailure {
    pub platform: String,
    pub request: String,
    pub build: String,
    build_revision: u64,
    run: Option<(String, u64)>,
}

impl std::fmt::Display for TrainFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.run {
            Some((run, _)) => write!(
                f,
                "{}: tests failed: {run} (build {})",
                self.platform, self.build
            ),
            None => write!(f, "{}: build failed: {}", self.platform, self.build),
        }
    }
}
impl std::error::Error for TrainFailure {}

impl Gate<'_> {
    pub(super) async fn failure(
        &self,
        hub: &dyn Hub,
        platform: &str,
        request: &Draft,
        built: &Value,
        verdict: Option<&Value>,
    ) -> Result<TrainFailure> {
        let id = built["id"].as_str().context("missing build id")?;
        let build = hub
            .doc_get(&format!("{BUILD}.{id}"))
            .await?
            .context("missing train build")?;
        let b = &build.value;
        let req = &b["asked"]["request"];
        let job = request.id.as_ref().context("missing request id")?;
        let exact = |row: &Value| {
            row["repo"] == self.ask.repo
                && row["head"] == self.staged.merge
                && row["base_sha"] == self.staged.main
                && row["tree"] == self.staged.tree
                && row["unit"] == self.unit
                && row["purpose"] == "gate"
                && stated(row) == platform
        };
        ensure!(
            exact(built)
                && exact(b)
                && b["id"] == id
                && b["status"] == built["status"]
                && b["compared"] == self.staged.main
                && req["env"]["id"] == *job
                && req["env"]["sender"] == "lander"
                && req["env"]["kind"] == "req.builder.run"
                && req["body"] == request.body
                && b["replaced"].is_null(),
            "failed work does not match the train build"
        );
        let run = if let Some(v) = verdict {
            let run = v["id"].as_str().context("missing run id")?;
            let doc = hub
                .doc_get(&format!("{RUN}.{run}"))
                .await?
                .context("missing train run")?;
            let r = &doc.value;
            ensure!(
                b["status"] == "pass"
                    && exact(v)
                    && v["word"] == "fail"
                    && exact(r)
                    && r["id"] == run
                    && r["status"] == "fail"
                    && r["kind"] == "release"
                    && r["build"] == id
                    && r["recipe_rev"] == self.test_recipe
                    && r["asked"]["event"]["kind"] == "evt.builder.built"
                    && r["asked"]["event"]["build"] == id
                    && r["asked"]["request"].is_null()
                    && r["replaced"].is_null()
                    && r["replaces"].is_null()
                    && (r["retry_of"].is_null() || r["automatic_retry"] == true),
                "failed work does not match the train tests"
            );
            Some((run.to_owned(), doc.revision.0))
        } else {
            ensure!(b["status"] == "fail", "train build did not fail");
            None
        };
        Ok(TrainFailure {
            platform: platform.to_owned(),
            request: job.clone(),
            build: id.to_owned(),
            build_revision: build.revision.0,
            run,
        })
    }
}

impl TrainFailure {
    pub(crate) fn failed_id(&self) -> &str {
        self.run.as_ref().map_or(&self.build, |(id, _)| id)
    }

    /// Recheck the failed upper bound even after a passing probe.
    pub(crate) async fn evidence(&self, hub: &dyn Hub) -> Result<Value> {
        let build = hub
            .doc_get(&format!("{BUILD}.{}", self.build))
            .await?
            .context("lost failed train build")?;
        ensure!(
            build.revision.0 == self.build_revision
                && !any_replaced(&records(hub, BUILD, &self.build).await?),
            "train build changed during isolation"
        );
        if let Some((run, revision)) = &self.run {
            let doc = hub
                .doc_get(&format!("{RUN}.{run}"))
                .await?
                .context("lost failed train run")?;
            ensure!(
                doc.revision.0 == *revision && !run_replaced(hub, run).await?,
                "train run changed during isolation"
            );
            Ok(doc.value)
        } else {
            Ok(build.value)
        }
    }
}
