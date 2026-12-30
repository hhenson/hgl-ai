//! A failed event can narrow a train only with the exact work behind it.
//! Never interpret the text of a log or a refusal as a work identifier.
use super::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct TrainFailure {
    /// Of a unit train. A train of the whole repository has one target: [Self::unit].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    pub platform: String,
    pub request: String,
    pub build: String,
    build_revision: u64,
    run: Option<(String, u64)>,
}

impl std::fmt::Display for TrainFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(unit) = &self.unit {
            write!(f, "{unit} ")?;
        }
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
    /// `unit`: whether the failure is to name it, as one of several targets.
    pub(super) async fn failure(
        &self,
        hub: &dyn Hub,
        platform: &str,
        request: &Draft,
        built: &Value,
        verdict: Option<&Value>,
        unit: bool,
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
                && match self.unit {
                    REPOSITORY => b["compared"] == self.staged.main,
                    _ => b["compared"].is_null(),
                }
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
            unit: unit.then(|| self.unit.to_owned()),
            platform: platform.to_owned(),
            request: job.clone(),
            build: id.to_owned(),
            build_revision: build.revision.0,
            run,
        })
    }
}

impl TrainFailure {
    pub(crate) fn kept(
        job: &crate::ahead::Job,
        build: &hgl_ai_kit::Doc,
        run: Option<&hgl_ai_kit::Doc>,
        units: bool,
    ) -> Self {
        Self {
            unit: units.then(|| job.body["unit"].as_str().unwrap_or_default().to_owned()),
            platform: crate::builds::platform(&job.body),
            request: job.id.clone(),
            build: job.build().into(),
            build_revision: build.revision.0,
            run: run.map(|r| {
                (
                    r.value["id"].as_str().unwrap_or_default().to_owned(),
                    r.revision.0,
                )
            }),
        }
    }

    /// The target that failed.
    pub(crate) fn unit(&self) -> &str {
        self.unit.as_deref().unwrap_or(REPOSITORY)
    }

    pub(crate) fn failed_id(&self) -> &str {
        self.run.as_ref().map_or(&self.build, |(id, _)| id)
    }

    /// The failed step and what its record says of it, for the author of the change. Only a
    /// bridge or an operator may read the log itself.
    pub(crate) fn told(&self, record: &Value) -> String {
        let text = |v: &Value| v.as_str().map(str::to_owned).filter(|s| !s.is_empty());
        let rows = |v: &Value| v.as_array().cloned().unwrap_or_default();
        let steps = rows(&record["steps"]);
        let Some(step) = steps.iter().find(|s| s["status"] == "fail") else {
            return text(&record["reason"]).unwrap_or_else(|| "no step is named".into());
        };
        let of = |row: &&Value| row["step"] == step["name"];
        let tests = rows(&record["tests"]["failures"]);
        let errors = rows(&record["errors"]);
        let mut said: Vec<_> = tests
            .iter()
            .filter(of)
            .map(|t| [&t["name"], &t["message"]])
            .chain(
                errors
                    .iter()
                    .filter(of)
                    .map(|e| [&e["file"], &e["message"]]),
            )
            .map(|parts| parts.into_iter().filter_map(text).collect::<Vec<_>>())
            .map(|parts| parts.join(": "))
            .collect();
        if said.is_empty() {
            said.extend(text(&step["reason"]));
        }
        let name = text(&step["name"]).unwrap_or_default();
        format!("step {name}: {}", said.join("; "))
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
