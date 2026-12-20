//! The decision can follow the landing before its artifact builds end.
//! Join both halves by the task. The hub keeps them across a restart.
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
        let name = landing(repo, issue);
        loop {
            let old = h.doc_get(&name).await?;
            let mut row = old
                .as_ref()
                .map(|r| r.value.clone())
                .unwrap_or_else(|| json!({"repo":repo,"issue":issue}));
            if row["done"] == true {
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
            // Leave the landing pending and let the service start so the
            // operator can save the work with a tree-remove override.
            match self.try_remove(h, &name).await {
                Err(e) if e.is::<crate::lane::NotOnForge>() => {
                    tracing::warn!(%name, %e, "task cleanup awaits work on the forge or a tree-remove override");
                }
                result => result?,
            }
        }
        Ok(())
    }
    pub(super) async fn artifact_ended(&self, h: &dyn Hub, id: &str) -> Result<()> {
        let build = get(h, id).await?;
        if let Some(issue) = build.value["landing"].as_u64() {
            self.try_remove(h, &landing(field(&build.value, "repo")?, issue))
                .await?;
        }
        Ok(())
    }

    async fn try_remove(&self, h: &dyn Hub, name: &str) -> Result<()> {
        let _lock = self.cleanup.lock().await;
        let Some(mut row) = h.doc_get(name).await? else {
            return Ok(());
        };
        if row.value["done"] == true {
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
        self.remove(h, repo, issue).await?;
        row.value["done"] = true.into();
        h.doc_update(name, row.value, row.revision).await?;
        Ok(())
    }
}
