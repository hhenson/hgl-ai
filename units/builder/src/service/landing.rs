//! The decision can follow the landing before its artifact builds end.
//! Join both halves by the task. A closed task has no builds to wait for.
//! The same row remembers a place held for unpushed work across a restart.
use super::*;

const CLAIMS: &str = "doc.builder.artifact-owner.";
pub(super) const WAKE: &str = "doc.builder.artifact-change";

// Cleanup belongs to a place on one host. The list it waits for is the
// entire landing on every host, including builds not submitted yet.
fn prefix(h: &dyn Hub) -> String {
    match h.host() {
        Some(host) => format!("doc.builder.retire.{host}."),
        None => "doc.builder.landing.".into(),
    }
}
fn landing(h: &dyn Hub, repo: &str, issue: u64) -> String {
    format!("{}{repo}.{issue}", prefix(h))
}

impl Worker {
    pub(super) async fn place_artifact(
        &self,
        h: Bus,
        id: &str,
        issue: u64,
        asked: Value,
    ) -> Result<()> {
        let name = format!("{CLAIMS}{id}");
        let claim = if let Some(d) = h.doc_get(&name).await? {
            d.value
        } else {
            // A landing first processed before the per-host cutover
            // already has an owner, even if eligibility has since changed.
            let selected = if let Some(old) = h.doc_get(&key(id)).await? {
                ensure!(
                    old.value["asked"] == asked && old.value["landing"] == issue,
                    "artifact id already taken"
                );
                Some(field(&old.value, "host")?.to_owned())
            } else {
                self.select(h.as_ref(), asked_body(&asked), None, None)
                    .await?
            };
            let candidate = json!({"host":selected.as_ref().unwrap_or(&self.lane.cfg.host),
                "unsupported":selected.is_none(), "asked":asked, "landing":issue});
            match h.doc_create(&name, candidate.clone()).await {
                Ok(_) => candidate,
                Err(HubError::Conflict { .. }) => {
                    h.doc_get(&name)
                        .await?
                        .context("lost artifact claim")?
                        .value
                }
                Err(e) => return Err(e.into()),
            }
        };
        ensure!(
            claim["asked"] == asked && claim["landing"] == issue,
            "artifact id collision"
        );
        self.submit_owned(h, &claim).await
    }

    async fn submit_owned(&self, h: Bus, claim: &Value) -> Result<()> {
        if claim["host"] != self.lane.cfg.host {
            return Ok(());
        }
        let asked = &claim["asked"];
        let id = field(asked_body(asked), "id")?;
        if let Some(d) = h.doc_get(&key(id)).await? {
            ensure!(
                d.value["host"] == claim["host"] && d.value["asked"] == *asked,
                "artifact id already taken"
            );
            if d.value["not_run_cause"] == "no-builder" && d.value["published"] != true {
                publish(h.as_ref(), &d.value).await?;
                self.artifact_ended(h.as_ref(), id).await?;
            }
            return Ok(());
        }
        let mut r = self.initial(h.as_ref(), id, asked.clone());
        r["landing"] = claim["landing"].clone();
        if claim["unsupported"] == true {
            unsupported(h.as_ref(), &mut r);
            self.submit(h.clone(), r).await?;
            self.artifact_ended(h.as_ref(), id).await?;
        } else {
            self.validate_local(h.as_ref(), asked).await?;
            self.submit(h, r).await?;
        }
        Ok(())
    }

    pub(super) async fn resume_artifacts(&self, h: Bus) -> Result<()> {
        for name in h.doc_keys(CLAIMS).await? {
            let d = h.doc_get(&name).await?.context("lost artifact claim")?;
            self.submit_owned(h.clone(), &d.value).await?;
        }
        // Recovery could have stopped after a terminal write, before
        // waking the other hosts. Recheck their outstanding joins too.
        owner::replace(h.as_ref(), WAKE, json!({})).await?;
        Ok(())
    }

    pub(super) async fn record_landing(
        &self,
        h: &dyn Hub,
        repo: &str,
        issue: u64,
        part: Value,
    ) -> Result<()> {
        let _lock = self.cleanup.lock().await;
        let name = landing(h, repo, issue);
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
        for name in h.doc_keys(&prefix(h)).await? {
            let _lock = self.cleanup.lock().await;
            self.try_remove(h, &name).await?;
        }
        Ok(())
    }
    pub(super) async fn artifact_ended(&self, h: &dyn Hub, id: &str) -> Result<()> {
        let build = get(h, id).await?;
        if let Some(issue) = build.value["landing"].as_u64() {
            let repo = field(&build.value, "repo")?;
            if h.host().is_some() {
                owner::replace(h, WAKE, json!({"repo":repo, "issue":issue})).await?;
            }
            let _lock = self.cleanup.lock().await;
            self.try_remove(h, &landing(h, repo, issue)).await?;
        }
        Ok(())
    }

    pub(super) async fn changed(&self, h: &dyn Hub, row: &Value) -> Result<()> {
        if let (Some(repo), Some(issue)) = (row["repo"].as_str(), row["issue"].as_u64()) {
            let _lock = self.cleanup.lock().await;
            self.try_remove(h, &landing(h, repo, issue)).await
        } else {
            self.resume_landings(h).await
        }
    }

    // The override holds cleanup and tree has already removed this place.
    // Journal that fact before deleting files so recovery needs no second removal.
    pub(super) async fn finish_salvage(&self, h: &dyn Hub, repo: &str, issue: u64) -> Result<bool> {
        let name = landing(h, repo, issue);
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
            let Some(build) = h
                .doc_get(&key(id.as_str().context("bad artifact id")?))
                .await?
            else {
                return Ok(());
            };
            if h.host().is_some() {
                let claim = h
                    .doc_get(&format!("{CLAIMS}{}", field(&build.value, "id")?))
                    .await?
                    .context("lost artifact claim")?;
                ensure!(
                    claim.value["asked"] == build.value["asked"]
                        && claim.value["host"] == build.value["host"]
                        && build.value["landing"] == issue,
                    "wrong landing artifact"
                );
            }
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
