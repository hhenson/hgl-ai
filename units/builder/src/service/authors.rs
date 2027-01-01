//! An author's own build that finds no place, or that the operator ends (hgl-ai#8303). Its
//! end is an answer: the author gets a note, and the coordinator gets no second build for it.
//! `waits.author_wait` switches this on, since the readers of that note have to know it first.
use super::*;
use hgl_ai_kit::{Check, clock::Time};

const CHECK: &str = "author builds";

/// The operator's word that the build `id` is not to be made again, until it has ended.
fn wish_doc(id: &str) -> String {
    format!("doc.builder.author-end.{id}")
}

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

    /// The operator ends the build `id`. Say so before its job is stopped: whoever writes the
    /// end reads this.
    pub(super) async fn wish_end(&self, h: &dyn Hub, id: &str, reason: &str) -> Result<()> {
        if self.lane.cfg.waits.get().author_wait.is_zero() {
            return Ok(());
        }
        let row = h.doc_get(&key(id)).await?;
        if row.is_some_and(|d| pending(&d.value) && answerable(&d.value)) {
            owner::replace(h, &wish_doc(id), json!({"reason":reason})).await?;
        }
        Ok(())
    }

    /// The build `id` has its end, or keeps its result.
    pub(super) async fn forget_wish(&self, h: &dyn Hub, id: &str) -> Result<()> {
        let name = wish_doc(id);
        while let Some(wish) = h.doc_get(&name).await? {
            match h.doc_delete(&name, wish.revision).await {
                Ok(()) => break,
                Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    /// Before the end `r` is written: if the operator wished it, it is the last word.
    pub(super) async fn obey_wish(&self, h: &dyn Hub, r: &mut Value) -> Result<()> {
        if judged(r) || !answerable(r) {
            return Ok(());
        }
        if let Some(wish) = h.doc_get(&wish_doc(field(r, "id")?)).await? {
            let why = field(&wish.value, "reason")?;
            answer(h, r, &format!("ended by the operator: {why}"));
        }
        Ok(())
    }
}
