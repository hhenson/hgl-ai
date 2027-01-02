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

/// This builder stops, and the queued build that waited stays for the next one.
#[derive(Debug, thiserror::Error)]
#[error("the build stays queued")]
pub(super) struct LeftQueued;

/// What the record of a waiting build says on the hub beyond its [`Doc`] here.
#[derive(Default)]
pub(super) struct ListWait {
    /// The last statement that the hub has or may have.
    sent: Option<Value>,
    /// Its write failed, so the hub may have it or not.
    unsure: bool,
}

/// Do the read `$read` of a starting build until the list of builds is there.
macro_rules! listed {
    ($worker:expr, $h:expr, $doc:expr, $cancel:expr, $read:expr) => {{
        let mut wait = listed::ListWait::default();
        loop {
            let read = $worker.unless_ended($cancel, $read).await;
            let read = $worker.listed($h, $doc, $cancel, &mut wait, read);
            if let Some(got) = read.await? {
                break got;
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

    /// The answer of `read`. `None`: it lacked the list, the pause is over, and it is to be
    /// done again. The statement is only on the hub: what `d` has unsaved stays as it is.
    pub(super) async fn listed<T>(
        &self,
        h: &dyn Hub,
        d: &mut Doc,
        cancel: &Cancel,
        wait: &mut ListWait,
        read: Result<T>,
    ) -> Result<Option<T>> {
        let error = match read {
            Err(error) if error.is::<Unlisted>() => error,
            Err(error) => return Err(error),
            Ok(got) => {
                self.unless_ended(cancel, self.end_list_wait(h, d, wait))
                    .await?;
                return Ok(Some(got));
            }
        };
        tracing::warn!(build = %d.name, %error, "a build waits for the list of builds");
        let queued = d.value["status"] == "queued";
        let pause = async {
            self.state_list_wait(h, d, wait, &error).await;
            self.result_pause(h).await;
            anyhow::Ok(())
        };
        let left = async {
            match queued {
                true => self.none_starts().await,
                false => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            () = left => {}
            paused = self.unless_ended(cancel, pause) => return paused.map(|()| None),
        }
        // No peer may wait for a start that does not come.
        let announced = d.value.as_object_mut().unwrap().remove("starting_unit");
        if (announced.is_some() || wait.sent.is_some())
            && let Err(error) = self.clear_list_wait(h, d, wait).await
        {
            tracing::warn!(build = %d.name, %error, "the next builder clears what it waited for");
        }
        Err(LeftQueued.into())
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
        shown["reason"] = format!("{error}; it is read again").into();
        // Before the write: this can be dropped while the hub has not answered.
        (wait.sent, wait.unsure) = (Some(shown.clone()), true);
        match h.doc_update(&d.name, shown, d.revision).await {
            Ok(revision) => {
                d.revision = revision;
                wait.unsure = false;
            }
            Err(error) => {
                if matches!(error, HubError::Conflict { .. }) {
                    *wait = ListWait::default();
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
            if Some(&now.value) == wait.sent.as_ref() || now.value == d.value {
                d.revision = now.revision;
            }
            wait.unsure = false;
        }
        Ok(())
    }

    async fn clear_list_wait(&self, h: &dyn Hub, d: &mut Doc, wait: &mut ListWait) -> Result<()> {
        self.settle_list_wait(h, d, wait).await?;
        (wait.sent, wait.unsure) = (Some(d.value.clone()), true);
        self.save(h, d).await?;
        *wait = ListWait::default();
        Ok(())
    }

    /// The build goes on, and its next write needs the revision: so this one is made sure.
    async fn end_list_wait(&self, h: &dyn Hub, d: &mut Doc, wait: &mut ListWait) -> Result<()> {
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
