use super::*;

/// State an event once under its id. What an earlier copy says is checked:
/// ids are shared with every other sender, and with the notes.
pub(super) async fn state_once(hub: &dyn Hub, event: Draft) -> Result<()> {
    if let Some(group) = event.body.get("train_remaining") {
        let evt = hub.stream_state("evt.forge.pr").await?;
        ensure!(
            group["created"] == json!(evt.created)
                && group["after"]
                    .as_u64()
                    .is_some_and(|after| after <= evt.last),
            "train evidence belongs to a different EVT history"
        );
    }
    let id = event.id.clone().context("missing event id")?;
    let says = |m: &Message| {
        m.env.id == id
            && m.place.stream == hub::EVENTS
            && m.env.sender == "lander"
            && m.env.kind == event.kind
            && m.env.v == event.v
            && m.env.about == event.about
            && m.body == event.body
    };
    let conflict = || format!("conflicting {} event", event.kind);
    let prior = hub.fetch(&id).await?;
    if let Some(prior) = prior.filter(|m| m.place.stream == hub::EVENTS) {
        ensure!(says(&prior), conflict());
        return Ok(());
    }
    let sent = hub.publish(event.clone()).await?;
    if sent.duplicate {
        let prior = hub.read_at(&sent.place).await?;
        ensure!(prior.is_some_and(|m| says(&m)), conflict());
    }
    Ok(())
}

/// How many of the refusals that cannot be stated are shown.
pub(super) const SHOWN: usize = 3;

/// Whether the hub or the lease failed, and not only what was asked of the hub.
pub(super) fn lost_hub(e: &anyhow::Error) -> bool {
    let invalid = matches!(e.downcast_ref(), Some(HubError::Invalid(_)));
    !invalid && (e.is::<HubError>() || e.is::<LeaseError>())
}

/// What a document under [queue::lost_under] holds. `told`: the refusal was stated, or the head
/// landed after all. So it is owed no more, whatever document still says so.
pub(super) fn lost_mark(id: &str, told: bool) -> Value {
    match told {
        true => json!({"request": id, "told": true}),
        false => json!({"request": id}),
    }
}

/// Whether a document says that this ask was refused, and then whether that is over.
pub(super) async fn marked_lost(hub: &dyn Hub, repo: &str, id: &str) -> Result<Option<bool>> {
    let found = find_spares(hub, &queue::lost_under(repo)?, id).await?;
    let says = |told| {
        found
            .docs
            .iter()
            .any(|doc| doc.value == lost_mark(id, told))
    };
    if let Some(told) = [true, false].into_iter().find(|told| says(*told)) {
        return Ok(Some(told));
    }
    let other = || {
        Some(format!(
            "{} does not name its ask",
            found.docs.first()?.name
        ))
    };
    match found.unread.clone().or_else(other) {
        Some(why) => Err(anyhow::Error::msg(why).context(BESIDE)),
        None => Ok(None),
    }
}

/// [marked_lost]. A document that does not name this ask says nothing of it.
pub(super) async fn mark_of(hub: &dyn Hub, repo: &str, id: &str) -> Result<Option<bool>> {
    match marked_lost(hub, repo, id).await {
        Err(e) if e.is::<NotNow>() => Ok(None),
        marked => marked,
    }
}

/// The requests of these whose mark says that they were refused, and not that this is over.
pub(super) async fn untold(
    hub: &dyn Hub,
    repo: &str,
    of: impl Fn(&str) -> bool,
) -> Result<BTreeSet<String>> {
    let under = queue::lost_under(repo)?;
    let keys = hub.doc_keys(&under).await?;
    let ids = keys.iter().filter_map(|key| queue::spare_id(&under, key));
    let mut ids: BTreeSet<_> = ids.filter(|id| of(id)).map(str::to_owned).collect();
    for id in ids.clone() {
        if mark_of(hub, repo, &id).await? != Some(false) {
            ids.remove(&id);
        }
    }
    Ok(ids)
}

/// Keep for good that this ask was refused, so that it is not taken when it comes again, and
/// whether that is over. A document there that does not say so is written over. Past one that
/// is no JSON the next name is used.
pub(super) async fn mark_lost(hub: &dyn Hub, repo: &str, id: &str, told: bool) -> Result<()> {
    let mark = lost_mark(id, told);
    let Spares { docs, free, unread } = find_spares(hub, &queue::lost_under(repo)?, id).await?;
    // What was told stays told.
    if docs
        .iter()
        .any(|doc| doc.value == mark || doc.value == lost_mark(id, true))
    {
        return Ok(());
    }
    if let Some(why) = unread {
        tracing::warn!(repo, why = %crate::redact::redact(&why), "mark of a lost ask not read");
    }
    match docs.first() {
        Some(doc) => {
            hub.doc_update(&doc.name, mark, doc.revision).await?;
        }
        None => {
            let none = || anyhow::anyhow!("no document can mark {id} as lost").context(BESIDE);
            write_once(hub, &free.ok_or_else(none)?, mark).await?;
        }
    }
    Ok(())
}

/// A document of a lost ask. The inner error says why it cannot be read: the hub then
/// gives no revision of it either, so nothing can be written over it.
pub(super) async fn read_spare(
    hub: &dyn Hub,
    key: &str,
) -> Result<Option<std::result::Result<Doc, String>>> {
    match hub.doc_get(key).await {
        Ok(doc) => Ok(doc.map(Ok)),
        Err(HubError::Invalid(why)) => Ok(Some(Err(why))),
        Err(e) => Err(e.into()),
    }
}

/// The documents of a request under its names. Any of them can be gone while a later one is
/// there.
pub(super) struct Spares {
    /// Those that read.
    pub(super) docs: Vec<Doc>,
    /// The first name that has no document.
    pub(super) free: Option<String>,
    /// Why the first that does not read cannot be read.
    pub(super) unread: Option<String>,
}

pub(super) async fn find_spares(hub: &dyn Hub, under: &str, id: &str) -> Result<Spares> {
    let first = queue::spare_key(under, id, 0)?;
    let mut names = hub.doc_keys(&format!("{first}.")).await?;
    names.retain(|name| queue::spare_id(under, name) == Some(id));
    names.insert(0, first);
    let (mut docs, mut unread, mut taken) = (Vec::new(), None, BTreeSet::new());
    for name in names {
        match read_spare(hub, &name).await? {
            None => continue,
            Some(Ok(doc)) => docs.push(doc),
            Some(Err(why)) => {
                unread.get_or_insert(why);
            }
        }
        taken.insert(name);
    }
    let mut free = None;
    for spare in 0..queue::SPARES {
        let name = queue::spare_key(under, id, spare)?;
        if !taken.contains(&name) {
            free = Some(name);
            break;
        }
    }
    Ok(Spares { docs, free, unread })
}

/// Where the refusal of a request is owed.
pub(super) async fn find_owed(hub: &dyn Hub, repo: &str, id: &str) -> Result<Spares> {
    find_spares(hub, &queue::owed_under(repo)?, id).await
}

/// This head landed, so what is owed of these requests, or of any other ask for it, is over:
/// each has what it asked for. `asked`: what a request asked for, where that is known. It says
/// more than the document, which can be damaged: one of another change is corrected and stays.
pub(super) async fn end_owed(
    hub: &dyn Hub,
    repo: &str,
    (pr, head): (u64, &str),
    requests: &[String],
    asked: impl Fn(&str) -> Option<LandAsk>,
) -> Result<()> {
    let under = queue::owed_under(repo)?;
    for key in hub.doc_keys(&under).await? {
        let Some(id) = queue::spare_id(&under, &key) else {
            continue;
        };
        let doc = match read_spare(hub, &key).await? {
            None => continue,
            Some(doc) => doc.ok(),
        };
        let asked = asked(id);
        let same = match (&asked, &doc) {
            (Some(ask), _) => ask.pr == pr && ask.head == head,
            (None, Some(doc)) => doc.value["pr"] == pr && doc.value["head"] == head,
            (None, None) => false,
        };
        if same || requests.iter().any(|request| request == id) {
            // Before the document goes, as in [state_lost].
            mark_lost(hub, repo, id, true).await?;
            if let Some(doc) = &doc {
                end_doc(hub, doc).await?;
            }
        } else if let (Some(ask), Some(_)) = (&asked, &doc) {
            owe(hub, repo, ask, true).await?;
        }
    }
    Ok(())
}

/// Delete this document, unless it is gone or another one by now.
pub(super) async fn end_doc(hub: &dyn Hub, doc: &Doc) -> Result<()> {
    match hub.doc_delete(&doc.name, doc.revision).await {
        Ok(()) | Err(HubError::Conflict { .. }) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// This ask is lost: from now on it is refused, and that is to be stated ([state_lost]), unless
/// it was. It has a document of its own, so that no damage to the queue and no other ask touches
/// it. `sure`: the ask is as it was accepted, so it also corrects what is there. Else it only
/// mends what no longer names a head.
pub(super) async fn owe(hub: &dyn Hub, repo: &str, ask: &LandAsk, sure: bool) -> Result<()> {
    let id = ask.request.as_str();
    if mark_of(hub, repo, id).await? == Some(true) {
        return Ok(());
    }
    let target = json!({"pr": ask.pr, "head": ask.head, "issue": ask.issue});
    let Spares { docs, free, .. } = find_owed(hub, repo, id).await?;
    if docs.is_empty() {
        let none = || anyhow::anyhow!("no document can owe the refusal of {id}").context(BESIDE);
        write_once(hub, &free.ok_or_else(none)?, target.clone()).await?;
    }
    for doc in docs {
        let names = LandAsk::named(repo, id, &doc.value).is_some();
        if doc.value != target && (sure || !names) {
            hub.doc_update(&doc.name, target.clone(), doc.revision)
                .await?;
        }
    }
    // After it, so that no mark is of an ask whose refusal nothing owes.
    mark_lost(hub, repo, id, false).await
}

/// State the refusal that this document owes, and end it. The answer says why it cannot be
/// stated. An error is of the hub.
pub(super) async fn state_lost(
    hub: &dyn Hub,
    repo: &str,
    id: &str,
    doc: Doc,
) -> Result<Option<String>> {
    // The lander can have stopped between the two.
    mark_lost(hub, repo, id, false).await?;
    if mark_of(hub, repo, id).await? != Some(true) && !told_refused(hub, id).await? {
        // The issue is left out where it is none.
        let Some(ask) = LandAsk::named(repo, id, &doc.value) else {
            return Ok(Some(format!(
                "{} names no head of a pull request",
                doc.name
            )));
        };
        match state_once(hub, renew::lost_event(&ask)).await {
            Ok(()) => {}
            // Of this event alone.
            Err(e) if !lost_hub(&e) => {
                let why = format!(
                    "{repo}#{}: {id} is lost, and that cannot be stated: {e:#}",
                    ask.pr
                );
                return Ok(Some(why));
            }
            Err(e) => return Err(e),
        }
    }
    // Before the document goes: another one of it can be left that nobody can read or end.
    mark_lost(hub, repo, id, true).await?;
    end_doc(hub, &doc).await?;
    Ok(None)
}

/// Whether the hub still has the event of this ask's refusal. Any sender can take its ID.
pub(super) async fn told_refused(hub: &dyn Hub, id: &str) -> Result<bool> {
    let told = hub.fetch(&crate::standing::refused_id(id)).await?;
    Ok(told.is_some_and(|m| {
        m.place.stream == hub::EVENTS
            && m.env.sender == "lander"
            && m.env.kind == "evt.lander.refused"
            && m.body["request"] == id
    }))
}

impl Journal {
    /// Correct the target of each refusal that is owed by its request. Where only the mark says
    /// that one is owed, as its document is gone or cannot be read, it gets a document again. A
    /// later save moves the request out of the queue, and then nothing else says what it was for.
    pub(super) async fn mend_owed(&mut self) -> Result<()> {
        let (hub, repo) = (self.hub.clone(), self.repo.clone());
        let (hub, queue) = (hub.as_ref(), self.kept.queue.clone());
        let work = async {
            let mut owed = untold(hub, &repo, |id| queue.asked(id).is_some()).await?;
            let under = queue::owed_under(&repo)?;
            for key in hub.doc_keys(&under).await? {
                if let Some(id) = queue::spare_id(&under, &key)
                    && let Some(Ok(_)) = read_spare(hub, &key).await?
                {
                    owed.insert(id.to_owned());
                }
            }
            for ask in owed.iter().filter_map(|id| queue.asked(id)) {
                owe(hub, &repo, &ask, true).await?;
            }
            anyhow::Ok(())
        };
        self.while_held(work).await
    }

    /// State the saved refusal, then let its entry go.
    pub async fn state_refusal(&mut self) -> Result<()> {
        let Some(refusal) = self.kept.refusal.clone() else {
            return Ok(());
        };
        if let Some(aside) = &refusal.aside {
            aside.write(self.hub.as_ref()).await?;
        }
        let event = Draft::new("evt.lander.refused", refusal.body)
            .id(crate::standing::refused_id(&refusal.ask.request))
            .about(refusal.ask.about());
        state_once(self.hub.as_ref(), event).await?;
        let mut kept = self.kept.clone();
        kept.queue.refuse(&refusal.ask)?;
        kept.refusal = None;
        self.save(kept).await
    }

    /// State the refusal of each lost ask that is owed. The answer says why some cannot be
    /// stated, as where the event's ID is taken or the document is damaged: they stay owed, and
    /// nothing waits for them. An error is of the hub or of the save.
    pub async fn state_owed(&mut self) -> Result<Option<String>> {
        if !self.owes {
            return Ok(None);
        }
        let (hub, repo) = (self.hub.clone(), self.repo.clone());
        let hub = hub.as_ref();
        let under = queue::owed_under(&repo)?;
        let keys = async { anyhow::Ok(hub.doc_keys(&under).await?) };
        let (mut left, mut unstated) = (false, Vec::new());
        let keys = self.while_held(keys).await?;
        for key in &keys {
            let Some(id) = queue::spare_id(&under, key) else {
                unstated.push(format!("{key} names no request"));
                continue;
            };
            // The refusal that was decided for it is stated, and ends this too.
            if self.refusing().is_some_and(|ask| ask.request == id) {
                left = true;
                continue;
            }
            let mut doc = match self.while_held(read_spare(hub, key)).await? {
                None => continue,
                Some(doc) => doc,
            };
            // It landed, and that is stated. So nothing is owed of it.
            let landed = |r: &&Record| r.state == State::Finished && r.ask.request == id;
            if self.record().filter(landed).is_some() {
                self.while_held(mark_lost(hub, &repo, id, true)).await?;
                if let Ok(doc) = &doc {
                    self.while_held(end_doc(hub, doc)).await?;
                }
                continue;
            }
            // It is refused, so it cannot land.
            let mut open = self.queue().asks().iter();
            let open = open.find(|ask| ask.request == id && !ask.under_way);
            let open = open.cloned();
            let mut ask = open.clone();
            if ask.is_none()
                && doc.is_err()
                && self.while_held(mark_of(hub, &repo, id)).await? == Some(false)
            {
                // Its request can still say what the document no longer does.
                ask = self.queue().asked(id);
            }
            if let Some(ask) = ask {
                // What is owed is as the entry has it before that goes.
                self.while_held(owe(hub, &repo, &ask, true)).await?;
                if let Some(open) = &open {
                    let mut kept = self.kept.clone();
                    kept.queue.refuse(open)?;
                    self.save(kept).await?;
                }
                let owed = self.while_held(find_owed(hub, &repo, id)).await?;
                // What was there before has its own turn.
                let new = owed
                    .docs
                    .into_iter()
                    .filter(|doc| !keys.contains(&doc.name));
                for owed in new {
                    let stated = state_lost(hub, &repo, id, owed);
                    unstated.extend(self.while_held(stated).await?);
                }
                match self.while_held(read_spare(hub, key)).await? {
                    None => continue,
                    Some(now) => doc = now,
                }
            }
            match doc {
                Ok(doc) => {
                    let stated = state_lost(hub, &repo, id, doc);
                    unstated.extend(self.while_held(stated).await?);
                }
                Err(why) => unstated.push(format!("{key} cannot be read: {why}")),
            }
        }
        self.owes = left || !unstated.is_empty();
        let more = unstated.len().saturating_sub(SHOWN);
        unstated.truncate(SHOWN);
        if more > 0 {
            unstated.push(format!("and {more} more"));
        }
        Ok((!unstated.is_empty()).then(|| unstated.join("; ")))
    }
}
