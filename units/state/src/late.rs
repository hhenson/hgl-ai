//! A review can precede the PR's task link (hgl-ai#4445), and a copied
//! Ready result can precede the build that proves what it replaces. An edit of
//! a comment can precede the event that says it is on a pull request. A comment
//! can precede its review, which can be of another task (hgl-ai#8419).
//! Keep the picture before the first affected event so only events since
//! then need folding again. The result is that of a full fold.
use super::*;

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub(super) enum Link {
    Pr(String, u64),
    Build(String),
    // For the pull request of a comment, or for its review.
    Comment(String, u64, u64),
}

/// The tasks that reviews give to comments whose earlier events have another.
type Owners = BTreeMap<Comment, Task>;

/// The picture before the first event needing `link`, at `place`. It is
/// without the IDs and `stored`, which the later picture has too. The tasks and
/// documents are shared until they change.
#[derive(Clone)]
pub(super) struct Point {
    pub(super) link: Link,
    pub(super) place: u64,
    pub(super) picture: Picture,
}

fn point_for(old: &Picture, msg: &Message, owners: &Owners) -> Option<usize> {
    if !owners.is_empty() {
        // Any copy from before all their events serves.
        let first = old.table.first_place(owners.keys())?;
        return old.points.iter().rposition(|p| p.place <= first);
    }
    let event = Event::new(msg, String::new());
    let link = if let Some(id) = old.fleet.requests.late_source(&event) {
        Link::Build(id.into())
    } else if old.table.needs_discovery(&event) {
        let (repo, number) = event.pr()?;
        Link::Pr(repo, number)
    } else if let Some(((repo, number), id)) = old.finds_comment(&event) {
        Link::Comment(repo, number, id)
    } else {
        return None;
    };
    old.points.iter().position(|p| p.link == link)
}

/// The copy that `entries` need, and the owners that they show.
pub(super) fn rewind(
    old: &Picture,
    entries: &[Entry],
    delivering: Option<u64>,
) -> Option<(usize, Owners)> {
    let mut all = Owners::new();
    let mut first: Option<usize> = None;
    for e in entries
        .iter()
        .filter(|e| !e.pending || delivering == Some(e.msg.place.seq))
        .filter(|e| !old.ids.contains_key(&e.msg.env.id))
    {
        let owners = old.finds_owners(&e.msg);
        if let Some(at) = point_for(old, &e.msg, &owners) {
            first = Some(first.map_or(at, |first| first.min(at)));
            for (comment, task) in owners {
                all.entry(comment).or_insert(task);
            }
        }
    }
    first.map(|at| (at, all))
}

impl Picture {
    /// The comments that `msg` gives to another task than their events so far.
    pub(super) fn finds_owners(&self, msg: &Message) -> Owners {
        let mut e = Event::new(msg, String::new());
        self.find_comment_pr(&mut e);
        self.table.finds_owners(&e)
    }
    /// The task of `comment` is no guess any more, so nothing needs its copy.
    pub(super) fn drop_point(&mut self, ((repo, number), id): Comment) {
        let link = Link::Comment(repo, number, id);
        self.points.retain(|point| point.link != link);
    }

    pub(super) fn trim_points(&mut self, limit: usize) {
        let excess = self.points.len().saturating_sub(limit);
        if excess > 0 {
            self.points.drain(..excess);
            self.resave = true;
        }
    }

    /// Before the fold of `e`: keep a copy if a later link can change it.
    pub(super) fn keep_point(&mut self, e: &Event, limit: usize) {
        if let Some(id) = self.fleet.requests.missing_source(e) {
            if !self.far {
                self.keep_link(e, Link::Build(id.into()), limit);
            }
            self.fleet.requests.defer(id);
            return;
        }
        if self.far {
            return;
        }
        if let Some(((repo, number), id)) = self.guess(e) {
            self.keep_link(e, Link::Comment(repo, number, id), limit);
            return;
        }
        if let Some(((repo, number), id)) = self.table.needs_point(e) {
            self.keep_link(e, Link::Comment(repo, number, id), limit);
            return;
        }
        if e.task().is_some() {
            return;
        }
        let Some(pr) = e.pr() else { return };
        if !self.table.unseen(&pr) || self.table.link(&pr).is_some() {
            return;
        }
        self.keep_link(e, Link::Pr(pr.0, pr.1), limit);
    }

    fn keep_link(&mut self, e: &Event, link: Link, limit: usize) {
        let ids = std::mem::take(&mut self.ids);
        let dirty = std::mem::take(&mut self.dirty);
        let stored = std::mem::take(&mut self.stored);
        let mut points = std::mem::take(&mut self.points);
        let excess = points.len().saturating_sub(limit - 1);
        points.drain(..excess);
        points.push(Point {
            link,
            place: e.msg.place.seq,
            picture: self.clone(),
        });
        self.ids = ids;
        self.dirty = dirty;
        self.stored = stored;
        self.points = points;
    }

    /// Fold `later`, the entries after this picture in order, with the links
    /// that they have. Some: why only a full fold can tell what they give.
    pub(super) async fn fold_later(
        &mut self,
        hub: &dyn Hub,
        later: &[Entry],
        delivering: Option<u64>,
        reading: &Reading,
    ) -> Result<Option<String>> {
        let waits = |entry: &Entry| entry.pending && delivering != Some(entry.msg.place.seq);
        let mut heads = self.table.heads();
        let mut ids = BTreeSet::new();
        for entry in later {
            let msg = &entry.msg;
            let event = Event::new(msg, entry.at.clone());
            let why = if entry.retried.is_some() || disposition(msg).is_some() {
                "changes what an earlier event means"
            } else if !event.valid() {
                "is not valid"
            } else if !ids.insert(msg.env.id.as_str())
                || self.ids.contains_key(&msg.env.id)
                || waits(entry)
            {
                continue;
            } else if self.fleet.requests.late_source(&event).is_some() {
                "identifies the source of a build copy before this picture"
            } else if self.finds_comment(&event).is_some() {
                "shows a comment folded before this picture to be on a pull request"
            } else if self.table.discover(&event, &mut heads) {
                "links a pull request whose first events are too far back"
            } else {
                self.fleet.requests.discover(&event);
                continue;
            };
            return Ok(Some(format!("{} {why}", named(msg))));
        }
        for (n, entry) in later.iter().enumerate() {
            reading.step("later events folded", n, later.len()).await;
            self.entries += 1;
            if waits(entry) {
                self.pass_over(&entry.msg);
                self.unsettled = self.unsettled.or(Some(entry.msg.place.seq));
                continue;
            }
            let mut event = Event::new(&entry.msg, entry.at.clone());
            if !self.fold(hub, &mut event, reading).await? {
                let named = named(&entry.msg);
                return Ok(Some(format!("{named} contradicts earlier NOTE evidence")));
            }
            // Also one that was foreseen: a link can have changed the review's task.
            if !event.moved_comments.is_empty() {
                let named = named(&entry.msg);
                return Ok(Some(format!(
                    "{named} gives earlier events of a comment to another task"
                )));
            }
        }
        self.publish_summaries(reading.policy)?;
        Ok(None)
    }
}

/// An event in words, for the log and health.
pub(super) fn named(msg: &Message) -> String {
    let (env, place) = (&msg.env, &msg.place);
    format!("{} {} at {} {}", env.kind, env.id, place.stream, place.seq)
}

/// Fold a late PR owner, build source, or pull request or review of a comment from the
/// first event that needs it.
/// None: there is no copy from before that event,
/// or it cannot tell every document.
pub(super) async fn relink(
    hub: &dyn Hub,
    old: Picture,
    msg: &Message,
    reading: &Reading,
) -> Result<Option<Picture>> {
    let owners = old.finds_owners(msg);
    let Some(at) = point_for(&old, msg, &owners) else {
        return Ok(None);
    };
    let from = old.points[at].place;
    let mut places: Vec<_> = old.ids.values().copied().filter(|&s| s >= from).collect();
    places.push(msg.place.seq);
    places.sort_unstable();
    let later = past::History::of(hub, reading, places)
        .read(0..u64::MAX, "later events read")
        .await?;
    let count = old.entries + 1;
    let to = (at, owners);
    refold(hub, old, to, &later, Some(msg.place.seq), count, reading).await
}

pub(super) async fn refold(
    hub: &dyn Hub,
    mut old: Picture,
    (at, owners): (usize, Owners),
    later: &[Entry],
    delivering: Option<u64>,
    count: u64,
    reading: &Reading,
) -> Result<Option<Picture>> {
    // The later copies lack this link. The fold makes them again.
    old.points.truncate(at + 1);
    let Some(point) = old.points.pop() else {
        return Ok(None);
    };
    let from = point.place;
    let mut new = point.picture;
    new.table.foresee(old.table.foreseen().clone());
    new.table.foresee(owners);
    new.ids = old.ids;
    new.ids.retain(|_, seq| *seq < from);
    new.points = old.points;
    new.timelines.published(old.timelines);
    new.stored = old.stored;
    new.writer = old.writer;
    new.epoch = old.epoch;
    new.last_excluded = old.last_excluded;
    new.skipped = old.skipped;
    new.skipped_ends = old.skipped_ends;
    // A copy made while a retry was folded has the mark of that delivery.
    new.retry_after = None;
    let why = new.fold_later(hub, later, delivering, reading).await?;
    if why.is_some() {
        return Ok(None);
    }
    // What a full read learned of a retry at its end is in no copy.
    new.unsettled = old.unsettled.or(new.unsettled);
    // An event whose ID came before is an entry too, but has no place in `ids`.
    new.entries = count;
    new.saved = old.saved;
    new.saved_through = old.saved_through;
    new.resave = old.resave || old.saved_through >= from;
    // A standby has not published its previous rounds. Even unchanged
    // documents still owed by that picture must reach the hub at takeover.
    let mut dirty: BTreeSet<_> = new
        .docs
        .keys()
        .filter(|key| old.dirty.contains(*key) || !old.docs.contains_key(*key))
        .cloned()
        .collect();
    let mut gone = Vec::new();
    for (key, doc) in old.docs {
        match new.docs.get(&key) {
            Some(now) if Arc::ptr_eq(now, &doc) || *now == doc => {}
            Some(_) => {
                dirty.insert(key);
            }
            // It can be from before the picture was loaded.
            None if !new.whole => return Ok(None),
            None => gone.push((key, doc)),
        }
    }
    new.dirty = dirty;
    // As a full read does with them (`repair_partial`).
    for (key, doc) in gone {
        let kind = key.split('.').nth(2).unwrap_or_default().to_owned();
        if new.retires(&kind)
            && doc["withdrawn"] != true
            && !days::past(&key, hub.clock().now(), reading.policy.event_keep_days)
        {
            new.withdraw(key, &kind, &doc, None);
        }
    }
    Ok(Some(new))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reducing_the_point_limit_keeps_the_newest_and_marks_the_picture_for_save() {
        let mut picture = Picture {
            points: (1..=3)
                .map(|place| Point {
                    link: Link::Build(place.to_string()),
                    place,
                    picture: Picture::default(),
                })
                .collect(),
            ..Picture::default()
        };

        picture.trim_points(1);

        assert_eq!(picture.points.len(), 1);
        assert_eq!(picture.points[0].place, 3);
        assert!(picture.resave);
    }
}
