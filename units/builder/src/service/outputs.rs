use super::*;

pub(super) enum OutputCleanup {
    Prune,
    Retain,
    Salvage,
}

impl Worker {
    pub(super) async fn free(&self, h: &dyn Hub, key: &str, r: &Value) -> Result<bool> {
        let lane = self.lane.clone();
        let tree = key.to_owned();
        let user = field(r, "id")?.to_owned();
        let freed = self
            .blocking(self.writing(r)?, move || lane.release(&tree, &user))
            .await??;
        let id = field(r, "id")?;
        let returned = self.returned(id, freed);
        self.retire_lender(h, id).await;
        Ok(returned)
    }

    /// Whether this host has the build `r`, and it is of the task.
    pub(super) fn of_task_here(&self, r: &Value, repo: &str, issue: u64) -> bool {
        r["repo"] == repo && task_issue(r) == Some(issue) && r["host"] == self.lane.cfg.host
    }

    /// Stop what `end`, told by the decision `by`, ends here of the task, and remove its place
    /// and outputs. Why the place and the outputs stay, if nothing proves that the place is
    /// the one that ended.
    pub(super) async fn remove(
        &self,
        h: &dyn Hub,
        repo: &str,
        issue: u64,
        end: &landing::Ending,
        by: String,
    ) -> Result<Option<&'static str>> {
        let history = self.history(h).await?;
        // Before the stops: each writes the record, which can be all that dates a build.
        let over: BTreeSet<String> = landing::docs_of(&history, repo, issue)
            .into_iter()
            .filter(|doc| end.ends(doc) == Some(true))
            .filter_map(|doc| doc.value["id"].as_str().map(str::to_owned))
            .collect();
        for id in &over {
            let r = &history[&key(id)].value;
            if !pending(r) || !self.of_task_here(r, repo, issue) {
                continue;
            }
            // The caller tries again.
            ensure!(
                !self.not_followed_yet(id),
                "another process of this host still runs the build {id}"
            );
            self.stop(h, id).await?;
        }
        drop(history);
        let host = &self.lane.cfg.host;
        // Also of a build that has moved to another host since.
        let history = self.history(h).await?;
        let docs = landing::docs_of(&history, repo, issue);
        let (openings, unproven) = landing::openings(&docs, host, end, &over);
        drop(docs);
        drop(history);
        let place = format!("{host}={repo}={issue}");
        match self.remove_openings(h, place, openings, end, by).await? {
            Removal::Void => return Ok(Some(landing::REMADE)),
            Removal::Other if unproven => {
                return Ok(Some(
                    "no build has on record that the place was opened before the end",
                ));
            }
            Removal::Gone | Removal::Other => {}
        }
        self.drop_task_outputs(h, repo, issue, end, &over).await?;
        Ok(None)
    }

    /// Try each of the openings until the place is gone. An opening holds within one EVT, and
    /// the checkouts can be a long wait away, so each removal asks for EVT on its own.
    pub(super) async fn remove_openings(
        &self,
        h: &dyn Hub,
        place: String,
        openings: Vec<String>,
        end: &landing::Ending,
        by: String,
    ) -> Result<Removal> {
        let lane = self.lane.clone();
        let (ask, mut asks) =
            tokio::sync::mpsc::unbounded_channel::<tokio::sync::oneshot::Sender<bool>>();
        let removal = self.on_checkout(move || {
            for opening in &openings {
                // Nobody answers once the caller is gone. Then nothing is removed.
                let holds = || {
                    let (tell, told) = tokio::sync::oneshot::channel();
                    ask.send(tell).ok().context("the cleanup has ended")?;
                    told.blocking_recv().context("EVT is not known")
                };
                let removed = lane.remove_opening(&place, opening, &by, holds)?;
                if removed != Removal::Other {
                    return Ok(removed);
                }
            }
            Ok(Removal::Other)
        });
        tokio::pin!(removal);
        loop {
            tokio::select! {
                removed = &mut removal => return removed,
                Some(tell) = asks.recv() => {
                    let holds = landing::evt_made(h).await? == end.evt;
                    let _ = tell.send(holds);
                }
            }
        }
    }

    /// Of the builds that `end` ends, `over` among them, and of none that was asked for since.
    pub(super) async fn drop_task_outputs(
        &self,
        h: &dyn Hub,
        repo: &str,
        issue: u64,
        end: &landing::Ending,
        over: &BTreeSet<String>,
    ) -> Result<()> {
        let history = self.history(h).await?;
        for doc in history.values() {
            let r = &doc.value;
            if !self.of_task_here(r, repo, issue) {
                continue;
            }
            let id = field(r, "id")?;
            if !over.contains(id) && end.ends(doc) != Some(true) {
                continue;
            }
            let retained = history.values().any(|v| {
                let v = &v.value;
                v["purpose"] == "artifact" && v["status"] == "pass" && work(v) == id
            });
            self.mark_gone(h, id, retained).await?;
        }
        Ok(())
    }

    pub(super) async fn mark_gone(&self, h: &dyn Hub, id: &str, retained: bool) -> Result<()> {
        let cleanup = if retained {
            OutputCleanup::Retain
        } else {
            OutputCleanup::Prune
        };
        self.clear_outputs(h, id, cleanup).await
    }

    pub(super) async fn clear_outputs(
        &self,
        h: &dyn Hub,
        id: &str,
        cleanup: OutputCleanup,
    ) -> Result<()> {
        crate::build::check_build_id(id)?;
        let _access = self.pack_access.write().await;
        let _changes = self.pack_changes.lock().await;
        let retained = !matches!(cleanup, OutputCleanup::Prune);
        let deferred = !retained && self.protected(h, id).await?;
        let retained = retained || deferred;
        if !retained {
            let path = self.lane.cfg.root.join("artifacts").join(id);
            if path.exists() {
                std::fs::remove_dir_all(path)?;
            }
        }
        // Publishing the final result can still advance the same record.
        loop {
            let mut d = get(h, id).await?;
            // Automatic cleanup may have deferred pruning until a reservation
            // ends. An older salvage must not change that decision, even on a
            // retry after a revision conflict.
            if matches!(cleanup, OutputCleanup::Salvage) && d.value["gone"] == true {
                break;
            }
            d.value["gone"] = true.into();
            if deferred {
                d.value["prune_pending"] = true.into();
            } else {
                d.value.as_object_mut().unwrap().remove("prune_pending");
            }
            if !retained {
                d.value["removed"] = true.into();
                // Thousands of names, which nobody can fetch any more, and each builder
                // holds all records.
                if d.value["unit"].as_str().is_some_and(crate::unit::is_area) {
                    for step in d.value["steps"].as_array_mut().into_iter().flatten() {
                        if let Some(step) = step.as_object_mut() {
                            step.remove("artifacts");
                        }
                    }
                }
            }
            match h.doc_update(&d.name, d.value, d.revision).await {
                Ok(_) => break,
                Err(HubError::Conflict { .. }) => continue,
                Err(e) => return Err(e.into()),
            }
        }
        self.lane.forget_log(id)
    }
}
