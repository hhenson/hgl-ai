//! The places of finished tasks that no event has ended here: this host's builder did not
//! hear of the end, heard one half of a landing, or the task was opened again after its
//! place had gone (hgl-ai#6569). Beside a bridge its closing turn removes them. A build home
//! of its own has only this.
use super::*;

/// The state unit's document of a task, `doc.state.task.v1`.
const TASK: &str = "doc.state.task.";

fn look() -> chrono::Duration {
    chrono::Duration::minutes(10)
}

/// How long ago a task was closed before a look ends it: its own events come first.
fn grace() -> chrono::Duration {
    chrono::Duration::hours(1)
}

/// A task's place that nobody uses, by tree's list.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct TaskPlace {
    pub repo: String,
    pub issue: u64,
    pub life: u64,
}

impl TaskPlace {
    /// Whether the document `task` says that the life which the place is of has ended. A
    /// life is numbered by the event that opened it, so a document that has not folded
    /// that one tells of an earlier life.
    fn finished(&self, task: &Value, now: hgl_ai_kit::Time) -> bool {
        let closed = task["closed_at"]
            .as_str()
            .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok());
        closed.is_some_and(|at| now.signed_duration_since(at) >= grace())
            && task["folded"]["place"]
                .as_u64()
                .is_some_and(|folded| folded >= self.life)
    }
}

impl Worker {
    pub(super) async fn follow_finished(&self, h: &dyn Hub) {
        let clock = h.clock();
        loop {
            clock.until(clock.now() + look()).await;
            if self.handed_over() || self.shutdown.is_cancelled() {
                continue;
            }
            if let Err(error) = self.end_finished(h).await {
                tracing::warn!(%error, "cannot look for the places of finished tasks");
            }
        }
    }

    /// Start the cleanup of each such place, by the rules of a task's end.
    pub(super) async fn end_finished(&self, h: &dyn Hub) -> Result<()> {
        let lane = self.lane.clone();
        for place in tokio::task::spawn_blocking(move || lane.task_places()).await?? {
            let name = format!("{TASK}{}.{}", place.repo, place.issue);
            let Some(task) = h.doc_get(&name).await? else {
                continue;
            };
            if place.finished(&task.value, h.clock().now()) {
                self.end_place(h, &place).await?;
            }
        }
        Ok(())
    }

    async fn end_place(&self, h: &dyn Hub, place: &TaskPlace) -> Result<()> {
        let TaskPlace { repo, issue, life } = place;
        let name = landing::landing(h, repo, *issue);
        loop {
            let old = h.doc_get(&name).await?;
            let mut row = match &old {
                // The operator has been asked to save its work.
                Some(d) if d.value["waiting_for_salvage"] == true => return Ok(()),
                Some(d) if d.value["done"] != true => d.value.clone(),
                // Of an earlier life, or none.
                _ => json!({"repo":repo,"issue":issue}),
            };
            row["ended"] = true.into();
            row["life"] = (*life).into();
            if !row["builds"].is_array() {
                row["builds"] = self.landed_builds(h, repo, *issue).await?.into();
            }
            let wrote = match old {
                Some(d) if d.value == row => break,
                Some(d) => h.doc_update(&name, row, d.revision).await,
                None => h.doc_create(&name, row).await,
            };
            match wrote {
                Ok(_) => break,
                Err(HubError::Conflict { .. }) => continue,
                Err(e) => return Err(e.into()),
            }
        }
        let _lock = self.cleanup.lock().await;
        self.attempt_remove(h, &name).await;
        Ok(())
    }

    /// The artifact builds of the task's landing that some builder has placed.
    async fn landed_builds(&self, h: &dyn Hub, repo: &str, issue: u64) -> Result<Vec<String>> {
        let of = |v: &Value, asked: &Value| {
            v["landing"] == issue && asked_body(asked)["repo"].as_str() == Some(repo)
        };
        if h.host().is_none() {
            let rows = records(h).await?;
            let own = rows.iter().filter(|r| of(r, &r["asked"]));
            return Ok(own
                .filter_map(|r| r["id"].as_str())
                .map(Into::into)
                .collect());
        }
        let held = self
            .artifact_claims
            .get_or_try_init(|| h.doc_hold(landing::CLAIMS))
            .await?;
        let claims = held.newest().await?;
        Ok(claims
            .iter()
            .filter(|(_, d)| of(&d.value, &d.value["asked"]))
            .filter_map(|(name, _)| name.strip_prefix(landing::CLAIMS))
            .map(Into::into)
            .collect())
    }
}
