use super::*;

/// Whether the answer of a `set-aside` says of which attempt it is and what became of that.
pub(super) fn decides(aside: &Value) -> bool {
    let outcome = &aside["outcome"];
    aside["attempt"].as_str().is_some_and(hub::is_id)
        && match outcome.is_null() {
            // Only an attempt that was over needs no outcome ([Record::outstanding]).
            true => State::deserialize(&aside["state"])
                .is_ok_and(|state| matches!(state, State::Missed | State::Finished)),
            false => [Said::Landed, Said::Missed]
                .iter()
                .any(|said| *outcome == said.word()),
        }
}

/// An entry that an override dropped. The kit can run the way again, also after
/// a later drop.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub(super) struct Dropped {
    pub(super) by: String,
    pub(super) ask: LandAsk,
    /// What [Journal::set_aside] answered. The kit can ask again before it has
    /// recorded that.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) aside: Option<Value>,
    /// Private copy bound by the landed answer's digest. Keep it out of
    /// the override reply and validate it only when repairing the train.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) confirmed: Option<Value>,
}

impl Dropped {
    /// How much it says of what a `set-aside` answered: nothing, a part, or all.
    pub(super) fn says(&self) -> u8 {
        self.aside.as_ref().map_or(0, says)
    }

    /// What this row makes of the document that it moves to. Only of the same ask can one be
    /// a more complete version of the other.
    pub(super) fn beside(&self, old: &Value, repo: &str) -> Beside {
        let Some(known) = Self::known(old, repo, &self.by) else {
            let mut new = self.clone();
            // The ask is damaged there. The answer can be all the same, and a part of one
            // still shows that this was a `set-aside`.
            if old["by"] == self.by
                && says(&old["aside"]) > self.says()
                && !names_another(&old["ask"], &json!(self.ask))
                && !self
                    .aside
                    .as_ref()
                    .is_some_and(|own| contradicts(&old["aside"], own))
            {
                new.aside = Some(old["aside"].clone());
            }
            return Beside::Less(json!(new));
        };
        if known == *self {
            return Beside::Enough;
        }
        if known.ask != self.ask {
            return Beside::Other;
        }
        if let (Some(old), Some(own)) = (&known.aside, &self.aside)
            && contradicts(old, own)
        {
            return Beside::Other;
        }
        match (&known.confirmed, &self.confirmed) {
            (Some(old), Some(own)) if old != own => Beside::Other,
            // The stronger answer and its confirmation can be split
            // between the two copies in either direction.
            (Some(_), None) if known.says() < self.says() => Beside::Other,
            (None, Some(_)) if known.says() > self.says() => Beside::Other,
            (Some(_), None) => Beside::Enough,
            _ if known.says() > self.says() => Beside::Enough,
            _ => Beside::Less(json!(self)),
        }
    }
}

/// How much this says of what a `set-aside` answered: nothing, a part, or all.
pub(super) fn says(aside: &Value) -> u8 {
    match aside {
        Value::Null => 0,
        aside if !decides(aside) => 1,
        _ => 2,
    }
}

/// Whether two of these answers are of two attempts, or say two things of one.
pub(super) fn contradicts(one: &Value, other: &Value) -> bool {
    let differ = |part: &str, reads: fn(&Value) -> bool| {
        let (one, other) = (&one[part], &other[part]);
        reads(one) && reads(other) && one != other
    };
    let is_word = |v: &Value| [Said::Landed, Said::Missed].iter().any(|s| *v == s.word());
    differ("attempt", |v| v.as_str().is_some_and(hub::is_id))
        || differ("outcome", is_word)
        || decides(one) && decides(other) && one != other
}

/// What the document has that a row of the queue moves to.
pub(super) enum Beside {
    /// As much as the row, or more: it stays.
    Enough,
    /// Something else, so neither is known to be right.
    Other,
    /// Less, or it does not read: this is to be there.
    Less(Value),
}

/// Whether what still reads of both, where one is damaged, is of two asks.
pub(super) fn names_another(one: &Value, other: &Value) -> bool {
    let differ = |part: &str, reads: fn(&Value) -> bool| {
        let (one, other) = (&one[part], &other[part]);
        reads(one) && reads(other) && one != other
    };
    differ("request", |v| v.as_str().is_some_and(hub::is_id))
        || differ("head", |v| v.as_str().is_some_and(crate::git::full_head))
        || differ("pr", |v| v.as_u64().is_some_and(|pr| pr > 0))
        || differ("repo", |v| v.as_str().is_some_and(hub::is_repo))
}

/// The document of an override's own drop is there and cannot be read. So the drop was saved,
/// and that is no refusal of it.
#[derive(Debug)]
pub struct UnreadDrop(pub(super) String);

/// What a drop leaves. An unsettled push is settled first: landed, or dropped.
pub(crate) fn left(ask: &LandAsk, action: Withdrawal) -> Value {
    match action {
        Withdrawal::Removed => Value::Null,
        Withdrawal::Reconcile => json!({"dropping":ask.request}),
    }
}

/// How an override ended. The kit can run its way again before it has recorded that,
/// and other overrides can have followed by then.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Ended {
    Landed(Merged),
    /// An operator set its attempt aside.
    SetAside,
}

/// The nonce of an attempt of this override. The mark commit has it, so the forge itself says
/// whose landing it is once the saved attempt is lost (hgl-ai#5283). It is as long as any other
/// nonce, since the command past an attempt has it and stays whole ([Record::stuck]).
pub(super) fn override_nonce(request: &str) -> String {
    format!("{}-{}", &hub::new_id()[..15], request_digest(request))
}

pub(super) fn request_digest(request: &str) -> String {
    attempt::digest(request.as_bytes())[..16].into()
}

/// The [request_digest] in this nonce. One from before it was there has none.
pub(super) fn nonce_request(nonce: &str) -> Option<&str> {
    nonce.split_once('-').map(|(_, request)| request)
}

impl Journal {
    /// What the override `by` dropped or set aside, and what that left, read
    /// without the lease.
    pub async fn dropped(hub: &dyn Hub, repo: &str, by: &str) -> Result<Option<(LandAsk, Value)>> {
        let name = format!("doc.lander.dispatch.{}", queue::token(repo)?);
        let doc = hub.doc_get(&name).await?;
        match doc.filter(|d| d.value.get("asks").is_some()) {
            Some(doc) => {
                let kept = Self::restore(repo, &doc.value)?;
                let done = kept.dropped(hub, repo, by).await?;
                Ok(done.map(|d| d.after(&kept.queue)))
            }
            None => Ok(None),
        }
    }

    /// How the override `by` ended, until the kit has recorded its answer.
    pub fn ended(&self, by: &str) -> Option<&Ended> {
        self.kept.ends.get(by)
    }

    /// [Self::ended] by the saved journal, without its lease. The inner `None`: a push
    /// of the override waits to be settled.
    pub async fn of_override(hub: &dyn Hub, repo: &str, by: &str) -> Result<Option<Option<Ended>>> {
        let name = format!("doc.lander.dispatch.{}", queue::token(repo)?);
        let Some(doc) = hub.doc_get(&name).await? else {
            return Ok(None);
        };
        if let Some(ended) = doc.value["ends"].get(by) {
            return Ok(Some(Some(serde_json::from_value(ended.clone())?)));
        }
        let attempt = &doc.value["attempt"];
        let open = attempt["over"].is_object()
            && attempt["ask"]["request"] == by
            && (attempt["state"] == "Dispatched" || attempt["state"] == "Landed");
        Ok(open.then_some(None))
    }

    /// Keep how the override `by` ended. Those that the kit has recorded go.
    pub(super) async fn end(&self, kept: &mut Kept, by: &str, ended: Ended) -> Result<()> {
        for id in self.kept.ends.keys() {
            let record = format!("doc.lander.override.{id}");
            if self.hub.doc_get(&record).await?.is_some() {
                kept.ends.remove(id);
            }
        }
        kept.ends.insert(by.into(), ended);
        Ok(())
    }

    /// Whether this ask was refused, where neither the queue nor a [Spent] document knows it:
    /// a `queue-renew` can have lost both. The hub gives an ask again until it is taken,
    /// however old, and keeps events for a time only, so the document counts first
    /// (hgl-ai#5258).
    pub(super) async fn was_refused(&self, id: &str) -> Result<bool> {
        let hub = self.hub.as_ref();
        if marked_lost(hub, &self.repo, id).await?.is_some() {
            return Ok(true);
        }
        match find_owed(hub, &self.repo, id).await? {
            Spares { docs, .. } if !docs.is_empty() => Ok(true),
            Spares {
                unread: Some(why), ..
            } => Err(anyhow::Error::msg(why).context(BESIDE)),
            _ => told_refused(hub, id).await,
        }
    }

    /// A document beside the queue. One that does not read goes: it would refuse each ask
    /// that it concerns, for good.
    pub(super) async fn beside<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        let Some(doc) = self.hub.doc_get(key).await? else {
            return Ok(None);
        };
        if let Ok(read) = T::deserialize(&doc.value) {
            return Ok(Some(read));
        }
        self.mend(&doc, None, "what it said is not known any more")
            .await?;
        Ok(None)
    }

    /// [Self::dropped] under the lease.
    pub async fn dropped_by(&self, by: &str) -> Result<Option<(LandAsk, Value)>> {
        let done = self.kept.dropped(self.hub.as_ref(), &self.repo, by).await?;
        Ok(done.map(|d| d.after(self.queue())))
    }

    /// [Self::withdraw] for the override `by`, whose answer is saved with it.
    /// `None`: there is no such entry. After an error the drop may be saved.
    /// Ask again under a new lease: that fences a write still on its way.
    /// `tail`: EVT as it was before this drop. `allowed` is asked last before the save.
    pub async fn drop_ask(
        &mut self,
        by: &str,
        item: &Value,
        tail: &hub::StreamState,
        allowed: &Allowed<'_>,
    ) -> Result<Option<(LandAsk, Withdrawal)>> {
        let done = self.kept.dropped(self.hub.as_ref(), &self.repo, by);
        if let Some(done) = done.await? {
            return Ok(Some(done.answer(self.queue())));
        }
        let ask = self.queue().asks().iter().find(|a| a.matches_item(item));
        let Some(ask) = ask.cloned() else {
            return Ok(None);
        };
        let mut kept = self.kept.clone();
        // Its refusal could not be stated, and is not tried again (#4306). What keeps the
        // visit out is decided all the same, and the refusal has the only copy.
        if let Some(refusal) = kept.refusal.take_if(|r| r.ask == ask)
            && let Some(aside) = &refusal.aside
        {
            aside.write(self.hub.as_ref()).await?;
        }
        if ask.under_way {
            // The operator's record tells of it from now on.
            kept.untold = None;
        }
        let action = kept.queue.withdraw(item)?;
        kept.drops.push(Dropped {
            by: by.into(),
            ask: ask.clone(),
            aside: None,
            confirmed: None,
        });
        kept.fence(&ask, tail, self.revision());
        self.save_if(kept, allowed).await?;
        Ok(Some((ask, action)))
    }

    /// The place of the newest drop for this task at this head, in the EVT made
    /// at `made`. All of that one is later than a drop from before it.
    pub async fn dropped_at(
        &self,
        pr: u64,
        task: u64,
        head: &str,
        made: Time,
    ) -> Result<Option<u64>> {
        let after = |f: &Fence| match f.made {
            Some(of) if of != made => 0,
            _ => f.after,
        };
        let key = format!("{}{task}.{head}", fences_key(&self.repo, pr)?);
        let doc = self.hub.doc_get(&key).await?;
        let moved = doc.as_ref().and_then(|d| Fence::deserialize(&d.value).ok());
        let fences = self.kept.fences.iter();
        let fences = fences.filter(|f| (f.pr, f.task, &*f.head) == (pr, task, head));
        // Where the dispatch document was edited, it can have more than one, and one that is
        // older than the fence's own document.
        if let Some(fence) = fences.chain(&moved).max_by_key(|f| f.at()) {
            return Ok((!fence.ended).then(|| after(fence)));
        }
        let Some(doc) = doc else {
            return Ok(None);
        };
        // Where the drop was is not known, so only a push from now on ends it.
        let evt = self.hub.stream_state("evt.>").await?;
        let fence = Fence {
            pr,
            task,
            head: head.into(),
            after: evt.last,
            made: Some(evt.created),
            over: self.revision().0,
            ended: false,
        };
        let how = "the head counts as dropped now";
        self.mend(&doc, Some(json!(fence)), how).await?;
        Ok(Some(after(&fence)))
    }
}
