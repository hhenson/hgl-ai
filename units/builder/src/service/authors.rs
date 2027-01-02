//! An author's own build that finds no place, or that the operator ends (hgl-ai#8303). Its
//! end is an answer: the author gets a note, and the coordinator gets no second build for it.
//! `waits.author_wait` switches this on, since the readers of that note have to know it first.
use super::*;
use hgl_ai_kit::{Check, clock::Time};

const CHECK: &str = "author builds";

/// Whether an implementor asked for the `iterate` build `r`, by parts that a note can go to.
fn answerable(r: &Value) -> bool {
    superseded::by_author(r)
        && r["notify_parts"]["kind"] == "worker"
        && r["notify_parts"]["role"] == "impl"
}

pub(super) fn no_place(host: &str, waited: std::time::Duration) -> String {
    format!(
        "no place on {host} after {}s: hand in, or go on without it",
        waited.as_secs()
    )
}

fn by_operator(reason: &str) -> String {
    format!("ended by the operator: {reason}")
}

/// `r` ends here for good, and its author is told why.
pub(super) fn answer(h: &dyn Hub, r: &mut Value, reason: &str) {
    not_run(h, r, reason, Some("ended"));
    r["note_owed"] = true.into();
}

fn since(r: &Value) -> Option<Time> {
    r["started_at"].as_str().and_then(crate::parse_stamp)
}

/// The queued builds of authors, by ID, and since when each waits.
pub(super) type Waiting = Arc<Mutex<BTreeMap<String, Time>>>;

/// One of them, until this is dropped.
pub(super) struct Waits<'a>(&'a Worker, String);

impl Drop for Waits<'_> {
    fn drop(&mut self) {
        self.0.authors.lock().unwrap().remove(&self.1);
        self.0.slots.look_again();
    }
}

impl Worker {
    pub(super) fn author_waits(&self, r: &Value) -> Option<Waits<'_>> {
        let (id, at) = (r["id"].as_str()?, since(r)?);
        superseded::by_author(r).then(|| {
            self.authors.lock().unwrap().insert(id.into(), at);
            Waits(self, id.into())
        })
    }

    /// Since when the oldest of them waits, and which it is.
    pub(super) fn oldest_author(&self) -> Option<(Time, String)> {
        let authors = self.authors.lock().unwrap();
        authors.iter().map(|(id, at)| (*at, id.clone())).min()
    }

    pub(super) fn authors_check(&self, now: Time) -> Check {
        let Some((at, id)) = self.oldest_author() else {
            return Check::ok(CHECK, "none waits for a place");
        };
        let age = (now - at).to_std().unwrap_or_default();
        let limit = self.lane.cfg.waits.get().author_late;
        let text = format!(
            "the oldest, {id}, has waited for a place for {}s",
            age.as_secs()
        );
        if age <= limit {
            return Check::ok(CHECK, text);
        }
        Check::warn(
            CHECK,
            format!(
                "{text}, over {}s (builder.waits.author_late)",
                limit.as_secs()
            ),
            format!(
                "`hgl-ai build override end --authors {} --reason TEXT` ends all that wait there",
                self.lane.cfg.host
            ),
        )
    }

    /// How long the queued build `r` of an author has waited, once that is over
    /// `waits.author_wait`.
    pub(super) fn waited_out(&self, h: &dyn Hub, r: &Value) -> Option<std::time::Duration> {
        let limit = self.lane.cfg.waits.get().author_wait;
        if limit.is_zero() || !answerable(r) {
            return None;
        }
        let age = (h.clock().now() - since(r)?).to_std().ok()?;
        (age >= limit).then_some(age)
    }

    /// Wait for [`Self::waited_out`], through each change of the setting.
    pub(super) async fn waits_out(&self, h: &dyn Hub, r: &Value) {
        let mut settings = self.lane.cfg.waits.changes();
        let (Some(from), true) = (since(r), answerable(r)) else {
            return std::future::pending().await;
        };
        let clock = h.clock();
        loop {
            let limit = settings.borrow_and_update().in_force.author_wait;
            let end = chrono::Duration::from_std(limit)
                .ok()
                .filter(|by| !by.is_zero())
                .and_then(|by| from.checked_add_signed(by));
            let over = async {
                match end {
                    Some(end) => clock.until(end).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                () = over => return,
                changed = settings.changed() => {
                    if changed.is_err() {
                        return std::future::pending().await;
                    }
                }
            }
        }
    }

    /// The operator ends the build `id`. Say so in the ask for its end before its job is
    /// stopped: whoever writes the end reads the reason there, also after a restart. `false`:
    /// the end is no answer, or the build is of another host. The builder of that host would
    /// obey the ask also if the end is refused here, so [`Worker::end_of_gone`] takes the
    /// reason itself.
    pub(super) async fn wish_end(&self, h: &dyn Hub, id: &str, reason: &str) -> Result<bool> {
        let row = h.doc_get(&key(id)).await?;
        let wished = row.is_some_and(|d| {
            d.value["host"] == self.lane.cfg.host && pending(&d.value) && self.answers(&d.value)
        });
        if wished {
            let ask = json!({"id":id,"reason":reason});
            owner::replace(h, &handover::end_doc(id), ask).await?;
        }
        Ok(wished)
    }

    /// Whether an end of the build `r` without a result is an answer to its author.
    pub(super) fn answers(&self, r: &Value) -> bool {
        !self.lane.cfg.waits.get().author_wait.is_zero() && answerable(r)
    }

    /// `r` ends without its builder, for the operator's `reason`.
    pub(super) fn end_for(&self, h: &dyn Hub, r: &mut Value, reason: &str) {
        if self.answers(r) {
            answer(h, r, &by_operator(reason));
            self.takes_note(h, r);
        }
    }

    /// Have the owed note of `r` told from here: its readers take it only from the host that
    /// the record names. The former host stays in `away` and `moved`, so that its builder
    /// frees what it has of the build. `false`: this host has the record already.
    pub(super) fn takes_note(&self, h: &dyn Hub, r: &mut Value) -> bool {
        let here = &self.lane.cfg.host;
        if r["note_owed"] != true || r["host"] == *here {
            return false;
        }
        let from = r["host"].clone();
        absent::moves(h, r, &from, false);
        if r["away"].is_null() {
            r["away"] = from;
        }
        r["host"] = here.clone().into();
        // Both are of the former builder alone.
        for k in ["taking_tree", "owner"] {
            r.as_object_mut().unwrap().remove(k);
        }
        true
    }

    /// The record of the ended build `id`, once this builder has it if it owes a note that is
    /// not out. Of two builders that tell, the last one to write has the record.
    pub(super) async fn take_note(&self, h: &dyn Hub, id: &str) -> Result<Doc> {
        loop {
            let mut d = get(h, id).await?;
            if d.value["published"] == true || !self.takes_note(h, &mut d.value) {
                return Ok(d);
            }
            match h.doc_update(&d.name, d.value.clone(), d.revision).await {
                Ok(revision) => {
                    d.revision = revision;
                    return Ok(d);
                }
                Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Before the end `r` is written: if the operator wished it, it is the last word.
    pub(super) async fn obey_wish(&self, h: &dyn Hub, r: &mut Value) -> Result<()> {
        if judged(r) || !answerable(r) {
            return Ok(());
        }
        let ask = h.doc_get(&handover::end_doc(field(r, "id")?)).await?;
        if let Some(why) = ask.as_ref().and_then(|d| d.value["reason"].as_str()) {
            answer(h, r, &by_operator(why));
        }
        Ok(())
    }
}
