//! A pull request can have events before the one that names its task: the forge
//! states the reviews of a new one before its opening. Such a link decides who
//! owned those events at their places (hgl-ai#4445). It changes nothing before
//! the first of them, so the picture as it was then is kept, and only what
//! came since is folded again. The result is that of a full fold.
use super::*;

/// The pull requests without an owner for which a copy is kept. Most new ones
/// get theirs within a few events, and some never do.
const POINTS: usize = 8;
/// How near its end a full read keeps copies.
pub(super) const NEAR: usize = 1_000;

/// The picture before the first event of `pr`, which is at `place`. It is
/// without the IDs, which the later picture has too. The tasks and documents
/// are shared until they change.
#[derive(Clone)]
pub(super) struct Point {
    pr: (String, u64),
    place: u64,
    picture: Picture,
}

impl Picture {
    /// Before the fold of `e`: keep a copy if a later link can change it.
    pub(super) fn keep_point(&mut self, e: &Event) {
        if self.far || e.task().is_some() {
            return;
        }
        let Some(pr) = e.pr() else { return };
        if !self.table.unseen(&pr) || self.table.link(&pr).is_some() {
            return;
        }
        let ids = std::mem::take(&mut self.ids);
        let dirty = std::mem::take(&mut self.dirty);
        let mut points = std::mem::take(&mut self.points);
        if points.len() == POINTS {
            points.remove(0);
        }
        points.push(Point {
            pr,
            place: e.msg.place.seq,
            picture: self.clone(),
        });
        self.ids = ids;
        self.dirty = dirty;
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
                || !self.table.discover(&event, &mut heads)
            {
                continue;
            } else {
                "links a pull request whose first events are too far back"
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
            if !self.fold(hub, &mut event).await? {
                let named = named(&entry.msg);
                return Ok(Some(format!("{named} contradicts earlier NOTE evidence")));
            }
        }
        self.publish_summaries()?;
        Ok(None)
    }
}

/// An event in words, for the log and health.
pub(super) fn named(msg: &Message) -> String {
    let (env, place) = (&msg.env, &msg.place);
    format!("{} {} at {} {}", env.kind, env.id, place.stream, place.seq)
}

/// `old` with `msg`, the event after it, which links events of its pull request
/// that `old` folded without an owner. None: there is no copy from before them,
/// or it cannot tell every document.
pub(super) async fn relink(
    hub: &dyn Hub,
    mut old: Picture,
    msg: &Message,
    reading: &Reading,
) -> Result<Option<Picture>> {
    let pr = Event::new(msg, String::new()).pr();
    let at = old.points.iter().position(|p| Some(&p.pr) == pr.as_ref());
    let Some(at) = at else { return Ok(None) };
    // The later copies have the same events without their owner. The fold
    // makes them again.
    old.points.truncate(at + 1);
    let Some(point) = old.points.pop() else {
        return Ok(None);
    };
    let from = point.place;
    let mut places: Vec<_> = old.ids.values().copied().filter(|&s| s >= from).collect();
    places.push(msg.place.seq);
    places.sort_unstable();
    let mut later = Vec::with_capacity(places.len());
    for seq in places {
        later.push(Entry::read(hub, seq).await?);
    }
    let mut new = point.picture;
    new.ids = old.ids;
    new.ids.retain(|_, seq| *seq < from);
    new.points = old.points;
    new.writer = old.writer;
    new.last_excluded = old.last_excluded;
    // A copy made while a retry was folded has the mark of that delivery.
    new.retry_after = None;
    let why = new
        .fold_later(hub, &later, Some(msg.place.seq), reading)
        .await?;
    if why.is_some() {
        return Ok(None);
    }
    // What a full read learned of a retry at its end is in no copy.
    new.unsettled = old.unsettled.or(new.unsettled);
    // An event whose ID came before is an entry too, but has no place in `ids`.
    new.entries = old.entries + 1;
    new.saved = old.saved;
    new.saved_through = old.saved_through;
    new.resave = old.resave || old.saved_through >= from;
    // What is stored is as `old` has it.
    let mut dirty: BTreeSet<_> = new
        .docs
        .keys()
        .filter(|key| !old.docs.contains_key(*key))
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
        if new.retires(&kind) && doc["withdrawn"] != true && !days::past(&key, hub.clock().now()) {
            new.withdraw(key, &kind, &doc, None);
        }
    }
    Ok(Some(new))
}
