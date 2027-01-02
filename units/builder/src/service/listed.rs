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

const AGAIN: &str = "; it is read again";

/// The `reason` of a build that waits, for `error`.
pub(super) fn waits_for(error: &anyhow::Error) -> String {
    format!("{error}{AGAIN}")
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
    /// The hub has the statement.
    pub(super) stated: bool,
    /// A write with no answer: its value, and whether that has the statement.
    unsure: Option<(Value, bool)>,
}

/// Why a queued build waits no longer, though it has no list.
pub(super) enum Leave {
    /// This builder starts no more builds.
    Closing,
    /// Its author has waited for a place too long.
    WaitedOut,
}

/// Do the read `$read` of a starting build until the list of builds is there. The whole of it
/// ends with a stop, and for a queued build also as [`Leave`] says: the reads, the pauses and
/// the writes. `$placed`: the build has its place already. `$end`: what ends the statement.
macro_rules! listed {
    ($worker:expr, $h:expr, $doc:expr, $cancel:expr, $read:expr) => {{
        let mut wait = listed::ListWait::default();
        listed!(
            wait,
            false,
            $worker,
            $h,
            $doc,
            $cancel,
            $read,
            $worker.end_list_wait($h, $doc, &mut wait)
        )
    }};
    ($wait:ident, $placed:expr, $worker:expr, $h:expr, $doc:expr, $cancel:expr, $read:expr, $end:expr) => {
        loop {
            let row = $doc.value.clone();
            let read = async {
                loop {
                    match $read.await {
                        Err(error) if error.is::<listed::Unlisted>() => {
                            $worker.wait_for_list($h, $doc, &mut $wait, error).await?;
                        }
                        read => {
                            let got = read?;
                            $end.await?;
                            break anyhow::Ok(got);
                        }
                    }
                }
            };
            let done = tokio::select! {
                biased;
                // A limit that is due goes before another try that is due with it.
                why = $worker.leaves($h, &row, $placed) => Err(why),
                got = $worker.unless_ended($cancel, read) => Ok(got?),
            };
            match done {
                Ok(got) => break got,
                Err(why) => {
                    // A stop goes before both.
                    anyhow::ensure!(!$cancel.is_cancelled(), "ended");
                    $worker.leave_unlisted($h, $doc, &mut $wait, why).await?
                }
            }
        }
    };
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
        let mut wait = ListWait::default();
        let none = || std::future::ready(anyhow::Ok(()));
        let turn = listed!(wait, true, self, h, d, cancel, self.unit_turn(h, d), none());
        Ok((turn, wait.stated))
    }

    /// Wait until the build `row` is to be left without the list. Never for one that runs.
    pub(super) async fn leaves(&self, h: &dyn Hub, row: &Value, placed: bool) -> Leave {
        if row["status"] != "queued" {
            return std::future::pending().await;
        }
        let waited_out = async {
            match placed {
                true => std::future::pending().await,
                false => self.waits_out(h, row).await,
            }
        };
        tokio::select! {
            biased;
            () = self.none_starts() => Leave::Closing,
            () = waited_out => Leave::WaitedOut,
        }
    }

    /// Leave the queued build `d`, for `why`. `Ok`: it is to be looked at again.
    pub(super) async fn leave_unlisted(
        &self,
        h: &dyn Hub,
        d: &mut Doc,
        wait: &mut ListWait,
        why: Leave,
    ) -> Result<()> {
        match why {
            Leave::Closing => {
                // No peer may wait for a start that does not come.
                let announced = d.value.as_object_mut().unwrap().remove("starting_unit");
                let clear = self.clear_list_wait(h, d, wait, announced.is_some());
                if let Err(error) = clear.await {
                    tracing::warn!(build = %d.name, %error, "the next builder clears what it waited for");
                }
            }
            Leave::WaitedOut => {
                let id = field(&d.value, "id")?.to_owned();
                loop {
                    // A write of this wait can have been cut short, and can still arrive.
                    let mut now = self.insist(h, &id, || self.stated(h, &d.name)).await?;
                    let revision = now.revision;
                    match self.end_waited_out(h, &mut now).await {
                        Err(error)
                            if matches!(error.downcast_ref(), Some(HubError::Conflict { .. })) => {}
                        Err(error) if is_away(&error) => self.result_pause(h).await,
                        Ok(false) => {
                            // The setting has changed since.
                            let reason = now.value["reason"].as_str().unwrap_or_default();
                            wait.stated = reason.ends_with(AGAIN);
                            (d.revision, wait.unsure) = (revision, None);
                            return Ok(());
                        }
                        ended => {
                            ended?;
                            break;
                        }
                    }
                }
            }
        }
        Err(Left.into())
    }

    /// The normal end of an author's build without a place, but for a task that is over: that
    /// has no author to answer.
    async fn end_waited_out(&self, h: &dyn Hub, d: &mut Doc) -> Result<bool> {
        if self.moved_task_over(h, &d.value).await? {
            waits_no_more(&mut d.value);
            d.value["not_run_cause"] = "ended".into();
            self.conclude(h, d.clone(), Some(absent::TASK_OVER)).await?;
            return Ok(true);
        }
        self.end_without_place(h, &mut Row::of(d)).await
    }

    /// A read of the starting build `d` lacked the list, for `error`: say so and wait until it
    /// is to be done again. The statement is only on the hub: what `d` has unsaved stays as it
    /// is. Afterwards `d` has the revision of the statement.
    pub(super) async fn wait_for_list(
        &self,
        h: &dyn Hub,
        d: &mut Doc,
        wait: &mut ListWait,
        error: anyhow::Error,
    ) -> Result<()> {
        tracing::warn!(build = %d.name, %error, "a build waits for the list of builds");
        if let Err(error) = self.state_list_wait(h, d, wait, &error).await {
            // Nothing acts on the statement, so a failed write ends no build.
            tracing::warn!(build = %d.name, %error, "could not state what a build waits for");
        }
        self.result_pause(h).await;
        while let Err(error) = self.settle_list_wait(h, d, wait).await {
            if !is_away(&error) {
                return Err(error);
            }
            self.result_pause(h).await;
        }
        Ok(())
    }

    async fn state_list_wait(
        &self,
        h: &dyn Hub,
        d: &mut Doc,
        wait: &mut ListWait,
        error: &anyhow::Error,
    ) -> Result<()> {
        self.settle_list_wait(h, d, wait).await?;
        if wait.stated {
            return Ok(());
        }
        // The read goes before the fence in `unless_ended`, and the record is the successor's.
        ensure!(!self.fenced.is_cancelled(), "successor took over");
        let mut shown = d.value.clone();
        if shown["status"] == "running" {
            deadline::progress(h, &mut shown, "read: list of builds");
        }
        shown["reason"] = waits_for(error).into();
        // Before the write: this can be dropped while the hub has not answered.
        wait.unsure = Some((shown.clone(), true));
        match h.doc_update(&d.name, shown, d.revision).await {
            Ok(revision) => {
                d.revision = revision;
                *wait = ListWait {
                    stated: true,
                    unsure: None,
                };
                Ok(())
            }
            Err(error) => {
                if matches!(error, HubError::Conflict { .. }) {
                    wait.unsure = None;
                }
                Err(error.into())
            }
        }
    }

    /// Know the revision of `d` after a write with no answer, and what the hub has. A record
    /// with another writer keeps the old one, so that the next write of the build fails.
    async fn settle_list_wait(&self, h: &dyn Hub, d: &mut Doc, wait: &mut ListWait) -> Result<()> {
        let Some((value, states)) = &wait.unsure else {
            return Ok(());
        };
        let now = h.doc_get(&d.name).await?.context("lost build record")?;
        // Not by the value of `d`, which can have more than was ever saved.
        if now.revision != d.revision && now.value == *value {
            (d.revision, wait.stated) = (now.revision, *states);
        }
        wait.unsure = None;
        Ok(())
    }

    /// `write`: also where the hub has no statement.
    async fn clear_list_wait(
        &self,
        h: &dyn Hub,
        d: &mut Doc,
        wait: &mut ListWait,
        write: bool,
    ) -> Result<()> {
        self.settle_list_wait(h, d, wait).await?;
        if wait.stated || write {
            wait.unsure = Some((d.value.clone(), false));
            self.save(h, d).await?;
            *wait = ListWait::default();
        }
        Ok(())
    }

    /// The build goes on, and its next write needs the revision: so this one is made sure.
    pub(super) async fn end_list_wait(
        &self,
        h: &dyn Hub,
        d: &mut Doc,
        wait: &mut ListWait,
    ) -> Result<()> {
        loop {
            match self.clear_list_wait(h, d, wait, false).await {
                Err(error) if is_away(&error) => {
                    tracing::warn!(build = %d.name, %error, "the end of a wait is stated again");
                    self.result_pause(h).await;
                }
                done => return done,
            }
        }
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
