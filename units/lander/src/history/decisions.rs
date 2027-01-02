//! Acknowledged places will not be delivered again. Keep the EVT read separate
//! from the head revision used to publish its result.
use super::*;

#[derive(Default)]
pub(super) struct Recovery {
    through: u64,
    // Include gaps: another reader can fill one without advancing the head.
    candidates: BTreeMap<u64, Message>,
    // A repair can adopt any whole page of this EVT. Reuse it by place
    // instead of deleting it or writing another copy on each conflict.
    pages: Vec<(String, BTreeSet<u64>)>,
}

/// Staged decisions were written in place order. Compare the entire row,
/// including the storage time. Rows now indexed by the other writer still
/// have to decode when the page is read back.
fn matches_page(
    page: &Value,
    made: Time,
    places: &BTreeSet<u64>,
    found: &BTreeMap<u64, &Message>,
) -> bool {
    let Some(rows) = page["facts"].as_array() else {
        return false;
    };
    page["made"] == json!(made)
        && rows.len() == places.len()
        && rows
            .iter()
            .zip(places)
            .all(|(saved, seq)| match found.get(seq) {
                Some(m) => *saved == row(m),
                None => fact(saved).is_ok_and(|m| m.place.seq == *seq),
            })
}

/// An unpublished page may have disappeared or changed since the last
/// attempt. Read it directly, bypassing the cache of published pages.
async fn stage_pages(
    hub: &dyn Hub,
    made: Time,
    found: &BTreeMap<u64, &Message>,
    page_bytes: usize,
    pages: &mut Vec<(String, BTreeSet<u64>)>,
) -> Result<Changes> {
    let mut covered = BTreeSet::new();
    for i in (0..pages.len()).rev() {
        let (id, places) = &pages[i];
        if !places.iter().any(|seq| found.contains_key(seq)) {
            continue;
        }
        let doc = hub
            .doc_get(&format!("{PAGES}{id}"))
            .await
            .context(NotNow("cannot check staged writer decisions"))?;
        if doc.is_some_and(|doc| matches_page(&doc.value, made, places, found)) {
            covered.extend(places.iter().copied());
        } else {
            pages.swap_remove(i);
        }
    }
    let new = found
        .values()
        .copied()
        .filter(|m| !covered.contains(&m.place.seq))
        .collect();
    mend::write_pages(hub, made, new, page_bytes, pages).await?;
    let rows = pages.iter().flat_map(|(id, places)| {
        places
            .iter()
            .filter_map(move |seq| found.get(seq).map(|m| (id.as_str(), *m)))
    });
    Ok(fact_rows(rows))
}

impl History {
    pub(crate) fn recovery_pending(&self) -> bool {
        !self.head.writer_decisions
    }

    /// Operator command against an existing copy. Never create or mend a head
    /// here, and report failure if the marker could not be published.
    pub async fn upgrade_decisions(hub: Arc<dyn Hub>, figures: &Figures) -> Result<()> {
        ensure!(hub.identity() == "lander", "requires lander identity");
        let mut history = Self::saved(hub, figures).await?;
        history.recover_decisions().await
    }

    pub(super) fn adopt(&mut self, mut saved: Self) -> Result<()> {
        let saved_evt = self.made();
        let now = saved.made();
        ensure!(
            now == saved_evt,
            Remade {
                saved: saved_evt,
                now
            }
        );
        if saved.recovery_pending() {
            saved.recovery = std::mem::take(&mut self.recovery);
        }
        // Both are of this same EVT. A repair can have found a page changed, so the
        // facts are read again after one.
        if saved.mended.is_none() {
            saved.mended = self.mended.take();
            saved.shared = self.shared.clone();
        }
        saved.stored = self.stored.clone();
        saved.health = self.health.take();
        saved.readers = std::mem::take(&mut self.readers);
        saved.replace(Vec::new());
        *self = saved;
        self.report_health();
        Ok(())
    }

    /// A readable copy still lets the journal settle an earlier push. Only
    /// startup and maintenance can defer. A landing view needs the marker.
    pub(crate) async fn try_recovery(&mut self) -> Result<()> {
        if !self.head.archived
            && let Err(e) = self.archive_controls().await
        {
            let why = crate::redact::redact(&e.to_string());
            tracing::warn!(%why, "control turn migration deferred");
            // Another writer may have published a new root and retired this
            // one. Recheck a fresh head on the next maintenance pass.
            self.verify_index = true;
        }
        // Retained decisions can expire while an unrelated page stays unreadable.
        match Box::pin(self.recover_decisions()).await {
            Err(e) if e.is::<NotNow>() && e.is::<HubError>() => {
                let why = crate::redact::redact(&e.to_string());
                tracing::warn!(%why, "writer decision recovery deferred");
                Ok(())
            }
            result => result,
        }
    }

    pub(super) async fn recover_decisions(&mut self) -> Result<()> {
        let tries = self.figures.decision_recovery_tries.max(1);
        for attempt in 1..=tries {
            if !self.recovery_pending() {
                return Ok(());
            }
            self.retained_decisions()
                .await
                .context(NotNow("cannot read retained writer decisions"))?;
            let error = match self.publish_decisions().await {
                Ok(()) => return Ok(()),
                Err(e) => e,
            };
            // A concurrent index rotation can remove a node of the old root
            // before we even reach the conditional write.
            let conflict = matches!(error.downcast_ref(), Some(HubError::Conflict { .. }));
            if !conflict && !unread::is_unreadable(&error) {
                return Err(error);
            }
            let mut saved = Self::saved(self.data.hub.clone(), &self.figures).await?;
            // This reload did not verify the index.
            saved.verify_index = self.verify_index;
            if !conflict && saved.head_revision == self.head_revision {
                return Err(error);
            }
            let expected = self.head_revision.0;
            self.adopt(saved)?;
            if !self.recovery_pending() {
                return Ok(());
            }
            if attempt == tries {
                return Err(HubError::Conflict {
                    key: HEAD.into(),
                    expected,
                })
                .context(NotNow("writer decision recovery still pending"));
            }
        }
        unreachable!()
    }

    async fn retained_decisions(&mut self) -> Result<()> {
        same_evt(self.data.hub.as_ref(), self.made()).await?;
        let mut tail = self.data.hub.events_tail().await?;
        tail.seq = tail.seq.min(self.head.through);
        let read = &mut self.recovery;
        if read.through >= tail.seq {
            return Ok(());
        }
        let mut at = Place::new(hub::EVENTS, read.through);
        let filters = [DECISION.to_owned()];
        let start = tokio::time::Instant::now();
        let mut events = 0_u64;
        tracing::warn!(
            after = at.seq,
            through = tail.seq,
            "reading retained writer decisions"
        );
        let result = async {
            while at.seq < tail.seq {
                let step = self.data.hub.event_next(&filters, &at, &tail).await?;
                #[cfg(test)]
                super::tests::decision_read(at.seq).await;
                let Some(place) = step.place() else { break };
                at = place.clone();
                if !matches!(&step, EventStep::Gap { .. }) {
                    events += 1;
                }
                if let EventStep::Event(m) = step
                    && writer_decision(&m)
                {
                    read.candidates.insert(at.seq, *m);
                }
                read.through = at.seq;
            }
            same_evt(self.data.hub.as_ref(), self.data.head.made).await
        }
        .await;
        tracing::warn!(
            events,
            seconds = start.elapsed().as_secs_f64(),
            through = read.through,
            complete = result.is_ok(),
            "finished reading retained writer decisions"
        );
        result
    }

    /// Reconcile with this revision's pages and index before adding rows.
    /// Publish the root, counts and marker together, leaving gaps untouched.
    async fn publish_decisions(&mut self) -> Result<()> {
        let mut head = self.head.clone();
        let mut found = BTreeMap::new();
        let mut known = Vec::new();
        for (&seq, m) in &self.recovery.candidates {
            if head.lacks(seq) {
                continue;
            }
            let key = fact_key(&subjects(m)[0], seq);
            if self.recent.contains_key(&seq)
                || self
                    .data
                    .index
                    .get(head.root.as_ref(), &key)
                    .await
                    .context(NotNow("cannot check indexed writer decisions"))?
                    .is_some()
            {
                known.push(seq);
            } else {
                found.insert(seq, m);
            }
        }
        let mut old = Nodes::new();
        let mut created = Nodes::new();
        if !found.is_empty() {
            let changes = stage_pages(
                self.data.hub.as_ref(),
                head.made,
                &found,
                self.figures.page_bytes,
                &mut self.recovery.pages,
            )
            .await?;
            let added = found.len() as u64;
            old = self.stage_index(&mut head, changes, &mut created).await?;
            head.indexed += added;
            head.facts += added;
        }
        for seq in known {
            self.recovery.candidates.remove(&seq);
        }
        head.writer_decisions = true;
        self.publish_index(head, created).await?;
        self.recovery = Recovery::default();
        self.retire(old).await;
        Ok(())
    }
}
