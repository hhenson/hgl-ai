//! The decision can follow the landing before its artifact builds end.
//! Join both halves by the task. A closed task has no builds to wait for.
//! The same row remembers a place held for unpushed work across a restart.
use super::*;

const PREFIX: &str = "doc.builder.landing.";
fn landing(repo: &str, issue: u64) -> String {
    format!("{PREFIX}{repo}.{issue}")
}

impl Worker {
    pub(super) async fn record_landing(
        &self,
        h: &dyn Hub,
        repo: &str,
        issue: u64,
        part: Value,
    ) -> Result<()> {
        let _lock = self.cleanup.lock().await;
        let name = landing(repo, issue);
        loop {
            let old = h.doc_get(&name).await?;
            let mut row = old
                .as_ref()
                .map(|r| r.value.clone())
                .unwrap_or_else(|| json!({"repo":repo,"issue":issue}));
            if row["done"] == true || row["waiting_for_salvage"] == true {
                return Ok(());
            }
            row.as_object_mut()
                .context("bad landing record")?
                .extend(part.as_object().unwrap().clone());
            let wrote = match old {
                Some(d) => h.doc_update(&name, row, d.revision).await,
                None => h.doc_create(&name, row).await,
            };
            match wrote {
                Ok(_) => return self.try_remove(h, &name).await,
                Err(HubError::Conflict { .. }) => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }

    pub(super) async fn resume_landings(&self, h: &dyn Hub) -> Result<()> {
        for name in h.doc_keys(PREFIX).await? {
            let _lock = self.cleanup.lock().await;
            self.try_remove(h, &name).await?;
        }
        Ok(())
    }
    pub(super) async fn artifact_ended(&self, h: &dyn Hub, id: &str) -> Result<()> {
        let build = get(h, id).await?;
        if let Some(issue) = build.value["landing"].as_u64() {
            let _lock = self.cleanup.lock().await;
            self.try_remove(h, &landing(field(&build.value, "repo")?, issue))
                .await?;
        }
        Ok(())
    }

    // The override holds cleanup and tree has already removed this place.
    // Journal that fact before deleting files so recovery needs no second removal.
    pub(super) async fn finish_salvage(&self, h: &dyn Hub, repo: &str, issue: u64) -> Result<bool> {
        let name = landing(repo, issue);
        let Some(mut row) = h.doc_get(&name).await? else {
            return Ok(false);
        };
        if row.value["waiting_for_salvage"] != true {
            return Ok(false);
        }
        row.value["waiting_for_salvage"] = false.into();
        row.value["salvaged"] = true.into();
        h.doc_update(&name, row.value, row.revision).await?;
        self.try_remove(h, &name).await?;
        Ok(true)
    }

    // Every caller holds cleanup, including delivery of either event.
    async fn try_remove(&self, h: &dyn Hub, name: &str) -> Result<()> {
        let Some(mut row) = h.doc_get(name).await? else {
            return Ok(());
        };
        if row.value["done"] == true || row.value["waiting_for_salvage"] == true {
            return Ok(());
        }
        let Some(builds) = row.value["builds"].as_array() else {
            return Ok(());
        };
        let repo = field(&row.value, "repo")?;
        if row.value["ended"] != true {
            return Ok(());
        }
        let issue = row.value["issue"].as_u64().context("missing issue")?;
        for id in builds {
            let build = get(h, id.as_str().context("bad artifact id")?).await?;
            if !judged(&build.value)
                && build.value["not_run_cause"] != "no-builder"
                && !records(h).await?.iter().any(|r| {
                    r["retry_of"] == *id && r["landing"] == build.value["landing"] && judged(r)
                })
            {
                return Ok(());
            }
        }
        if row.value["salvaged"] == true {
            self.drop_task_outputs(h, repo, issue).await?;
        } else if let Err(e) = self.remove(h, repo, issue).await {
            if !e.is::<crate::lane::NotOnForge>() {
                return Err(e);
            }
            tracing::warn!(%name, %e, "task cleanup awaits a tree-remove override");
            row.value["waiting_for_salvage"] = true.into();
            h.doc_update(name, row.value, row.revision).await?;
            return Ok(());
        }
        row.value["done"] = true.into();
        h.doc_update(name, row.value, row.revision).await?;
        Ok(())
    }
}
