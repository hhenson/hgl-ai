//! A review can precede the PR's task link (hgl-ai#4445), and a copied
//! Ready result can precede the build that proves what it replaces.
//! Keep the picture before the first affected event so only events since
//! then need folding again. The result is that of a full fold.
use super::*;

/// Number of unresolved links for which a copy is kept.
const POINTS: usize = 8;
/// How near its end a full read keeps copies.
pub(super) const NEAR: usize = 1_000;

#[derive(Clone, PartialEq)]
enum Link {
    Pr(String, u64),
    Build(String),
}

/// The picture before the first event needing `link`, at `place`. It is
/// without the IDs, which the later picture has too. The tasks and documents
/// are shared until they change.
#[derive(Clone)]
pub(super) struct Point {
    link: Link,
    place: u64,
    picture: Picture,
}

impl Picture {
    /// Before the fold of `e`: keep a copy if a later link can change it.
    pub(super) fn keep_point(&mut self, e: &Event) {
        if let Some(id) = self.fleet.requests.missing_source(e) {
            if !self.far {
                self.keep_link(e, Link::Build(id.into()));
            }
            self.fleet.requests.defer(id);
            return;
        }
        if self.far || e.task().is_some() {
            return;
        }
        let Some(pr) = e.pr() else { return };
        if !self.table.unseen(&pr) || self.table.link(&pr).is_some() {
            return;
        }
        self.keep_link(e, Link::Pr(pr.0, pr.1));
    }

    fn keep_link(&mut self, e: &Event, link: Link) {
        let ids = std::mem::take(&mut self.ids);
        let dirty = std::mem::take(&mut self.dirty);
        let mut points = std::mem::take(&mut self.points);
        if points.len() == POINTS {
            points.remove(0);
        }
        points.push(Point {
            link,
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
            {
                continue;
            } else if self.fleet.requests.late_source(&event).is_some() {
                "identifies the source of a build copy before this picture"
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

/// Fold a late PR owner or build source from the first event that needs it.
/// None: there is no copy from before that event,
/// or it cannot tell every document.
pub(super) async fn relink(
    hub: &dyn Hub,
    mut old: Picture,
    msg: &Message,
    reading: &Reading,
) -> Result<Option<Picture>> {
    let event = Event::new(msg, String::new());
    let link = if let Some(id) = old.fleet.requests.late_source(&event) {
        Link::Build(id.into())
    } else if let Some((repo, number)) = event.pr() {
        Link::Pr(repo, number)
    } else {
        return Ok(None);
    };
    let at = old.points.iter().position(|p| p.link == link);
    let Some(at) = at else { return Ok(None) };
    // The later copies lack this link. The fold makes them again.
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
