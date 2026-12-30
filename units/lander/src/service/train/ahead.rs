//! Compile the current train and one predicted successor. Only a current
//! tip can receive an admission, and only after every prefix compiled.
use super::*;
use crate::ahead::{Book, Handoff, Job, Status};
use crate::builds::kept;
use crate::settings::CompileAhead;
use recipe::RecipePlan;
mod recipe;
#[cfg(test)]
mod tests;

pub(in crate::service) fn conflict(enabled: bool, why: &str) -> anyhow::Error {
    if enabled {
        gone("CONFLICT", why)
    } else {
        on(6, why)
    }
}

impl Job {
    fn compile(&self) -> Draft {
        Draft::new("req.builder.run", self.body.clone())
            .v(3)
            .id(&self.id)
            .about(self.about.clone())
    }

    fn request(&self) -> Draft {
        match &self.gate {
            None => self.compile(),
            Some(g) => Draft::new("req.builder.gate", g.body.clone())
                .id(&g.id)
                .host(&g.host)
                .about(self.about.clone()),
        }
    }
}

impl Lander {
    async fn release_job(&self, j: &Job, until: Time) -> Result<bool> {
        let h = self.hub.as_ref();
        let key = format!("doc.builder.build.{}", j.build());
        let Some(doc) = h.doc_get(&key).await? else {
            // Fence a delayed compile even if the sender died after the save.
            let base = j.body["base"].as_str().context("missing compile base")?;
            cancel::mark(h, j.build(), &format!("ended: replaced by {base}")).await?;
            return Ok(h.doc_get(&key).await?.is_none());
        };
        let b = &doc.value;
        if b["asked"]["request"]["env"]["id"] != j.id || !b["reservation_ended"].is_null() {
            return Ok(true);
        }
        let stack = &j.body["compile_only"]["keep"]["stack"];
        ensure!(
            b["id"] == j.build() && b["compile_only"]["keep"]["stack"] == *stack,
            "wrong reservation owner"
        );
        let Some(host) = b["host"].as_str() else {
            return Ok(self.now() >= j.until);
        };
        let id = hub::new_id();
        let request = Draft::new(
            "req.builder.release-pack",
            json!({"build":j.build(),"stack":stack}),
        )
        .host(host)
        .id(&id);
        let stop = async {
            if matches!(b["status"].as_str(), Some("queued" | "running")) {
                let base = j.body["base"].as_str().context("missing compile base")?;
                let reason =
                    cancel::mark(h, j.build(), &format!("ended: replaced by {base}")).await?;
                cancel::interrupt(h, "builder", b, &reason, until).await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        let (released, stopped) = futures::join!(h.request(request, until), stop);
        if let Err(e) = stopped {
            tracing::warn!(build=%j.build(),reason=%e,"could not interrupt retired compile");
        }
        let Answer::Reply(m) = released? else {
            return Ok(self.now() >= j.until);
        };
        Ok(Reply::of(&m.body).is_some_and(|(of, r)| {
            of == id && r.state == Said::Done && is_service(&m.env.sender, "builder")
        }) || self.now() >= j.until)
    }

    async fn release_old(&self, book: &mut Book, fig: &Figures) -> Result<bool> {
        let until = self.now() + seconds(fig.ask_seconds);
        let results = join_all(book.retired.iter().map(|job| self.release_job(job, until))).await;
        let mut done = results.into_iter().collect::<Result<Vec<_>>>()?.into_iter();
        book.retired.retain(|_| done.next() != Some(true));
        Ok(book.retired.is_empty())
    }

    pub(in crate::service) async fn clean_ahead(
        &self,
        j: &mut Journal,
        fig: &Figures,
        all: bool,
    ) -> Result<()> {
        let mut book = j.ahead().clone();
        if all {
            book.align(&[], false);
        }
        if !book.retired.is_empty() {
            j.save_ahead(&book).await?;
            self.release_old(&mut book, fig).await?;
        }
        j.save_ahead(&book).await
    }

    async fn reserve_tip(&self, remote: &Remotes, head: &str) -> Result<()> {
        let name = crate::landing::ahead_ref(head);
        match remote.ws.remote_ref(&remote.forge, &name).await? {
            Some(at) => ensure!(at == head, "unexpected compile ref"),
            None => remote.keep_ahead(head).await?,
        }
        Ok(())
    }

    async fn prepare_jobs(
        &self,
        remote: &Remotes,
        gate: &TrainGate,
        ask: &LandAsk,
        stack: &str,
        cfg: CompileAhead,
    ) -> Result<Vec<Job>> {
        let head = &gate.tip().merge;
        let base = &gate.members[0].staged.main;
        self.reserve_tip(remote, head).await?;
        let mut ask = ask.clone();
        ask.head = head.clone();
        ask.request = gate.request()?;
        let mut jobs = Vec::new();
        for target in gate.whole()? {
            for platform in target.platforms {
                let recipe = RecipePlan::load(
                    &remote.ws,
                    &ask.repo,
                    gate,
                    &target.unit,
                    &platform,
                    cfg.checks,
                )
                .await?;
                let now = self.now();
                let until = now + seconds(cfg.keep_seconds);
                let draft = plan::builder_request(
                    &ask,
                    (gate.after(), None),
                    base,
                    &target.unit,
                    &platform,
                    &hub::new_id(),
                    true,
                )?;
                let mut body = draft.body;
                body["compile_only"] = json!({"keep":{"stack":stack,"until":hgl_ai_kit::clock::utc_stamp(until)},"quick_steps":recipe.quick});
                ensure!(
                    schema::accepts("req.builder.run.v3", &body),
                    "invalid kept compile"
                );
                jobs.push(Job {
                    id: draft.id.context("missing compile id")?,
                    about: ask.about(),
                    body,
                    until,
                    sent: now,
                    accepted: false,
                    declined: false,
                    retry: None,
                    gate: None,
                });
            }
        }
        ensure!(!jobs.is_empty(), "empty compile plan");
        Ok(jobs)
    }

    async fn send_kept(&self, j: &mut Job, fig: &Figures) -> Result<()> {
        let draft = j.request();
        let id = draft.id.clone().context("missing request id")?;
        let until = self.now() + seconds(fig.ask_seconds);
        let result = request_gate(self.hub.as_ref(), &self.gate_delays, draft, until).await;
        let again = self.now() + seconds(fig.retry_seconds);
        let Ok(Answer::Reply(m)) = result else {
            // No answer is ambiguous. Keep the binding across retries.
            j.retry = Some(again);
            return Ok(());
        };
        let (_, reply) = Reply::of(&m.body)
            .filter(|(of, _)| *of == id && is_service(&m.env.sender, "builder"))
            .context("invalid kept reply")?;
        if reply.state == Said::Accepted {
            if j.gate.is_none() {
                j.accepted = true;
            }
            j.retry = Some(again);
        } else {
            let why = reply.reason.unwrap_or_default();
            tracing::warn!(request=%id, build=%j.build(),reason=%why,"kept request refused");
            if let Some(gate) = &mut j.gate
                && why == plan::LATE
            {
                gate.id = hub::new_id();
            } else {
                j.declined = true;
            }
            j.retry = Some(again);
        }
        Ok(())
    }
}

pub(super) struct Look<'a> {
    pub config: CompileAhead,
    pub settings: &'a Settings,
    pub remote: &'a Remotes,
    pub gate: &'a TrainGate,
    pub later: bool,
    pub pinned: bool,
    pub batch: Batch,
    pub events: &'a [&'a Message],
    pub compiled_events: &'a BTreeMap<String, Message>,
}

impl Lander {
    /// Called with the queue slot held. Pin the entire request before any
    /// send. The record, not a reply, determines whether to advance.
    pub(super) async fn ahead(
        &self,
        j: &mut Journal,
        look: Look<'_>,
        train: &mut Train,
    ) -> Result<Progress> {
        let Look {
            config: cfg,
            settings: s,
            remote,
            gate,
            later,
            pinned,
            batch,
            events,
            compiled_events,
        } = look;
        let n = gate.members.len();
        let mut book = j.ahead().clone();
        let limit = cfg.length.min(batch.limit());
        let end = if later {
            j.train().len().min(n.saturating_add(limit))
        } else {
            n
        };
        let members = j
            .train()
            .get(..end)
            .context("missing train prefix")?
            .to_vec();
        let repo = j
            .queue()
            .asks()
            .iter()
            .find(|a| a.request == members[0].request)
            .context("missing stack member")?
            .repo
            .clone();
        let mut end = members.len();
        for (adjacent, m) in members.iter().enumerate() {
            if m.recipe_wait.is_some()
                || (adjacent > 0 && members[adjacent - 1].staged.merge != m.staged.main)
            {
                end = adjacent;
                break;
            }
        }
        ensure!(end >= n, "incomplete current stack");
        let deferred = pinned
            && !later
            && j.queue()
                .asks()
                .iter()
                .any(|a| !gate.members.iter().any(|m| m.request == a.request));
        book.arrange(&members[..end], n, deferred);
        // Keep the old generation visible until release is durable. A
        // takeover sees the same obligations even if the heads return.
        if !book.retired.is_empty() && book.retired != j.ahead().retired {
            let mut old = j.ahead().clone();
            old.retired.clone_from(&book.retired);
            j.save_ahead(&old).await?;
        }
        let handed = !later && book.rows[n - 1].jobs.iter().any(|job| job.gate.is_some());
        if !self.release_old(&mut book, &s.figures).await? && !handed {
            train.isolating = Some("waiting for the previous pack release".into());
            return Ok(Progress::Waiting);
        }
        let mut pending = Vec::new();
        let mut busy = book.running();
        let mut ready = true;
        let mut passes = Vec::new();
        let mut failures = Vec::new();
        let mut recipes = BTreeMap::<String, Value>::new();
        let mut distinct = BTreeSet::new();
        for i in (if later { n } else { 0 })..end {
            // Once the tip was handed off, expiry of a lower diagnostic
            // pack has no bearing on the gate being tested.
            if handed && i + 1 < n && book.rows[i].compiled {
                let row = &book.rows[i];
                let ids = row
                    .jobs
                    .iter()
                    .map(Job::build)
                    .collect::<Vec<_>>()
                    .join(", ");
                train
                    .notes
                    .insert(row.member.staged.pr, format!("compiled: {ids}"));
                continue;
            }
            let start = if later { n } else { 0 };
            let prefix = TrainGate {
                members: members[start..=i].to_vec(),
                platforms: gate.platforms.clone(),
                search: None,
                restart: None,
            };
            let member = prefix.tip();
            let row = &mut book.rows[i];
            let ask = j
                .queue()
                .asks()
                .iter()
                .find(|a| a.request == row.member.request)
                .context("missing compile ask")?;
            if row.jobs.is_empty() {
                if busy >= cfg.at_once {
                    train
                        .notes
                        .insert(ask.pr, "waiting for a compile slot".into());
                    ready = false;
                    continue;
                }
                row.jobs = self
                    .prepare_jobs(remote, &prefix, ask, &row.stack, cfg)
                    .await?;
                busy += 1;
            }
            let mut compiled = true;
            let mut retry = false;
            let mut notes = Vec::new();
            for (k, job) in row.jobs.iter_mut().enumerate() {
                let key = format!("doc.builder.build.{}", job.build());
                let doc = self.hub.doc_get(&key).await?;
                let b = doc.as_ref().map(|d| &d.value);
                let status = if b.is_some_and(|b| b["asked"]["request"]["env"]["id"] != job.id)
                    || (b.is_some_and(|b| b["reused"].is_object())
                        && plan::build_replaced(self.hub.as_ref(), job.build()).await?)
                {
                    Status::Retry
                } else {
                    job.status(b, self.now(), cfg.timeout_seconds)
                };
                let wait = job.retry.is_some_and(|t| t > self.now());
                notes.push(format!(
                    "{} {} build {}",
                    job.body["unit"].as_str().unwrap_or_default(),
                    crate::builds::platform(&job.body),
                    job.build()
                ));
                match status {
                    Status::Wait | Status::Send => {
                        compiled = false;
                        if !wait && status == Status::Send {
                            pending.push((i, k));
                        }
                    }
                    Status::Retry => {
                        compiled = false;
                        retry |= !wait;
                        notes.push("waiting to retry unavailable compile or pack".into());
                    }
                    Status::Failed => {
                        compiled = false;
                        let d = doc.as_ref().context("missing failed build")?;
                        let b = &d.value;
                        if ready
                            && b["asked"]["request"]["body"] == job.body
                            && b["id"] == job.build()
                            && b["head"] == member.merge
                            && b["base_sha"] == prefix.members[0].staged.main
                            && b["tree"] == member.tree
                            && b["asked"]["request"]["env"]["sender"] == "lander"
                            && b["replaced"].is_null()
                            && compiled_events
                                .get(job.build())
                                .is_some_and(|m| kept::outcome(job, b, m))
                        {
                            let failure =
                                plan::TrainFailure::kept(job, d, None, prefix.unit_train());
                            train.failed_compile = Some((
                                ask.request.clone(),
                                format!("{failure}: {}", failure.told(b)),
                            ));
                            return Ok(Progress::Waiting);
                        }
                    }
                    Status::Compiled | Status::Admitted => {
                        let d = doc.as_ref().context("missing build")?;
                        let b = &d.value;
                        let Some(event) = compiled_events.get(job.build()) else {
                            compiled = false;
                            notes.push("waiting for the compile event".into());
                            continue;
                        };
                        ensure!(
                            kept::outcome(job, b, event)
                                && kept::compiled(job, b, &member.tree)
                                && job.body["head"] == member.merge
                                && job.body["base"] == prefix.members[0].staged.main
                                && job.body["compile_only"]["keep"]["stack"] == row.stack,
                            "wrong kept proof"
                        );
                    }
                }
            }
            if retry {
                book.retired.append(&mut row.jobs);
                pending.retain(|(index, _)| *index != i);
            }
            if compiled && !row.compiled {
                busy = busy.saturating_sub(1);
            }
            row.compiled = compiled;
            ready &= compiled;
            train.notes.insert(
                ask.pr,
                format!(
                    "{}: {}",
                    if compiled { "compiled" } else { "compiling" },
                    notes.join(", ")
                ),
            );
        }
        if !later && ready {
            let row = &mut book.rows[n - 1];
            let mut invalid = false;
            let mut expected = gate
                .whole()?
                .into_iter()
                .flat_map(|t| t.platforms.into_iter().map(move |p| (t.unit.clone(), p)));
            for (k, job) in row.jobs.iter_mut().enumerate() {
                let (unit, platform) = expected.next().context("extra gate job")?;
                ensure!(
                    job.body["unit"] == unit && crate::builds::platform(&job.body) == platform,
                    "gate targets changed"
                );
                let recipe =
                    RecipePlan::load(&remote.ws, &repo, gate, &unit, &platform, cfg.checks).await?;
                let d = self
                    .hub
                    .doc_get(&format!("doc.builder.build.{}", job.build()))
                    .await?
                    .context("lost compile")?;
                let b = &d.value;
                ensure!(
                    kept::compiled(job, b, &gate.tip().tree)
                        && job.body["compile_only"]["quick_steps"] == json!(recipe.quick),
                    "changed gate recipe"
                );
                ensure!(
                    *recipes
                        .entry(unit.clone())
                        .or_insert_with(|| b["recipe_rev"].clone())
                        == b["recipe_rev"],
                    "different gate recipes"
                );
                let body = json!({"build":job.build(),"tree":gate.tip().tree,"base_sha":gate.members[0].staged.main,
                    "stack":row.stack,"unit":unit,"platform":b["platform"],"arch":b["arch"],"recipe_rev":b["recipe_rev"],
                    "test_rev":recipe.test_rev,"plan":recipe.tests});
                let host = b["host"].as_str().context("no owning builder")?;
                ensure!(
                    schema::accepts("req.builder.gate.v1", &body),
                    "invalid gate admission"
                );
                if job.gate.is_none() {
                    ensure!(b.get("gate").is_none(), "missing saved admission request");
                    job.gate = Some(Handoff {
                        id: hub::new_id(),
                        host: host.into(),
                        body: body.clone(),
                    });
                    job.retry = None;
                    job.sent = self.now();
                }
                ensure!(
                    job.gate
                        .as_ref()
                        .is_some_and(|g| g.host == host && g.body == body),
                    "gate binding changed"
                );
                let Some(run) = b["gate"]["run"].as_str() else {
                    if self.now() >= job.sent + seconds(cfg.timeout_seconds) {
                        job.declined = true;
                    } else if job.retry.is_none_or(|t| t <= self.now()) {
                        pending.push((n - 1, k));
                    }
                    continue;
                };
                for member in &gate.members {
                    let note = train.notes.entry(member.staged.pr).or_default();
                    note.push_str(&format!(", gate {} test {run}", job.build()));
                }
                let Some(r) = self.hub.doc_get(&format!("doc.tester.run.{run}")).await? else {
                    continue;
                };
                if matches!(r.value["status"].as_str(), Some("not-run" | "stopped"))
                    || !r.value["replaced"].is_null()
                    || (r.value["reused"].is_object()
                        && plan::run_replaced(self.hub.as_ref(), run).await?)
                {
                    invalid = true;
                    pending.clear();
                    break;
                }
                if !matches!(r.value["status"].as_str(), Some("pass" | "fail")) {
                    continue;
                }
                if !events
                    .iter()
                    .any(|m| m.env.kind == "evt.tester.verdict" && m.body["id"] == run)
                {
                    continue;
                }
                let pass =
                    kept::verdict(self.hub.as_ref(), job, &d, &r, events, &recipe.builds).await?;
                ensure!(
                    [pass.build, pass.verdict].into_iter().all(|seq| {
                        let (after, moved) = gate
                            .moved()
                            .map_or((gate.after(), None), |(at, floor)| (floor, Some(at)));
                        events.iter().any(|m| {
                            m.place.seq == seq
                                && crate::journal::current_visit(m, events, after, moved)
                        })
                    }) && distinct.insert(pass.build)
                        && distinct.insert(pass.verdict),
                    "old or duplicate gate evidence"
                );
                if r.value["status"] == "fail" {
                    failures.push(plan::TrainFailure::kept(
                        job,
                        &d,
                        Some(&r),
                        gate.unit_train(),
                    ));
                } else {
                    passes.push(pass);
                }
            }
            if invalid {
                book.retired.append(&mut row.jobs);
                row.compiled = false;
            }
            if row.compiled {
                ensure!(expected.next().is_none(), "missing gate job");
            }
        }

        j.save_ahead(&book).await?;
        if !pending.is_empty() && book.retired.is_empty() {
            self.check_train_enabled(&repo, batch)?;
            ensure!(
                self.settings.current().compile_ahead.get(&repo) == Some(&cfg),
                "compile settings changed"
            );
            ensure!(
                remote.ws.remote_ref(&remote.forge, MAIN).await?.as_ref()
                    == Some(&gate.members[0].staged.main),
                "main moved before compile"
            );
            let last = pending
                .iter()
                .map(|(i, _)| *i)
                .max()
                .context("missing compile")?;
            for row in &book.rows[..=last] {
                let m = &row.member.staged;
                ensure!(
                    remote
                        .ws
                        .remote_ref(&remote.forge, &pull_ref(m.pr))
                        .await?
                        .as_ref()
                        == Some(&m.head),
                    "head moved before compile"
                );
            }
            j.refresh().await?;
            ensure!(
                j.train_gate() == Some(gate) && j.ahead() == &book,
                "stack changed before send"
            );
            ensure!(
                book.rows[..=last].iter().all(|row| j
                    .queue()
                    .asks()
                    .iter()
                    .any(|a| a.request == row.member.request && a.head == row.member.staged.head)),
                "withdrawn stack member"
            );
            let sends = pending.iter().map(|&(i, k)| {
                let mut job = book.rows[i].jobs[k].clone();
                async move {
                    self.send_kept(&mut job, &s.figures).await?;
                    Ok::<_, anyhow::Error>((i, k, job))
                }
            });
            for result in join_all(sends).await {
                let (i, k, job) = result?;
                book.rows[i].jobs[k] = job;
            }
            j.save_ahead(&book).await?;
        }
        let tip = &book.rows[n - 1];
        if !later && ready && tip.compiled && passes.len() + failures.len() == tip.jobs.len() {
            if !failures.is_empty() {
                if s.figures.red_builds == 0 {
                    train.stop("the kept gate failed", "check the failed run");
                    return Ok(Progress::Waiting);
                }
                return Ok(Progress::Narrow(Probe {
                    failures,
                    passes: Vec::new(),
                }));
            }
            return Ok(Progress::Passed(Box::new(TrainWork {
                gate: gate.clone(),
                stack: false,
                passes,
            })));
        }
        Ok(Progress::Waiting)
    }
}
