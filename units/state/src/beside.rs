//! Read the history beside the writer, for a build that is to take over from it. The
//! writer goes on as if nobody read: this claims nothing, and writes only the saved
//! picture of its own fold.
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
    /// this build's own fold. The next round adds what came since. It writes no other
    /// document. After an error the next round begins at the saved picture.
    ///
    /// The picture stays in memory without the writer. It has every document only
    /// where this instance read the whole history. One that began at a saved picture
    /// has those that changed since. The first event that this
    /// instance then handles claims it, and begins at the saved picture.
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

    async fn save_beside(&self, hub: &dyn Hub, picture: &mut Picture, reading: &Reading) {
        let first = picture.saved == 0 && picture.entries > 0;
        let due = first || picture.resave || picture.entries >= picture.saved + self.0.every.0;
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
        // The save sets the picture from before aside, so until it is done none is saved.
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
        reading.saved(failed);
    }
}

/// `picture` with the entries that came after it, or why everything must be read.
async fn add(
    hub: &dyn Hub,
    picture: Picture,
    reading: &Reading,
) -> Result<Result<Picture, String>> {
    let past = past::History::list(hub, reading).await?;
    let fits = past
        .fits(picture.through, picture.entries, Some(&picture))
        .await?;
    if fits != Some(true) {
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
