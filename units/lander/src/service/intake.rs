use super::*;

pub(super) fn landing_file(s: &Settings) -> Result<Value> {
    let text = std::fs::read_to_string(&s.landing).context("cannot read landing settings")?;
    let file = toml::from_str(&text).map_err(|_| anyhow::anyhow!("invalid landing TOML"))?;
    ensure!(
        schema::accepts("file.lander.landing.v1", &file),
        "invalid landing settings"
    );
    Ok(file)
}

/// Why this ask, which is over, stays all the same, with the operator's way past it.
pub(super) fn unstated(ask: &LandAsk, why: &anyhow::Error) -> anyhow::Error {
    let command = format!(
        "hgl-ai land override drop {}#{} {} --at {} --ask-id {} --reason TEXT",
        ask.repo, ask.pr, ask.head, ask.revision, ask.request
    );
    let why = format!("this ask is refused, and that cannot be stated: {why:#}");
    let then = ". If it stays, drop the ask: ";
    anyhow::Error::msg(way_past(&why, then, &command))
}

pub(super) fn wrong_task(task: u64) -> String {
    format!("Forge binds this pull request to task {task}")
}

impl Lander {
    /// [Self::take_ask]. An ask that comes again can be saved already, by a
    /// lander that stopped before its reply. The hub keeps the answer, so none
    /// is a refusal before the saved queue was read.
    pub(super) async fn answer_ask(&self, msg: &Message) -> Reply {
        let e = match self.take_ask(msg).await {
            Ok(reply) => return reply,
            Err(e) => e,
        };
        let about = msg.env.about.as_ref();
        let repo = about.and_then(|a| a.repo.as_deref());
        let Some(repo) = repo.filter(|r| hub::is_repo(r)) else {
            return no(&e);
        };
        loop {
            match Journal::saved(self.hub.as_ref(), repo, Revision(0), msg).await {
                Ok(Saved::Taken(queue, entry)) => {
                    self.poke(Some(repo));
                    return taken(&queue, &entry);
                }
                Ok(_) => return no(&e),
                Err(unread) => {
                    let why = redact(&format!("{unread:#}"));
                    tracing::warn!(repo, id = %msg.env.id, %why, "the saved queue is unread");
                    // Every other request waits behind this one.
                    if !passes(&unread) {
                        return no(&unread.context(NotNow("the lander cannot read its queue")));
                    }
                }
            }
            let retry = self.settings.current().figures.retry_seconds;
            self.hub.clock().until(self.now() + seconds(retry)).await;
        }
    }

    pub(super) async fn take_ask(&self, msg: &Message) -> Result<Reply> {
        let about = msg.env.about.as_ref().context("the ask names no target")?;
        let repo = about
            .repo
            .as_deref()
            .context("the ask names no repository")?;
        let pr = about.pr.context("the ask names no pull request")?;
        ensure!(
            about.head.as_deref().is_some_and(full_head),
            "the ask names no full head"
        );
        let intake = msg.accepted_at().context("the ask has no intake time")?;
        let s = self.settings.current();
        let landing = landing_file(&s).context(NotNow("the lander has no usable settings"))?;
        ensure!(
            landing["github"]["gate"].get(repo).is_some(),
            "no landing settings for this repository"
        );
        ensure!(!follow::is_followed(&landing, repo), follow::REFUSED);
        let named = about.issue.unwrap_or(pr);
        let binds = |task: Option<u64>| match task.filter(|t| *t != named) {
            Some(task) => {
                anyhow::bail!("name the task of this pull request in about.issue: {task}")
            }
            None => Ok(()),
        };
        // The copy can be behind, so it alone refuses and ends nothing.
        let (task, made) = {
            let mut history = self.history.lock().await;
            history.configure(&s.figures);
            (history.task_of(repo, pr).await, history.made())
        };
        let task = task.context(NotNow("the lander cannot read its evidence"))?;
        if binds(task).is_err() {
            binds(self.task_now(repo, pr).await?)?;
        }
        let r = self.repo(repo);
        let mut tries = 0;
        // The last failed try, and the revision that its save was sent at.
        let mut failed: Option<(Revision, anyhow::Error)> = None;
        loop {
            // It can be saved all the same, and that is read without a lease.
            if let Some((sent, _)) = &failed
                && let Ok(Saved::Taken(queue, entry)) =
                    Journal::saved(self.hub.as_ref(), repo, *sent, msg).await
            {
                r.news.send_modify(|n| *n += 1);
                return Ok(taken(&queue, &entry));
            }
            // Every other request waits behind this one, so the lease of another holder is
            // not waited for: the asker asks again.
            let mut slot = match self.free_slot(&r, repo, &s.figures).await {
                Ok(slot) => slot,
                Err(e) => {
                    let e = e.context(NotNow("the lander cannot open its queue"));
                    let Some((sent, _)) = &failed else {
                        return Err(e);
                    };
                    // The hub keeps the answer, so there is none while the ask
                    // can be saved without this lander knowing.
                    match Journal::saved(self.hub.as_ref(), repo, *sent, msg).await {
                        Ok(Saved::Taken(queue, entry)) => {
                            r.news.send_modify(|n| *n += 1);
                            return Ok(taken(&queue, &entry));
                        }
                        Ok(Saved::No) => return Err(e),
                        Err(e) if !passes(&e) => {
                            return Err(e.context(NotNow("the lander cannot read its queue")));
                        }
                        Ok(Saved::Unknown) if !passes(&e) => return Err(e),
                        Ok(Saved::Unknown) | Err(_) => {}
                    }
                    self.note(repo, Some(format!("ask {}: {e:#}", msg.env.id)));
                    let again = self.now() + seconds(s.figures.retry_seconds);
                    self.hub.clock().until(again).await;
                    continue;
                }
            };
            let journal = self.journal(&mut slot, repo, &s.figures).await?;
            if tries > s.figures.lease_retries
                && let Some((_, e)) = failed.take()
                && journal.taken(msg).await?.is_none()
            {
                return Err(e);
            }
            let result = async {
                // Sent before its sender knew of the drop (#3384).
                if msg.env.sender == "coordinator" && journal.taken(msg).await?.is_none() {
                    let head = about.head.as_deref().unwrap_or_default();
                    let task = about.issue.unwrap_or(pr);
                    if let Some(after) = journal.dropped_at(pr, task, head, made).await? {
                        let back = self.came_back((repo, pr, head), after).await?;
                        ensure!(back, DROPPED);
                    }
                }
                // One taken before Forge named the task cannot be judged. It
                // must not hold off the ask that names the right one.
                let asks = journal.queue().asks();
                let old = asks.iter().find(|a| a.pr == pr && !a.under_way).cloned();
                if let Some(old) = old.filter(|a| a.task() != named) {
                    // Also where the copy has no task yet.
                    let task = self.task_now(repo, pr).await?;
                    binds(task)?;
                    if task.is_some() {
                        let end = End {
                            failure: "blocked",
                            kind: "BLOCKED",
                        };
                        let body = refused(&old, end, &wrong_task(named), None);
                        let ended = journal.refuse(&old, body).await;
                        ended.context(NotNow("the earlier ask is not ended yet"))?;
                    }
                }
                journal.enqueue(msg, intake).await
            }
            .await;
            // Saved, although its public view may be owed: the next round
            // publishes it. A refusal here would be about a queued ask.
            let e = match (journal.taken(msg).await, result) {
                (Ok(Some(entry)), _) => {
                    r.news.send_modify(|n| *n += 1);
                    return Ok(taken(journal.queue(), &entry));
                }
                (Ok(None), Ok(())) => anyhow::bail!("no accepted ask"),
                (_, Err(e)) | (Err(e), Ok(())) => e,
            };
            if !lease_lost(&e) {
                return Err(e);
            }
            failed = Some((journal.revision(), e));
            self.let_go(repo, &mut slot).await;
            tries += 1;
        }
    }

    /// The task that Forge names for this pull request, read to the EVT tail.
    pub(super) async fn task_now(&self, repo: &str, pr: u64) -> Result<Option<u64>> {
        let figures = self.settings.current().figures;
        self.history.lock().await.configure(&figures);
        self.of_evt(history::task_now(self.hub.as_ref(), &self.history, repo, pr).await)
    }

    /// What was read of EVT. If that was made again, this run ends.
    pub(super) fn of_evt<T>(&self, read: Result<T>) -> Result<T> {
        if read.as_ref().is_err_and(|e| e.is::<Remade>()) {
            self.remade.notify_one();
        }
        read
    }

    /// Whether the branch has left this head and come back since an EVT place.
    /// The asker can have read further than this lander has.
    pub(super) async fn came_back(&self, change: (&str, u64, &str), after: u64) -> Result<bool> {
        let (repo, pr, _) = change;
        let figures = self.settings.current().figures;
        self.history.lock().await.configure(&figures);
        let pulls = history::pulls_now(self.hub.as_ref(), &self.history, repo, pr).await;
        let pulls = self.of_evt(pulls)?;
        Ok(visits::came_back(pulls.iter(), change, after))
    }
}
