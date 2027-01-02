//! A build that starts needs the list of all builds. Where the hub gives none that is whole,
//! the build waits and asks again, and its record says so (hgl-ai#8747).
use super::*;

/// The list of builds could not be read. The hub's own error is its source.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(super) struct Unlisted(String);

impl Unlisted {
    /// `None`: an error that another try does not change.
    pub(super) fn of(error: &HubError) -> Option<Self> {
        let HubError::Unreachable { reason, .. } = error else {
            return None;
        };
        // The kit has no kind of its own for a hub that answers (hgl-ai#8772).
        Some(Self(if reason.ends_with("no read of it was whole") {
            "the hub answered, but its list of builds could not be read whole".into()
        } else {
            format!("the list of builds could not be read: {error}")
        }))
    }
}

/// The `reason` of a build that waits, for `error`.
pub(super) fn waits_for(error: &anyhow::Error) -> String {
    format!("{error}; it is read again")
}

/// The held copy of every build record.
#[derive(Default)]
pub(super) struct Builds {
    held: tokio::sync::OnceCell<hgl_ai_kit::Held>,
    /// For each next read, whether the hub gives it incomplete as it does on NATS: the
    /// scripted hub has no such read.
    #[cfg(test)]
    pub(super) incomplete: Mutex<std::collections::VecDeque<bool>>,
}

impl Builds {
    pub(super) async fn newest(
        &self,
        h: &dyn Hub,
    ) -> std::result::Result<hgl_ai_kit::HeldDocs, HubError> {
        let held = self.held.get_or_try_init(|| h.doc_hold(PREFIX)).await?;
        let docs = held.newest().await;
        #[cfg(test)]
        if self.incomplete.lock().unwrap().pop_front() == Some(true) {
            return Err(HubError::Unreachable {
                url: "nats://hub".into(),
                reason: "reading $KV.doc_builder.build.>: no read of it was whole".into(),
            });
        }
        docs
    }
}

/// The job has no more to do with the build: it has ended, or stays queued for the next builder.
#[derive(Debug, thiserror::Error)]
#[error("the build is left")]
pub(super) struct Left;

/// What the record of a waiting build says on the hub beyond its [`Doc`] here.
#[derive(Default)]
pub(super) struct ListWait {
    /// The last statement that the hub has or may have.
    sent: Option<Value>,
    /// Its write failed, so the hub may have it or not.
    unsure: bool,
    /// The build has its place already, so its author's wait for one is over.
    placed: bool,
}

/// Do the read `$read` of a starting build until the list of builds is there.
macro_rules! listed {
    ($worker:expr, $h:expr, $doc:expr, $cancel:expr, $read:expr) => {{
        let mut wait = listed::ListWait::default();
        loop {
            match $worker.unless_ended($cancel, $read).await {
                Err(error) if error.is::<listed::Unlisted>() => {
                    let pause = $worker.wait_for_list($h, $doc, $cancel, &mut wait, error);
                    pause.await?;
                }
                read => {
                    let got = read?;
                    let end = $worker.end_list_wait($h, $doc, &mut wait);
                    $worker.unless_ended($cancel, end).await?;
                    break got;
                }
            }
        }
    }};
}
pub(super) use listed;

impl Worker {
    /// `read`, unless the build is stopped or a successor has it first.
    pub(super) async fn unless_ended<T>(
        &self,
        cancel: &Cancel,
        read: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        tokio::select! {
            biased;
            read = read => read,
            () = cancelled(cancel) => bail!("ended"),
            () = cancelled(&self.fenced) => bail!("successor took over"),
        }
    }

    /// [`Self::unit_turn`] of the announced build `d`, and whether its record says that it
    /// waited. The caller's next write clears that: one between the decision and that write
    /// would make the announcement newer than a peer's that came after the decision, and both
    /// would start.
    pub(super) async fn listed_unit_turn(
        &self,
        h: &dyn Hub,
        d: &mut Doc,
        cancel: &Cancel,
    ) -> Result<(landing::UnitTurn, bool)> {
        let mut wait = ListWait {
            placed: true,
            ..Default::default()
        };
        loop {
            match self.unless_ended(cancel, self.unit_turn(h, d)).await {
                Err(error) if error.is::<Unlisted>() => {
                    self.wait_for_list(h, d, cancel, &mut wait, error).await?;
                }
                turn => return Ok((turn?, wait.sent.is_some())),
            }
        }
    }

    /// A read of the starting build `d` lacked the list, for `error`: say so and wait until it
    /// is to be done again. The statement is only on the hub: what `d` has unsaved stays as it
    /// is. Afterwards `d` has the revision of the statement.
    pub(super) async fn wait_for_list(
        &self,
        h: &dyn Hub,
        d: &mut Doc,
        cancel: &Cancel,
        wait: &mut ListWait,
        error: anyhow::Error,
    ) -> Result<()> {
        tracing::warn!(build = %d.name, %error, "a build waits for the list of builds");
        let queued = d.value["status"] == "queued";
        let (row, placed) = (d.value.clone(), wait.placed);
        let pause = async {
            self.state_list_wait(h, d, wait, &error).await;
            self.result_pause(h).await;
            while let Err(error) = self.settle_list_wait(h, d, wait).await {
                if !is_away(&error) {
                    return Err(error);
                }
                self.result_pause(h).await;
            }
            Ok(())
        };
        let stops = async {
            match queued {
                true => self.none_starts().await,
                false => std::future::pending().await,
            }
        };
        let waited_out = async {
            match queued && !placed {
                true => self.waits_out(h, &row).await,
                false => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            () = stops => {}
            () = waited_out => {
                let id = field(&row, "id")?;
                let name = key(id);
                let mut doc = self.insist(h, id, || self.stated(h, &name)).await?;
                // The setting can have changed since. Then the build is looked at again.
                let ended = self.end_without_place(h, &mut Row::of(&mut doc)).await?;
                if !ended {
                    (d.revision, wait.unsure) = (doc.revision, false);
                    return Ok(());
                }
                return Err(Left.into());
            }
            paused = self.unless_ended(cancel, pause) => return paused,
        }
        // No peer may wait for a start that does not come.
        let announced = d.value.as_object_mut().unwrap().remove("starting_unit");
        if (announced.is_some() || wait.sent.is_some())
            && let Err(error) = self.clear_list_wait(h, d, wait).await
        {
            tracing::warn!(build = %d.name, %error, "the next builder clears what it waited for");
        }
        Err(Left.into())
    }

    /// Nothing acts on the statement, so a failed write ends no build.
    async fn state_list_wait(
        &self,
        h: &dyn Hub,
        d: &mut Doc,
        wait: &mut ListWait,
        error: &anyhow::Error,
    ) {
        if self.fenced.is_cancelled() || wait.sent.is_some() && !wait.unsure {
            return;
        }
        if let Err(error) = self.settle_list_wait(h, d, wait).await {
            tracing::warn!(build = %d.name, %error, "could not state what a build waits for");
            return;
        }
        let mut shown = d.value.clone();
        if shown["status"] == "running" {
            deadline::progress(h, &mut shown, "read: list of builds");
        }
        shown["reason"] = waits_for(error).into();
        // Before the write: this can be dropped while the hub has not answered.
        (wait.sent, wait.unsure) = (Some(shown.clone()), true);
        match h.doc_update(&d.name, shown, d.revision).await {
            Ok(revision) => {
                d.revision = revision;
                wait.unsure = false;
            }
            Err(error) => {
                if matches!(error, HubError::Conflict { .. }) {
                    (wait.sent, wait.unsure) = (None, false);
                }
                tracing::warn!(build = %d.name, %error, "could not state what a build waits for");
            }
        }
    }

    /// Know the revision of `d` after a write with no answer. A record with another writer
    /// keeps the old one, so that the next write of the build fails.
    async fn settle_list_wait(&self, h: &dyn Hub, d: &mut Doc, wait: &mut ListWait) -> Result<()> {
        if wait.unsure {
            let now = h.doc_get(&d.name).await?.context("lost build record")?;
            if Some(&now.value) == wait.sent.as_ref() {
                d.revision = now.revision;
            } else if now.value == d.value {
                // The hub did not get it, so the next try states it again.
                d.revision = now.revision;
                wait.sent = None;
            }
            wait.unsure = false;
        }
        Ok(())
    }

    async fn clear_list_wait(&self, h: &dyn Hub, d: &mut Doc, wait: &mut ListWait) -> Result<()> {
        self.settle_list_wait(h, d, wait).await?;
        (wait.sent, wait.unsure) = (Some(d.value.clone()), true);
        self.save(h, d).await?;
        (wait.sent, wait.unsure) = (None, false);
        Ok(())
    }

    /// The build goes on, and its next write needs the revision: so this one is made sure.
    pub(super) async fn end_list_wait(
        &self,
        h: &dyn Hub,
        d: &mut Doc,
        wait: &mut ListWait,
    ) -> Result<()> {
        while wait.sent.is_some() {
            match self.clear_list_wait(h, d, wait).await {
                Err(error) if is_away(&error) => {
                    tracing::warn!(build = %d.name, %error, "the end of a wait is stated again");
                    self.result_pause(h).await;
                }
                done => return done,
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn only_an_unread_list_is_waited_for_and_its_text_says_what_happened() {
    let away = |reason: &str| HubError::Unreachable {
        url: "nats://hub".into(),
        reason: reason.into(),
    };
    let text = |error: &HubError| Unlisted::of(error).map(|e| e.to_string());
    let partial = text(&away(
        "reading $KV.doc_builder.build.>: no read of it was whole",
    ));
    assert_eq!(
        partial.as_deref(),
        Some("the hub answered, but its list of builds could not be read whole")
    );
    let gone = text(&away("no route")).unwrap();
    assert!(
        gone.contains("no route") && !gone.contains("answered"),
        "{gone}"
    );
    assert_eq!(text(&HubError::Invalid("bad".into())), None);
}
