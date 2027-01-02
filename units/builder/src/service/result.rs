use super::*;

impl Worker {
    /// Save the record of a build that this worker still owns. A successor's claim of
    /// the record has a later revision, so a write under way at the takeover fails.
    pub(super) async fn save(&self, h: &dyn Hub, d: &mut Doc) -> Result<()> {
        ensure!(!self.fenced.is_cancelled(), "successor took over");
        let write = h.doc_update(&d.name, d.value.clone(), d.revision).await;
        d.revision = match write {
            Err(HubError::Conflict { .. })
                if d.value["compile_only"]["keep"].is_object()
                    && (d.value["reservation_ended"].is_null()
                        || d.value["proof"] == "compiled")
                    && self.merge_end(h, d).await? =>
            {
                h.doc_update(&d.name, d.value.clone(), d.revision).await?
            }
            other => other?,
        };
        Ok(())
    }

    /// [`Self::save`], where the write counts also if only its answer was lost: the record
    /// then says just this. Whoever takes a build over writes something else.
    pub(super) async fn save_sure(&self, h: &dyn Hub, d: &mut Doc) -> Result<()> {
        let Err(error) = self.save(h, d).await else {
            return Ok(());
        };
        if is_away(&error)
            && let Ok(Some(now)) = h.doc_get(&d.name).await
            && now.value == d.value
        {
            d.revision = now.revision;
            return Ok(());
        }
        Err(error)
    }

    /// Do `step` again while the hub does not take it, as with its storage full: a build
    /// that has ended is not left `running` (hgl-ai#3940). `step` may have taken effect
    /// before, so it reads what the hub has first.
    pub(super) async fn insist<T, F: Future<Output = Result<T>>>(
        &self,
        h: &dyn Hub,
        id: &str,
        step: impl Fn() -> F,
    ) -> Result<T> {
        loop {
            match step().await {
                Err(e) if is_away(&e) => {
                    ensure!(!self.fenced.is_cancelled(), "successor took over");
                    tracing::warn!(%id, %e, "tried again until the hub takes it");
                }
                result => return result,
            }
            tokio::select! {
                () = self.result_pause(h) => {}
                () = cancelled(&self.fenced) => bail!("successor took over"),
            }
        }
    }

    pub async fn result_pause(&self, h: &dyn Hub) {
        let waits = &self.lane.cfg.waits;
        waits.pause(h.clock().as_ref(), |w| w.result_retry).await;
    }

    /// End the build with the result in `d`, however long the hub does not take it.
    pub(super) async fn conclude(&self, h: &dyn Hub, d: Doc, why: Option<&str>) -> Result<()> {
        let id = field(&d.value, "id")?;
        let first = std::sync::atomic::AtomicBool::new(true);
        self.insist(h, id, || async {
            if !first.swap(false, std::sync::atomic::Ordering::Relaxed) {
                let now = get(h, id).await?;
                // A peer's result is its own to tell.
                ensure!(
                    now.value["host"] == self.lane.cfg.host,
                    "another builder has this build now"
                );
                // The write took effect, and its answer was lost.
                if !pending(&now.value) {
                    self.keep(h, &now.value).await;
                    return publish(h, &now.value, &self.lane).await;
                }
            }
            self.finish(h, d.clone(), why).await
        })
        .await
    }

    pub(super) async fn finish(&self, h: &dyn Hub, mut d: Doc, why: Option<&str>) -> Result<()> {
        deadline::clear(&mut d.value);
        let mut stop = cancel::reason(h, &d.value).await?;
        // A stop, or the end of an author's wait or of the task, stands also while the list of
        // builds cannot be read. Else a build that another one replaces could be made again.
        let known =
            matches!(why, Some("ended" | absent::TASK_OVER)) || d.value["note_owed"] == true;
        let unlisted = |error: &anyhow::Error| known && error.is::<listed::Unlisted>();
        if stop.is_none() {
            let by = match self.superseded(h, &d.value).await {
                Err(error) if unlisted(&error) => {
                    let active = self.active.lock().unwrap();
                    let cancel = active.get(field(&d.value, "id")?);
                    cancel.and_then(|cancel| cancel.replaced_by())
                }
                by => by?,
            };
            if let Some(by) = by {
                stop = Some(superseded::reason(&by));
                d.value["superseded_by"] = by.into();
            }
        }
        let mut replaced = None;
        if stop.is_none()
            && (why.is_some() || (!judged(&d.value) && d.value["not_run_cause"] != "no-builder"))
        {
            let by = match self.stopped_for(h, &d.value).await? {
                Some(by) => Some(by),
                None => match self.replaced_landing(h, &d.value).await {
                    Err(error) if unlisted(&error) => None,
                    by => by?,
                },
            };
            if let Some(by) = by {
                replaced = Some(landing::replaced_reason(&by));
                d.value["superseded_by"] = by.into();
            }
        }
        let why = replaced.as_deref().or(why);
        if let Some(reason) = stop.as_deref().or(why) {
            let r = &mut d.value;
            r["status"] = "not-run".into();
            r["reason"] = crate::build::not_run_reason(reason).into();
            r["ended_at"] = utc_stamp(h.clock().now()).into();
            if stop.is_some() || matches!(reason, "ended" | "builder restarted") {
                r.as_object_mut().unwrap().remove("conflict");
                r["not_run_cause"] = "ended".into();
            } else if replaced.is_some() {
                r.as_object_mut().unwrap().remove("conflict");
                r.as_object_mut().unwrap().remove("not_run_cause");
            }
        }
        if stop.is_some() {
            // Another build answers the author, or none is waited for.
            d.value.as_object_mut().unwrap().remove("note_owed");
        } else {
            self.obey_wish(h, &mut d.value).await?;
        }
        if d.value["status"] != "pass" {
            // Only of a build that passed, and a stop can come after the pass.
            d.value.as_object_mut().unwrap().remove("cxx_cache_unsaved");
        }
        if !judged(&d.value)
            && let Some(test) = asked_body(&d.value["asked"]).get("test").cloned()
        {
            d.value["test"] = test;
        }
        // The successor's claim may still be to come, so the revision alone does not do.
        ensure!(!self.fenced.is_cancelled(), "successor took over");
        fixed::finish(&mut d.value);
        self.store_result(h, &mut d).await?;
        if d.value["status"] == "not-run"
            && let (Some(id), Some(reason)) = (d.value["id"].as_str(), d.value["reason"].as_str())
        {
            self.note_record_refusal(id, reason);
        }
        // The row has ended now, whether or not its result can be published.
        self.keep(h, &d.value).await;
        publish(h, &d.value, &self.lane).await
    }
}

/// Whether the hub did not take or answer it, so that nothing is known against it.
pub(crate) fn is_away(e: &anyhow::Error) -> bool {
    matches!(e.downcast_ref(), Some(HubError::Unreachable { .. }))
}

pub(super) fn not_run(h: &dyn Hub, r: &mut Value, reason: &str, cause: Option<&str>) {
    if let Some(test) = asked_body(&r["asked"]).get("test").cloned() {
        r["test"] = test;
    }
    r["status"] = "not-run".into();
    if let Some(cause) = cause {
        r["not_run_cause"] = cause.into();
    }
    r["reason"] = crate::build::not_run_reason(reason).into();
    r["ended_at"] = utc_stamp(h.clock().now()).into();
}

/// The final snapshot is independent of the terminal result. Keep it in the row
/// until the hub accepts it, with the same ID on each attempt.
async fn send_final_progress(h: &dyn Hub, r: &Value, id: &str) -> bool {
    let Some(body) = r.get("final_progress") else {
        return false;
    };
    let event = Draft::new("evt.builder.progress", body.clone())
        .id(format!("progress-final-{id}"))
        .about(change(r));
    match h.publish(event).await {
        Ok(_) => true,
        Err(error) => {
            tracing::warn!(%id, %error, "final progress is still owed");
            false
        }
    }
}

impl Worker {
    async fn retry_final_progress(&self, h: &dyn Hub, mut doc: Doc) -> Result<()> {
        let id = field(&doc.value, "id")?;
        if send_final_progress(h, &doc.value, id).await {
            doc.value.as_object_mut().unwrap().remove("final_progress");
            match h.doc_update(&doc.name, doc.value, doc.revision).await {
                Ok(_) | Err(HubError::Conflict { .. }) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    /// This loop owns no task-end or startup work while waiting for progress writes.
    pub(super) async fn follow_final_progress(&self, h: &dyn Hub) {
        let mut after = String::new();
        loop {
            self.kept_pause(h).await;
            if let Err(error) = self.retry_published_progress(h, &mut after).await {
                tracing::warn!(%error, "cannot read pending final progress");
            }
        }
    }

    pub(super) async fn retry_published_progress(
        &self,
        h: &dyn Hub,
        after: &mut String,
    ) -> Result<()> {
        const BATCH: usize = 8;
        use std::ops::Bound::{Excluded, Unbounded};

        let history = self.history(h).await?;
        let ordered = history
            .range::<str, _>((Excluded(after.as_str()), Unbounded))
            .chain(history.range(..=after.clone()));
        let batch: Vec<_> = ordered
            .filter(|(_, doc)| {
                doc.value["host"] == self.lane.cfg.host
                    && doc.value["published"] == true
                    && doc.value.get("final_progress").is_some()
            })
            .take(BATCH)
            .map(|(_, doc)| doc.clone())
            .collect();
        for doc in batch {
            after.clone_from(&doc.name);
            if let Err(error) = self.retry_final_progress(h, doc.as_ref().clone()).await {
                tracing::warn!(name = %doc.name, %error, "cannot settle final progress");
            }
        }
        Ok(())
    }
}

/// Tell of the end `r`, unless it owes a note and is another host's: that one's note counts.
pub(super) async fn publish(h: &dyn Hub, r: &Value, lane: &Arc<Lane>) -> Result<()> {
    if authors::owed_elsewhere(r, &lane.cfg.host) {
        return Ok(());
    }
    tell(h, r, lane).await
}

/// [`publish`], also of an end that a builder which is gone may have left untold. The hub
/// keeps the first note, so the record then names the host whose note that is.
pub(super) async fn tell(h: &dyn Hub, r: &Value, lane: &Arc<Lane>) -> Result<()> {
    fixed::check_record(r)?;
    if r["published"] == true {
        return Ok(());
    }
    let id = field(r, "id")?;
    // A build that ran has looked before. One that ended without a builder has not.
    if !judged(r) && !ids::keeps(h, r).await? {
        ids::withdraw(h, r).await?;
        return Err(IdTaken.into());
    }
    // Give progress the first attempt, but let delivery finish even if its
    // acknowledgement stalls. The saved snapshot covers an uncertain send.
    let delivery = send_result(h, r, lane, id);
    tokio::pin!(delivery);
    let (sent_progress, noted) = tokio::select! {
        biased;
        sent = send_final_progress(h, r, id) => (sent, delivery.await?),
        result = &mut delivery => (false, result?),
    };
    let here = &lane.cfg.host;
    loop {
        let mut latest = get(h, id).await?;
        // Another builder may have taken the record, but the hub has the note of this one.
        let taken = noted && authors::takes_note(h, &mut latest.value, here);
        if latest.value["published"] == true && !taken {
            return Ok(());
        }
        let host = &latest.value["host"];
        if r["note_owed"] == true && *host != *here && *host != r["host"] {
            // The one that has it now tells.
            return Ok(());
        }
        latest.value["published"] = true.into();
        if sent_progress {
            latest
                .value
                .as_object_mut()
                .unwrap()
                .remove("final_progress");
        }
        match h
            .doc_update(&latest.name, latest.value, latest.revision)
            .await
        {
            Ok(_) => return Ok(()),
            Err(HubError::Conflict { .. }) => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

/// Whether the event at `sent` says that the host `here` ended the build.
async fn told_from(h: &dyn Hub, sent: &hgl_ai_kit::SendReceipt, here: &str) -> Result<bool> {
    if !sent.duplicate {
        return Ok(true);
    }
    let first = h.read_at(&sent.place).await?;
    Ok(first.is_some_and(|m| m.body["host"] == here))
}

/// Take the record of the ended build `id` from the host `from`, before the note.
async fn claim(h: &dyn Hub, id: &str, from: &Value, here: &str) -> Result<()> {
    loop {
        let mut d = get(h, id).await?;
        if d.value["published"] == true
            || d.value["host"] != *from
            || !authors::takes_note(h, &mut d.value, here)
        {
            return Ok(());
        }
        match h.doc_update(&d.name, d.value, d.revision).await {
            Err(HubError::Conflict { .. }) => {}
            written => return Ok(written.map(drop)?),
        }
    }
}

/// Send the event of the end `r` and the note to its asker. `true`: it is an owed note, and
/// the hub had none yet.
async fn send_result(h: &dyn Hub, r: &Value, lane: &Arc<Lane>, id: &str) -> Result<bool> {
    let here = &lane.cfg.host;
    let mut body = r.clone();
    let takes = authors::takes_note(h, &mut body, here);
    body.as_object_mut().unwrap().remove("final_progress");
    for k in [
        "gate_plan",
        "gate",
        "pack_digest",
        "reservation_ended",
        "reservation_parent",
        "transfer_until",
        "pack_bytes",
        "reservation_failed",
        "prune_pending",
    ] {
        body.as_object_mut().unwrap().remove(k);
    }
    if !judged(r) {
        body.as_object_mut().unwrap().remove("compile_only");
    }
    let about = change(r);
    for k in [
        "taking_tree",
        "openings",
        "admitted",
        "ready_key",
        "ready_main",
        "ready_placement",
        "author_placement",
        "work_key",
        "checked_base",
        "gate_place",
        "planned",
        "retry_of",
        "automatic_retry",
        "moved",
        "resolved",
        "asked",
        "published",
        "artifact_source",
        "away",
        "package_present",
        "landing",
        "landing_seq",
        "superseded_by",
        "asked_order",
        "rank",
        "note_owed",
        "starting_unit",
        "fingerprint",
        "replaced",
        "replacement",
        "stamp",
        "files",
        "kit",
        "removed",
        "gone",
    ] {
        body.as_object_mut().unwrap().remove(k);
    }
    let event = if judged(r) {
        "evt.builder.built"
    } else {
        for k in PLAN {
            body.as_object_mut().unwrap().remove(k);
        }
        "evt.builder.not_run"
    };
    // Two seats can have one written name, so a worker or topic goes by its parts only.
    let parts = &r["notify_parts"];
    let seat = match r["notify"].as_str() {
        Some(name) => Some(Seat::Control { name: name.into() }),
        None if parts.is_null() => None,
        None => Some(serde_json::from_value(parts.clone())?),
    };
    // v1 of a result has no parts and no plan. A reader of v1 would take the result for
    // unasked, or a step that the plan left out for one that ran.
    let v = if r["purpose"] == "main" {
        if judged(r) { 5 } else { 2 }
    } else if judged(r) && r["compile_only"].is_object() {
        3
    } else if judged(r) && r["purpose"] == "ready" && r["base_sha"].is_string() {
        4
    } else if judged(r) && (!parts.is_null() || PLAN.iter().any(|k| !r[*k].is_null())) {
        2
    } else {
        1
    };
    let mut draft = Draft::new(event, body.clone())
        .v(v)
        .id(format!("result-{id}"));
    if about != About::default() {
        draft = draft.about(about.clone());
    }
    let sent = h.publish(draft).await?;
    if r["note_owed"] == true
        && let Some(seat) = &seat
    {
        // The event goes before the note. So where the first event is from here, the former
        // builder has sent no note, and the record can say whose it is before it is out.
        // Else only the receipt of the note tells.
        if takes && told_from(h, &sent, here).await? {
            claim(h, id, &r["host"], here).await?;
        }
        // v2 is the word that no result comes. v1 has one. `state` finds the build by the ID.
        let note = Draft::new("note.build", body)
            .v(2)
            .id(format!("build-{id}"))
            .about(about);
        return Ok(!h.send_note_to(seat, note).await?.duplicate);
    }
    if judged(r)
        && let Some(seat) = seat
        && (r["test"].is_null() || (r["status"] == "fail" && matches!(seat, Seat::Worker { .. })))
    {
        if body["status"] == "fail"
            && body["host"] == lane.cfg.host
            && matches!(seat, Seat::Worker { .. })
        {
            let lane = Arc::clone(lane);
            let id = id.to_owned();
            body = tokio::task::spawn_blocking(move || {
                if let Ok(location) = lane.log_location(&id) {
                    crate::log::attach_failure(&location, &id, &lane.cfg.host, &mut body);
                }
                body
            })
            .await?;
        }
        let note = Draft::new("note.build", body)
            .id(format!("build-{id}"))
            .about(about);
        match &seat {
            Seat::Control { name } => h.send_note(name, note).await?,
            _ => h.send_note_to(&seat, note).await?,
        };
    }
    Ok(false)
}
