//! Read the history beside the writer, for a build that is to take over from it. The
//! reader saves its own picture and updates its fold's row in `doc.state.picture.folds`.
use super::*;

/// What a round of [`Projector::read_beside`] came to.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Round {
    /// The place in EVT of the last event that the picture has.
    pub through: u64,
    /// The index entries that this round added, or all where it read everything.
    pub added: u64,
    /// How far the saved picture reaches that this one goes on from: saved by this
    /// instance, or found there as it began. None: there is none.
    pub saved: Option<u64>,
    /// The place of an event that the writer did not finish, or that an unskip gave
    /// again and whose record has not come. Until then no picture is saved and no
    /// round goes on.
    pub waits: Option<u64>,
}

impl Projector {
    /// Fold what the index has now, beside the running writer, and save that under
    /// this build's own fold. The next round adds what came since. After an error
    /// the next round begins at the saved picture.
    ///
    /// The picture stays in memory without the writer. It has every document only
    /// where this instance read the whole history. One that began at a saved picture
    /// has those that changed since. On takeover the service claims the writer
    /// and adds the last entries to this picture.
    pub async fn read_beside(&self, hub: &dyn Hub) -> Result<Round> {
        let mut slot = self.0.slot.lock().await;
        let reading = self.limits(hub, true).await;
        let reading = &reading;
        ensure!(
            slot.as_ref().is_none_or(|p| p.writer == 0),
            "this instance is the writer, and reads nothing beside itself"
        );
        // Before the index: what begins an epoch later ends this picture.
        let writer = hub.doc_get(WRITER).await?;
        let writer =
            writer.context("no state has written here, so there is none to read beside")?;
        let epoch = text(&writer.value["epoch"]).to_owned();
        let _beside = reading.beside();

        let known = match slot.take() {
            Some(picture) if picture.epoch != epoch => {
                Err("a skip, an unskip or a rebuild came after the picture".into())
            }
            Some(mut picture) => {
                picture.trim_points(reading.policy.points);
                if let Some(place) = picture.unsettled {
                    if unfinished(hub, place, reading).await? {
                        let round = picture.round(0);
                        *slot = Some(picture);
                        return Ok(round);
                    }
                    Err(format!("the event at EVT place {place} is finished now"))
                } else {
                    let before = picture.entries;
                    let added = add(hub, picture, reading).await?;
                    added.map(|picture| (before, picture))
                }
            }
            None => saved::resume(hub, None, None, true, reading)
                .await?
                .map(|picture| (picture.saved, picture)),
        };
        let (mut before, mut picture) = match known {
            Ok(known) => known,
            Err(why) => {
                reading.whole(&why, None);
                let mut picture = Picture {
                    epoch: epoch.clone(),
                    ..Default::default()
                };
                // With a limit it compares nothing with the documents: they are the
                // writer's, and the start that claims compares them.
                let all = Some(u64::MAX);
                replay(hub, &mut picture, None, all, true, reading).await?;
                (0, picture)
            }
        };
        picture.epoch = epoch;
        // Save marks only for documents this fold would publish.
        if timeline::retain(hub, &mut picture, reading, None, None).await? {
            before = 0;
        }
        if picture.unsettled.is_none() {
            picture.unsettled = given_again(hub, &picture, reading).await?;
        }
        self.save_beside(hub, &mut picture, reading).await;
        let round = picture.round(picture.entries - before);
        *slot = Some(picture);
        Ok(round)
    }

    /// How long a standby may take to read all that this writer has, at the pace of the
    /// rules now. It grows with the history, so no default falls below a full read.
    pub(super) async fn full_read(&self, hub: &dyn Hub) -> chrono::Duration {
        let pace = self.limits(hub, false).await.policy.beside;
        let slot = self.0.slot.lock().await;
        time_to_read(slot.as_ref().map_or(0, |p| p.entries), pace)
    }

    // The round may have spent minutes reading or saving after its listing.
    // Count the tail now and reject insertions inside the folded prefix.
    pub(super) async fn caught_up(&self, hub: &dyn Hub) -> Result<bool> {
        let slot = self.0.slot.lock().await;
        let picture = slot.as_ref().context("missing standby picture")?;
        let reading = self.limits(hub, false).await;
        let pace = reading.policy.beside.per_second();
        let writer = hub.doc_get(WRITER).await?.context("missing writer")?;
        // Counting a prefix that ends inside a part reads that part.
        let _beside = reading.beside();
        let past = past::History::list(hub, &reading).await?;
        if text(&writer.value["epoch"]) != picture.epoch
            || past.count(picture.through).await? != picture.entries
        {
            return Ok(false);
        }
        // Count each place once even while both the index and a part hold it.
        match past.last() {
            Some(last) if last > picture.through => {
                Ok(past.count(last).await? - picture.entries <= pace)
            }
            _ => Ok(true),
        }
    }

    async fn save_beside(&self, hub: &dyn Hub, picture: &mut Picture, reading: &Reading) {
        let first = picture.saved == 0 && picture.entries > 0;
        let due = self.is_due(hub, picture, first, reading);
        reading.unsettled(picture.unsettled);
        if !due || picture.unsettled.is_some() {
            return;
        }
        // What this fold would leave in the hub.
        let marks = picture.docs.iter();
        let marks = marks.map(|(key, doc)| (key.clone(), saved::mark(doc)));
        if picture.whole {
            picture.stored = marks.collect();
        } else {
            picture.stored.extend(marks);
        }
        // The writer can remove the picture from before. So until this one is saved, none
        // is known to be.
        (picture.saved, picture.saved_through) = (0, 0);
        let failed = match saved::save_beside(hub, picture, reading).await {
            Ok(true) => {
                picture.saved = picture.entries;
                picture.saved_through = picture.through;
                picture.resave = false;
                None
            }
            Ok(false) => None,
            Err(e) => Some(e.to_string()),
        };
        *self.saved_at() = Some(hub.clock().now());
        reading.saved(failed);
    }
}

/// Twice the paced reads, since the fold and the save come after them, and two hours at least.
fn time_to_read(entries: u64, pace: BesideReads) -> chrono::Duration {
    let reads = entries.div_ceil(pace.per_second());
    chrono::Duration::hours(2).max(chrono::Duration::seconds(2 * reads as i64))
}

/// `picture` with the entries that came after it, or why everything must be read.
async fn add(
    hub: &dyn Hub,
    picture: Picture,
    reading: &Reading,
) -> Result<Result<Picture, String>> {
    let past = past::History::list(hub, reading).await?;
    if past.count(picture.through).await? != picture.entries {
        return Ok(Err(
            "the index has another event before the end of the picture".into(),
        ));
    }
    saved::follow(hub, picture, &past, u64::MAX, None, true, reading).await
}

/// Whether the writer still has to finish the event at `place`. The end of one that an
/// unskip gave again begins an epoch.
async fn unfinished(hub: &dyn Hub, place: u64, reading: &Reading) -> Result<bool> {
    let entry = past::entry(hub, place, reading).await?;
    Ok(entry.pending || entry.retried.is_some())
}

impl Picture {
    fn round(&self, added: u64) -> Round {
        Round {
            through: self.through,
            added,
            saved: (self.saved > 0).then_some(self.saved_through),
            waits: self.unsettled,
        }
    }
}

// The consumer has drained. Claim before listing the tail, exactly as on
// a cold start. An invalidated prefix goes through normal recovery.
pub(super) async fn take_over(
    hub: &dyn Hub,
    picture: Picture,
    reading: &Reading,
) -> Result<Picture> {
    let claim = rebuild::claim_writer(hub, Some(&reading.fold)).await?;
    if picture.epoch == claim.epoch
        && picture.unsettled.is_none()
        && given_again(hub, &picture, reading).await?.is_none()
        && let Ok(mut p) = add(hub, picture, reading).await?
    {
        p.writer = claim.revision.0;
        if (p.whole || p.pending_tail.is_some())
            && repair_partial(hub, &mut p, &BTreeMap::new(), reading).await?
        {
            return restore(hub, None, None, reading).await;
        }
        // Expired timelines may still be stored by the old writer, even
        // when this process folded every event. Let publication remove them.
        if (p.whole && !p.timelines.has_expired()
            || mend_other(hub, &mut p, reading).await?.is_none())
            && builds::ended(hub, &p, p.through, false).await?.is_empty()
        {
            p.resave = true;
            return Ok(p);
        }
    }
    restore(hub, None, None, reading).await
}

#[test]
fn the_default_wait_is_never_below_a_full_read() {
    let wait = |entries, pace| time_to_read(entries, BesideReads::new(pace).unwrap()).num_seconds();
    assert_eq!(wait(0, 1_000), 7_200);
    // The history of 1 January 2027, at the default and at the pace before that.
    assert_eq!(wait(1_540_000, 1_000), 7_200);
    assert_eq!(wait(1_540_000, 250), 12_320);
    for entries in [10_000_000, 40_000_000] {
        for pace in [1, 250, 1_000, 10_000] {
            assert!(wait(entries, pace) >= 2 * entries as i64 / pace);
        }
    }
}
