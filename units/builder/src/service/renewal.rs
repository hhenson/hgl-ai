use super::*;

/// Another build has the ID.
#[derive(Debug, thiserror::Error)]
#[error("build id is already taken")]
pub(super) struct IdTaken;

#[derive(Debug, thiserror::Error)]
#[error("conflicting build was withdrawn")]
pub(super) struct Withdrawn;

/// A build that had left the queue is in it again: a release whose input was replaced, or
/// one that waited for a place when the last was given.
#[derive(Debug, thiserror::Error)]
#[error("the build is queued again")]
pub(super) struct QueuedAgain;

pub(super) fn next_id(m: &Message, part: &str) -> String {
    let hash = crate::lane::digest(format!("{}:{part}", m.env.id).as_bytes());
    format!(
        "{}-{:06x}",
        m.env.time.format("%Y%m%d-%H%M%S"),
        hash & 0xffffff
    )
}

/// An ID that no build has now, for the replacement of `old`.
pub(super) async fn free_id(h: &dyn Hub, old: &str) -> Result<String> {
    let mut n = 0;
    loop {
        let hash = crate::lane::digest(format!("{old}:stamp:{n}").as_bytes());
        let time = h.clock().now().format("%Y%m%d-%H%M%S");
        let id = format!("{time}-{:06x}", hash & 0xffffff);
        if h.doc_get(&key(&id)).await?.is_none() && !ids::is_kept(h, &id).await? {
            return Ok(id);
        }
        n += 1;
    }
}

pub(super) fn first_doc(m: &Message) -> String {
    format!("doc.builder.first-asked.{}", m.env.id)
}

/// `m` with the time of its first delivery, once that is saved.
pub(super) async fn first_asked(h: &dyn Hub, m: &Message) -> Result<Option<Message>> {
    let Some(first) = h.doc_get(&first_doc(m)).await? else {
        return Ok(None);
    };
    let mut m = m.clone();
    m.env.time = hgl_ai_kit::clock::parse_stamp(field(&first.value, "time")?)
        .context("bad time of the first request")?;
    Ok(Some(m))
}

/// `m` with the time of its first delivery, from which [`next_id`] makes the IDs of its
/// builds. Sent again outside the hub's deduplication, it has a later time. `made`: the
/// build that a builder from before this record made for it, whose ID has the time.
pub(super) async fn as_first_asked(
    h: &dyn Hub,
    m: &Message,
    made: Option<&str>,
) -> Result<Message> {
    loop {
        if let Some(first) = first_asked(h, m).await? {
            return Ok(first);
        }
        let time = match made {
            Some(made) => {
                crate::build::check_build_id(made)?;
                format!("{}T{}Z", &made[..8], &made[9..15])
            }
            None => utc_stamp(m.env.time),
        };
        match h.doc_create(&first_doc(m), json!({"time":time})).await {
            Ok(_) | Err(HubError::Conflict { .. }) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

fn accepted_doc(m: &Message) -> String {
    format!("doc.builder.request-accepted.{}.{}", m.env.kind, m.env.id)
}

/// Keep when the hub took `m`, a request for a build that the kit is to pass to another
/// builder: the copy is a later record of the hub.
pub(super) async fn note_accepted(h: &dyn Hub, m: &Message) -> hgl_ai_kit::hub::Result<()> {
    let builds = matches!(m.env.kind.as_str(), "req.builder.run" | "req.builder.again");
    let Some(at) = m.accepted_at().filter(|_| builds) else {
        return Ok(());
    };
    match h.doc_create(&accepted_doc(m), json!({"at":at})).await {
        Ok(_) | Err(HubError::Conflict { .. }) => Ok(()),
        Err(e) => Err(e),
    }
}

/// Give `r` the time at which the hub took `m`, its request or landing, or the original of a
/// passed copy.
pub(super) async fn date(h: &dyn Hub, m: &Message, r: &mut Value) -> Result<()> {
    let first = match m.env.host {
        // Only such a request can be a copy.
        Some(_) => h.doc_get(&accepted_doc(m)).await?,
        None => None,
    };
    let at = match first {
        Some(d) => Some(serde_json::from_value(d.value["at"].clone())?),
        None => m.accepted_at(),
    };
    let now = h.clock().now();
    rank::ask_at(r, at.unwrap_or(now), now);
    Ok(())
}

/// The replacement of the work of `old` that the `fresh` `m` itself has made.
pub(super) async fn replacement_by(
    h: &dyn Hub,
    m: &Message,
    old: &Value,
) -> Result<Option<String>> {
    let leader = get(h, work(old)).await?.value;
    let replaced = &leader["replaced"];
    let own = replaced["override"] == m.env.id.as_str();
    let by = replaced["by"].as_str().filter(|_| own);
    Ok(by.map(str::to_owned))
}

/// Say of the work `leader` that `r`, as `by`, replaces it for the `fresh` `m`.
pub(super) async fn replace_work(
    h: &dyn Hub,
    m: &Message,
    mut leader: Doc,
    by: &str,
    r: &Value,
    borrower: Option<&Value>,
) -> Result<()> {
    loop {
        let replaced = &leader.value["replaced"];
        if !replaced.is_null() {
            ensure!(
                replaced["override"] == m.env.id,
                "already replaced by {0}; name that build, and see `hgl-ai build status {0}`",
                replaced["by"].as_str().unwrap_or("another")
            );
        }
        // Each attempt needs its own borrower revision. Recovery may have
        // invalidated the previous source revision and released the note.
        if let Some(old) = borrower {
            Worker::note_fresh(h, m, old).await?;
        }
        if !replaced.is_null() {
            return Ok(());
        }
        leader.value["replaced"] = json!({"by":by,"override":m.env.id});
        leader.value["replacement"] = r.clone();
        let written = h.doc_update(&leader.name, leader.value, leader.revision);
        match written.await {
            Ok(_) => return Ok(()),
            // `validate_local` may have corrected `package_present` in this record.
            Err(HubError::Conflict { .. }) => {
                leader = h.doc_get(&leader.name).await?.context("unknown build")?;
            }
            Err(e) => return Err(e.into()),
        }
    }
}

/// The `fresh` that replaces, or may yet, the build `r`, which borrowed its result. As long as
/// it has not replaced the work itself, only `freshening` says so: no asker, tester or reader
/// goes by that, and `replaced` is never taken back.
pub(super) fn fresh_of(r: &Value) -> Option<&str> {
    if work(r) == r["id"] {
        return None;
    }
    let replaced = r["replaced"]["override"].as_str();
    r["freshening"].as_str().or(replaced)
}

/// Whether the replacement that `source` has saved has a record of its own under the ID that
/// `source` names. Until then that can be the ID of another build, and gives way to a new one.
pub(super) async fn is_submitted(h: &dyn Hub, source: &Value) -> Result<bool> {
    let (by, r) = (field(&source["replaced"], "by")?, &source["replacement"]);
    let Some(d) = h.doc_get(&key(by)).await? else {
        return Ok(false);
    };
    Ok(d.value["id"] == by
        && same_build(&d.value, r, field(source, "host")?)
        && ids::keeps(h, &d.value).await?)
}

/// Settle the `fresh` of the build `id` by the work itself: it replaces both or neither. The
/// build is told of its replacement only once that is submitted, and keeps the note till then.
pub(super) async fn settle_fresh(h: &dyn Hub, id: &str) -> Result<()> {
    loop {
        let mut d = get(h, id).await?;
        let Some(fresh) = fresh_of(&d.value).map(str::to_owned) else {
            return Ok(());
        };
        let leader = get(h, work(&d.value)).await?;
        let source = leader.value;
        let of = &source["replaced"];
        let noted = d.value["freshening"].is_string();
        if of["override"] == fresh {
            let replaced = json!({"by":of["by"],"override":fresh});
            if !noted && d.value["replaced"] == replaced || !is_submitted(h, &source).await? {
                return Ok(());
            }
            d.value["replaced"] = replaced;
        } else if !noted {
            return Ok(());
        } else if of.is_null() {
            // Fence a source write still in flight before releasing the borrower.
            // A later attempt must renew the note, invalidating our borrower CAS.
            match h.doc_update(&leader.name, source, leader.revision).await {
                Ok(_) => {}
                Err(HubError::Conflict { .. }) => continue,
                Err(e) => return Err(e.into()),
            }
        }
        d.value.as_object_mut().unwrap().remove("freshening");
        match h.doc_update(&d.name, d.value, d.revision).await {
            Ok(_) => return Ok(()),
            Err(HubError::Conflict { .. }) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

pub(super) fn check_unjudged(id: &str, r: &Value) -> Result<()> {
    ensure!(
        !judged(r),
        "already built; `hgl-ai build override fresh {id} --reason TEXT` builds it again"
    );
    Ok(())
}

impl Worker {
    pub(super) async fn again(&self, h: Bus, m: &Message, old: &Value, way: &str) -> Result<Reply> {
        let made = match way {
            "fresh" => replacement_by(h.as_ref(), m, old).await?,
            _ => None,
        };
        let id = made.unwrap_or_else(|| next_id(m, way));
        self.again_as(h, m, old, way, id).await
    }

    pub(super) async fn again_as(
        &self,
        h: Bus,
        m: &Message,
        old: &Value,
        way: &str,
        id: String,
    ) -> Result<Reply> {
        ensure!(old["purpose"] != "main", "ask for a new main batch");
        // One revision decides whether another build may start: a fence of the tester can come
        // at any time, and is no leave for that. Only a placed Ready gets one.
        let now = match old["ready_placement"].is_string() {
            true => Some(get(h.as_ref(), field(old, "id")?).await?),
            false => None,
        };
        let old = now.as_ref().map_or(old, |d| &d.value);
        if old["replaced"]["ready_run"].is_string() {
            // Its rebuild answers the ask. A `fresh` build of the work would be a second one.
            ensure!(
                way == "again",
                "already replaced by {0}; name that build, and see `hgl-ai build status {0}`",
                field(&old["replaced"], "by")?
            );
            let by = self.linked(h.as_ref(), old).await?;
            return Ok(Reply {
                value: Some(json!({"id":by})),
                ..Reply::accepted()
            });
        }
        let mut r = self.initial(h.as_ref(), &id, old["asked"].clone());
        date(h.as_ref(), m, &mut r).await?;
        if !old["asked_order"].is_null() {
            r["asked_order"] = old["asked_order"].clone();
        }
        if r["compile_only"]["keep"].is_object() {
            r["reservation_parent"] = old["id"].clone();
        }
        ensure!(
            way != "without" || r["compile_only"].is_null(),
            "cannot omit a compile-only step"
        );
        let leader = match &now {
            Some(d) if work(old) == old["id"] => d.clone(),
            _ => get(h.as_ref(), work(old)).await?,
        };
        let anew = way == "again" && self.placed_anew(h.as_ref(), old).await?;
        ensure!(
            leader.value["host"] == self.lane.cfg.host || anew,
            "the builder of {} has this work; if it will not come back, ask for a new build",
            field(&leader.value, "host")?
        );
        if way == "without" {
            r["without"] = field(&m.body, "value")?.into();
        } else if !old["without"].is_null() {
            r["without"] = old["without"].clone();
        }
        if way == "again" {
            if m.env.sender == "coordinator"
                && let Some(reason) = cancel::reason(h.as_ref(), old).await?
            {
                bail!(reason);
            }
            repeats(&mut r, m, old);
        } else if way == "fresh" {
            r["replaces"] = leader.value["id"].clone();
        }
        // Only this build itself, saved by an earlier delivery, was looked at before.
        let saved = h.doc_get(&key(&id)).await?;
        let known = saved.is_some_and(|s| same_build(&s.value, &r, &self.lane.cfg.host));
        if !known {
            if way == "again"
                && let Some(by) = self.superseded(h.as_ref(), old).await?
            {
                bail!(superseded::reason(&by));
            }
            self.stamp(h.as_ref(), &mut r).await?;
        }
        if known {
            // Submitted again as it is.
        } else if accepted::is_placed(old) && m.env.kind != "req.builder.again" {
            let request = &r["asked"]["request"];
            let budget = self.budget_for(h.as_ref(), old).await?;
            let same = ready::For::Same;
            self.verify_ready(h.as_ref(), request, &Value::Null, same, budget.as_ref())
                .await?;
            r[accepted::reason_key(old)] = "fresh build on the original artifact host".into();
        } else if way == "again"
            && let Some(budget) = self.budget_for(h.as_ref(), &r).await?
        {
            // However the retry came here, this pair must be one for the rebuild. The tester
            // beside it runs the tests, as of every placed Ready.
            let (request, same) = (&r["asked"]["request"], ready::For::Same);
            self.verify_ready(h.as_ref(), request, &Value::Null, same, Some(&budget))
                .await?;
            r["ready_placement"] = "retry of the rebuild on this host".into();
        } else {
            // Only a new placement elects a host. A pass to the saved host
            // says nothing about which builders can serve the original ask.
            let retry = (anew && m.env.kind == "req.builder.again").then_some(m);
            self.validate_local(h.as_ref(), &r["asked"], r["without"].as_str(), retry)
                .await?;
        }
        match way {
            "fresh" => {
                ensure!(
                    judged(old),
                    "no result to replace; `hgl-ai build again {}` asks for one",
                    field(old, "id")?
                );
                let _marking = self.marking.lock().await;
                let replaced = &leader.value["replaced"];
                let borrowed = work(old) != old["id"]
                    && old["ready_placement"].is_string()
                    && (replaced.is_null() || replaced["override"] == m.env.id);
                let replaces =
                    replace_work(h.as_ref(), m, leader, &id, &r, borrowed.then_some(old));
                if let Err(error) = replaces.await {
                    // Each of the two writes can have taken effect. A refusal leaves neither,
                    // and otherwise the note stays until the replacement is submitted.
                    let took = self.finish_submission(h.as_ref(), &id, || async {
                        settle_fresh(h.as_ref(), field(old, "id")?).await?;
                        let work = get(h.as_ref(), work(old)).await?.value;
                        Ok(work["replaced"]["override"] == m.env.id)
                    });
                    if !took.await? {
                        return Err(error);
                    }
                }
            }
            "without" => {
                ensure!(!pending(old), "build still pending");
                ensure!(
                    old["purpose"] == "artifact" && old["without"].is_null(),
                    "requires a complete artifact build"
                );
                let step = field(&m.body, "value")?;
                ensure!(
                    step == "pack"
                        || old["planned"].as_array().map_or_else(
                            || old["steps"]
                                .as_array()
                                .is_some_and(|rows| rows.iter().any(|s| s["name"] == step)
                                    || rows.is_empty() && !judged(old)),
                            |rows| rows.iter().any(|s| s == step)
                        ),
                    "unknown step"
                );
            }
            _ => ensure!(
                !pending(old)
                    && (!judged(old)
                        || rebuild::overridden(old)
                        || rebuild::overridden(&leader.value)),
                "build is still in force; `hgl-ai build override fresh {} --reason TEXT` replaces it",
                field(old, "id")?
            ),
        }
        if way == "fresh" {
            let of = field(&r, "replaces")?.to_owned();
            let reply = self.submit_replacement(&h, &of, r).await;
            // Now, as the ID was not reserved and could change.
            let old = field(old, "id")?;
            self.finish_submission(h.as_ref(), old, || settle_fresh(h.as_ref(), old))
                .await?;
            return reply;
        }
        self.submit(h, r).await
    }

    /// `fresh` of the placed Ready `old`, which borrowed its result: its own record says first
    /// that this one is about to answer it, so that the fence of its tester cannot too.
    async fn note_fresh(h: &dyn Hub, m: &Message, old: &Value) -> Result<()> {
        loop {
            let mut d = get(h, field(old, "id")?).await?;
            let replaced = &d.value["replaced"];
            let now = replaced["by"].as_str().unwrap_or("another");
            ensure!(
                replaced.is_null() || replaced["override"] == m.env.id,
                "already replaced by {now}; name that build, and see `hgl-ai build status {now}`"
            );
            if !replaced.is_null() {
                return Ok(());
            }
            if d.value["freshening"].is_string() && d.value["freshening"] != m.env.id {
                let id = field(old, "id")?;
                settle_fresh(h, id).await?;
                ensure!(
                    get(h, id).await?.value["freshening"].is_null(),
                    "another fresh build is pending"
                );
                continue;
            }
            d.value["freshening"] = m.env.id.clone().into();
            match h.doc_update(&d.name, d.value, d.revision).await {
                Ok(_) => return Ok(()),
                Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// The rebuild that the fence of the placed Ready `id` has linked. Without one the record
    /// gets a new revision. A fence that read the former one looks again, and finds that the
    /// work is replaced.
    pub(super) async fn linked_or_kept(&self, h: &dyn Hub, id: &str) -> Result<Option<String>> {
        loop {
            let d = get(h, id).await?;
            if let Some(by) = rebuild::rebuild_of(&d.value) {
                return Ok(Some(by.to_owned()));
            }
            match h.doc_update(&d.name, d.value, d.revision).await {
                Ok(_) => return Ok(None),
                Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// After `fresh` of `old`: ask again for each other request whose answer was the result
    /// that is now replaced, where its asker has asked nothing since (hgl-ai#3847). Each
    /// takes over the new result. Gives the new builds, and the old ones that still need
    /// `again`.
    pub(super) async fn answer_again(
        &self,
        h: &Bus,
        m: &Message,
        old: &Value,
    ) -> Result<(Vec<String>, Vec<String>)> {
        let history = self.history(h.as_ref()).await?;
        let mut rows = values(&history);
        let next = |r: &Value| next_id(m, &format!("fresh-{}", r["id"]));
        // After a redelivery these are there already.
        let mut own: BTreeSet<_> = rows.iter().map(|r| next(r)).collect();
        own.extend(replacement_by(h.as_ref(), m, old).await?);
        rows.retain(|r| {
            r["asked"]["request"].is_object()
                && r["id"].as_str().is_some_and(|id| !own.contains(id))
        });
        // The ids begin with the time of the ask.
        rows.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
        let mut last = BTreeMap::new();
        for r in rows {
            let of = [
                "repo",
                "unit",
                "purpose",
                "platform",
                "arch",
                "notify",
                "notify_parts",
            ];
            let asker = (task_issue(r), of.map(|k| r[k].to_string()));
            last.insert(asker, r);
        }
        let (mut answers, mut left) = (Vec::new(), Vec::new());
        last.retain(|_, r| {
            work(r) == work(old) && r["id"] != old["id"] && judged(r) && r["gone"] != true
        });
        for r in last.into_values() {
            let id = field(r, "id")?;
            // Its tester's fence has a rebuild under way, which uses no former result.
            if r["ready_placement"].is_string()
                && let Some(by) = self.linked_or_kept(h.as_ref(), id).await?
            {
                answers.push(by);
                continue;
            }
            if r["host"] != self.lane.cfg.host {
                left.push(id.to_owned());
                continue;
            }
            let by = next(r);
            let again = self.again_as(h.clone(), m, r, "again", by.clone());
            match again.await {
                Ok(_) => answers.push(by),
                Err(error) => {
                    tracing::warn!(%id, %error, "a build is not answered again");
                    left.push(id.to_owned());
                }
            }
        }
        Ok((answers, left))
    }
}
