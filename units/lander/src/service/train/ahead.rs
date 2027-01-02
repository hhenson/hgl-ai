//! Compile the current train and one predicted successor. Only a current
//! tip can receive an admission, and only after every prefix compiled.
use super::*;
use crate::ahead::{Book, Handoff, Job, Status, Stopped};
use crate::builds::kept;
use crate::settings::CompileAhead;
use recipe::RecipePlan;
mod recipe;
#[cfg(test)]
mod tests;

// Builders can report this planner error without an invalid-request cause, and name the
// file of the plan before it.
const NO_PRODUCER: &str = "no test executable producer";

/// Why the builder refuses the plan of this compile. The same request would end so again.
fn refused_plan(b: &Value) -> Option<&str> {
    let why = b["reason"].as_str().unwrap_or("invalid-request");
    (b["status"] == "not-run"
        && (b["not_run_cause"] == "invalid-request" || why.ends_with(NO_PRODUCER)))
    .then_some(why)
}

pub(in crate::service) fn conflict(judged: &mut Judged, enabled: bool, conflict: &PrefixConflict) {
    judged.prefix_conflict = true;
    let why = conflict.to_string();
    let decision = match conflict {
        PrefixConflict::Merge(member) if enabled => {
            judged.blocking_member = Some(member.clone());
            gone("CONFLICT", why)
        }
        // An included ancestor still needs its own flow judgement.
        _ => on(6, why),
    };
    judged.standing.take::<()>(6, Err(decision));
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

/// What is left of a compile that is not needed any more.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Left {
    Nothing,
    /// Its pack alone: it has ended or has its durable stop, and was handed to no tester. So
    /// nothing has to wait for it (hgl-ai#8493).
    Pack,
    /// A tester can still take its gate.
    Gate,
}

impl Lander {
    /// What is left of this compile, by the builder's record. This asks for its pack and waits
    /// for no reply: one that comes wakes the repository for another look.
    async fn release_job(&self, j: &Job, wait: chrono::Duration) -> Result<Left> {
        let h = self.hub.as_ref();
        let key = format!("doc.builder.build.{}", j.build());
        let Some(doc) = h.doc_get(&key).await? else {
            // Fence a delayed compile even if the sender died after the save.
            let base = j.body["base"].as_str().context("missing compile base")?;
            cancel::mark(h, j.build(), &format!("ended: replaced by {base}")).await?;
            return Ok(match h.doc_get(&key).await? {
                None => Left::Nothing,
                Some(_) => Left::Pack,
            });
        };
        let b = &doc.value;
        let pending = matches!(b["status"].as_str(), Some("queued" | "running"));
        // Its pack can end before it does: that alone stops no compile (hgl-ai#8630).
        let given_back = !b["reservation_ended"].is_null();
        if b["asked"]["request"]["env"]["id"] != j.id || (given_back && !pending) {
            return Ok(Left::Nothing);
        }
        let stack = &j.body["compile_only"]["keep"]["stack"];
        ensure!(
            b["id"] == j.build() && b["compile_only"]["keep"]["stack"] == *stack,
            "wrong reservation owner"
        );
        let left = match j.gate {
            _ if self.now() >= j.until => Left::Nothing,
            Some(_) => Left::Gate,
            None => Left::Pack,
        };
        if pending {
            let base = j.body["base"].as_str().context("missing compile base")?;
            let reason = cancel::mark(h, j.build(), &format!("ended: replaced by {base}")).await?;
            self.cancellations
                .ask(&self.hub, "builder", b, &reason, wait)?;
        }
        if given_back {
            return Ok(Left::Nothing);
        }
        let Some(host) = b["host"].as_str() else {
            return Ok(left);
        };
        let request = Draft::new(
            "req.builder.release-pack",
            json!({"build":j.build(),"stack":stack}),
        )
        .host(host);
        let repo = b["repo"].as_str().map(|name| self.repo(name));
        self.cancellations
            .release(&self.hub, j.build(), request, wait, move || {
                if let Some(repo) = repo {
                    repo.news.send_modify(|n| *n += 1);
                }
            });
        Ok(left)
    }

    /// [Self::release_job] of a retired compile. One that `fences` a new stack gets its stop
    /// also where its gate was handed over, so that the new one need not wait for the host. A
    /// test of it that is under way is interrupted.
    async fn release_retired(&self, j: &Job, fences: bool, wait: chrono::Duration) -> Result<Left> {
        let left = self.release_job(j, wait).await?;
        if j.gate.is_none() || !fences {
            return Ok(left);
        }
        let base = j.body["base"].as_str().context("missing compile base")?;
        let reason = format!("ended: replaced by {base}");
        if left == Left::Gate {
            // First, for a tester that takes it from now on.
            cancel::mark(self.hub.as_ref(), j.build(), &reason).await?;
        }
        let of = |b: &Value| b["id"] == j.build() && b["asked"]["request"]["env"]["id"] == j.id;
        self.cancellations
            .stop(&self.hub, &reason, of, wait)
            .await?;
        Ok(match left {
            Left::Gate => Left::Pack,
            left => left,
        })
    }

    async fn release_old(&self, book: &mut Book, fig: &Figures) {
        let wait = seconds(fig.ask_seconds);
        let each = book.retired.iter().map(|job| {
            let fences = book.fences.contains(&job.id);
            self.release_retired(job, fences, wait)
        });
        let results = join_all(each).await;
        let mut done = results.into_iter();
        book.retired.retain(|job| match done.next() {
            Some(Ok(left @ (Left::Nothing | Left::Pack))) => {
                book.fences.remove(&job.id);
                left == Left::Pack
            }
            Some(Err(e)) => {
                tracing::warn!(build=%job.build(),reason=%e,"pack release pending");
                true
            }
            _ => true,
        });
    }

    pub(in crate::service) async fn clean_ahead(
        &self,
        j: &mut Journal,
        fig: &Figures,
        all: bool,
    ) -> Result<()> {
        let mut book = j.ahead().clone();
        if all {
            // Not what a landing left: its builds are the proof of what landed.
            book.fences.extend(book.ids());
            book.align(&[], false);
        }
        if !book.retired.is_empty() {
            j.save_ahead(&book).await?;
            self.release_old(&mut book, fig).await;
        }
        j.save_ahead(&book).await
    }

    /// What is left of a compile that gets a replacement, which has to wait for [Left::Gate]
    /// alone. Release and admission share the builder lock. A deadline alone
    /// doesn't settle a handoff whose answer was lost.
    async fn left_before_retry(&self, job: &Job, fig: &Figures) -> Result<Left> {
        let left = self.release_job(job, seconds(fig.ask_seconds)).await?;
        if left == Left::Gate || job.gate.is_none() {
            return Ok(left);
        }
        let ended = self.handoff_ended(job).await?;
        Ok(if ended { left } else { Left::Gate })
    }

    async fn handoff_ended(&self, job: &Job) -> Result<bool> {
        let key = format!("doc.builder.build.{}", job.build());
        let Some(doc) = self.hub.doc_get(&key).await? else {
            return Ok(true);
        };
        let b = &doc.value;
        if let Some(id) = b["gate"]["run"].as_str() {
            let Some(r) = self.hub.doc_get(&format!("doc.tester.run.{id}")).await? else {
                return Ok(false);
            };
            return Ok(
                matches!(r.value["status"].as_str(), Some("not-run" | "stopped"))
                    || !r.value["replaced"].is_null()
                    || (r.value["reused"].is_object()
                        && plan::run_replaced(self.hub.as_ref(), id).await?),
            );
        }
        Ok(!b["reservation_ended"].is_null())
    }

    async fn prepare_jobs(
        &self,
        remote: &impl CompileSource,
        gate: &TrainGate,
        ask: &LandAsk,
        stack: &str,
        (cfg, judge): (CompileAhead, bool),
        only: Option<usize>,
    ) -> Result<Vec<Job>> {
        let head = &gate.tip().merge;
        let base = &gate.members[0].staged.main;
        remote.reserve_tip(head).await?;
        let mut ask = ask.clone();
        ask.head = head.clone();
        ask.request = gate.request()?;
        let mut jobs = Vec::new();
        let targets = gate.whole()?.into_iter().flat_map(|target| {
            target
                .platforms
                .into_iter()
                .map(move |p| (target.unit.clone(), p))
        });
        for (index, (unit, platform)) in targets.enumerate() {
            if only.is_some_and(|k| k != index) {
                continue;
            }
            let recipe = remote
                .recipe(&ask.repo, gate, &unit, &platform, cfg.checks, judge)
                .await?;
            let now = self.now();
            let until = now + seconds(cfg.keep_seconds);
            let draft = plan::builder_request(
                &ask,
                (gate.after(), None),
                base,
                &unit,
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
                refusal: None,
                hold: None,
                retry: None,
                retry_run: None,
                gate: None,
            });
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
            } else if why == plan::LATE
                || reply.value.as_ref().is_some_and(|v| {
                    matches!(
                        v["kind"].as_str(),
                        Some(
                            "pack_expired"
                                | "pack_missing"
                                | "not_compiled"
                                | "stale_stack"
                                | "build_not_kept"
                        )
                    )
                })
            {
                j.declined = true;
            } else if reply.value.as_ref().is_some_and(|v| {
                matches!(
                    v["kind"].as_str(),
                    Some(
                        "wrong_plan"
                            | "wrong_scope"
                            | "wrong_host"
                            | "wrong_tree"
                            | "wrong_base"
                            | "wrong_platform"
                            | "invalid-request"
                    )
                )
            }) || why == "invalid-request"
            {
                j.hold = Some(format!("{}: {why}", j.build()));
            } else if j.refusal.is_some() {
                j.hold = Some(format!("{} refused twice: {why}", j.build()));
            } else {
                j.refusal = Some(why);
                if let Some(gate) = &mut j.gate {
                    gate.id = hub::new_id();
                } else {
                    j.declined = true;
                }
            }
            j.retry = Some(again);
        }
        Ok(())
    }
}

pub(super) trait CompileSource {
    async fn reserve_tip(&self, head: &str) -> Result<()>;
    async fn recipe(
        &self,
        repo: &str,
        gate: &TrainGate,
        unit: &str,
        platform: &str,
        checks: bool,
        judge: bool,
    ) -> Result<RecipePlan>;
    async fn verify(&self, main: &str, rows: &[crate::ahead::Position]) -> Result<()>;
}

impl CompileSource for Remotes {
    async fn reserve_tip(&self, head: &str) -> Result<()> {
        let name = crate::landing::ahead_ref(head);
        match self.ws.remote_ref(&self.forge, &name).await? {
            Some(at) => ensure!(at == head, "unexpected compile ref"),
            None => self.keep_ahead(head).await?,
        }
        Ok(())
    }
    async fn recipe(
        &self,
        repo: &str,
        gate: &TrainGate,
        unit: &str,
        platform: &str,
        checks: bool,
        judge: bool,
    ) -> Result<RecipePlan> {
        RecipePlan::load(&self.ws, repo, gate, unit, platform, checks, judge).await
    }
    async fn verify(&self, main: &str, rows: &[crate::ahead::Position]) -> Result<()> {
        ensure!(
            self.ws.remote_ref(&self.forge, MAIN).await?.as_deref() == Some(main),
            "main moved before compile"
        );
        for row in rows {
            let m = &row.member.staged;
            ensure!(
                self.ws
                    .remote_ref(&self.forge, &pull_ref(m.pr))
                    .await?
                    .as_ref()
                    == Some(&m.head),
                "head moved before compile"
            );
        }
        Ok(())
    }
}

fn work_at<'a>(
    j: &'a Journal,
    members: &[Admission],
    gate: &TrainGate,
    later: bool,
    i: usize,
) -> Result<(TrainGate, &'a LandAsk)> {
    let start = if later { gate.members.len() } else { 0 };
    let member = &members[i];
    let ask = j
        .queue()
        .asks()
        .iter()
        .find(|a| a.request == member.request && a.head == member.staged.head)
        .context("missing compile ask")?;
    Ok((
        TrainGate {
            members: members[start..=i].to_vec(),
            platforms: gate.platforms.clone(),
            search: None,
            restart: None,
            sent: None,
        },
        ask,
    ))
}

/// A tester can claim a run between our read and cancellation. It reads
/// the durable build mark at admission, including after a takeover.
async fn stop_siblings(
    (bus, work): (&Arc<dyn Hub>, &cancel::Work),
    jobs: &[Job],
    runs: &[Value],
    failures: &[plan::TrainFailure],
    reason: &str,
    wait: chrono::Duration,
) -> Result<()> {
    let h = bus.as_ref();
    let mut marked = BTreeMap::new();
    for job in jobs {
        if job.gate.is_some() && !failures.iter().any(|f| f.build == job.build()) {
            let why = cancel::mark(h, job.build(), reason).await?;
            marked.insert(job.build(), why);
        }
    }
    for run in runs {
        let build = run["build"].as_str().context("missing sibling build")?;
        let why = marked.get(build).context("unowned sibling run")?;
        work.ask(bus, "tester", run, why, wait)?;
    }
    Ok(())
}

pub(super) struct Look<'a, R> {
    pub config: CompileAhead,
    pub settings: &'a Settings,
    pub remote: &'a R,
    pub gate: &'a TrainGate,
    pub later: bool,
    pub successor: usize,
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
        mut look: Look<'_, impl CompileSource>,
        train: &mut Train,
        review: &mut review::Check,
    ) -> Result<Progress> {
        let progress = self.ahead_pass(j, &look, train).await?;
        if look.later || train.failed_compile.is_some() || j.ahead().stopped.is_some() {
            return Ok(progress);
        }
        // Commit the front's clock under this lease before any successor
        // read can fail. An expired front needs a new formation first.
        let mut wait = j.review_wait().clone();
        if review.update(&mut wait, self.now(), &progress) {
            j.save_review_wait(look.gate, wait).await?;
        }
        if review.expired {
            train.again = true;
            return Ok(progress);
        }
        // A full flow look already checked the successor. Keep its jobs
        // current while the front waits for either tests or landing proofs.
        if look.successor > 0
            && (matches!(progress, Progress::Waiting)
                || (review.held && matches!(progress, Progress::Passed(_))))
        {
            look.later = true;
            self.ahead_pass(j, &look, train).await?;
        }
        Ok(progress)
    }

    async fn ahead_pass(
        &self,
        j: &mut Journal,
        look: &Look<'_, impl CompileSource>,
        train: &mut Train,
    ) -> Result<Progress> {
        let Look {
            config: cfg,
            settings: s,
            remote,
            gate,
            later,
            successor,
            pinned,
            batch,
            events,
            compiled_events,
            ..
        } = *look;
        if j.ahead().stop(Some(&cfg)).is_some() {
            train.again = true;
            return Ok(Progress::Waiting);
        }
        let n = gate.members.len();
        let mut book = j.ahead().clone();
        // Formation already applied both limits and revalidated the pinned suffix.
        let limit = successor;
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
        let judge = s.judge_repository.as_deref() == Some(repo.as_str());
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
        book.reconcile(&members[..end], n, deferred, &gate.platforms, cfg.checks);
        // Remove obsolete ownership atomically. The next cleanup retries
        // just the outstanding releases, even across a lease takeover.
        j.save_ahead(&book).await?;
        if book.rows.len() < end {
            for m in &members[book.rows.len()..end] {
                train
                    .notes
                    .insert(m.staged.pr, "waiting for the previous pack release".into());
            }
            end = book.rows.len();
        }
        let handed =
            !later && end >= n && book.rows[n - 1].jobs.iter().any(|job| job.gate.is_some());
        let mut pending = Vec::new();
        let mut replacements = BTreeSet::new();
        let mut busy = book.running();
        let mut ready = !later || (end >= n && book.rows[..n].iter().all(|p| p.compiled));
        let (spent, charged) = j.train_spent();
        let mut extra = 0;
        let mut passes = Vec::new();
        let mut failures = Vec::new();
        let mut recipes = BTreeMap::<String, Value>::new();
        let mut distinct = BTreeSet::new();
        let start = if later { n } else { 0 };
        for (i, row) in book.rows.iter_mut().enumerate().take(end).skip(start) {
            // Once the tip was handed off, expiry of a lower diagnostic
            // pack has no bearing on the gate being tested.
            if handed && i + 1 < n && row.compiled {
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
            let (prefix, ask) = work_at(j, &members, gate, later, i)?;
            let member = prefix.tip();
            if row.jobs.is_empty() {
                if busy >= cfg.at_once {
                    train
                        .notes
                        .insert(ask.pr, "waiting for a compile slot".into());
                    ready = false;
                    continue;
                }
                row.jobs = self
                    .prepare_jobs(remote, &prefix, ask, &row.stack, (cfg, judge), None)
                    .await?;
                if charged && !later {
                    extra += row.jobs.len();
                }
                busy += 1;
            }
            let mut compiled = true;
            let mut finished = true;
            let mut failed = None;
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
                // A completed build frees capacity even if its event or a
                // lower prefix is still missing. Count every target first.
                finished &= job.declined
                    || (job.hold.is_some() && job.gate.is_none() && !job.accepted && b.is_none())
                    || b.is_some_and(|doc| {
                        matches!(
                            doc["status"].as_str(),
                            Some("pass" | "fail" | "not-run" | "stopped")
                        )
                    });
                let wait = job.retry.is_some_and(|t| t > self.now());
                notes.push(format!(
                    "{} {} build {}",
                    job.body["unit"].as_str().unwrap_or_default(),
                    crate::builds::platform(&job.body),
                    job.build()
                ));
                if let Some(why) = b
                    .filter(|b| b["asked"]["request"]["env"]["id"] == job.id)
                    .and_then(refused_plan)
                {
                    // Save only the stop. Earlier rows may contain unsent
                    // requests which have not passed the budget check.
                    let mut saved = j.ahead().clone();
                    saved.stopped = Some(Stopped {
                        build: job.build().into(),
                        why: crate::redact::redact(why),
                        entry: cfg.entry(),
                    });
                    j.save_ahead(&saved).await?;
                    // The next look goes on with one build of the group.
                    train.again = true;
                    return Ok(Progress::Waiting);
                }
                if let Some(why) = &job.hold {
                    train.stop(why, "Check the request and drop the affected member");
                    notes.push(why.clone());
                    compiled = false;
                    continue;
                }
                if let Some(why) = &job.refusal {
                    notes.push(why.clone());
                }
                match status {
                    Status::Wait | Status::Send => {
                        compiled = false;
                        if !wait && status == Status::Send {
                            pending.push((i, k));
                        }
                    }
                    Status::Retry => {
                        compiled = false;
                        if !wait {
                            replacements.insert((i, k));
                        }
                        notes.push("waiting to retry unavailable compile or pack".into());
                    }
                    Status::Failed => {
                        compiled = false;
                        let d = doc.as_ref().context("missing failed build")?;
                        let b = &d.value;
                        if b["asked"]["request"]["body"] == job.body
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
                            failed =
                                Some(plan::TrainFailure::kept(job, d, None, prefix.unit_train()));
                            notes.push("failed, waiting for lower compiles".into());
                        } else if self.now() >= job.sent + seconds(cfg.timeout_seconds)
                            || self.now() >= job.until
                        {
                            replacements.insert((i, k));
                            notes.push("unproven failure, retrying".into());
                        } else {
                            notes.push("waiting for proof of the failed compile".into());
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
            if ready
                && let Some(failure) = failed
                && !row.jobs.iter().any(|j| j.hold.is_some())
            {
                if spent + 1 > s.figures.red_builds as usize {
                    train.refused = Some(failure.to_string());
                    train.hold(gate, (spent, 1), s.figures.red_builds);
                } else {
                    train.failed_compile = Some((i, failure));
                }
                return Ok(Progress::Waiting);
            }
            if finished {
                if !row.compiled && !row.waiting_slot {
                    busy = busy.saturating_sub(1);
                }
                row.waiting_slot = !compiled;
            } else if row.compiled {
                row.waiting_slot = true;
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
        if !later && (ready || handed) && end >= n {
            let row = &mut book.rows[n - 1];
            let mut runs = Vec::new();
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
                if !ready && job.gate.is_none() {
                    continue;
                }
                let recipe = remote
                    .recipe(&repo, gate, &unit, &platform, cfg.checks, judge)
                    .await?;
                let Some(d) = self
                    .hub
                    .doc_get(&format!("doc.builder.build.{}", job.build()))
                    .await?
                else {
                    ready = false;
                    continue;
                };
                let b = &d.value;
                if !ready && b["gate"]["run"].as_str().is_none() {
                    continue;
                }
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
                    if !ready {
                        continue;
                    }
                    if self.now() >= job.sent + seconds(cfg.timeout_seconds) {
                        job.declined = true;
                    } else if job.retry.is_none_or(|t| t <= self.now()) {
                        pending.push((n - 1, k));
                    }
                    continue;
                };
                for member in &gate.members {
                    let note = train.notes.entry(member.staged.pr).or_default();
                    note.insert_str(0, &format!("test {run} build {}, ", job.build()));
                }
                let Some(r) = self.hub.doc_get(&format!("doc.tester.run.{run}")).await? else {
                    continue;
                };
                if matches!(r.value["status"].as_str(), Some("not-run" | "stopped"))
                    || !r.value["replaced"].is_null()
                    || (r.value["reused"].is_object()
                        && plan::run_replaced(self.hub.as_ref(), run).await?)
                {
                    let retry = job
                        .retry_run
                        .get_or_insert_with(|| self.now() + seconds(s.figures.retry_seconds));
                    if self.now() >= *retry {
                        replacements.insert((n - 1, k));
                    } else {
                        train
                            .notes
                            .entry(row.member.staged.pr)
                            .or_default()
                            .push_str(", waiting to retry stopped test");
                    }
                    continue;
                }
                if !matches!(r.value["status"].as_str(), Some("pass" | "fail")) {
                    ensure!(
                        b["gate"]["request"]["body"] == body
                            && b["gate"]["request"]["env"]["sender"] == "lander"
                            && r.value["id"] == run
                            && r.value["builder"] == b["host"]
                            && r.value["build"] == job.build()
                            && r.value["asked"]["event"]["id"] == b["gate"]["event"],
                        "wrong active run"
                    );
                    runs.push(r.value);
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
            ensure!(expected.next().is_none(), "missing gate job");
            if !failures.is_empty() {
                let (more, most) = (gate.unprobed(charged), s.figures.red_builds);
                let held = most == 0 || (more > 0 && spent + more > most as usize);
                if row.jobs.iter().any(|j| j.hold.is_some()) {
                    return Ok(Progress::Waiting);
                }
                if s.gate.stop_on_failure {
                    let reason = format!("ended: the gate failed on {}", failures[0].platform);
                    j.refresh().await?;
                    let stopped = stop_siblings(
                        (&self.hub, &self.cancellations),
                        &row.jobs,
                        &runs,
                        &failures,
                        &reason,
                        seconds(s.figures.ask_seconds),
                    )
                    .await;
                    match stopped {
                        // The next look tries again. The hold is said all the same.
                        Err(e) if held => {
                            let why = crate::redact::redact(&format!("{e:#}"));
                            tracing::warn!(repo, %why, "could not stop the rest of a failed gate");
                        }
                        done => done?,
                    }
                }
                if held {
                    train.refused = Some(failures[0].to_string());
                    train.hold(gate, (spent, more), most);
                    return Ok(Progress::Waiting);
                }
                // Every admission without a visible run must be fenced
                // before isolation. A concurrent admission wins the lock.
                // Work that has its stop is not waited for.
                let mut settled = true;
                for job in &row.jobs {
                    let key = format!("doc.builder.build.{}", job.build());
                    let d = self.hub.doc_get(&key).await?.context("lost kept gate")?;
                    if let Some(id) = d.value["gate"]["run"].as_str() {
                        let run = self.hub.doc_get(&format!("doc.tester.run.{id}")).await?;
                        settled &= match run.as_ref().and_then(|r| r.value["status"].as_str()) {
                            Some("fail") => failures.iter().any(|f| f.failed_id() == id),
                            Some("pass" | "not-run" | "stopped") => true,
                            _ => cancel::is_stopped(self.hub.as_ref(), job.build()).await?,
                        };
                    } else {
                        settled &= cancel::is_stopped(self.hub.as_ref(), job.build()).await?
                            || self.left_before_retry(job, &s.figures).await? != Left::Gate;
                    }
                }
                if settled {
                    return Ok(Progress::Narrow(Probe {
                        failures,
                        passes: Vec::new(),
                    }));
                }
                train.isolating = Some("waiting for the other kept runs to finish".into());
                return Ok(Progress::Waiting);
            }
        }
        for (i, k) in replacements {
            if cfg.at_once == 0 {
                continue;
            }
            let row = &mut book.rows[i];
            let needs_slot = row.compiled || row.waiting_slot;
            if needs_slot && busy >= cfg.at_once {
                train
                    .notes
                    .insert(row.member.staged.pr, "waiting for a retry slot".into());
                continue;
            }
            let job = &row.jobs[k];
            let left = self.left_before_retry(job, &s.figures).await?;
            if left == Left::Gate {
                continue;
            }
            let (prefix, ask) = work_at(j, &members, gate, later, i)?;
            let mut replacement = self
                .prepare_jobs(remote, &prefix, ask, &row.stack, (cfg, judge), Some(k))
                .await?
                .pop()
                .context("missing retry target")?;
            if !job.declined || job.gate.is_some() || job.accepted {
                extra += 1;
            }
            replacement.refusal.clone_from(&job.refusal);
            if needs_slot {
                busy += 1;
            }
            row.waiting_slot = false;
            let old = std::mem::replace(&mut row.jobs[k], replacement);
            if left == Left::Pack {
                // Its host may not have read the request. It is asked until it has, and holds
                // no new stack.
                book.retired.push(old);
            }
            row.compiled = false;
            pending.push((i, k));
        }
        if extra > 0 && spent + extra > s.figures.red_builds as usize {
            // Leave every new intent out of the journal together. Requests
            // already pinned before the budget changed may still be sent.
            train.hold(gate, (spent, extra), s.figures.red_builds);
            let saved = j.ahead();
            pending.retain(|&(i, k)| saved.rows[i].jobs.get(k) == Some(&book.rows[i].jobs[k]));
            book.clone_from(saved);
            extra = 0;
            ready = false;
        }
        self.check_train_figures(s, &repo, batch)?;
        j.pin_ahead(&book, gate, extra).await?;
        if !pending.is_empty() {
            ensure!(
                self.settings.for_repo(&repo).compile_ahead.get(&repo) == Some(&cfg),
                "compile settings changed"
            );
            let last = pending
                .iter()
                .map(|(i, _)| *i)
                .max()
                .context("missing compile")?;
            remote
                .verify(&gate.members[0].staged.main, &book.rows[..=last])
                .await?;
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
            self.check_train_figures(s, &repo, batch)?;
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
        if end < n {
            return Ok(Progress::Waiting);
        }
        let tip = &book.rows[n - 1];
        if !later && ready && tip.compiled && passes.len() + failures.len() == tip.jobs.len() {
            return Ok(Progress::Passed(Box::new(TrainWork {
                gate: gate.clone(),
                stack: None,
                passes,
            })));
        }
        Ok(Progress::Waiting)
    }
}
