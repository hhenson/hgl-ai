//! The repository lease serializes its gate. A single revision serializes
//! admissions across repositories, even on different lander instances.
use super::*;
use crate::unread;

const KEY: &str = "doc.lander.trains";

/// The roster and its revision. One that does not read is rebuilt from the dispatch
/// documents. A reservation is marked there before the roster has it, so none is missed. One
/// that is on its way was read at the damaged revision, so either it or the rebuild
/// conflicts.
async fn roster(hub: &dyn Hub, journal: &Journal) -> Result<(BTreeSet<String>, Option<Revision>)> {
    let read = |d: &hgl_ai_kit::Doc| -> Result<BTreeSet<String>> {
        serde_json::from_value(d.value.clone()).context(KEY)
    };
    let Some(doc) = hub.doc_get(KEY).await? else {
        return Ok((BTreeSet::new(), None));
    };
    if let Ok(owners) = read(&doc) {
        return Ok((owners, Some(doc.revision)));
    }
    let owners = Journal::train_owners(hub)
        .await
        .with_context(|| format!("{KEY} cannot be read, nor be rebuilt yet"))?;
    let how = "rebuilt from the dispatch documents";
    match unread::mend(hub, journal.mended(), &doc, Some(json!(owners)), how).await {
        // Another holder was first. What it wrote counts.
        Err(e) if matches!(e.downcast_ref(), Some(HubError::Conflict { .. })) => {}
        done => done?,
    }
    let doc = hub.doc_get(KEY).await?.context("lost train roster")?;
    Ok((read(&doc)?, Some(doc.revision)))
}

/// Reserve before saving a new gate. Release only after clearing it. A
/// crash in either gap leaves an extra reservation, repaired by the next
/// look under that repository's lease. A lease timeout alone frees nothing.
async fn change(
    hub: &dyn Hub,
    journal: &mut Journal,
    repo: &str,
    limit: Option<u32>,
) -> Result<bool> {
    ensure!(
        journal.train_gate().is_none(),
        "a train still owns the gate"
    );
    let (mut owners, revision) = roster(hub, journal).await?;
    match limit {
        Some(n) => {
            let full = |owners: &BTreeSet<String>| {
                owners.iter().filter(|r| r.as_str() != repo).count() >= n as usize
            };
            if full(&owners) {
                // A rebuild can bring back a place that its holder was just giving up, and
                // nobody releases that again. The journals are read after the roster, so a
                // reservation made meanwhile conflicts with the write below.
                for other in owners.clone() {
                    if other != repo && !Journal::may_reserve(hub, &other).await? {
                        owners.remove(&other);
                    }
                }
                if full(&owners) {
                    return Ok(false);
                }
            }
            journal.set_train_place(true).await?;
            // Even if already present, write a new revision to fence a
            // delayed release by a prior holder of this repository.
            owners.insert(repo.to_owned());
        }
        None => {
            // Fence an earlier admission even if it has not committed yet.
            owners.remove(repo);
        }
    }
    // Read the global revision BEFORE confirming the repository lease.
    // If a takeover intervenes after refresh, only one writer can win.
    journal.refresh().await?;
    let result = match revision {
        Some(at) => hub.doc_update(KEY, json!(owners), at).await,
        None => hub.doc_create(KEY, json!(owners)).await,
    };
    match result {
        Ok(_) => Ok(true),
        Err(HubError::Conflict { .. }) if limit.is_some() => Ok(false),
        Err(e) => Err(e.into()),
    }
}

pub(super) async fn admit(hub: &dyn Hub, j: &mut Journal, repo: &str, limit: u32) -> Result<bool> {
    change(hub, j, repo, Some(limit)).await
}

pub(in crate::service) async fn release(hub: &dyn Hub, j: &mut Journal, repo: &str) -> Result<()> {
    if j.train_place() {
        change(hub, j, repo, None).await?;
        j.set_train_place(false).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::hub::memory::MemoryHub;

    #[tokio::test]
    async fn own_place_counts_once_and_takeover_fences_a_delayed_admission() -> Result<()> {
        let (hub, clock) = MemoryHub::scripted();
        let own: Arc<dyn Hub> = Arc::new(hub.connect("lander"));
        let h = own.as_ref();
        let take = |holder| Journal::acquire(own.clone(), "a", holder, seconds(60));
        let mut a = take("one").await?;
        let before = h.doc_create(KEY, json!(["a", "b"])).await?;
        assert!(!admit(h, &mut a, "a", 1).await?);
        assert!(admit(h, &mut a, "a", 2).await?);
        assert_ne!(h.doc_get(KEY).await?.unwrap().revision, before);
        release(h, &mut a, "a").await?;
        let gate = hub.gate(&format!("put:{KEY}"));
        let takeover = async {
            gate.reached().await;
            clock.advance(seconds(61));
            let mut next = take("two").await?;
            assert!(next.train_place());
            release(h, &mut next, "a").await?;
            gate.open();
            Ok::<_, anyhow::Error>(())
        };
        let (reserved, ()) = tokio::try_join!(admit(h, &mut a, "a", 2), takeover)?;
        assert!(!reserved);
        assert_eq!(h.doc_get(KEY).await?.unwrap().value, json!(["b"]));
        Ok(())
    }

    #[tokio::test]
    async fn two_holders_cannot_take_the_last_place() -> Result<()> {
        let (hub, _) = MemoryHub::scripted();
        let own: Arc<dyn Hub> = Arc::new(hub.connect("lander"));
        let mut a = Journal::acquire(own.clone(), "a", "one", seconds(60)).await?;
        let mut b = Journal::acquire(own.clone(), "b", "two", seconds(60)).await?;
        own.doc_create(KEY, json!(["c", "d", "e"])).await?;
        let gate = hub.gate(&format!("put:{KEY}"));
        let other = async {
            gate.reached().await;
            let result = admit(own.as_ref(), &mut b, "b", 4).await;
            gate.open();
            result
        };
        let (first, second) = tokio::join!(admit(own.as_ref(), &mut a, "a", 4), other);
        assert!(!first? && second?);
        assert_eq!(
            own.doc_get(KEY).await?.unwrap().value,
            json!(["b", "c", "d", "e"])
        );
        Ok(())
    }

    #[tokio::test]
    async fn four_places_survive_a_restart_and_a_lower_limit() -> Result<()> {
        let (hub, clock) = MemoryHub::scripted();
        let own: Arc<dyn Hub> = Arc::new(hub.connect("lander"));
        let take = |name| Journal::acquire(own.clone(), name, "one", seconds(60));
        for name in ["a", "b", "c", "d"] {
            let mut j = take(name).await?;
            assert!(admit(own.as_ref(), &mut j, name, 4).await?);
        }
        clock.advance(seconds(61));
        let mut fifth = take("e").await?;
        assert!(!admit(own.as_ref(), &mut fifth, "e", 4).await?);
        let mut prior = Journal::acquire(own.clone(), "a", "two", seconds(60)).await?;
        release(own.as_ref(), &mut prior, "a").await?;
        assert!(!admit(own.as_ref(), &mut fifth, "e", 3).await?);
        assert!(admit(own.as_ref(), &mut fifth, "e", 4).await?);
        Ok(())
    }

    async fn spoil(h: &dyn Hub) -> Result<Revision> {
        let at = h.doc_get(KEY).await?.unwrap().revision;
        Ok(h.doc_update(KEY, json!({"broken":true}), at).await?)
    }

    #[tokio::test]
    async fn a_damaged_roster_is_rebuilt_from_every_reservation() -> Result<()> {
        let (hub, _) = MemoryHub::scripted();
        let own: Arc<dyn Hub> = Arc::new(hub.connect("lander"));
        let h = own.as_ref();
        let take = |name| Journal::acquire(own.clone(), name, "one", seconds(60));
        let (mut a, mut b) = (take("a").await?, take("b").await?);
        assert!(admit(h, &mut a, "a", 4).await?);
        // Its journal does not read, and only the saved send names its gate.
        let sent = json!({"train_sent":{"train_gate":{}}});
        h.doc_create("doc.lander.dispatch.c", sent).await?;
        let mut single = take("single").await?;
        let broken = spoil(h).await?;
        // One without a reservation never reads the roster.
        release(h, &mut single, "single").await?;
        assert_eq!(h.doc_get(KEY).await?.unwrap().revision, broken);
        // The places of others count before a new one is given.
        assert!(!admit(h, &mut b, "b", 2).await?);
        assert_eq!(h.doc_get(KEY).await?.unwrap().value, json!(["a", "c"]));
        let kept = h.doc_keys("doc.lander.unread.trains.").await?;
        assert_eq!(kept.len(), 1);
        let old = h.doc_get(&kept[0]).await?.unwrap().value;
        assert_eq!(old, json!({"broken":true}));
        assert!(b.mended().lines()[0].contains(&kept[0]));
        // A release repairs it too.
        spoil(h).await?;
        release(h, &mut a, "a").await?;
        assert_eq!(h.doc_get(KEY).await?.unwrap().value, json!(["c"]));
        assert!(!a.train_place());
        Ok(())
    }

    /// The journal of `c`, whole but for the mark of its reservation.
    async fn damaged_mark() -> Result<Value> {
        let own: Arc<dyn Hub> = Arc::new(MemoryHub::scripted().0.connect("lander"));
        let mut c = Journal::acquire(own.clone(), "c", "one", seconds(60)).await?;
        c.set_train_place(true).await?;
        let mut raw = own.doc_get("doc.lander.dispatch.c").await?.unwrap().value;
        raw.as_object_mut().unwrap().remove("_lease");
        assert_eq!(raw["train_place"], true);
        raw["train_place"] = json!("damaged");
        Ok(raw)
    }

    /// Journals that do not read and do not say whether they have a reservation. Without its
    /// lease the second is like an empty one.
    async fn unreadable() -> Result<[Value; 3]> {
        Ok([
            json!({"train_sent":"damaged"}),
            json!({"_lease":"damaged"}),
            damaged_mark().await?,
        ])
    }

    #[tokio::test]
    async fn a_followed_repository_gives_up_a_place_whose_mark_is_damaged() -> Result<()> {
        let (hub, _) = MemoryHub::scripted();
        let own: Arc<dyn Hub> = Arc::new(hub.connect("lander"));
        let h = own.as_ref();
        let ttl = seconds(60);
        h.doc_create("doc.lander.dispatch.c", damaged_mark().await?)
            .await?;
        h.doc_create(KEY, json!(["c"])).await?;
        assert!(Journal::needs_drain(h, "c").await?);
        let mended = Mended::default();
        Journal::mend_train(own.clone(), "c", "one", ttl, &mended).await?;
        assert_eq!(mended.lines().len(), 1);
        let mut c = Journal::acquire(own.clone(), "c", "one", ttl).await?;
        release(h, &mut c, "c").await?;
        assert_eq!(h.doc_get(KEY).await?.unwrap().value, json!([]));
        assert!(!Journal::needs_drain(h, "c").await?);
        Ok(())
    }

    #[tokio::test]
    async fn a_journal_that_may_hide_a_reservation_holds_the_rebuild() -> Result<()> {
        for lost in unreadable().await? {
            let (hub, _) = MemoryHub::scripted();
            let own: Arc<dyn Hub> = Arc::new(hub.connect("lander"));
            let h = own.as_ref();
            let mut a = Journal::acquire(own.clone(), "a", "one", seconds(60)).await?;
            assert!(admit(h, &mut a, "a", 4).await?);
            h.doc_create("doc.lander.dispatch.c", lost).await?;
            let broken = spoil(h).await?;
            let why = format!("{:#}", release(h, &mut a, "a").await.unwrap_err());
            assert!(why.contains("doc.lander.dispatch.c"), "{why}");
            assert_eq!(h.doc_get(KEY).await?.unwrap().revision, broken);
            assert!(a.train_place());
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_place_given_up_during_a_rebuild_does_not_stay_taken() -> Result<()> {
        let (hub, _) = MemoryHub::scripted();
        let own: Arc<dyn Hub> = Arc::new(hub.connect("lander"));
        let h = own.as_ref();
        let take = |name| Journal::acquire(own.clone(), name, "one", seconds(60));
        let (mut a, mut b) = (take("a").await?, take("b").await?);
        assert!(admit(h, &mut a, "a", 1).await?);
        // The release has left the roster, and its journal still has the mark.
        let left = hub.gate(&format!("wrote:{KEY}"));
        let cleared = Notify::new();
        let giving_up = async {
            let released = release(h, &mut a, "a").await;
            cleared.notify_one();
            released
        };
        let rebuilding = async {
            left.reached().await;
            spoil(h).await?;
            // The rebuild has read the mark. It is cleared before the rebuild is written.
            let rebuild = hub.gate(&format!("put:{KEY}"));
            let clearing = async {
                rebuild.reached().await;
                left.open();
                cleared.notified().await;
                rebuild.open();
            };
            let (admitted, ()) = tokio::join!(admit(h, &mut b, "b", 1), clearing);
            admitted
        };
        let (released, admitted) = tokio::join!(giving_up, rebuilding);
        released?;
        assert!(admitted?);
        // Once by its own admission, and once by the rebuild.
        let writes = hub.writes();
        let of_a = |w: &&hgl_ai_kit::hub::memory::Write| w.name == KEY && w.value == json!(["a"]);
        assert_eq!(writes.iter().filter(of_a).count(), 2);
        assert_eq!(h.doc_get(KEY).await?.unwrap().value, json!(["b"]));
        Ok(())
    }

    #[tokio::test]
    async fn a_full_roster_keeps_the_place_of_a_journal_that_does_not_read() -> Result<()> {
        for lost in unreadable().await? {
            let (hub, _) = MemoryHub::scripted();
            let own: Arc<dyn Hub> = Arc::new(hub.connect("lander"));
            let h = own.as_ref();
            let take = |name| Journal::acquire(own.clone(), name, "one", seconds(60));
            let (_over, mut b) = (take("over").await?, take("b").await?);
            h.doc_create("doc.lander.dispatch.c", lost).await?;
            h.doc_create(KEY, json!(["c", "over"])).await?;
            assert!(!admit(h, &mut b, "b", 1).await?);
            assert!(admit(h, &mut b, "b", 2).await?);
            assert_eq!(h.doc_get(KEY).await?.unwrap().value, json!(["b", "c"]));
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_delayed_rebuild_cannot_undo_a_later_admission() -> Result<()> {
        let (hub, _) = MemoryHub::scripted();
        let own: Arc<dyn Hub> = Arc::new(hub.connect("lander"));
        let h = own.as_ref();
        let take = |name| Journal::acquire(own.clone(), name, "one", seconds(60));
        let (mut a, mut b) = (take("a").await?, take("b").await?);
        assert!(admit(h, &mut a, "a", 4).await?);
        spoil(h).await?;
        let gate = hub.gate(&format!("put:{KEY}"));
        let other = async {
            // The rebuild of the release has read every journal by now.
            gate.reached().await;
            let admitted = admit(h, &mut b, "b", 4).await;
            gate.open();
            admitted
        };
        let (released, admitted) = tokio::join!(release(h, &mut a, "a"), other);
        released?;
        assert!(admitted?);
        assert_eq!(h.doc_get(KEY).await?.unwrap().value, json!(["b"]));
        Ok(())
    }
}
