//! Findings have a request journal of their own. A restart can finish the
//! reply and the event pair, but can never give the pack a second launch.
use super::*;
use sha2::{Digest, Sha256};

pub(super) fn key(m: &Message) -> String {
    format!(
        "doc.tester.programs.{}",
        hex::encode(Sha256::digest(m.env.id.as_bytes()))
    )
}

fn gone(m: &Message) -> Reply {
    Reply {
        value: Some(json!({"build":m.body["build"],"kind":"build_not_kept"})),
        ..Reply::refused("build is no longer kept")
    }
}

type Results = BTreeMap<String, StepStatus>;
pub(super) type Progress = tokio::sync::watch::Sender<Results>;

fn answer(m: &Message, results: &Results, missing: &str) -> Reply {
    let programs: Vec<_> = m.body["programs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|name| {
            let result = results.get(name.as_str().unwrap());
            match result {
                Some(StepStatus::Pass) => json!({"name":name,"status":"passed"}),
                Some(StepStatus::Fail) => json!({"name":name,"status":"failed"}),
                _ => {
                    let reason = if result.is_some() {
                        "program did not complete"
                    } else {
                        missing
                    };
                    json!({"name":name,"status":"not_run","reason":reason})
                }
            }
        })
        .collect();
    Reply::value(json!({"build":m.body["build"],"programs":programs}))
}

async fn event(h: &dyn Hub, m: &Message, id: &str, end: Option<&Reply>) -> Result<()> {
    let mut body = json!({"run":id,"kind":"named","build":m.body["build"],
        "by":"lander","tests":m.body["programs"],"event":"started"});
    let phase = if let Some(reply) = end {
        let rows = reply.value.as_ref().and_then(|v| v["programs"].as_array());
        let count = |status: &str| {
            rows.into_iter()
                .flatten()
                .filter(|r| r["status"] == status)
                .count()
        };
        let passed = count("passed");
        let total = m.body["programs"].as_array().unwrap().len();
        let failed = count("failed");
        body["event"] = "ended".into();
        body["passed"] = (passed == total).into();
        body["counts"] = json!({"passed":passed,"failed":failed,"skipped":total-passed-failed});
        "e"
    } else {
        "s"
    };
    let mut draft = Draft::new("evt.tester.run", body).id(format!("run-{id}-{phase}"));
    if let Some(about) = m.env.about.clone() {
        draft = draft.about(about);
    }
    h.publish(draft).await?;
    Ok(())
}

struct Running<'a>(&'a Worker, &'a str);
impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.findings.lock().unwrap().remove(self.1);
    }
}

impl Worker {
    async fn kept(&self, h: &dyn Hub, m: &Message) -> Result<Option<Value>> {
        let id = field(&m.body, "build")?;
        crate::build::check_build_id(id)?;
        let Some(doc) = h.doc_get(&format!("{}{id}", lane::BUILDS)).await? else {
            return Ok(None);
        };
        let b = doc.value;
        self.lane.check_build(&doc.name, &b)?;
        ensure!(b["status"] == "pass", "build did not pass");
        let keep = &b["compile_only"]["keep"];
        if m.env.v == 2 || keep.is_object() {
            let original = &b["asked"]["request"]["body"];
            ensure!(
                b["proof"] == "compiled"
                    && keep.is_object()
                    && b["compile_only"] == original["compile_only"]
                    && b["base_sha"] == original["base"]
                    && b["head"] == original["head"],
                "missing or inconsistent compiled proof"
            );
            if m.env.v == 2 {
                ensure!(m.body["tree"] == b["tree"], "build tree mismatch");
                ensure!(
                    m.body["stack"] == keep["stack"],
                    "stack generation mismatch"
                );
            }
            let until = hgl_ai_kit::clock::parse_stamp(field(keep, "until")?)
                .context("invalid reservation deadline")?;
            if b.get("reservation_ended").is_some() || until <= h.clock().now() {
                return Ok(None);
            }
        }
        ensure!(self.lane.here.runs(&b), "wrong tester platform");
        Ok(Some(b))
    }

    pub(super) async fn diagnose<F>(
        &self,
        h: &dyn Hub,
        m: &Message,
        run: impl FnOnce(Value, String, Cancel, Progress) -> F,
    ) -> Result<Reply>
    where
        F: Future<Output = Result<Results>>,
    {
        ensure!(
            m.env.sender == "lander",
            "only the lander may ask for programs"
        );
        let names: Vec<String> = serde_json::from_value(m.body["programs"].clone())?;
        ensure!(
            !names.is_empty()
                && names.iter().all(|s| !s.is_empty())
                && names.iter().collect::<BTreeSet<_>>().len() == names.len(),
            "empty or duplicate program names"
        );
        let name = key(m);
        let _lock = self.queues.get(name.clone()).acquire_owned().await?;
        if let Some(d) = h.doc_get(&name).await? {
            return self.replay_programs(h, m, d).await;
        }
        ensure!(
            names.len() <= self.lane.figures().program_names as usize,
            "too many program names"
        );
        let Some(build) = self.kept(h, m).await? else {
            return Ok(gone(m));
        };
        let id = next_id(m, "programs");
        ensure!(
            h.doc_get(&super::key(&id)).await?.is_none(),
            "run id already used"
        );
        let cancel = Cancel::default();
        let _slot = tokio::select! {
            _ = self.quieted() => bail!("tester stopping"),
            slot = self.program_slots.acquire() => slot?,
        };
        let mut place = self.enter_run(&id, field(&build, "repo")?, false);
        place.ordinary_only();
        tokio::select! {
            _ = self.quieted() => bail!("tester stopping"),
            result = place.acquire(&cancel) => result?,
        }
        let Some(build) = self.kept(h, m).await? else {
            return Ok(gone(m));
        };
        let mut record = json!({"id":id,"host":self.lane.cfg.host,"v":m.env.v,"body":m.body});
        let mut revision = match h.doc_create(&name, record.clone()).await {
            Ok(revision) => revision,
            Err(e @ HubError::Conflict { .. }) => {
                return self
                    .replay_programs(h, m, h.doc_get(&name).await?.ok_or(e)?)
                    .await;
            }
            Err(e) => return Err(e.into()),
        };
        h.doc_create(
            &format!("doc.tester.program-host.{id}"),
            json!({"host":self.lane.cfg.host}),
        )
        .await?;
        self.findings
            .lock()
            .unwrap()
            .insert(id.clone(), cancel.clone());
        let _running = Running(self, &id);
        event(h, m, &id, None).await?;
        let (send, mut updates) = tokio::sync::watch::channel(Results::new());
        let execute = run(build, id.clone(), cancel.clone(), send);
        let checkpoint = async {
            while updates.changed().await.is_ok() {
                record["completed"] = json!(*updates.borrow_and_update());
                match h.doc_update(&name, record.clone(), revision).await {
                    Ok(next) => revision = next,
                    Err(e) => tracing::warn!(%id,%e,"could not save program progress"),
                }
            }
        };
        let (outcome, ()) = tokio::join!(execute, checkpoint);
        let reply = match outcome {
            Ok(results) => answer(m, &results, "missing from packed programs"),
            Err(_) if cancel.is_cancelled() => answer(m, &BTreeMap::new(), "ended by operator"),
            Err(e) if e.is::<lane::MissingPack>() => gone(m),
            Err(e) => {
                tracing::warn!(%id, reason = %self.told(m,&e), "programs did not start");
                answer(m, &BTreeMap::new(), "program could not start")
            }
        };
        record["reply"] = json!(reply);
        let revision = h.doc_update(&name, record.clone(), revision).await?;
        event(h, m, &id, Some(&reply)).await?;
        record["published"] = true.into();
        h.doc_update(&name, record, revision).await?;
        Ok(reply)
    }

    pub(super) async fn replay_programs(
        &self,
        h: &dyn Hub,
        m: &Message,
        mut d: Doc,
    ) -> Result<Reply> {
        ensure!(
            d.value["body"] == m.body && d.value["v"] == m.env.v,
            "request id already used"
        );
        let id = field(&d.value, "id")?.to_owned();
        let reply = if let Some(saved) = d.value.get("reply") {
            serde_json::from_value(saved.clone())?
        } else {
            ensure!(self.owns(&d.value), "programs taken by another tester");
            let completed: Results = d
                .value
                .get("completed")
                .cloned()
                .map(serde_json::from_value)
                .transpose()?
                .unwrap_or_default();
            let interrupted = answer(m, &completed, "tester restarted");
            d.value["reply"] = json!(interrupted);
            d.revision = h.doc_update(&d.name, d.value.clone(), d.revision).await?;
            event(h, m, &id, None).await?;
            interrupted
        };
        if d.value["published"] != true {
            event(h, m, &id, Some(&reply)).await?;
            d.value["published"] = true.into();
            h.doc_update(&d.name, d.value, d.revision).await?;
        }
        Ok(reply)
    }
}

impl Worker {
    pub(super) async fn run_programs(
        &self,
        h: &dyn Hub,
        m: &Message,
        build: Value,
        id: String,
        cancel: Cancel,
        progress: Progress,
    ) -> Result<Results> {
        // Publishing the start can itself have waited behind a release.
        let Some(current) = self.kept(h, m).await? else {
            bail!(lane::MissingPack)
        };
        ensure!(
            current["steps"] == build["steps"] && current["reused"] == build["reused"],
            "pack changed before transfer"
        );
        let run = json!({
            "kind":"programs","id":id,"build":build["id"],"repo":build["repo"],
            "unit":build["unit"],"purpose":"programs","programs":m.body["programs"],
            "worktree_trigger":"manual","asked":{"request":{"body":{"keep_going":true}}}
        });
        let dir = self.lane.program_dir()?;
        let (send, _) = tokio::sync::watch::channel(Value::Null);
        let prepared = self
            .lane
            .prepare_pack(h, &run, &build, dir.path().to_owned(), &cancel, send)
            .await;
        let lane = self.lane.clone();
        tokio::task::spawn_blocking(move || {
            let execute = || {
                let job = prepared?;
                if job.opts.only.as_ref().is_some_and(Vec::is_empty) {
                    return Ok(BTreeMap::new());
                }
                let project = |summary: &Summary| -> Results {
                    summary
                        .steps
                        .iter()
                        .filter(|s| s.status != StepStatus::Running)
                        .map(|s| {
                            let name = job
                                .opts
                                .program_ids
                                .as_ref()
                                .and_then(|ids| ids.get(&s.name))
                                .unwrap_or(&s.name);
                            (name.clone(), s.status)
                        })
                        .collect()
                };
                let driven = crate::driver::drive(
                    &job.exec,
                    &job.ws,
                    &job.recipe,
                    &job.meta,
                    &job.opts,
                    &cancel,
                    &mut |summary| {
                        let done = project(summary);
                        if !done.is_empty() && *progress.borrow() != done {
                            progress.send_replace(done);
                        }
                    },
                );
                ensure!(!driven.unreachable, "test supervision failed");
                Ok(project(&driven.summary))
            };
            let result = execute();
            lane.clear_scratch(Some(&id));
            if lane.launcher.fenced() {
                let _ = dir.keep();
            }
            result
        })
        .await?
    }
}
