use super::*;

/// The lander's own gates, as a new head of a pull request has to know them.
#[derive(Clone, Copy)]
pub(super) struct Own<'a> {
    pub(super) train_tip: Option<&'a str>,
    pub(super) sent: &'a [SentGate],
}

/// Whether the sender may override in this repository. The settings and its name. Only
/// `skip-merge` moves nothing on the forge, so it is for a followed one too. A `drop` and a
/// `set-aside` are also for one that left the settings, as its journal can owe a settlement.
pub(super) fn permitted<'a>(
    s: &Settings,
    req: &Message,
    ov: &'a Override,
) -> Result<(Value, &'a str)> {
    let file = landing_file(s)?;
    ensure!(
        file["landing"]["overriders"]
            .as_array()
            .is_some_and(|a| a.iter().any(|who| *who == req.env.sender)),
        "the landing settings do not name this sender as one that may override"
    );
    ensure!(
        schema::accepts(&format!("override.lander.v{}", req.env.v), &req.body),
        "invalid override request"
    );
    let repo = ov.item.repo.as_deref().context("missing repository")?;
    ensure!(
        ov.way == SKIP_MERGE || !follow::is_followed(&file, repo),
        follow::REFUSED
    );
    ensure!(
        !matches!(ov.way.as_str(), "merge" | SKIP_MERGE)
            || file["github"]["gate"][repo].is_object(),
        "no landing settings for this repository"
    );
    Ok((file, repo))
}

/// The answer to a `drop` or `set-aside` that was saved.
pub(super) fn dropped(ask: &LandAsk, after: Value) -> Changed {
    Changed {
        before: Some(json!(ask)),
        after: Some(after),
        ..Default::default()
    }
}

/// The answer to a `queue-renew` that is done.
pub(super) fn renewed(done: Renewed) -> Changed {
    Changed {
        set_aside: done.set_aside,
        before: done.before,
        ..Default::default()
    }
}

pub(super) fn renewable_error(
    repo: &str,
    at: u64,
    why: &anyhow::Error,
    identity: Result<String>,
    receiver_error_chars: usize,
) -> anyhow::Error {
    let why = cut(&format!("{why:#}"), LINE);
    let (receiver, then) = match identity {
        Ok(now) => (now, String::new()),
        Err(e) => {
            let e = cut(&format!("{e:#}"), receiver_error_chars);
            (
                "ID".into(),
                format!(" (the receiver's ID is not known: {e})"),
            )
        }
    };
    let command = overrides::renewal(repo, at, &receiver);
    anyhow::anyhow!("{why}. If the forge is no copy, renew the queue: {command}{then}")
}

/// Where the saved queue cannot be read: why, with the operator's whole command past it.
pub(super) async fn renewable(
    repo: &str,
    remotes: &Remotes,
    e: anyhow::Error,
    receiver_error_chars: usize,
) -> anyhow::Error {
    let Some(at) = e.downcast_ref::<Unread>().map(|unread| unread.at) else {
        return e;
    };
    let identity = remotes.identity().await;
    renewable_error(repo, at, &e, identity, receiver_error_chars)
}

impl Lander {
    /// The ways `drop` and `set-aside`. `None`: not known yet whether it was done.
    /// The kit asks again and takes other messages meanwhile.
    pub(super) async fn drop_(&self, req: &Message, ov: &Override) -> Result<Option<Changed>> {
        let id = &req.env.id;
        let waited = self.waiting.lock().expect("overrides").remove(id);
        let s = self.settings.current();
        if let Err(no) = permitted(&s, req, ov) {
            let Some(repo) = ov.item.repo.as_deref() else {
                return Err(no);
            };
            // One that this run allowed can be saved by now, whatever changed since.
            if waited {
                return self.saved_drop(repo, id, &s, no).await;
            }
            // So can one that an earlier run or another instance allowed.
            return self.dropped_before(repo, id, no).await;
        }
        let repo = ov.item.repo.as_deref().context("missing repository")?;
        let later = |e: &anyhow::Error| self.drop_later(repo, id, e);
        let aside = match Aside::of(&ov.way, &ov.item)? {
            None => None,
            Some(named) => match self.own_remotes(repo, &s, None).await {
                Ok(remotes) => Some((named, remotes)),
                // It can be saved by now, so this is no refusal.
                Err(e) if waited => {
                    later(&e);
                    return Ok(None);
                }
                // An earlier run can have saved it.
                Err(e) => return self.dropped_before(repo, id, e).await,
            },
        };
        let r = self.repo(repo);
        let mut slot = r.slot.lock().await;
        let tried = async {
            let journal = self.journal(&mut slot, repo, &s.figures).await?;
            if let Some(done) = journal.dropped_by(id).await? {
                return Ok(Some(done));
            }
            let tail = self.hub.stream_state("evt.>").await?;
            let item = json!(ov.item);
            // The settings can have changed during the waits before this.
            let allowed = || permitted(&self.settings.current(), req, ov).map(drop);
            if let Some((named, remotes)) = &aside {
                let done = journal.set_aside(id, &item, &tail, remotes, named, &allowed);
                return done.await.map(Some);
            }
            let done = journal.drop_ask(id, &item, &tail, &allowed).await?;
            Ok(done.map(|(ask, action)| {
                let after = left(&ask, action);
                (ask, after)
            }))
        }
        .await;
        // The kit records this answer for good, so give it only once the
        // journal says whether the entry was dropped.
        let (ask, after) = match tried {
            Ok(done) => done.context("entry changed")?,
            Err(e) if unknown(&e) => {
                later(&e);
                self.let_go(repo, &mut slot).await;
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        // The mark can have moved.
        slot.fenced &= aside.is_none();
        r.news.send_modify(|n| *n += 1);
        Ok(Some(dropped(&ask, after)))
    }

    /// The way `queue-renew` (hgl-ai#4581). `None`: another lander's lease is in force, or
    /// something is written and the rest is not. The kit asks again. An error is the refusal.
    pub(super) async fn queue_renew(
        &self,
        req: &Message,
        ov: &Override,
    ) -> Result<Option<Changed>> {
        let id = req.env.id.as_str();
        let s = self.settings.current();
        let hub = self.hub.as_ref();
        let file = match permitted(&s, req, ov) {
            Ok((file, _)) => file,
            Err(no) => {
                let Some(repo) = ov.item.repo.as_deref() else {
                    return Err(no);
                };
                // It can be done by now, whatever changed since.
                return match Journal::renewed(hub, repo, id).await {
                    Ok(Some(done)) => {
                        self.poke(Some(repo));
                        Ok(Some(renewed(done)))
                    }
                    Err(e) if lease_lost(&e) => Ok(None),
                    _ => Err(no),
                };
            }
        };
        let repo = ov.item.repo.as_deref().context("missing repository")?;
        let Some(At::Revision(at)) = ov.item.at else {
            anyhow::bail!("name the revision of the document");
        };
        let receiver = ov.item.extra.get("receiver").and_then(Value::as_str);
        let receiver = receiver.context("name the forge's receiver")?;
        let mut began = match Journal::renewal_began(hub, repo, id).await {
            Ok(began) => began,
            // Not known, so this is no refusal.
            Err(e) if passes(&e) => {
                self.note(repo, Some(format!("override {id}: {e:#}")));
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        // A plan is made only once, so its events have to be of one EVT. Where that was made
        // again, the next start takes the request up.
        if let Err(e) = self.same_evt().await {
            if began || passes(&e) || e.is::<Remade>() {
                self.note(repo, Some(format!("override {id}: {e:#}")));
                return Ok(None);
            }
            return Err(e);
        }
        // The settings can have changed during the waits.
        let allowed = || match permitted(&self.settings.current(), req, ov) {
            Ok(_) => Ok(()),
            Err(no) => Err(anyhow::Error::msg(NotRenewed(format!("{no:#}")))),
        };
        let r = self.repo(repo);
        let tried = async {
            let remotes = self.own_remotes(repo, &s, None).await?;
            let mut slot = r.slot.lock().await;
            // One that this run still has is of a document that is gone.
            if slot.journal.is_some() && Journal::is_unread(hub, repo).await? {
                self.let_go(repo, &mut slot).await;
            }
            let renewal = Renewal {
                by: id,
                at,
                receiver,
                sender: &req.env.sender,
                over: ov,
                remotes: &remotes,
                file: &file,
                history: &self.evidence,
                mended: &self.mended,
                figures: &s.figures,
                holder: &self.holder,
                allowed: &allowed,
            };
            let done = Journal::renew(self.hub.clone(), repo, &renewal, &mut began).await;
            // The mark can have moved.
            slot.fenced = false;
            let done = done?;
            // A try that stopped after its save left the public queue as it was. Taking the
            // journal writes that. Another holder has written it already, or was killed: then
            // the loop writes it once that lease has ended.
            match self.journal(&mut slot, repo, &s.figures).await {
                Err(e) if !matches!(e.downcast_ref(), Some(LeaseError::Held { .. })) => Err(e),
                _ => Ok(done),
            }
        }
        .await;
        match tried {
            Ok(done) => {
                r.news.send_modify(|n| *n += 1);
                Ok(Some(renewed(done)))
            }
            Err(e) if e.is::<NotRenewed>() => Err(e),
            Err(e) if began || matches!(e.downcast_ref(), Some(LeaseError::Held { .. })) => {
                self.note(repo, Some(format!("override {id}: {e:#}")));
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    /// The answer to a `drop` or `set-aside` that cannot be done now, for the reason `no`:
    /// what an earlier run or another instance did of it, read without the lease.
    pub(super) async fn dropped_before(
        &self,
        repo: &str,
        id: &str,
        no: anyhow::Error,
    ) -> Result<Option<Changed>> {
        let hub = self.hub.as_ref();
        // Before the drop is looked for: a renewal can come between.
        let unread = Journal::is_unread(hub, repo).await;
        match Journal::dropped(hub, repo, id).await {
            Ok(Some((ask, after))) => {
                self.poke(Some(repo));
                Ok(Some(dropped(&ask, after)))
            }
            Err(e) if lease_lost(&e) => Ok(None),
            Err(e) if e.is::<UnreadDrop>() => {
                self.drop_later(repo, id, &e);
                Ok(None)
            }
            _ => refused_unless(unread, no),
        }
    }

    /// The kit asks for this `drop` or `set-aside` again.
    pub(super) fn drop_later(&self, repo: &str, id: &str, why: &anyhow::Error) {
        // The loop shows an unread queue, with the command past it.
        if !why.is::<Unread>() {
            self.note(repo, Some(format!("override {id}: {why:#}")));
        }
        self.waiting.lock().expect("overrides").insert(id.into());
    }

    /// The answer to a `drop` or `set-aside` that this run allowed and could not end, and
    /// that the settings no longer allow, for the reason `no`. It is read under a new
    /// lease, which fences a write still on its way, and nothing else is done.
    pub(super) async fn saved_drop(
        &self,
        repo: &str,
        id: &str,
        s: &Settings,
        no: anyhow::Error,
    ) -> Result<Option<Changed>> {
        let r = self.repo(repo);
        let mut slot = r.slot.lock().await;
        let held = slot.journal.is_some();
        let saved = async {
            // Without a queue nothing was dropped. The lease would make one, and a repository
            // that is followed by now would count as served before ([follow::look]).
            if !held && !Journal::exists(self.hub.as_ref(), repo).await? {
                return Ok(None);
            }
            let journal = self.journal(&mut slot, repo, &s.figures).await?;
            journal.dropped_by(id).await
        }
        .await;
        // No loop may be left to let go of a lease that was taken for this answer alone.
        if !held {
            self.let_go(repo, &mut slot).await;
        }
        match saved {
            Ok(Some((ask, after))) => {
                r.news.send_modify(|n| *n += 1);
                Ok(Some(dropped(&ask, after)))
            }
            Ok(None) => Err(no),
            Err(e) if unknown(&e) => {
                self.drop_later(repo, id, &e);
                self.let_go(repo, &mut slot).await;
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }
}
