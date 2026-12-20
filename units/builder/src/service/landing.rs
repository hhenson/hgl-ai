//! The decision can follow the landing before its artifact builds end.
//! Join by repository and PR when available, otherwise by EVT sequence. The hub keeps both halves across a builder restart.
use super::*;

const PREFIX: &str = "doc.builder.landing.";
fn landing(seq: u64) -> String {
    format!("{PREFIX}{seq}")
}

fn decision(repo: &str, pr: u64) -> String {
    format!("{PREFIX}pr.{repo}.{pr}")
}

impl Worker {
    pub(super) async fn record_landing(&self, h: &dyn Hub, seq: u64, part: Value) -> Result<()> {
        let by_pr = part["task"]["pr"].as_u64();
        let name = match by_pr {
            Some(pr) => decision(field(&part["task"], "repo")?, pr),
            None => landing(seq),
        };
        loop {
            let old = h.doc_get(&name).await?;
            let mut row = old
                .as_ref()
                .map(|r| r.value.clone())
                .unwrap_or_else(|| json!({}));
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
                Ok(_) if by_pr.is_some() => return self.resume_landings(h).await,
                Ok(_) => return self.try_remove(h, &name).await,
                Err(HubError::Conflict { .. }) => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }

    pub(super) async fn resume_landings(&self, h: &dyn Hub) -> Result<()> {
        for name in h.doc_keys(PREFIX).await? {
            self.try_remove(h, &name).await?;
        }
        Ok(())
    }
    pub(super) async fn artifact_ended(&self, h: &dyn Hub, id: &str) -> Result<()> {
        let build = get(h, id).await?;
        if let Some(seq) = build.value["landing"].as_u64() {
            self.try_remove(h, &landing(seq)).await?;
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
        // A decision may cite a different trigger or no trigger. When it
        // names the PR, join by that stable key in either delivery order.
        let linked = if let Some(pr) = row.value["pr"].as_u64() {
            h.doc_get(&decision(repo, pr)).await?
        } else {
            None
        };
        let Some(task) = linked
            .as_ref()
            .map(|d| &d.value["task"])
            .or_else(|| row.value.get("task"))
        else {
            return Ok(());
        };
        let repo = field(task, "repo")?;
        ensure!(row.value["repo"] == repo, "different landing repository");
        let issue = task["issue"].as_u64().context("missing issue")?;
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
        let pr = task["pr"].as_u64().or_else(|| row.value["pr"].as_u64());
        self.remove_task(h, repo, issue, pr).await?;
        row.value["done"] = true.into();
        h.doc_update(name, row.value, row.revision).await?;
        Ok(())
    }

    pub(super) async fn remove_task(
        &self,
        h: &dyn Hub,
        repo: &str,
        issue: u64,
        pr: Option<u64>,
    ) -> Result<()> {
        self.remove(h, repo, issue).await?;
        if let Some(pr) = pr.filter(|&n| n != issue) {
            // Only a gate with no task issue uses a PR-number place.
            let rows = records(h).await?;
            let mut fallback = false;
            for v in rows {
                if v["repo"] == repo
                    && task_issue(&v) == Some(pr)
                    && v["host"] == self.lane.cfg.host
                    && v["gone"] != true
                {
                    if v["purpose"] != "gate"
                        || v["issue"] != pr
                        || !v["asked"]["request"]["env"]["about"]["issue"].is_null()
                    {
                        return Ok(());
                    }
                    fallback = true;
                }
            }
            if fallback {
                self.remove(h, repo, pr).await?;
            }
        }
        Ok(())
    }
}
