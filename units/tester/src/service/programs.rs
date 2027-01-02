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

impl Worker {
    // A replacement can replay a saved claim. A stopped worker must not
    // hold the root while waiting for a disconnected hub to return.
    async fn journal_retry<T, F: Future<Output = Result<T>>>(
        &self,
        h: &dyn Hub,
        id: &str,
        op: impl Fn() -> F,
    ) -> Result<T> {
        // Give a healthy hub the first write even during a graceful drain.
        // Only the recovery wait needs to give way to quiescence.
        let mut stop = self.stop.subscribe();
        let first = tokio::select! {
            biased;
            outcome = op() => outcome,
            _ = stop.wait_for(|s| *s) => bail!("tester stopping"),
        };
        let error = match first {
            Err(e) if unreachable(&e) => e,
            result => return result,
        };
        tokio::select! {
            biased;
            _ = self.quieted() => Err(error),
            _ = stop.wait_for(|s| *s) => bail!("tester stopping"),
            outcome = retry_failed(h,id,h.clock().now(),op) => outcome,
        }
    }
    async fn program_event(
        &self,
        h: &dyn Hub,
        m: &Message,
        id: &str,
        end: Option<&Reply>,
    ) -> Result<()> {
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
        self.journal_retry(h, id, || {
            let draft = draft.clone();
            async move {
                h.publish(draft).await?;
                Ok(())
            }
        })
        .await
    }
}
struct Running<'a>(&'a Worker, &'a str);
impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.findings.lock().unwrap().remove(self.1);
    }
}

impl Worker {
    // Each retry reads the current revision. A lost acknowledgement may
    // already have installed exactly the checkpoint being saved.
    async fn save_progress(&self, h: &dyn Hub, name: &str, key: &str, value: Value) -> Result<()> {
        self.journal_retry(h, name, || async {
            amend_document(h, name, "missing programs journal", |record| {
                if record[key] == value {
                    return Ok(false);
                }
                record[key] = value.clone();
                Ok(true)
            })
            .await?;
            Ok(())
        })
        .await
    }

    async fn start_finding(&self, h: &dyn Hub, m: &Message, id: &str, name: &str) -> Result<()> {
        self.program_event(h, m, id, None).await?;
        self.save_progress(h, name, "started", true.into()).await
    }

    async fn finish_finding(
        &self,
        h: &dyn Hub,
        m: &Message,
        id: &str,
        name: &str,
        reply: &Reply,
    ) -> Result<()> {
        self.save_progress(h, name, "reply", json!(reply)).await?;
        self.program_event(h, m, id, Some(reply)).await?;
        self.save_progress(h, name, "published", true.into()).await
    }
}
struct Registration(Active, String, tokio::sync::watch::Sender<bool>);
impl Drop for Registration {
    fn drop(&mut self) {
        self.0.lock().unwrap().remove(&self.1);
        self.2.send_replace(true);
    }
}

impl Worker {
    // The kit may drop a concurrent reader during shutdown. The task owns
    // its turn and registration until the blocking driver and cleanup end.
    pub(super) async fn track_programs<F>(
        &self,
        key: String,
        work: impl FnOnce(Cancel) -> F,
    ) -> Result<Reply>
    where
        F: Future<Output = Result<Reply>> + Send + 'static,
    {
        let cancel = Cancel::default();
        let guard = loop {
            let mut done = {
                let mut active = self.active.lock().unwrap();
                ensure!(!*self.stop.borrow(), "tester stopping");
                if let Some((_, done)) = active.get(&key) {
                    done.clone()
                } else {
                    let (tx, rx) = tokio::sync::watch::channel(false);
                    active.insert(key.clone(), (cancel.clone(), rx));
                    break Registration(self.active.clone(), key, tx);
                }
            };
            let _ = done.wait_for(|v| *v).await;
        };
        let task = work(cancel);
        tokio::spawn(async move {
            let _guard = guard;
            task.await
        })
        .await?
    }

    async fn kept(&self, h: &dyn Hub, m: &Message, cancel: &Cancel) -> Result<Option<Value>> {
        let id = field(&m.body, "build")?;
        crate::build::check_build_id(id)?;
        let Some(doc) = h.doc_get(&format!("{}{id}", lane::BUILDS)).await? else {
            return Ok(None);
        };
        let b = doc.value;
        self.lane.check_build(&doc.name, &b)?;
        ensure!(b["status"] == "pass", "build did not pass");
        ensure!(b["purpose"] != plan::fixed::KIND, plan::fixed::ONCE);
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
        if let Err(e) = self.lane.in_force(h, &b, Some(cancel)).await {
            if e.is::<lane::UnknownBuild>() || e.is::<lane::MissingPack>() {
                return Ok(None);
            }
            return Err(e);
        }
        Ok(Some(b))
    }

    pub(super) async fn diagnose<F>(
        &self,
        h: &dyn Hub,
        m: &Message,
        cancel: Cancel,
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
        let id = next_id(m, "programs");
        let admission = async {
            let Some(build) = self.kept(h, m, &cancel).await? else {
                return Ok(None);
            };
            ensure!(
                h.doc_get(&super::key(&id)).await?.is_none(),
                "run id already used"
            );
            let slot = self.program_slots.acquire().await?;
            let ask = offer::Ask {
                class: hgl_ai_kit::fleet::Class::Other,
                at: m.env.time,
            };
            let repo = field(&build, "repo")?;
            let mut place = self.enter_run_checking(&id, repo, false, false, false, ask);
            place.ordinary_only();
            self.take_place(h.clock().as_ref(), &place, &cancel).await?;
            let Some(current) = self.kept(h, m, &cancel).await? else {
                return Ok(None);
            };
            ensure!(
                current["repo"] == build["repo"],
                "build changed while queued"
            );
            Ok(Some((current, slot, place)))
        };
        let admitted = tokio::select! {
            biased;
            _ = self.quieted() => bail!("tester stopping"),
            _ = cancelled(&cancel) => bail!("tester stopping"),
            result = request::before_deadline(h,m,admission) => result?,
        };
        let Some((build, _slot, _place)) = admitted else {
            return Ok(gone(m));
        };
        let record = json!({"id":id,"host":self.lane.cfg.host,"v":m.env.v,"body":m.body});
        match h.doc_create(&name, record).await {
            Ok(_) => (),
            Err(e @ (HubError::Conflict { .. } | HubError::Unreachable { .. })) => {
                return self
                    .replay_programs(
                        h,
                        m,
                        self.journal_retry(h, &id, || async { Ok(h.doc_get(&name).await?) })
                            .await?
                            .ok_or(e)?,
                    )
                    .await;
            }
            Err(e) => return Err(e.into()),
        };
        let host_key = format!("doc.tester.program-host.{id}");
        let host = json!({"host":self.lane.cfg.host});
        self.journal_retry(h, &id, || async {
            match h.doc_create(&host_key, host.clone()).await {
                Ok(_) => Ok(()),
                Err(HubError::Conflict { .. })
                    if h.doc_get(&host_key).await?.is_some_and(|d| d.value == host) =>
                {
                    Ok(())
                }
                Err(e) => Err(e.into()),
            }
        })
        .await?;
        self.findings
            .lock()
            .unwrap()
            .insert(id.clone(), cancel.clone());
        let _running = Running(self, &id);
        self.start_finding(h, m, &id, &name).await?;
        let (send, mut updates) = tokio::sync::watch::channel(Results::new());
        let execute = run(build, id.clone(), cancel.clone(), send);
        let checkpoint = async {
            while updates.changed().await.is_ok() {
                let completed = json!(*updates.borrow_and_update());
                if let Err(e) = self.save_progress(h, &name, "completed", completed).await {
                    tracing::warn!(%id,%e,"could not save program progress");
                }
            }
        };
        let (outcome, ()) = tokio::join!(execute, checkpoint);
        let reply = match outcome {
            Ok(results) => answer(m, &results, "missing from packed programs"),
            Err(_) if cancel.is_cancelled() => answer(m, &updates.borrow(), "ended by operator"),
            Err(e) if e.is::<lane::MissingPack>() => gone(m),
            Err(e) => {
                tracing::warn!(%id, reason = %self.told(m,&e), "programs did not start");
                answer(m, &updates.borrow(), "program could not start")
            }
        };
        self.finish_finding(h, m, &id, &name, &reply).await?;
        Ok(reply)
    }

    pub(super) async fn replay_programs(&self, h: &dyn Hub, m: &Message, d: Doc) -> Result<Reply> {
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
            answer(m, &completed, "tester restarted")
        };
        if d.value["published"] != true {
            if d.value["started"] != true {
                self.start_finding(h, m, &id, &d.name).await?;
            }
            self.finish_finding(h, m, &id, &d.name, &reply).await?;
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
        let Some(current) = self.kept(h, m, &cancel).await? else {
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
            .prepare_pack(
                h,
                &run,
                (&build, None),
                dir.path().to_owned(),
                &cancel,
                send,
            )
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
                        .flat_map(|s| {
                            job.opts
                                .program_ids
                                .as_ref()
                                .and_then(|ids| ids.get(&s.name))
                                .into_iter()
                                .flatten()
                                .map(move |name| (name.clone(), s.status))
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
            let fenced = lane.launcher.recheck().is_err();
            lane.clear_scratch(Some(&id));
            if fenced {
                let _ = dir.keep();
            }
            result
        })
        .await?
    }
}
