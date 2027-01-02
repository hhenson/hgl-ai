//! Which reply ends which of a seat's build, test and helper waits. The ask's
//! row keeps what was asked for, the builder's and the tester's records prove
//! what a reply is of, and the turn that admits the reply keeps the match until
//! the wait is retired (doc.bridge.seat, `turn.matched`).
use super::*;
use bindings::list;
use kit::{DocRow, testing::layout::Layout};
use refusals::{Refusal, Unreadable, Unsettled};
use sha2::{Digest, Sha256};
use std::{cell::Cell, collections::BTreeSet, path::Path};
use tokio::sync::{Notify, watch};

/// How long the proofs that a note's looks were given are kept after the last of them. It
/// drops what an admission left that never came to its end. However long the hub's lists
/// take, they stay while a look for the note still waits for one, and for the next pass of
/// the seat loop; a first look's stay as long as each pass looks for that note again.
const KEPT: chrono::TimeDelta = chrono::TimeDelta::seconds(60);

/// When a proof was given, and the pass in which it was given or last served.
#[derive(Clone, Copy)]
struct Proof {
    at: Time,
    pass: u64,
}

impl Proof {
    fn holds(self, now: Time, passes: u64) -> bool {
        passes - self.pass <= 1 || now - self.at < KEPT
    }
}

/// The admission that a look at the records is for.
struct Look {
    note: String,
    /// Right before the claim, and not the first one.
    last: bool,
    /// It asked the follower for what it needs, and comes again.
    lacked: Cell<bool>,
}

tokio::task_local! {
    static LOOK: Look;
}

tokio::task_local! {
    static READS: std::cell::RefCell<Reads>;
}

#[derive(Default)]
pub(super) struct Reads {
    docs: BTreeMap<String, Option<Revision>>,
    groups: BTreeMap<(String, String), Vec<String>>,
}

impl Reads {
    pub(super) fn remember(&mut self, name: String, at: Revision) {
        self.docs.entry(name).or_insert(Some(at));
    }

    async fn unchanged(&self, bus: &Bus) -> bool {
        futures::stream::iter(self.docs.clone())
            .map(|(key, at)| async move {
                matches!(bus.hub.doc_get(&key).await,Ok(doc) if doc.as_ref().map(|d|d.revision)==at)
            })
            .buffer_unordered(feed::AHEAD)
            .all(futures::future::ready)
            .await
    }

    pub(super) async fn current(self, bus: &Bus) -> bool {
        // Reads can span beats. Check membership after the reads and
        // compare every watched group and revision without yielding.
        if !self.unchanged(bus).await {
            return false;
        }
        let index = &bus.bound.kin;
        let followed = index.known.lock().unwrap().followed;
        let mut buckets = BTreeMap::new();
        for (of, key) in self.groups.keys() {
            if followed {
                if let std::collections::btree_map::Entry::Vacant(slot) = buckets.entry(of.clone())
                {
                    let Ok(created) = index.catch_up(bus, of).await else {
                        return false;
                    };
                    slot.insert(created);
                }
            } else if index.listed(bus, of, key).await.is_err() {
                return false;
            }
        }
        // A list proves which names exist. The watch may still be behind
        // on a replacement of an existing name, including a rebuild fence,
        // and without a watch a list reads no known name again.
        if !self.groups.is_empty() && !self.unchanged(bus).await {
            return false;
        }
        let known = index.known.lock().unwrap();
        self.groups.iter().all(|((of, key), names)| {
            let Some(group) = known.of.get(of) else {
                return !followed && names.is_empty();
            };
            if followed && group.created.as_ref() != buckets.get(of) {
                return false;
            }
            group.of(key) == *names
                && (!followed
                    || names.iter().all(|name| {
                        group.names.get(name).map(|(_, at)| Some(*at))
                            == self.docs.get(name).copied()
                    }))
        })
    }
}

fn remember(doc: &Doc) {
    let _ = READS.try_with(|reads| reads.borrow_mut().remember(doc.name.clone(), doc.revision));
}

/// Remember the first revision read, even if origin reads a record again.
pub(super) async fn tracked<T>(look: impl Future<Output = T>) -> (T, Reads) {
    READS
        .scope(Default::default(), async {
            let result = look.await;
            (result, READS.with(|reads| reads.take()))
        })
        .await
}

/// Run `look` for the admission of `msg`. One within another is part of that. Once a last
/// look has all that it needs, the next one asks anew.
async fn looking<T>(bus: &Bus, msg: &Message, last: bool, look: impl Future<Output = T>) -> T {
    if LOOK.try_with(|_| ()).is_ok() {
        return look.await;
    }
    let this = Look {
        note: msg.env.id.clone(),
        last,
        lacked: Cell::new(false),
    };
    let look = async {
        let found = look.await;
        if last && !LOOK.with(|look| look.lacked.get()) {
            bus.bound.kin.spent(&msg.env.id);
        }
        found
    };
    LOOK.scope(this, look).await
}

/// A pending first or last look wakes the loop when its proof arrives.
fn too_early(bus: &Bus, msg: &Message) -> bool {
    let last = LOOK.try_with(|look| look.last).unwrap_or_default();
    !last && bus.bound.kin.awaits(&msg.env.id, false)
}

/// A normal wait for the follower. Callers must defer even a moved note.
#[derive(Debug)]
pub(super) struct Pending;

impl std::fmt::Display for Pending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("waiting for the record index")
    }
}

impl std::error::Error for Pending {}

/// Which request or event each record of the builder and the tester is of. A record
/// states it from its first write on and never changes it. A bridge that serves seats
/// follows the records in a task of its own ([`follow`]), and a look that comes before
/// the index holds what it needs proves nothing yet. Any other reader has no seat to
/// hold up, and its look reads the records itself.
#[derive(Default)]
pub(super) struct Kin {
    known: Mutex<Known>,
    /// Counts the looks that found too little: a watch that ended is opened again then.
    looks: watch::Sender<u64>,
    /// The index has moved on since such a look.
    moved: Notify,
}

#[derive(Default)]
struct Known {
    followed: bool,
    /// One look at many waits, which lists the records once ([`snapshot`]), and how many it
    /// reads at once.
    once: Option<usize>,
    /// The passes of the seat loop.
    passes: u64,
    /// By the prefix of the records.
    of: BTreeMap<String, Index>,
}

impl Known {
    /// Whether a look for `note`, or its last one, waits for the follower.
    fn awaits(&self, note: &str, last: bool) -> bool {
        let of = |index: &Index| {
            let needs = index.awaited.range(needs_of(note)..).map(|(need, _)| need);
            let mut own = needs.take_while(|need| need.0 == note);
            own.any(|need| need.2 || !last)
        };
        self.of.values().any(of)
    }
}

/// What a look needs the records for: the note that it is for (without one, what they are
/// of), what they are of, and whether it is that note's last look. The note comes first,
/// so a look passes only its own among those of a long queue.
type Need = (String, String, bool);

/// Where the needs of `note` begin.
fn needs_of(note: &str) -> Need {
    (note.to_owned(), String::new(), false)
}

/// The records under one prefix, and what is known of their being all.
#[derive(Default)]
struct Index {
    /// What each record is of, by its name, and the names by that.
    names: BTreeMap<String, (String, Revision)>,
    /// Latest list by the request count at its start.
    validation: watch::Sender<u64>,
    kin: BTreeMap<String, BTreeSet<String>>,
    /// When the hub made the bucket that these are of, once they are known to be all. One
    /// made again counts anew.
    created: Option<Time>,
    /// Every record is here up to this sequence of the bucket.
    through: u64,
    /// Counts the looks that found too little.
    asks: u64,
    /// A failed watch waits for the next interested look to reopen it.
    retry: bool,
    /// The last list for a reader that follows nothing, while it holds ([`Kin::settled`]),
    /// or the record that it could not read.
    listed: Option<Result<(), Unreadable>>,
    /// The bucket's making and its last write from before that list. None: not known.
    mark: Option<(Time, u64)>,
    /// What those need, by the count at the first of them.
    awaited: BTreeMap<Need, u64>,
    /// Every record from before the need was stated is here. With the last such proof for
    /// the same note.
    granted: BTreeMap<Need, Proof>,
}

impl Index {
    fn take(&mut self, name: &str, kin: Option<String>, at: Revision) {
        if let Some((old, revision)) = self.names.get_mut(name)
            && Some(&*old) == kin.as_ref()
        {
            *revision = at;
            return;
        }
        if let Some((old, _)) = self.names.remove(name)
            && let Some(names) = self.kin.get_mut(&old)
        {
            names.remove(name);
        }
        if let Some(kin) = kin {
            self.kin.entry(kin.clone()).or_default().insert(name.into());
            self.names.insert(name.into(), (kin, at));
        }
    }

    fn of(&self, kin: &str) -> Vec<String> {
        let names = self.kin.get(kin).into_iter().flatten();
        names.cloned().collect()
    }
}

impl Kin {
    /// Waits until the index has moved on since a look that found too little.
    pub async fn moved(&self) {
        self.moved.notified().await;
    }

    /// A pass of the seat loop begins, which looks at each note that can go.
    pub fn pass(&self) {
        self.known.lock().unwrap().passes += 1;
    }

    fn change<T>(&self, of: &str, change: impl FnOnce(&mut Index) -> T) -> T {
        let mut known = self.known.lock().unwrap();
        change(known.of.entry(of.into()).or_default())
    }

    /// Only a failed watch needs another signal while a look waits.
    pub fn awaits(&self, note: &str, last: bool) -> bool {
        let mut known = self.known.lock().unwrap();
        let waits = known.awaits(note, last);
        if waits
            && known
                .of
                .values_mut()
                .any(|index| std::mem::take(&mut index.retry))
        {
            self.looks.send_modify(|n| *n += 1);
        }
        waits
    }

    /// The records under `of` are all here up to `through`, by a list begun after the look
    /// `asked`. Whether a look waited for that.
    fn grant(&self, of: &str, created: Time, through: u64, asked: u64, now: Time) -> bool {
        let mut known = self.known.lock().unwrap();
        let passes = known.passes;
        let proof = Proof {
            at: now,
            pass: passes,
        };
        let index = known.of.entry(of.into()).or_default();
        index.created = Some(created);
        index.through = through;
        index.validation.send_replace(asked);
        // One that asked since has a list of its own next.
        let awaited = std::mem::take(&mut index.awaited).into_iter();
        let (had, later): (BTreeMap<_, _>, _) = awaited.partition(|(_, n)| *n <= asked);
        index.awaited = later;
        let notes: BTreeSet<String> = had.keys().map(|need| need.0.clone()).collect();
        let had = had.into_keys().map(|need| (need, proof));
        index.granted.extend(had);
        let awaited = known.of.values().flat_map(|index| index.awaited.keys());
        let waits: BTreeSet<String> = awaited.map(|need| need.0.clone()).collect();
        for index in known.of.values_mut() {
            index.granted.retain(|need, given| {
                if notes.contains(&need.0) {
                    *given = proof;
                }
                waits.contains(&need.0) || given.holds(now, passes)
            });
        }
        !notes.is_empty()
    }

    /// A resumed check needs its own grant. Later writes outside
    /// the watched prefix do not invalidate the requested list.
    async fn catch_up(&self, bus: &Bus, of: &str) -> Result<Time> {
        let state = bus.hub.stream_state(&format!("{of}>")).await?;
        let request = self.change(of, |index| {
            if index.created == Some(state.created) && index.through >= state.last {
                return None;
            }
            index.asks += 1;
            Some((index.asks, index.validation.subscribe()))
        });
        if let Some((asked, mut grants)) = request {
            self.looks.send_modify(|n| *n += 1);
            drop(grants.wait_for(|given| *given >= asked).await?);
        }
        Ok(state.created)
    }

    /// The admission of `note` is decided: another one needs its own proof.
    fn spent(&self, note: &str) {
        for index in self.known.lock().unwrap().of.values_mut() {
            index.awaited.retain(|need, _| need.0 != note);
            index.granted.retain(|need, _| need.0 != note);
        }
    }

    /// The names of the records that are of `kin`. They are all up to the last write that
    /// the hub has now, or, as writes of other keys never end, at least up to the first
    /// time that this look asked. An error: that is not known. The follower then finds it
    /// out, and wakes the loop for another look ([`Self::moved`]).
    async fn followed(&self, bus: &Bus, of: &str, kin: &str) -> Result<Vec<String>> {
        let look = LOOK.try_with(|look| (look.note.clone(), look.last));
        let (note, last) = look.unwrap_or_else(|_| (kin.to_owned(), false));
        if self.awaits(&note, last) {
            let _ = LOOK.try_with(|look| look.lacked.set(true));
            return Err(Pending.into());
        }
        let state = bus.hub.stream_state(&format!("{of}>")).await?;
        let now = bus.hub.clock().now();
        let names = {
            let mut known = self.known.lock().unwrap();
            let waits = known.awaits(&note, false);
            let passes = known.passes;
            let index = known.of.entry(of.into()).or_default();
            // What the last look was given is newer than what the first one needs.
            let granted = [last, true].iter().any(|last| {
                let need = (note.clone(), kin.to_owned(), *last);
                let given = index.granted.get(&need);
                given.is_some_and(|given| waits || given.holds(now, passes))
            });
            let same = index.created == Some(state.created);
            let names = if same && (index.through >= state.last || granted) {
                Some(index.of(kin))
            } else {
                index.asks += 1;
                let need = (note.clone(), kin.to_owned(), last);
                index.awaited.entry(need).or_insert(index.asks);
                None
            };
            // The note is still looked for, so what its first looks were given serves on.
            for index in known.of.values_mut() {
                let given = index.granted.range_mut(needs_of(&note)..);
                for (need, given) in given.take_while(|(need, _)| need.0 == note) {
                    if !need.2 && (waits || given.holds(now, passes)) {
                        given.pass = passes;
                    }
                }
            }
            names
        };
        if names.is_none() {
            // A look for no note has none.
            let _ = LOOK.try_with(|look| look.lacked.set(true));
            self.looks.send_modify(|n| *n += 1);
        }
        names.ok_or_else(|| Pending.into())
    }

    /// [`Self::followed`] for a reader that follows nothing. Each record is read once for
    /// it. Within one [`snapshot`] the names are listed once too, and again only after a
    /// write ([`Self::settled`]).
    async fn listed(&self, bus: &Bus, of: &str, kin: &str) -> Result<Vec<String>> {
        Ok(self.listed_marked(bus, of, kin).await?.0)
    }

    /// [`Self::listed`], together with the bucket creation time of the index it read from.
    async fn listed_marked(
        &self,
        bus: &Bus,
        of: &str,
        kin: &str,
    ) -> Result<(Vec<String>, Option<Time>)> {
        let kept = {
            let known = self.known.lock().unwrap();
            let index = known.of.get(of).filter(|_| known.once.is_some());
            index.and_then(|index| index.listed.clone())
        };
        if let Some(kept) = kept {
            kept?;
        } else {
            let once = self.known.lock().unwrap().once.is_some();
            let mark = mark_of(bus, of).await?;
            self.change(of, |index| {
                let same_bucket = mark.is_some()
                    && index.mark.map(|(created, _)| created) == mark.map(|(created, _)| created);
                if !same_bucket {
                    index.names.clear();
                    index.kin.clear();
                    index.mark = None;
                }
            });
            let read = self.list(bus, of).await;
            self.change(of, |index| {
                index.mark = mark;
                index.listed = if !once {
                    None
                } else {
                    match &read {
                        Ok(()) => Some(Ok(())),
                        // The next look asks again, and is told that the hub is away.
                        Err(error) if outage::away(error) => None,
                        Err(error) => {
                            let unread = error.downcast_ref::<Unreadable>();
                            Some(Err(unread
                                .cloned()
                                .unwrap_or_else(|| Unreadable(of.into()))))
                        }
                    }
                };
            });
            read?;
        }
        let known = self.known.lock().unwrap();
        let index = known.of.get(of);
        let names = index.map(|i| i.of(kin)).unwrap_or_default();
        let bucket = index.and_then(|i| i.mark.map(|(created, _)| created));
        Ok((names, bucket))
    }

    /// Within a [`snapshot`], after a look read the records `names` of `kin` under bucket
    /// generation `bucket`: whether these are all. Another attempt can come with no write
    /// to those that are known, so where the bucket has had any write since the list, the
    /// names are listed again. Where the bucket was made again, a reused key can hold
    /// another ask's or attempt's record, so the old index is dropped and the caller retries
    /// whenever the relisted generation differs from `bucket`.
    async fn settled(
        &self,
        bus: &Bus,
        of: &str,
        kin: &str,
        names: &[String],
        bucket: Option<Time>,
    ) -> Result<bool> {
        let now = mark_of(bus, of).await?;
        let same = self.change(of, |index| {
            let same = now.is_some()
                && bucket.is_some()
                && index.mark == now
                && index.mark.map(|(created, _)| created) == bucket;
            if !same {
                index.listed = None;
                let same_bucket = now.is_some()
                    && index.mark.map(|(created, _)| created) == now.map(|(created, _)| created);
                if !same_bucket {
                    index.names.clear();
                    index.kin.clear();
                    index.mark = None;
                }
            }
            same
        });
        if same {
            return Ok(true);
        }
        let (next, after) = self.listed_marked(bus, of, kin).await?;
        Ok(bucket.is_some() && after == bucket && next == names)
    }

    /// How many records are read at once.
    fn reads(&self) -> usize {
        self.known.lock().unwrap().once.unwrap_or(DOC_READS)
    }

    /// Read the records under `of` that the index lacks. An error: not all can be read.
    async fn list(&self, bus: &Bus, of: &str) -> Result<()> {
        if self.change(of, |index| index.names.is_empty()) {
            match self.list_whole(bus, of).await {
                Ok(true) => return Ok(()),
                Err(error @ kit::HubError::Unreachable { .. }) => return Err(error.into()),
                // The reads below pass over a record that went meanwhile, and say what is
                // wrong with any other.
                Ok(false) | Err(_) => {}
            }
        }
        let mut names = bus.hub.doc_keys(of).await?;
        self.change(of, |index| {
            names.retain(|name| !index.names.contains_key(name));
        });
        let mut docs = futures::stream::iter(names)
            .map(|name| async move { get(bus, &name).await })
            .buffer_unordered(self.reads());
        let mut unread = None;
        while let Some(doc) = docs.next().await {
            match doc {
                Ok(Some(doc)) => self.add(of, &doc),
                Ok(None) => {}
                // The others are kept, so that the next look reads this one alone.
                Err(error) if !outage::away(&error) => unread = Some(error),
                Err(error) => return Err(error),
            }
        }
        unread.map_or(Ok(()), Err)
    }

    /// Read every record under `of`, in batches where the hub has them. Whether each could
    /// be read.
    async fn list_whole(&self, bus: &Bus, of: &str) -> kit::hub::Result<bool> {
        let mut rows = bus.hub.doc_rows(of, self.reads()).await?;
        let mut all = true;
        while let Some(row) = rows.next().await {
            match row? {
                DocRow::Doc(doc) => self.add(of, &doc),
                DocRow::Unread(_) => all = false,
            }
        }
        Ok(all)
    }

    fn add(&self, of: &str, doc: &Doc) {
        let own = kin_of(&doc.value);
        self.change(of, |index| index.take(&doc.name, Some(own), doc.revision));
    }
}

/// When the bucket of the records under `of` was made, and its last write. None: the hub
/// does not say, so no list is known to hold.
async fn mark_of(bus: &Bus, of: &str) -> Result<Option<(Time, u64)>> {
    match bus.hub.stream_state(&format!("{of}>")).await {
        Ok(state) => Ok(Some((state.created, state.last))),
        Err(error @ kit::HubError::Unreachable { .. }) => Err(error.into()),
        Err(_) => Ok(None),
    }
}

/// `bus` is of one command, whose looks at the waits are one view: the records are listed
/// once for all of them, and read at most `reads` at once.
pub(super) fn snapshot(bus: &Bus, reads: usize) {
    bus.bound.kin.known.lock().unwrap().once = Some(reads);
}

/// The task that keeps the index. It ends with this.
pub(super) struct Follower(tokio::task::JoinHandle<()>);

impl Drop for Follower {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Keep the index of `bus` from here on, beside whoever looks.
pub(super) fn follow(bus: &Bus) -> Follower {
    bus.bound.kin.known.lock().unwrap().followed = true;
    let bus = bus.direct();
    Follower(tokio::spawn(async move {
        tokio::join!(keep(&bus, BUILDS), keep(&bus, RUNS));
    }))
}

async fn keep(bus: &Bus, of: &str) {
    let kin = &bus.bound.kin;
    let mut looks = kin.looks.subscribe();
    loop {
        looks.borrow_and_update();
        let mut given = Given::default();
        if let Err(error) = learn(bus, of, &mut given, &mut looks).await {
            tracing::warn!("the records under {of} are not followed: {error:#}");
        }
        // The next look that needs them asks for them again.
        let (old, waits) = kin.change(of, |index| {
            let none = Index {
                asks: index.asks,
                retry: index.created.is_none(),
                awaited: std::mem::take(&mut index.awaited),
                ..Default::default()
            };
            let waits = !none.awaited.is_empty();
            (std::mem::replace(index, none), waits)
        });
        // A watch that worked is opened again for a look that still waits.
        if waits && old.created.is_some() {
            looks.mark_changed();
        }
        // A long history takes a while to drop, and this thread serves every seat.
        tokio::task::spawn_blocking(move || drop((old, given)));
        if looks.changed().await.is_err() {
            return;
        }
    }
}

/// What the watch has given so far. It is the follower's own: a look waits for no
/// comparison of the whole history.
#[derive(Default)]
struct Given {
    names: BTreeSet<String>,
    /// The newest revision of them. The hub gives them in the order of their writes.
    newest: u64,
    /// Every record up to this sequence of the bucket is among them. None: not known yet.
    through: Option<u64>,
    /// The list that is compared with them now.
    list: Option<List>,
}

/// What the hub lists, and what of it the watch has not given yet.
struct List {
    missing: BTreeSet<String>,
    /// The bucket's sequence from before the list.
    last: u64,
    /// The looks that had asked before that.
    asked: u64,
}

/// How many names are compared before the other work of this thread has its turn.
const PART: usize = 256;

/// The `names` that are not `given`. One thread serves every seat, and the history is long.
async fn missing_of(names: Vec<String>, given: &BTreeSet<String>) -> BTreeSet<String> {
    let mut missing = BTreeSet::new();
    for (n, name) in names.into_iter().enumerate() {
        if n % PART == PART - 1 {
            tokio::task::yield_now().await;
        }
        if !given.contains(&name) {
            missing.insert(name);
        }
    }
    missing
}

async fn list_of(bus: &Bus, of: &str, created: Time, given: &Given) -> Result<List> {
    let asked = bus.bound.kin.change(of, |index| index.asks);
    let state = bus.hub.stream_state(&format!("{of}>")).await?;
    ensure!(state.created == created, "the bucket was made again");
    let mut missing = BTreeSet::new();
    // The watch can have come as far by itself since the look.
    if given.through.is_none_or(|through| through < state.last) {
        missing = missing_of(bus.hub.doc_keys(of).await?, &given.names).await;
    }
    Ok(List {
        missing,
        last: state.last,
        asked,
    })
}

/// Follow the records under `of` until the hub ends the watch. A record that the watch
/// gives shows that all before it are here. Where the bucket's last write is of another
/// key, only the hub's list shows it, which is read for a look that asks.
async fn learn(
    bus: &Bus,
    of: &str,
    given: &mut Given,
    looks: &mut watch::Receiver<u64>,
) -> Result<()> {
    let kin = &bus.bound.kin;
    let created = bus.hub.stream_state(&format!("{of}>")).await?.created;
    let mut records = bus.hub.doc_watch_all(of).await?;
    // Of the same bucket as the watch, for it is listed with the watch open.
    given.list = Some(list_of(bus, of, created, given).await?);
    loop {
        if let Some(done) = given.list.take_if(|list| list.missing.is_empty()) {
            let through = done.last.max(given.newest);
            given.through = Some(through);
            let now = bus.hub.clock().now();
            if kin.grant(of, created, through, done.asked, now) {
                kin.moved.notify_one();
            }
        }
        tokio::select! {
            biased;
            doc = records.next() => {
                let doc = doc.context("the watch ended")??;
                if let Some(list) = &mut given.list {
                    list.missing.remove(&doc.name);
                }
                given.newest = given.newest.max(doc.revision.0);
                given.through = given.through.map(|through| through.max(given.newest));
                let own = (!doc.is_deleted()).then(|| kin_of(&doc.value));
                kin.change(of, |index| {
                    index.take(&doc.name, own,doc.revision);
                    index.through = given.through.unwrap_or_default();
                });
                if doc.is_deleted() {
                    given.names.remove(&doc.name);
                } else {
                    given.names.insert(doc.name);
                }
            }
            changed = looks.changed(), if given.list.is_none() => {
                changed?;
                // The look can have been at the other records.
                if kin.change(of, |index| !index.awaited.is_empty() || index.validation.receiver_count()>0) {
                    given.list = Some(list_of(bus, of, created, given).await?);
                }
            }
        }
    }
}

/// The hub identities of the builder and the tester, as their hub.toml files
/// give them. Without a layout each is its unit's bare name.
#[derive(Clone, Default)]
pub(super) struct Senders(Option<Arc<Layout>>);

impl Senders {
    /// Of the hub.toml files that this program was built with.
    pub fn built() -> std::result::Result<Self, String> {
        Ok(Self(Some(Arc::new(Layout::built()?))))
    }

    pub fn read(contracts: &Path) -> std::result::Result<Self, String> {
        Ok(Self(Some(Arc::new(Layout::read(contracts)?))))
    }

    #[cfg(test)]
    pub fn of(layout: Layout) -> Self {
        Self(Some(Arc::new(layout)))
    }

    /// What a turn's events call the sender of a note from no seat. A string
    /// there is a seat's name (seat-ref.v1), which holds no dot: an identity
    /// with one, as a per-host one is, is called by its unit.
    pub(super) fn written(&self, sender: &str) -> String {
        let layout = self.0.as_ref().filter(|_| sender.contains('.'));
        layout
            .and_then(|layout| layout.account_of(sender))
            .unwrap_or_else(|| sender.into())
    }

    /// None: `sender` is not the unit's. Some: it is, on the host that a
    /// per-host identity names.
    fn host<'a>(&self, unit: &str, sender: &'a str) -> Option<Option<&'a str>> {
        let Some(layout) = &self.0 else {
            return (sender == unit).then_some(None);
        };
        if layout.account_of(sender)? != unit {
            return None;
        }
        // An identity may itself hold a dot: only a per-host one has a suffix
        // that names the host.
        let rights = layout.units.iter().find(|u| u.unit == unit)?;
        Some(match rights.identity.as_deref() {
            Some(id) if rights.per_host => {
                sender.strip_prefix(id).and_then(|h| h.strip_prefix('.'))
            }
            _ => None,
        })
    }
}

/// Keep in an ask's row what its request asked for. `expected`, `for`, `unit`, `host`
/// and `of_build` are private: roles sees the public row only.
pub(super) fn plan(row: &mut Value, ask: &str, body: &Value) {
    let copy = |row: &mut Value, keys: &[&str]| {
        for key in keys {
            if let Some(value) = body.get(*key) {
                row[*key] = value.clone();
            }
        }
    };
    match ask {
        "build" => {
            let scope = [
                "head",
                "purpose",
                "platform",
                "arch",
                "ready_alternatives",
                "for",
                "unit",
                "host",
            ];
            copy(row, &scope);
            row["expected"] = json!(expected(body));
        }
        "test" => {
            copy(row, &["purpose"]);
            row["expected"] = json!("custom");
            if let Some(build) = body.get("build") {
                row["of_build"] = build.clone();
            }
        }
        "debug" | "tests" => {
            let field = if ask == "tests" || body["build"].is_string() {
                "build"
            } else {
                "run"
            };
            if body[field].is_string() {
                row["ref"] = body[field].clone();
                row["ref_kind"] = json!(field);
            }
        }
        _ => {}
    }
}

/// What ends a build wait (note.test.v1): the build itself, its release tests
/// or its custom run.
fn expected(body: &Value) -> &'static str {
    match body["purpose"].as_str() {
        Some("ready") => "release",
        Some("custom") => "custom",
        _ if body["test"]["release"] == true => "release",
        _ if body["test"].is_object() => "custom",
        _ => "build",
    }
}

/// A Ready may offer additional complete pairs alongside its default.
fn platform(ask: &Value, body: &Value) -> bool {
    let same = |pair: &Value| {
        ["platform", "arch"]
            .iter()
            .all(|k| pair[k].is_string() && pair[k] == body[k])
    };
    let Some(pairs) = ask.get("ready_alternatives") else {
        return ["platform", "arch"]
            .iter()
            .all(|k| ask[k].is_null() || body[k] == ask[k]);
    };
    ask["purpose"] == "ready"
        && ask["host"].is_null()
        && ask["platform"].is_string()
        && ask["arch"].is_string()
        && pairs
            .as_array()
            .is_some_and(|others| same(ask) || others.iter().any(same))
}

/// A head is stated by
/// every pass, and a purpose where the summary names one is the one asked.
fn scope(ask: &Value, body: &Value) -> bool {
    let stated = |key: &str| ask[key].is_null() || body.get(key).is_none_or(|v| *v == ask[key]);
    platform(ask, body)
        && stated("purpose")
        && stated("head")
        && (ask["head"].is_null() || body["status"] != "pass" || body.get("head").is_some())
}

fn built(ask: &Value, body: &Value) -> bool {
    let ends = match body["status"].as_str() {
        Some("fail") => true,
        Some("pass") => ask["expected"].as_str().is_none_or(|e| e == "build"),
        _ => false,
    };
    ends && scope(ask, body)
}

/// Whether `msg` is the word that the own `iterate` build of the implementor of `value`,
/// or the tests planned with it, did not run (note.build.v2, note.test.v2). It answers
/// no other ask.
fn not_run(value: &Value, ask: &Value, msg: &Message) -> bool {
    let (seat, body) = (&value["seat"], &msg.body);
    let about = msg.env.about.as_ref().and_then(|a| a.head.as_deref());
    let planned = msg.env.kind != "note.test"
        || (body["kind"] == "custom" && ask["expected"].as_str().is_none_or(|e| e == "custom"));
    seat["kind"] == "worker"
        && seat["role"] == "impl"
        && ask["kind"] == "build"
        && body["purpose"] == "iterate"
        && body["status"] == "not-run"
        && about.is_some_and(|head| body["head"] == head)
        && planned
        && scope(ask, body)
}

/// A release pass states no failed test or step.
fn clean(body: &Value) -> bool {
    body["tests"]["failed"] == 0
        && ["passed", "skipped"]
            .iter()
            .all(|key| body["tests"][*key].is_u64())
        && body["steps"].as_array().is_some_and(|steps| {
            steps
                .iter()
                .all(|s| matches!(s["status"].as_str(), Some("pass" | "skipped")))
        })
}

/// What keeps a run that states a pass from being [`clean`].
fn unclean(run: &Value) -> String {
    let count = |key: &str| match run["tests"][key].as_u64() {
        Some(n) => format!("{n} {key}"),
        None => format!("no count of {key}"),
    };
    let counts = ["passed", "failed", "skipped"].map(count).join(", ");
    let Some(steps) = run["steps"].as_array() else {
        return format!("tests: {counts}; no steps");
    };
    let bad: Vec<_> = steps
        .iter()
        .filter(|s| !matches!(s["status"].as_str(), Some("pass" | "skipped")))
        .map(|s| s["name"].as_str().unwrap_or("unnamed"))
        .collect();
    let steps = if bad.is_empty() {
        "none".into()
    } else {
        bad.join(", ")
    };
    format!("tests: {counts}; steps that did not pass: {steps}")
}

fn tested(ask: &Value, body: &Value) -> bool {
    let Some(kind) = body["kind"].as_str() else {
        return false;
    };
    if ask["expected"].as_str().is_some_and(|e| e != kind) {
        return false;
    }
    // A direct role test is a custom run, whatever purpose it names.
    if ask["kind"] == "test"
        && (kind != "custom" || (ask["of_build"].is_string() && body["build"] != ask["of_build"]))
    {
        return false;
    }
    let ends = match body["status"].as_str() {
        Some("fail") => true,
        Some("pass") => kind != "release" || clean(body),
        _ => false,
    };
    ends && scope(ask, body)
}

/// The bridge's own word that no report came in time (note.report.v2): no
/// helper speaks in it.
fn unreported(ask: &Value, msg: &Message) -> bool {
    from_bridge(&msg.env.sender) && no_helper(ask, msg)
}

/// The coordinator's own word that it refuses the ask (note.report.v3): no
/// helper starts.
fn refused(by: &Senders, ask: &Value, msg: &Message) -> bool {
    by.host("coordinator", &msg.env.sender).is_some() && no_helper(ask, msg)
}

/// A word on `ask` itself, in which no helper speaks. It need not state the work.
fn no_helper(ask: &Value, msg: &Message) -> bool {
    let env = &msg.env;
    env.role.is_none()
        && env.from_seat().is_none()
        && msg.body["of"] == ask["kind"]
        && msg.body["ask"] == ask["id"]
        && of_its_work(ask, &msg.body)
}

/// The kind of work that a helper ask is of. A test writer's is always a build.
/// None: an older row does not say.
fn work_kind(ask: &Value) -> Option<&str> {
    match ask["kind"].as_str() {
        Some("tests") => Some("build"),
        _ => ask["ref_kind"].as_str(),
    }
}

/// What work `body` states, if any, is the one that was asked about, as far as the
/// row says: roles fails the turn of any other. An older row does not say all of
/// it, and [`helped`] reads the event that asked.
fn of_its_work(ask: &Value, body: &Value) -> bool {
    let is = |field: &str| {
        body.get(field).is_none_or(|work| {
            work_kind(ask).is_none_or(|kind| kind == field)
                && (ask["ref"].is_null() || *work == ask["ref"])
        })
    };
    is("build") && is("run") && !(names(body, "build") && names(body, "run"))
}

fn names(body: &Value, field: &str) -> bool {
    body.get(field).is_some()
}

fn from_bridge(sender: &str) -> bool {
    sender
        .strip_prefix("bridge.")
        .is_some_and(|host| kit::hub::is_seat(host) && !host.contains('_'))
}

/// The role that reports on a helper ask.
fn reporter(ask: &Value) -> &'static str {
    match ask["kind"].as_str() {
        Some("debug") => "debugger",
        _ => "test-writer",
    }
}

/// Whether a helper of the ask's own task speaks: a worker is of one task. The ask
/// of a control seat may name none, and then the task is the note's.
fn of_its_task(value: &Value, ask: &Value, msg: &Message) -> bool {
    use kit::hub::Seat;
    match &msg.env.from_seat() {
        Some(from @ Seat::Worker { role, .. }) => {
            let task = match dispatch::ask_task(value, ask) {
                Value::Null => dispatch::task(msg),
                task => task,
            };
            seat::role(role) == reporter(ask) && seat::task(from) == task
        }
        Some(Seat::Topic { .. }) => false,
        Some(Seat::Control { .. }) | None => true,
    }
}

/// Whether `msg` is a report that cites the open helper ask `ask`, in its envelope or in
/// its body. Until it is proven, for which both have to, or the ask is over, it starts no
/// turn.
fn cites(ask: &Value, msg: &Message) -> bool {
    let cited = msg.env.about.as_ref().and_then(|a| a.ask.as_deref());
    matches!(ask["kind"].as_str(), Some("debug" | "tests"))
        && msg.env.kind == "note.report"
        && (cited.is_some_and(|id| ask["id"] == id) || msg.body["ask"] == ask["id"])
}

/// Whether `msg` states a task, or a part of one, that is not `task`.
fn elsewhere(task: &Value, msg: &Message) -> bool {
    let Some(about) = msg.env.about.as_ref().filter(|_| task.is_object()) else {
        return false;
    };
    about.repo.as_ref().is_some_and(|r| task["repo"] != **r)
        || about.issue.is_some_and(|i| task["issue"] != i)
}

/// The tester states the head of its run in the envelope too, and both are one. Roles
/// makes no Ready of a pass without the two (units/roles/src/note_checks.rs, `check_pass`).
fn one_head(ask: &Value, msg: &Message) -> bool {
    let body = &msg.body;
    let ready = [ask, body].iter().any(|of| of["purpose"] == "ready");
    let about = msg.env.about.as_ref().and_then(|a| a.head.as_deref());
    match (about, body["head"].as_str()) {
        (Some(about), Some(body)) => about == body,
        _ => !(ready && body["kind"] == "release" && body["status"] == "pass"),
    }
}

/// Why [`one_head`] refuses a `note.test` v1 reply.
fn head_mismatch(ask: &Value, msg: &Message) -> Option<&'static str> {
    if one_head(ask, msg) {
        return None;
    }
    match msg.env.about.as_ref().and_then(|a| a.head.as_deref()) {
        None => Some("the note states no head in its envelope"),
        Some(_) => Some("the note's envelope head differs from its body"),
    }
}

fn helper(ask: &Value, msg: &Message) -> bool {
    let env = &msg.env;
    let host = from_bridge(&env.sender);
    let body = &msg.body;
    // The report states the one work that was asked about, and no other. An
    // older row names none: `prove` reads the event that asked.
    let reference = match (ask["ref"].as_str(), work_kind(ask)) {
        (Some(work), Some("build")) => body["build"] == work && body.get("run").is_none(),
        (Some(work), Some("run")) => body["run"] == work && body.get("build").is_none(),
        _ => true,
    };
    host && env.role.as_deref() == Some(reporter(ask))
        && body["of"] == ask["kind"]
        && body["ask"] == ask["id"]
        && reference
}

/// Whether `msg` is, as far as the row of `ask` in the document `value` says,
/// the reply that it waits for: its sender, address, kind and scope. The
/// records of the work prove the rest ([`prove`]).
pub(super) fn candidate(by: &Senders, value: &Value, ask: &Value, msg: &Message) -> bool {
    let env = &msg.env;
    let Some(id) = env.about.as_ref().and_then(|a| a.ask.as_deref()) else {
        return false;
    };
    if ask["id"] != id
        || (ask["task"].is_object() && ask["task"] != dispatch::task(msg))
        || elsewhere(&dispatch::ask_task(value, ask), msg)
    {
        return false;
    }
    let kind = ask["kind"].as_str().unwrap_or_default();
    if kind == "question" {
        return env.kind == "note.answer" && env.sender == "owner";
    }
    // Every other reply goes to the one that asked, in the same address form.
    if env.recipient().map(|to| json!(to)).as_ref() != Some(&value["seat"]) {
        return false;
    }
    match (kind, env.kind.as_str()) {
        ("debug" | "tests", "note.report") if env.v == 2 => unreported(ask, msg),
        ("debug" | "tests", "note.report") if env.v == 3 => refused(by, ask, msg),
        ("debug" | "tests", "note.report") => helper(ask, msg) && of_its_task(value, ask, msg),
        ("build", "note.build") if env.v == 2 => {
            by.host("builder", &env.sender).is_some() && not_run(value, ask, msg)
        }
        ("build", "note.build") => {
            by.host("builder", &env.sender).is_some() && built(ask, &msg.body)
        }
        ("build" | "test", "note.test") if env.v == 2 => {
            by.host("tester", &env.sender).is_some() && not_run(value, ask, msg)
        }
        ("build" | "test", "note.test") => {
            by.host("tester", &env.sender).is_some() && tested(ask, &msg.body)
        }
        _ => false,
    }
}

/// What roles sees of a wait.
fn public(ask: &Value) -> Value {
    let mut row = json!({});
    for key in [
        "id",
        "kind",
        "ref",
        "ref_kind",
        "turn",
        "head",
        "purpose",
        "platform",
        "arch",
        "ready_alternatives",
    ] {
        if let Some(value) = ask.get(key) {
            row[key] = value.clone();
        }
    }
    if matches!(ask["kind"].as_str(), Some("build" | "test"))
        && let Some(result) = ask.get("result")
    {
        row["result"] = result.clone();
    }
    row
}

/// What the rows and the records say of a note beside a wait.
pub(super) enum Weighed {
    /// The match of a reply: the wait's public fields and its private Ready flow.
    Proven(Value),
    /// The note is no reply to this wait.
    Unrelated,
    /// It answers this wait or cites it, and is not proven: both stay.
    Refused(Refusal),
}

/// Whether `id` is of a build or a run, as the contracts have it: a date, a time and six
/// hex digits.
fn is_work(id: &Value) -> bool {
    let digit = |b: u8| b.is_ascii_digit();
    let hex = |b: u8| digit(b) || (b'a'..=b'f').contains(&b);
    let parts: Vec<_> = id.as_str().unwrap_or_default().split('-').collect();
    matches!(parts[..], [date, time, rest] if (date.len(), time.len(), rest.len()) == (8, 6, 6)
        && date.bytes().chain(time.bytes()).all(digit)
        && rest.bytes().all(hex))
}

/// What `msg` is to the wait `ask`. An error: it is not known, being [`Pending`] or of a
/// record that could not be read.
pub(super) async fn weigh(bus: &Bus, value: &Value, ask: &Value, msg: &Message) -> Result<Weighed> {
    if !candidate(&bus.senders, value, ask, msg) {
        if !cites(ask, msg) {
            return Ok(Weighed::Unrelated);
        }
        // The report's body is not checked against its contract yet.
        let [build, run] = ["build", "run"].map(|key| match &msg.body[key] {
            Value::Null => Value::Null,
            id if is_work(id) => id.clone(),
            _ => json!(""),
        });
        let ids = [
            ("ask", &ask["id"]),
            ("asked work", &ask["ref"]),
            ("reported build", &build),
            ("reported run", &run),
        ];
        let why = Refusal::new("the report does not fit the ask that it cites", &ids);
        return Ok(Weighed::Refused(why));
    }
    let row = match ask["kind"].as_str() {
        Some("question") => Ok(ask.clone()),
        Some("debug" | "tests") => helped(bus, value, ask, msg).await?,
        Some("build" | "test") => {
            ensure!(!too_early(bus, msg), Pending);
            let look = Box::pin(worked(bus, value, ask, msg));
            looking(bus, msg, false, look).await?
        }
        _ => return Ok(Weighed::Unrelated),
    };
    Ok(match row {
        Ok(row) => {
            let mut matched = public(&row);
            if let Some(flow) = row.get("ready_flow") {
                matched["ready_flow"] = flow.clone();
            }
            Weighed::Proven(matched)
        }
        Err(why) => Weighed::Refused(why),
    })
}

/// The match of a reply ([`weigh`]). None: the reply is not proven and the wait stays.
pub(super) async fn prove(
    bus: &Bus,
    value: &Value,
    ask: &Value,
    msg: &Message,
) -> Result<Option<Value>> {
    Ok(match weigh(bus, value, ask, msg).await? {
        Weighed::Proven(matched) => Some(matched),
        Weighed::Unrelated | Weighed::Refused(_) => None,
    })
}

/// A reply's row as verified, or why it is not proven.
type Checked = Result<Value, Refusal>;

fn no(why: &'static str, ids: &[(&'static str, &Value)]) -> Result<Checked> {
    Ok(Err(Refusal::new(why, ids)))
}

/// Whether `from` is the seat of `value`.
fn from_seat(env: &kit::hub::Envelope, value: &Value) -> bool {
    env.from_seat().map(|s| json!(s)).as_ref() == Some(&value["seat"])
}

fn same_task(env: &kit::hub::Envelope, ask: &Value) -> bool {
    !ask["task"].is_object()
        || env
            .about
            .as_ref()
            .is_some_and(|about| json!({"repo":about.repo,"issue":about.issue}) == ask["task"])
}

/// The helper's report, or the word that none comes, against the event that asked for
/// it. An older row has its reference there only, and one that names no task has that
/// there too.
async fn helped(bus: &Bus, value: &Value, ask: &Value, msg: &Message) -> Result<Checked> {
    let asks = ("ask", &ask["id"]);
    let (contract, word) = match msg.env.v {
        1 => ("note.report.v1", false),
        2 => ("note.report.v2", true),
        3 => ("note.report.v3", true),
        _ => {
            return no(
                "the bridge does not know this version of the report",
                &[asks],
            );
        }
    };
    if bus.check(contract, &msg.body).is_err() {
        return no("the report is not by its contract", &[asks]);
    }
    // A word that states no work needs no proof of it.
    if word && !names(&msg.body, "build") && !names(&msg.body, "run") {
        return Ok(Ok(ask.clone()));
    }
    let mut row = ask.clone();
    if row["kind"] == "tests" && row["ref"].is_string() {
        row["ref_kind"] = json!("build");
    }
    let tasked = dispatch::ask_task(value, ask).is_object();
    // A word is of the ask by its id, so a row without a task is no reason to look.
    if row["ref"].is_null() || row["ref_kind"].is_null() || (!tasked && !word) {
        let id = ask["id"].as_str().context("missing ask id")?;
        let Some(asked) = bus.hub.fetch(id).await? else {
            return no("the hub has no event that asked", &[asks]);
        };
        if asked.env.kind != "evt.roles.asked"
            || !asked.env.sender.starts_with("bridge.")
            || !from_seat(&asked.env, value)
            || !same_task(&asked.env, ask)
            || elsewhere(&dispatch::ask_task(value, ask), &asked)
            || ask["role"]
                .as_str()
                .is_some_and(|role| asked.env.role.as_deref() != Some(role))
            || asked.body["ask"] != ask["kind"]
        {
            return no("the event of that id is not this ask", &[asks]);
        }
        if !tasked {
            let about = asked.env.about.clone().unwrap_or_default();
            let task = json!({"repo":about.repo,"issue":about.issue});
            if elsewhere(&task, msg) {
                return no("the report is of another task than the ask", &[asks]);
            }
            // A word may leave its task out.
            if !word {
                row["task"] = task;
            }
        }
        let known = row.get("ref").cloned();
        plan(
            &mut row,
            ask["kind"].as_str().unwrap_or_default(),
            &asked.body,
        );
        if row["ref"].is_null() {
            return no("the event that asked names no work", &[asks]);
        }
        if let Some(work) = known.filter(|work| row["ref"] != *work) {
            let ids = [asks, ("awaited work", &work), ("asked work", &row["ref"])];
            return no("the event that asked names other work than the wait", &ids);
        }
    }
    if !candidate(&bus.senders, value, &row, msg) {
        let ids = [
            asks,
            ("asked work", &row["ref"]),
            ("reported build", &msg.body["build"]),
            ("reported run", &msg.body["run"]),
        ];
        return no("the report is of other work than the ask", &ids);
    }
    Ok(Ok(row))
}

pub(super) const BUILDS: &str = "doc.builder.build.";
pub(super) const RUNS: &str = "doc.tester.run.";

/// The document `name`. An error names it, beside what the hub says.
async fn get(bus: &Bus, name: &str) -> Result<Option<Doc>> {
    let doc = bus.hub.doc_get(name).await;
    doc.with_context(|| Unreadable(name.into()))
}

/// A build's or a run's record. None: there is none that its contract takes.
async fn record(bus: &Bus, of: &str, id: &str) -> Result<Option<Value>> {
    if !kit::hub::is_id(id) || id.contains('.') {
        return Ok(None);
    }
    let key = format!("{of}{id}");
    let Some(doc) = get(bus, &key).await? else {
        let _ = READS.try_with(|reads| {
            reads.borrow_mut().docs.entry(key).or_insert(None);
        });
        return Ok(None);
    };
    remember(&doc);
    let value = doc.value;
    let taken = if of == BUILDS {
        bus.check("doc.builder.build.v2", &value).is_ok()
    } else {
        run_taken(bus, &value)
    };
    Ok((taken && value["id"] == id).then_some(value))
}

/// A tester's record of either major, told apart by its shape and checked
/// against that one alone. A record with two targets, or an automatic gate run
/// with any, is of neither, also where v1 would take it. A run that a request
/// asked for is its asker's, whatever its purpose: where the request names
/// none, that is its build's (#3346).
fn run_taken(bus: &Bus, run: &Value) -> bool {
    let event = &run["asked"]["event"];
    let named = |v: &Value| ["notify", "notify_parts"].map(|key| v.get(key).is_some());
    let both = |v: &Value| named(v) == [true, true];
    let any = |v: &Value| named(v) != [false, false];
    let gate = !event.is_null() && (run["purpose"] == "gate" || event["purpose"] == "gate");
    if both(run) || both(event) || (gate && (any(run) || any(event))) {
        return false;
    }
    let parts = run.get("notify_parts").is_some()
        || event.get("notify_parts").is_some()
        || run["asked"]["request"]["env"].get("seat_parts").is_some();
    let contract = if parts {
        "doc.tester.run.v2"
    } else {
        "doc.tester.run.v1"
    };
    bus.check(contract, run).is_ok()
}

/// A target that a record names is the seat of `value`. The builder copies a stamp's
/// parts as they came, so they can have fields that are not of the seat's identity.
fn targets(record: &Value, value: &Value) -> bool {
    let seat = |parts: &Value| serde_json::from_value::<kit::hub::Seat>(parts.clone()).ok();
    record
        .get("notify_parts")
        .is_none_or(|parts| seat(parts).is_some_and(|to| Some(to) == seat(&value["seat"])))
        && record
            .get("notify")
            .is_none_or(|name| value["seat"]["kind"] == "control" && *name == value["seat"]["name"])
}

/// The task that the original request of `record` is of.
fn original_task(record: &Value) -> Value {
    let about = &record["asked"]["request"]["env"]["about"];
    json!({"repo":about["repo"],"issue":about["issue"]})
}

/// The role in which a control seat or a topic asked: as its row keeps it, or for an
/// older row as the start of the turn that asked says. None: neither is there.
async fn asking_role(bus: &Bus, value: &Value, ask: &Value) -> Result<Option<String>> {
    let kept = [&ask["role"], &ask["request"]["role"]];
    if let Some(role) = kept.iter().find_map(|role| role.as_str()) {
        return Ok(Some(role.into()));
    }
    let Some(turn) = ask["turn"].as_str().filter(|id| kit::hub::is_id(id)) else {
        return Ok(None);
    };
    let start = bus.hub.fetch(turn).await?.filter(|event| {
        event.env.kind == "evt.bridge.turn"
            && from_bridge(&event.env.sender)
            && event.body["phase"] == "started"
            && event.body["id"] == turn
            && event.body["seat"] == value["seat"]
    });
    Ok(start.and_then(|event| event.body["role"].as_str().map(str::to_owned)))
}

/// The record's original request is the seat's ask: of its kind, through a bridge, in
/// the seat's role and for its task, with no other seat to notify. `asker` is the role of
/// a control seat or a topic, whose document does not say it ([`asking_role`]). Where that
/// is not known, a role has only to be stated.
fn asked_by(record: &Value, of: &str, value: &Value, ask: &Value, asker: Option<&str>) -> bool {
    let (request, task) = (&record["asked"]["request"], original_task(record));
    let Ok(env) = serde_json::from_value::<kit::hub::Envelope>(request["env"].clone()) else {
        return false;
    };
    let kind = if of == RUNS {
        "req.tester.run"
    } else {
        "req.builder.run"
    };
    let role = match value["seat"]["role"].as_str() {
        Some(worker) => env.role.as_deref() == Some(seat::role(worker)),
        None => env.role.is_some() && asker.is_none_or(|role| env.role.as_deref() == Some(role)),
    };
    let own = dispatch::ask_task(value, &Value::Null);
    ask["id"] == env.id.as_str()
        && env.kind == kind
        && from_bridge(&env.sender)
        && role
        && from_seat(&env, value)
        && same_task(&env, ask)
        && task["repo"].is_string()
        && task["issue"].is_u64()
        && (own.is_null() || own == task)
        && targets(&request["body"], value)
}

/// An attempt that ended without a result.
fn without_result(record: &Value) -> bool {
    matches!(record["status"].as_str(), Some("stopped" | "not-run"))
}

/// Whether `work` answers for `origin`, the attempt that the wait names: itself, or the
/// one finished attempt at the same request that took over from it. Where the wait names
/// a later attempt than the request does, that one too has to be the only one.
async fn succeeds(bus: &Bus, of: &str, origin: &Value, work: &Value) -> Result<bool> {
    let first = origin["asked"]["request"]["body"]["id"] == origin["id"];
    if first && work["id"] == origin["id"] {
        return Ok(true);
    }
    Ok(follows(bus, of, origin, work).await? && sole(bus, of, work).await?)
}

/// Whether `work` can have taken over from `origin`: itself, the work that `replaced.by`
/// leads to, or an attempt after one on that way that has no result in force. Where
/// another asker's `fresh` took the place, the way goes on with the attempt that was made
/// again from the replaced one for this ask, or with what replaced that `fresh` in turn.
/// No record links a build that was made again by hand, so [`sole`] decides between those.
async fn follows(bus: &Bus, of: &str, origin: &Value, work: &Value) -> Result<bool> {
    follows_among(bus, of, origin, work, None).await
}

/// [`follows`], where `known` are the records of all that was tried at what `work` was
/// asked, if the caller has read them.
async fn follows_among(
    bus: &Bus,
    of: &str,
    origin: &Value,
    work: &Value,
    known: Option<&[Value]>,
) -> Result<bool> {
    if work["asked"] != origin["asked"] {
        return Ok(false);
    }
    let mut seen = BTreeSet::new();
    let mut next = vec![origin.clone()];
    while let Some(at) = next.pop() {
        if at["id"] == work["id"] {
            return Ok(true);
        }
        if !seen.insert(at["id"].to_string()) {
            continue;
        }
        let Some(replaced) = replacement(bus, of, &at).await? else {
            if without_result(&at) {
                return Ok(true);
            }
            continue;
        };
        // The successor is known before it is written. Until then nothing else is it.
        let Some(by) = replaced["by"].as_str() else {
            continue;
        };
        let Some(fresh) = record(bus, of, by).await? else {
            continue;
        };
        if needs_fence(of, &at, &replaced) && !ready_successor(bus, &at, &fresh).await? {
            return Ok(false);
        }
        if fresh["asked"] == work["asked"] {
            next.push(fresh);
            continue;
        }
        // That one can have been replaced in turn, by the work of this ask.
        if fresh.get("replaced").is_some() {
            next.push(fresh);
        }
        // Two events can name one ask and one build. Only the same one is this work's.
        let mut tries = match known {
            Some(known) => known.to_vec(),
            None => kindred(bus, of, work).await?,
        };
        tries.retain(|r| r["asked"] == work["asked"]);
        // Two attempts at this ask can have had the one result. It is asked again for one
        // of them, which answers for both.
        let mut gone = vec![(at["id"].clone(), replaced.clone())];
        for other in &tries {
            if let Some(replaced) = replacement(bus, of, other).await?
                && replaced["by"] == by
            {
                gone.push((other["id"].clone(), replaced));
            }
        }
        let again = |r: &Value| gone.iter().any(|(old, why)| made_from(of, why, old, r));
        next.extend(tries.iter().filter(|r| again(r)).cloned());
    }
    Ok(false)
}

/// Whether `r` was made again from `old`, whose result `replaced` says another asker's
/// `fresh` took the place of. A run names that one, and is made again from a result only
/// once that is replaced. A build has only its id, which the builder makes from the
/// override. No clock proves the order.
fn made_from(of: &str, replaced: &Value, old: &Value, r: &Value) -> bool {
    if of != BUILDS {
        return r["retry_of"] == *old;
    }
    let made = [&replaced["by"], &replaced["override"], old].map(Value::as_str);
    let [Some(by), Some(request), Some(old)] = made else {
        return false;
    };
    answer_id(by, request, old).is_some_and(|id| r["id"] == id)
}

/// What replaced `work`, or the work that it states the result of.
async fn replacement(bus: &Bus, of: &str, work: &Value) -> Result<Option<Value>> {
    if let Some(replaced) = work.get("replaced") {
        return Ok(Some(replaced.clone()));
    }
    let Some(from) = work["reused"]["from"].as_str() else {
        return Ok(None);
    };
    let source = record(bus, of, from).await?;
    // A fenced release supersedes only its own ask, never the work
    // borrowed by another build. An override still replaces that work.
    Ok(source
        .and_then(|source| source.get("replaced").cloned())
        .filter(|link| of != BUILDS || link["ready_run"].is_null()))
}

/// The request, or the ask and the build of the event, that `record` is of.
fn kin_of(record: &Value) -> String {
    let asked = &record["asked"];
    let (ask, work) = match asked.get("request") {
        Some(request) => (&request["env"]["id"], &request["body"]["id"]),
        None => (&asked["event"]["ask"], &asked["event"]["build"]),
    };
    format!("{ask} {work}")
}

/// The records of all that was tried at what `work` was asked, as they are now. No id and
/// no clock says which these are, only what each record states. An error: it is not known
/// yet that they are all ([`Kin::followed`], [`Kin::settled`]).
async fn kindred(bus: &Bus, of: &str, work: &Value) -> Result<Vec<Value>> {
    let (index, key) = (&bus.bound.kin, kin_of(work));
    let (followed, once) = {
        let known = index.known.lock().unwrap();
        (known.followed, known.once.is_some())
    };
    if followed {
        let names = index.followed(bus, of, &key).await?;
        return read_kin(bus, of, key, names).await;
    }
    for _ in 0..READINGS {
        let (names, bucket) = index.listed_marked(bus, of, &key).await?;
        let found = read_kin(bus, of, key.clone(), names.clone()).await?;
        if !once || index.settled(bus, of, &key, &names, bucket).await? {
            return Ok(found);
        }
    }
    Err(Unsettled.into())
}

/// [`kindred`], with the records that the index has so far. They are known to be all only
/// once [`Reads::current`] says so.
async fn kindred_so_far(bus: &Bus, of: &str, work: &Value) -> Result<Vec<Value>> {
    let (index, key) = (&bus.bound.kin, kin_of(work));
    let followed = index.known.lock().unwrap().followed;
    let names = if followed {
        index.change(of, |index| index.of(&key))
    } else {
        index.listed(bus, of, &key).await?
    };
    read_kin(bus, of, key, names).await
}

/// The records `names`, as far as they are of `key`. [`Reads`] keeps the group and each
/// revision.
async fn read_kin(bus: &Bus, of: &str, key: String, names: Vec<String>) -> Result<Vec<Value>> {
    let _ = READS.try_with(|reads| {
        reads
            .borrow_mut()
            .groups
            .entry((of.to_owned(), key.clone()))
            .or_insert_with(|| names.clone());
    });
    let mut found = Vec::new();
    for name in names {
        let doc = get(bus, &name).await?;
        let _ = READS.try_with(|reads| {
            reads
                .borrow_mut()
                .docs
                .entry(name)
                .or_insert_with(|| doc.as_ref().map(|d| d.revision));
        });
        found.extend(doc.map(|doc| doc.value).filter(|r| kin_of(r) == key));
    }
    Ok(found)
}

/// Whether the tester fenced a run of the ask and the build of `run`. That can be another
/// retry than `run`, and it comes before the builder publishes a link.
async fn fenced(bus: &Bus, run: &Value) -> Result<bool> {
    let tries = kindred(bus, RUNS, run).await?;
    Ok(has_fence(&tries))
}

fn has_fence(tries: &[Value]) -> bool {
    tries.iter().any(|r| r["ready_rebuild"] == true)
}

/// A record that a result rests on and that no longer counts.
struct Gone {
    of: &'static str,
    id: String,
    why: Why,
}

enum Why {
    /// There is no valid record.
    Missing,
    Replaced,
    /// Another attempt is the one that answers.
    Later,
}

/// The first work under a result of `build` that is not in force: the artifacts that `for`
/// names, where `run` tested them, then the run and the build. A `fresh` can replace the
/// work while a caller reads, so the records of the work itself are the last that are read.
/// `last`: the run and the build have to be the last attempts too. Each is looked at whole
/// before the next one is read, as the look at the attempts can take a while.
async fn gone(bus: &Bus, build: &Value, run: Option<&str>, last: bool) -> Result<Option<Gone>> {
    let build_id = build["id"].as_str().context("missing build id")?;
    // A build's own failure stands whatever became of its artifacts, and no other reply
    // follows it.
    let artifact = run.and(build["for"].as_str());
    let works = [
        artifact.map(|id| (BUILDS, id, false)),
        run.map(|id| (RUNS, id, last)),
        Some((BUILDS, build_id, last)),
    ];
    for (of, id, last) in works.into_iter().flatten() {
        let why = match record(bus, of, id).await? {
            None => Why::Missing,
            Some(now) if !in_force(bus, of, &now).await? => Why::Replaced,
            Some(now)
                if last && !(sole(bus, of, &now).await? && is_last(bus, of, &now).await?) =>
            {
                Why::Later
            }
            Some(_) => continue,
        };
        let id = id.to_owned();
        return Ok(Some(Gone { of, id, why }));
    }
    Ok(None)
}

/// How often [`still_tested`] and [`kindred`] read in all, where what it read changes meanwhile.
pub(super) const READINGS: usize = 5;

/// Refuse the Ready `draft` whose `tested` names a run that is no release pass of its
/// head, or a run or a build that no longer counts, by the rules of its admission
/// ([`worked`]). All that it read, the retries of each run and of the build included, is
/// checked together at the end ([`Reads::current`]). Only a refusal that rests on current
/// records stands.
pub(super) async fn still_tested(bus: &Bus, draft: &Draft) -> Result<()> {
    let Some(tested) = draft.body.get("tested") else {
        return Ok(());
    };
    let head = draft.about.as_ref().and_then(|about| about.head.as_deref());
    let head = head.context("a Ready with `tested` names no head")?;
    for _ in 0..READINGS {
        let (counts, reads) = tracked(tested_counts(bus, tested, head)).await;
        if reads.current(bus).await {
            return counts;
        }
    }
    anyhow::bail!("the records of the Ready's test run are not known to be current")
}

/// One reading for [`still_tested`]. It takes the retries that the index has so far, which
/// proves nothing until the reads are found to be current.
async fn tested_counts(bus: &Bus, tested: &Value, head: &str) -> Result<()> {
    let id = |key: &str| tested[key].as_str().context("incomplete `tested`");
    let (run_id, build_id) = (id("run")?, id("build")?);
    let none =
        |of: &str, id: &str| format!("the Ready rests on {of}{id}, which has no valid record");
    let read = async |of: &str, id: &str| {
        let found = record(bus, of, id).await?;
        found.with_context(|| none(of, id))
    };
    let run = read(RUNS, run_id).await?;
    ensure!(
        run["build"] == build_id,
        "test run {run_id} is not of build {build_id}"
    );
    let of_head = |what: &str, work: &Value| {
        let of = work["head"].as_str().unwrap_or("no head");
        ensure!(of == head, "{what} is of {of}, and the Ready is of {head}");
        Ok(())
    };
    of_head(&format!("test run {run_id}"), &run)?;
    let status = run["status"].as_str().unwrap_or("unknown");
    ensure!(
        status == "pass",
        "test run {run_id} did not pass: its status is {status}"
    );
    ensure!(
        clean(&run),
        "test run {run_id} states a pass, and its results are not clean: {}",
        unclean(&run)
    );
    ensure!(
        run["kind"] == "release" && run["purpose"] == "ready",
        "test run {run_id} is not the release run of a Ready build"
    );
    let source = match run["reused"]["from"].as_str() {
        Some(from) => Some(read(RUNS, from).await?),
        None => None,
    };
    let mut retries = Vec::new();
    for run in std::iter::once(&run).chain(&source) {
        let tries = kindred_so_far(bus, RUNS, run).await?;
        ensure!(
            !has_fence(&tries),
            "test run {run_id} no longer counts: its build is made again"
        );
        retries.push(tries);
    }
    let build = read(BUILDS, build_id).await?;
    of_head(&format!("build {build_id}"), &build)?;
    let status = build["status"].as_str().unwrap_or("unknown");
    ensure!(
        status == "pass",
        "build {build_id} did not pass: its status is {status}"
    );
    ensure!(
        build["purpose"] == "ready",
        "build {build_id} is not a Ready build"
    );
    let (event, request) = (&run["asked"]["event"], &build["asked"]["request"]["body"]);
    ensure!(
        restates(&run, event, &build) && frozen(event, request, &build),
        "test run {run_id} is not the one that build {build_id} was to have"
    );
    if let Some(Gone { of, id, why }) = gone(bus, &build, Some(run_id), false).await? {
        let what = if of == RUNS { "test run" } else { "build" };
        match why {
            Why::Missing => anyhow::bail!(none(of, &id)),
            Why::Replaced => anyhow::bail!("{what} {id} no longer counts: it was replaced"),
            Why::Later => anyhow::bail!("{what} {id} no longer counts: another attempt does"),
        }
    }
    // The first are those of the run itself.
    ensure!(
        sole_among(bus, RUNS, &run, &retries[0]).await?,
        "test run {run_id} no longer counts alone: another attempt at it has a result of its \
         own, or is to have one"
    );
    // As [`origin`] and [`succeeds`] have it, a retry or replacement needs the first
    // attempt's record to prove it took over, and to stand alone among its kind.
    if request["id"] != build["id"] {
        let first_id = request["id"]
            .as_str()
            .context("build request names no id")?;
        let first = read(BUILDS, first_id).await?;
        let tries = kindred_so_far(bus, BUILDS, &build).await?;
        ensure!(
            follows_among(bus, BUILDS, &first, &build, Some(&tries)).await?,
            "build {build_id} no longer counts: it does not answer for {first_id}"
        );
        ensure!(
            sole_among(bus, BUILDS, &build, &tries).await?,
            "build {build_id} no longer counts alone: another attempt at it has a result of its \
             own, or is to have one"
        );
    }
    Ok(())
}

/// Whether no other finished attempt at what `work` was asked is in force with a
/// result of its own. Two retries of one stopped attempt leave neither current,
/// whichever note comes first, and so do two runs of one event. Each attempt that was
/// replaced has to lead to `work` as well: until its successor has ended, no other is it.
async fn sole(bus: &Bus, of: &str, work: &Value) -> Result<bool> {
    sole_among(bus, of, work, &kindred(bus, of, work).await?).await
}

/// [`sole`], where `others` are the records of all that was tried at what `work` was asked.
async fn sole_among(bus: &Bus, of: &str, work: &Value, others: &[Value]) -> Result<bool> {
    let result = |r: &Value| {
        let id = r["reused"]["from"].as_str().or(r["id"].as_str());
        id.map(str::to_owned)
    };
    // A retry can have a different run id. A fence voids every result
    // for this ask and build, including before Builder publishes the link.
    if of == RUNS && others.iter().any(|r| r["ready_rebuild"] == true) {
        return Ok(false);
    }
    for other in others.iter().filter(|r| r["asked"] == work["asked"]) {
        if replacement(bus, of, other).await?.is_some()
            && !follows_among(bus, of, other, work, Some(others)).await?
        {
            return Ok(false);
        }
        if matches!(other["status"].as_str(), Some("pass" | "fail"))
            && result(other) != result(work)
            && in_force(bus, of, other).await?
        {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Neither the work nor the work that it states the result of is replaced. A fence of a
/// build is of its own ask alone: what another ask made from it stands, and a rebuild
/// under the same ask cannot be made from it.
async fn in_force(bus: &Bus, of: &str, work: &Value) -> Result<bool> {
    if work.get("replaced").is_some() {
        return Ok(false);
    }
    let Some(from) = work["reused"]["from"].as_str() else {
        return Ok(true);
    };
    Ok(record(bus, of, from).await?.is_some_and(|from| {
        from.get("replaced").is_none()
            || (of == BUILDS
                && from["replaced"]["ready_run"].is_string()
                && from["replaced"]["override"].is_null()
                && kin_of(&from) != kin_of(work))
    }))
}

/// The ids of the build and test waits that the `assign` `msg` ends, which are
/// all that its worker has: no reply comes for any of them (hgl-ai#4213). None
/// where one may still have its reply, and the note waits as any other.
pub(super) async fn given_up(bus: &Bus, value: &Value, msg: &Message) -> Vec<Value> {
    let mut ids = Vec::new();
    if dispatch::assigns(value, msg) {
        for ask in list(value, "asks").iter().filter(|a| dispatch::waiting(a)) {
            if !gives_up(bus, value, ask, msg).await {
                return Vec::new();
            }
            ids.push(ask["id"].clone());
        }
    }
    ids
}

/// Whether the `assign` `msg` ends the wait `ask`, whose work is over with no result
/// ([`fruitless`]). The judgment of the waits and the admission ask this for the one note,
/// so they share the proof that the records are all there.
pub(super) async fn gives_up(bus: &Bus, value: &Value, ask: &Value, msg: &Message) -> bool {
    let look = Box::pin(fruitless(bus, value, ask));
    !too_early(bus, msg) && looking(bus, msg, false, look).await
}

/// Whether the `assign` `msg` still ends the waits `ids` that it was found to end
/// ([`given_up`]). As [`stands`], the last read before the claim.
pub(super) async fn still_given_up(bus: &Bus, value: &Value, msg: &Message, ids: &[Value]) -> bool {
    let look = Box::pin(given_up(bus, value, msg));
    looking(bus, msg, true, look).await == ids
}

/// Whether the work that `ask` waits for is over with no result: every attempt
/// at it was stopped or not run, and none is under way. No reply is sent for
/// such work, unless the last attempt says that a note is owed: that note ends the
/// wait (hgl-ai#7373). A record that cannot be read proves nothing.
pub(super) async fn fruitless(bus: &Bus, value: &Value, ask: &Value) -> bool {
    match over_without_result(bus, value, ask).await {
        Ok(over) => over,
        Err(error) if error.is::<Pending>() => false,
        Err(error) => {
            let why = refusals::unread(&error);
            tracing::warn!("the work of an ask is not known to be over: {why}");
            false
        }
    }
}

async fn over_without_result(bus: &Bus, value: &Value, ask: &Value) -> Result<bool> {
    let of = if ask["kind"] == "test" { RUNS } else { BUILDS };
    let Some(id) = ask["ref"].as_str() else {
        return Ok(false);
    };
    let Some(first) = origin(bus, of, value, ask, id).await? else {
        return Ok(false);
    };
    let request = &first["asked"]["request"];
    let ours = |r: &Value| r["asked"]["request"] == *request;
    let tries = attempts(bus, of, &first, ours).await?;
    let mut passed = tries.iter().filter(|r| !without_result(r));
    let Some(build) = passed.next() else {
        return Ok(!tries.is_empty() && !owes_note(of, &tries));
    };
    // A build that passed is no reply where its tests are awaited.
    let mut row = ask.clone();
    if row.get("expected").is_none() {
        let kind = ask["kind"].as_str().unwrap_or_default();
        plan(&mut row, kind, &request["body"]);
    }
    let tests = matches!(row["expected"].as_str(), Some("release" | "custom"));
    if of != BUILDS || !tests || build["status"] != "pass" || passed.next().is_some() {
        return Ok(false);
    }
    let id = build["id"].as_str().context("missing build id")?;
    let tested = json!({"asked":{"event":{"ask":ask["id"],"build":id}}});
    let ours = |r: &Value| {
        let event = &r["asked"]["event"];
        event["ask"] == ask["id"] && event["build"] == id
    };
    let runs = attempts(bus, RUNS, &tested, ours).await?;
    Ok(!runs.is_empty()
        && !owes_note(RUNS, &runs)
        && runs
            .iter()
            .all(|r| without_result(r) && r["ready_rebuild"] != true))
}

/// Whether the last of `tries`, which have all ended, says that its service sends
/// note.build.v2 or note.test.v2 for it. It does not say whether the note is out. Where
/// the last is not known, any that can be it counts.
fn owes_note(of: &str, tries: &[Value]) -> bool {
    let mut owing = tries.iter().filter(|r| r["note_owed"] == true);
    owing.any(|r| !tries.iter().any(|next| came_after(of, next, r)))
}

/// Whether the records show that the attempt `next` began after `old` had ended. A run
/// names the one that it retries. A build has its place in the hub's events from when it
/// was accepted, which a move to another host keeps (`stamp` in units/builder/src/service.rs).
/// A record can be written again long after its end, and each host has its own clock, so
/// neither a revision nor a time says it.
fn came_after(of: &str, next: &Value, old: &Value) -> bool {
    if of != BUILDS {
        return next["retry_of"].is_string() && next["retry_of"] == old["id"];
    }
    let place = |r: &Value| {
        let evt: Time = serde_json::from_value(r["admitted"]["evt"].clone()).ok()?;
        Some((evt, r["admitted"]["seen"].as_u64()?))
    };
    place(old).is_some_and(|old| place(next).is_some_and(|next| next > old))
}

/// Whether no later attempt at what `work` was asked is in force. For work without a
/// result, every other one ended so and is known not to be the last. Beside a build that
/// passed, none is under way: [`sole`] judges the results.
async fn is_last(bus: &Bus, of: &str, work: &Value) -> Result<bool> {
    let tries = attempts(bus, of, work, |_| true).await?;
    let here = tries.iter().any(|r| r["id"] == work["id"]);
    let mut others = tries.iter().filter(|r| r["id"] != work["id"]);
    if without_result(work) {
        let earlier = |r: &Value| tries.iter().any(|next| came_after(of, next, r));
        return Ok(here && !earlier(work) && others.all(|r| without_result(r) && earlier(r)));
    }
    let ended = |r: &Value| matches!(r["status"].as_str(), Some("pass" | "fail"));
    Ok(here && others.all(|r| without_result(r) || ended(r)))
}

/// The records of what `work` was asked that `ours` takes, less those that a
/// `fresh` replaced, or whose reused result it replaced. An empty list where an
/// attempt that takes over from one of these is not written yet.
async fn attempts(
    bus: &Bus,
    of: &str,
    work: &Value,
    ours: impl Fn(&Value) -> bool,
) -> Result<Vec<Value>> {
    let mut found = kindred(bus, of, work).await?;
    found.retain(&ours);
    let (mut current, mut gone) = (Vec::new(), Vec::new());
    for r in &found {
        match replacement(bus, of, r).await? {
            Some(replaced) => {
                if needs_fence(of, r, &replaced) {
                    let Some(by) = replaced["by"].as_str() else {
                        return Ok(Vec::new());
                    };
                    let Some(next) = record(bus, of, by).await? else {
                        return Ok(Vec::new());
                    };
                    if !ready_successor(bus, r, &next).await? {
                        return Ok(Vec::new());
                    }
                }
                gone.push((&r["id"], replaced));
            }
            None => current.push(r.clone()),
        }
    }
    for (_, replaced) in &gone {
        let mut by = replaced["by"].clone();
        // Two attempts at this ask can have had the one result. It is asked
        // again for one of them, which answers for both.
        let same = gone.iter().filter(|(_, other)| other["by"] == by);
        let mut made: Vec<_> = same.map(|(old, r)| ((*old).clone(), r.clone())).collect();
        let mut seen = Vec::new();
        loop {
            let id = by.as_str().context("replaced by no work")?;
            let Some(fresh) = record(bus, of, id).await? else {
                return Ok(Vec::new());
            };
            if found.iter().any(|r| r["id"] == by) {
                break;
            }
            // Another asker's `fresh` gives no reply here: an attempt that was made
            // again from the replaced one does.
            let again = |r: &Value| made.iter().any(|(old, why)| made_from(of, why, old, r));
            if !ours(&fresh) && found.iter().any(again) {
                break;
            }
            // So does the one that replaced that `fresh` in turn, as in [`follows`].
            let next = fresh.get("replaced").filter(|_| !ours(&fresh));
            let Some(next) = next.filter(|_| !seen.contains(&by)) else {
                return Ok(Vec::new());
            };
            made = vec![(fresh["id"].clone(), next.clone())];
            seen.push(std::mem::replace(&mut by, next["by"].clone()));
        }
    }
    Ok(current)
}

/// The id under which the builder asks again for `old`, whose result the `fresh`
/// override `request` replaced by `by` for another asker: `next_id` in the
/// builder's `answer_again`. Were that rule to change, no attempt would have
/// this id, and the wait would stay.
fn answer_id(by: &str, request: &str, old: &str) -> Option<String> {
    let second = by.get(.."20261217-000000".len())?;
    let hash = Sha256::digest(format!("{request}:fresh-\"{old}\""));
    let hash = u64::from_be_bytes(hash[..8].try_into().ok()?) >> 1;
    Some(format!("{second}-{:06x}", hash & 0xff_ffff))
}

/// What a record and a summary both state is equal. What the record leaves out has the
/// value that its plan has then, and a summary that states it states that one.
fn agrees(record: &Value, body: &Value) -> bool {
    const STATED: [&str; 15] = [
        "id", "repo", "head", "base_sha", "host", "platform", "arch", "status", "kind", "build",
        "builder", "purpose", "unit", "steps", "tests",
    ];
    let equal = |key: &&str| match (record.get(*key), body.get(*key)) {
        (Some(kept), Some(stated)) => kept == stated,
        _ => true,
    };
    STATED.iter().all(equal)
        && (body.get("times").is_none() || same_times(record, body))
        && (body.get("worktree_trigger").is_none() || trigger(record) == trigger(body))
}

/// What a run restates of its build and of the plan that was asked: an
/// automatic run's frozen one, or a direct run's request.
fn restates(run: &Value, asked: &Value, build: &Value) -> bool {
    let of_build = |key: &&str| match (run.get(*key), build.get(*key)) {
        (Some(ran), Some(built)) => ran == built,
        _ => true,
    };
    ["repo", "head", "base_sha", "platform", "arch", "unit"]
        .iter()
        .all(of_build)
        && run["purpose"] == *asked.get("purpose").unwrap_or(&build["purpose"])
        && same_times(run, asked)
        && trigger(run) == trigger(asked)
        && run.get("builder").is_none_or(|h| *h == build["host"])
}

/// How often a plan runs each test, as the tester reads it: every spelling of a whole
/// number counts, and only a count that is absent means one. None: it is no count.
fn times(plan: &Value) -> Option<u32> {
    let count = &plan["times"];
    if count.is_null() {
        return Some(1);
    }
    let whole = |n: &f64| n.fract() == 0.0 && (1.0..=f64::from(u32::MAX)).contains(n);
    count.as_f64().filter(whole).map(|n| n as u32)
}

fn same_times(one: &Value, other: &Value) -> bool {
    times(one).is_some_and(|n| times(other) == Some(n))
}

/// The whole trigger: that of a pull request has fields of its own.
fn trigger(plan: &Value) -> Value {
    match &plan["worktree_trigger"] {
        Value::Null => json!("full"),
        trigger => trigger.clone(),
    }
}

/// Whether an automatic run's frozen plan is the one that the seat's request
/// made and its build carries.
fn frozen(event: &Value, request: &Value, build: &Value) -> bool {
    let test = &build["test"];
    let planned = match event["purpose"].as_str() {
        Some("iterate" | "custom") => {
            request["test"]["steps"] == event["steps"]
                && same_times(&request["test"], event)
                && event["steps"].is_array()
        }
        _ => test["release"] == true && event.get("steps").is_none(),
    };
    planned
        && event["steps"] == test["steps"]
        && same_times(event, test)
        && event["unit"] == build["unit"]
        && [build, request]
            .iter()
            .all(|of| event["purpose"] == of["purpose"])
}

/// Whether `build` is of the target that `request` names. A `note.build` states no unit
/// and no purpose, so only the record can show another one at the same head.
fn on_target(build: &Value, request: &Value) -> bool {
    platform(request, build)
        && (request.get("ready_alternatives").is_none()
            || build["ready_placement"].is_string()
            || (build["platform"] == request["platform"] && build["arch"] == request["arch"]))
        && ["repo", "head", "purpose", "unit", "host"]
            .iter()
            .all(|key| request.get(*key).is_none_or(|asked| build[*key] == *asked))
}

fn needs_fence(of: &str, old: &Value, replaced: &Value) -> bool {
    of == BUILDS
        && (replaced.get("ready_run").is_some()
            || (old["purpose"] == "ready"
                && old["status"] == "pass"
                && old["ready_placement"].is_string()
                && replaced["override"].is_null()))
}

/// Builder may publish the link before the new record. Follow it only
/// after proving both directions and the tester's irrevocable fence.
async fn ready_successor(bus: &Bus, old: &Value, next: &Value) -> Result<bool> {
    let Some(id) = old["replaced"]["ready_run"].as_str() else {
        return Ok(false);
    };
    let Some(run) = record(bus, RUNS, id).await? else {
        return Ok(false);
    };
    let request = &old["asked"]["request"];
    let event = &run["asked"]["event"];
    Ok(old["purpose"] == "ready"
        && [old, next, &run, event].iter().all(|r| {
            r["notify"] == request["env"]["seat"]
                && r["notify_parts"] == request["env"]["seat_parts"]
        })
        && old["status"] == "pass"
        && old["ready_placement"].is_string()
        && next["ready_placement"].is_string()
        && old["asked"] == next["asked"]
        && next["replaces"] == old["id"]
        && old["replaced"]["by"] == next["id"]
        && old["replaced"]["override"].is_null()
        && on_target(old, &request["body"])
        && on_target(next, &request["body"])
        && run["ready_rebuild"] == true
        && run["status"] == "not-run"
        && run["kind"] == "release"
        && run["host"] == old["host"]
        && run["builder"] == old["host"]
        && run["build"] == old["id"]
        && event["build"] == old["id"]
        && event["kind"] == "evt.builder.built"
        && event["ask"] == request["env"]["id"]
        && frozen(event, &request["body"], old)
        && restates(&run, event, old)
        && ["notify", "notify_parts"]
            .iter()
            .all(|k| run[k] == old[k] && event[k] == old[k]))
}

/// Whether `request`, as a record of the work keeps it, is what the seat asked for: the
/// draft that the row holds until its service takes it, and the task and the scope that the
/// row states. A row from before states less.
fn as_asked(ask: &Value, request: &Value) -> bool {
    let mut asked = json!({});
    plan(
        &mut asked,
        ask["kind"].as_str().unwrap_or_default(),
        request,
    );
    let scope = [
        "head", "purpose", "platform", "arch", "for", "unit", "host", "expected", "of_build",
    ];
    // A test's request names no issue: its envelope does.
    let task = &ask["task"];
    let ours = !task.is_object()
        || (request["repo"] == task["repo"]
            && (ask["kind"] != "build" || request["issue"] == task["issue"]));
    ours && ask.get("ready_alternatives") == asked.get("ready_alternatives")
        && ask
            .get("request")
            .is_none_or(|draft| draft["body"] == *request)
        && scope
            .iter()
            .all(|key| ask.get(*key).is_none_or(|kept| asked[*key] == *kept))
}

/// Whether an automatic run took over from the work that it names: each retry from an
/// attempt at the same event that gave no result in force, and a `fresh` run from the one
/// whose record commits it. That one can be of another ask, whose result was reused, so
/// the successor that the tester froze there is what the run has to be.
async fn took_over(bus: &Bus, run: &Value) -> Result<bool> {
    let (mut run, mut seen) = (run.clone(), Vec::new());
    while !run["retry_of"].is_null() {
        let Some(id) = run["retry_of"].as_str().map(str::to_owned) else {
            return Ok(false);
        };
        if seen.contains(&id) {
            return Ok(false);
        }
        let Some(old) = record(bus, RUNS, &id).await? else {
            return Ok(false);
        };
        if old["asked"] != run["asked"]
            || old["build"] != run["build"]
            || !(without_result(&old) || replacement(bus, RUNS, &old).await?.is_some())
        {
            return Ok(false);
        }
        seen.push(id);
        run = old;
    }
    if run["replaces"].is_null() {
        return Ok(true);
    }
    let Some(id) = run["replaces"].as_str() else {
        return Ok(false);
    };
    let old = record(bus, RUNS, id).await?;
    Ok(old.is_some_and(|old| {
        old["replaced"]["by"] == run["id"]
            && ["id", "build", "asked"]
                .iter()
                .all(|key| old["replacement"][*key] == run[*key])
    }))
}

/// Most admission checks can borrow the document, including every
/// worker and topic. Copy only a desk with an unresolved wait.
pub(super) async fn scoped<'a>(bus: &Bus, value: &'a Value) -> Result<std::borrow::Cow<'a, Value>> {
    if value["seat"]["kind"] == "control"
        && list(value, "asks")
            .iter()
            .any(|a| dispatch::waiting(a) && a["task"].is_null() && a["ref"].is_string())
    {
        let mut owned = value.clone();
        scope_waits(bus, &mut owned).await?;
        return Ok(std::borrow::Cow::Owned(owned));
    }
    Ok(std::borrow::Cow::Borrowed(value))
}

/// Fill a temporary view for queueing, closures, tree admission and status.
/// Never persist this copy or use it to match a reply. An older ask and
/// its reply can both omit the task that the immutable request proves.
pub(super) async fn scope_waits(bus: &Bus, value: &mut Value) -> Result<()> {
    if value["seat"]["kind"] != "control" {
        return Ok(());
    }
    for i in 0..list(value, "asks").len() {
        let ask = &value["asks"][i];
        if dispatch::waiting(ask)
            && ask["task"].is_null()
            && let Some(id) = ask["ref"].as_str()
        {
            let of = if ask["kind"] == "test" { RUNS } else { BUILDS };
            if let Some(work) = Box::pin(origin(bus, of, value, ask, id)).await? {
                value["asks"][i]["task"] = original_task(&work);
            }
        }
    }
    Ok(())
}

/// The record of the work that `ask` waits for: of its reference, or for an older
/// row the one that the reply names. The request keeps the id of the first attempt.
/// Where the reference is a later one, the records have to lead from that to it.
async fn origin(
    bus: &Bus,
    of: &str,
    value: &Value,
    ask: &Value,
    named: &str,
) -> Result<Option<Value>> {
    let id = ask["ref"].as_str().unwrap_or(named);
    let Some(origin) = record(bus, of, id).await? else {
        return Ok(None);
    };
    let asker = asking_role(bus, value, ask).await?;
    if !asked_by(&origin, of, value, ask, asker.as_deref()) {
        return Ok(None);
    }
    let Some(first) = origin["asked"]["request"]["body"]["id"].as_str() else {
        return Ok(None);
    };
    if first != id {
        let Some(first) = record(bus, of, first).await? else {
            return Ok(None);
        };
        if !follows(bus, of, &first, &origin).await? {
            return Ok(None);
        }
    }
    Ok(Some(origin))
}

/// A lost acceptance needs only the builder's first record. The result and
/// any successors still have to pass the usual note checks in `worked`.
pub(super) async fn ready_recorded(bus: &Bus, seat: &Value, ask: &Value) -> Result<bool> {
    let Some(id) = ask["ref"].as_str() else {
        return Ok(false);
    };
    let Some(build) = record(bus, BUILDS, id).await? else {
        return Ok(false);
    };
    let request = &build["asked"]["request"];
    Ok(asked_by(&build, BUILDS, seat, ask, None)
        && request["env"]["sender"] == ask["request"]["sender"]
        && as_asked(ask, &request["body"])
        && on_target(&build, &request["body"])
        && targets(&build, seat))
}

/// The display fields of a verified build or test record. What the record does not state
/// is absent.
fn result_fields(record: &Value) -> Value {
    let mut fields = accounts::picked(
        record,
        &[
            "id", "head", "tree", "base_sha", "platform", "arch", "host", "status", "wall_ms",
        ],
    );
    if let Some(steps) = record["steps"].as_array() {
        let rows = steps
            .iter()
            .map(|step| {
                let mut row = accounts::picked(
                    step,
                    &[
                        "name",
                        "status",
                        "wall_ms",
                        "selection",
                        "trigger_skip",
                        "left_for",
                    ],
                );
                // Free-form diagnostics can contain artifact names and private data.
                if matches!(
                    step["reason"].as_str(),
                    Some(
                        "left out by the landed recipe"
                            | "left out by the override (without)"
                            | "stopped before it started"
                            | "iteration build has no comparison base"
                            | "build has no comparison base"
                    )
                ) {
                    row["reason"] = step["reason"].clone();
                }
                row
            })
            .collect::<Vec<_>>();
        fields["steps"] = Value::Array(rows);
    }
    fields
}

/// The builder's or the tester's reply against the records of the work: the
/// row as verified, with the work that is in force, or why it is not proven.
async fn worked(bus: &Bus, value: &Value, ask: &Value, msg: &Message) -> Result<Checked> {
    let body = &msg.body;
    let asks = ("ask", &ask["id"]);
    let test = msg.env.kind == "note.test";
    // The second version says that the work did not run, and has no result.
    let unrun = msg.env.v == 2;
    let contract = match (test, msg.env.v) {
        (false, 1) => "note.build.v1",
        (false, 2) => "note.build.v2",
        (true, 1) => "note.test.v1",
        (true, 2) => "note.test.v2",
        _ => return no("the bridge does not know this version of the note", &[asks]),
    };
    if bus.check(contract, body).is_err() {
        return no("the note is not by its contract", &[asks]);
    }
    // A release pass is clean in the run's own record too.
    let release = body["kind"] == "release" && body["status"] == "pass";
    let direct = ask["kind"] == "test";
    let Some(named) = body["id"].as_str() else {
        return no("the note names no work", &[asks]);
    };
    let Some(build_id) = body[if test { "build" } else { "id" }].as_str() else {
        return no("the note names no build", &[asks]);
    };
    // What the note names, for the reasons.
    let (run_named, build_named) = (json!(named), json!(build_id));
    let (runs, builds) = (("run", &run_named), ("build", &build_named));
    if test
        && !unrun
        && let Some(why) = head_mismatch(ask, msg)
    {
        return no(why, &[asks, runs]);
    }
    let run = if test {
        let Some(run) = record(bus, RUNS, named).await? else {
            return no("the run has no valid record", &[runs]);
        };
        if run["ready_rebuild"] == true {
            return no("the run is fenced for a rebuild", &[runs, builds]);
        }
        if run["build"] != build_id {
            let ids = [
                runs,
                ("noted build", &build_named),
                ("its build", &run["build"]),
            ];
            return no("the run is of another build", &ids);
        }
        if !agrees(&run, body) {
            return no("the note differs from the run's record", &[runs]);
        }
        if release && !clean(&run) {
            return no("the run's record is no clean release pass", &[runs]);
        }
        if !targets(&run, value) {
            return no("the run is for another seat", &[runs]);
        }
        if !in_force(bus, RUNS, &run).await? {
            let ids = [
                runs,
                ("successor", &run["replaced"]["by"]),
                ("reused run", &run["reused"]["from"]),
            ];
            return no("the run's result is not in force", &ids);
        }
        Some(run)
    } else {
        None
    };
    let Some(build) = record(bus, BUILDS, build_id).await? else {
        return no("the build has no valid record", &[builds]);
    };
    // The author is told why, so the reason has to be the one on record.
    let ended = run.as_ref().unwrap_or(&build);
    if unrun
        && ["reason", "not_run_cause"]
            .iter()
            .any(|key| ended[*key] != body[*key])
    {
        let ids = [("work", &run_named)];
        return no("the record says otherwise why the work did not run", &ids);
    }
    // A direct test may run another seat's build: its wait is for the run.
    if !(direct || targets(&build, value)) {
        return no("the build is for another seat", &[builds]);
    }
    if !targets(body, value) {
        return no("the note's result is for another seat", &[asks]);
    }
    if !(test || agrees(&build, body)) {
        return no("the note differs from the build's record", &[builds]);
    }
    if test && build["status"] != "pass" {
        return no("the build of the run did not pass", &[runs, builds]);
    }
    if !in_force(bus, BUILDS, &build).await? {
        let ids = [
            builds,
            ("successor", &build["replaced"]["by"]),
            ("reused build", &build["reused"]["from"]),
        ];
        return no("the build's result is not in force", &ids);
    }
    // A per-host sender is the host of the work that it states.
    let (unit, work_host) = match &run {
        Some(run) => ("tester", &run["host"]),
        None => ("builder", &build["host"]),
    };
    if let Some(host) = bus.senders.host(unit, &msg.env.sender).flatten()
        && (*work_host != host || body["host"] != host)
    {
        let sent = json!(host);
        let ids = [
            ("sender", &sent),
            ("noted host", &body["host"]),
            ("recorded host", work_host),
        ];
        return no("the sender is not the host of the work", &ids);
    }
    // The saved request, the address and the work that succeeded it.
    let (first, work) = if direct {
        let run = run.as_ref().context("a test reply without its run")?;
        let Some(first) = origin(bus, RUNS, value, ask, named).await? else {
            let ids = [asks, ("awaited run", &ask["ref"]), runs];
            return no("no record of the awaited run is of this ask", &ids);
        };
        let request = &first["asked"]["request"]["body"];
        if !succeeds(bus, RUNS, &first, run).await? {
            let ids = [("awaited run", &first["id"]), runs];
            return no("the run does not answer for the awaited one", &ids);
        }
        if request["build"] != build_id {
            let ids = [runs, ("asked build", &request["build"]), builds];
            return no("the test was asked of another build", &ids);
        }
        if request.get("repo").is_some_and(|repo| run["repo"] != *repo) {
            return no("the run is of another repository than the request", &[runs]);
        }
        (first, named)
    } else {
        let Some(first) = origin(bus, BUILDS, value, ask, build_id).await? else {
            let ids = [asks, ("awaited build", &ask["ref"]), builds];
            return no("no record of the awaited build is of this ask", &ids);
        };
        let request = &first["asked"]["request"]["body"];
        if !succeeds(bus, BUILDS, &first, &build).await? {
            let ids = [("awaited build", &first["id"]), builds];
            return no("the build does not answer for the awaited one", &ids);
        }
        if !on_target(&build, request) {
            return no("the build is of another target than the request", &[builds]);
        }
        // The source of a reused pass can be fenced whatever this build and its request say.
        if let Some(from) = run.as_ref().map(|r| &r["reused"]["from"])
            && let Some(id) = from.as_str()
        {
            let ids = [runs, ("reused run", from)];
            let Some(source) = record(bus, RUNS, id).await? else {
                return no("the reused run has no valid record", &ids);
            };
            if fenced(bus, &source).await? {
                return no("the reused run is fenced for a rebuild", &ids);
            }
        }
        let placed = build["ready_placement"].is_string();
        if (placed || request.get("ready_alternatives").is_some())
            && ["platform", "arch"]
                .iter()
                .any(|k| body[k] != build[k] || run.as_ref().is_some_and(|r| r[k] != build[k]))
        {
            return no(
                "the build and its tests are not of one platform",
                &[builds, runs],
            );
        }
        if placed
            && (body["host"] != build["host"]
                || run.as_ref().is_some_and(|r| r["host"] != build["host"]))
        {
            let ids = [
                builds,
                ("build host", &build["host"]),
                ("noted host", &body["host"]),
            ];
            return no("the placed build and its tests are not of one host", &ids);
        }
        if placed || request.get("ready_alternatives").is_some() {
            for (of, row) in [(BUILDS, Some(&build)), (RUNS, run.as_ref())] {
                let Some(row) = row else {
                    continue;
                };
                let Some(id) = row["reused"]["from"].as_str() else {
                    continue;
                };
                let ids = [
                    ("work", &row["id"]),
                    ("reused work", &row["reused"]["from"]),
                ];
                let Some(source) = record(bus, of, id).await? else {
                    return no("the reused work has no valid record", &ids);
                };
                // A placed Ready stays on one host, with the work of that host alone.
                let away = row["reused"]["host"] != build["host"]
                    || source["host"] != build["host"]
                    || source["reused"].is_object();
                if placed && away {
                    return no("the reused work is not of the host of the build", &ids);
                }
                if ["platform", "arch"].iter().any(|k| source[k] != build[k]) {
                    return no("the reused work is of another platform", &ids);
                }
            }
        }
        (first, build_id)
    };
    // The ask's row may name no task. Its request does. Roles takes no result for a worker
    // or a topic without the whole task (units/roles/src/replies.rs, `check_in`).
    let task = original_task(&first);
    let request = first["asked"]["request"]["body"].clone();
    let bound = matches!(value["seat"]["kind"].as_str(), Some("worker" | "topic"));
    let same = |of: &Value, key: &str| of.get(key).is_none_or(|stated| *stated == task[key]);
    // A direct test can run the build of another task, as a gate build is of its pull
    // request. The tester takes the task from the request for the test.
    if elsewhere(&task, msg) || (bound && dispatch::task(msg) != task) {
        return no("the note is of another task than the request", &[asks]);
    }
    if ![&request, body, &build].iter().all(|of| same(of, "repo"))
        || ![&request, body].iter().all(|of| same(of, "issue"))
        || !(direct || same(&build, "issue"))
    {
        return no(
            "the work is of another task than the request",
            &[asks, builds],
        );
    }
    // The seat's own word of the artifacts that it asked for, absence included. An
    // older row has none.
    if !direct && ask.get("expected").is_some() && ask.get("for") != request.get("for") {
        let ids = [
            asks,
            ("awaited artifacts", &ask["for"]),
            ("requested artifacts", &request["for"]),
        ];
        return no("the request is for other artifacts than the wait", &ids);
    }
    if !as_asked(ask, &request) {
        let ids = [asks, ("requested work", &request["id"])];
        return no("the request on record is not what the seat asked for", &ids);
    }
    // The selector agrees everywhere that names it, absence included.
    let selector = build["asked"]["request"]["body"].get("for");
    if let Some(run) = &run {
        let event = &run["asked"]["event"];
        if !restates(run, if direct { &request } else { event }, &build) {
            return no(
                "the run differs from its build or its plan",
                &[runs, builds],
            );
        }
        let builder = body.get("builder");
        if builder.is_some_and(|host| *host != build["host"]) {
            let ids = [
                builds,
                ("noted builder", &body["builder"]),
                ("build host", &build["host"]),
            ];
            return no("the note names another builder", &ids);
        }
        if !direct {
            // A later attempt at an automatic run names the one that it took over from.
            let again = run.get("retry_of").is_some() || run.get("replaces").is_some();
            // The tester starts one for a build that passed, and copies that build's host.
            let builder = match run.get("builder") {
                Some(host) => *host == build["host"],
                None => request.get("host").is_none(),
            };
            if ask["id"] != event["ask"] || event["build"] != build_id {
                let ids = [
                    runs,
                    asks,
                    ("event ask", &event["ask"]),
                    builds,
                    ("event build", &event["build"]),
                ];
                return no("the run was started for another ask or build", &ids);
            }
            if !builder {
                let ids = [runs, builds, ("build host", &build["host"])];
                return no("the run does not state the host of its build", &ids);
            }
            if !frozen(event, &request, &build) {
                return no("the run's plan is not the one asked for", &[runs, builds]);
            }
            if again && !took_over(bus, run).await? {
                let ids = [
                    runs,
                    ("retried run", &run["retry_of"]),
                    ("replaced run", &run["replaces"]),
                ];
                return no("the run did not take over from the one it names", &ids);
            }
            if !targets(event, value)
                || (event.get("notify").is_none() && event.get("notify_parts").is_none())
            {
                return no("the run was started for another seat", &[runs]);
            }
            if body["kind"] == "custom" && event.get("for") != build.get("for") {
                let ids = [
                    runs,
                    ("event artifacts", &event["for"]),
                    ("build artifacts", &build["for"]),
                ];
                return no("the run was started for other artifacts", &ids);
            }
            if !sole(bus, RUNS, run).await? {
                let why = "the run is not the only result in force for its build";
                return no(why, &[runs, builds]);
            }
        }
        if run.get("for") != build.get("for") || body.get("for") != build.get("for") {
            let ids = [
                ("noted artifacts", &body["for"]),
                ("run artifacts", &run["for"]),
                ("build artifacts", &build["for"]),
            ];
            return no("the run is of other artifacts than its build", &ids);
        }
    }
    if build.get("for") != selector {
        let ids = [
            builds,
            ("build artifacts", &build["for"]),
            ("requested artifacts", selector.unwrap_or(&Value::Null)),
        ];
        return no("the build is for other artifacts than its request", &ids);
    }
    // The reads above take time. A later attempt at work that did not run has a reply of
    // its own.
    let run_id = run.as_ref().map(|_| named);
    if let Some(Gone { of, id, why }) = gone(bus, &build, run_id, unrun).await? {
        if of == BUILDS && id != build_id {
            let ids = [builds, ("artifacts", &build["for"])];
            let why = match why {
                Why::Missing => "the tested artifacts have no valid record",
                Why::Replaced | Why::Later => "the tested artifacts are not in force",
            };
            return no(why, &ids);
        }
        let why = match why {
            Why::Missing => "the record of the work went during the check",
            Why::Replaced => "the work is no longer in force",
            Why::Later => "the work is not known to be the last attempt",
        };
        return no(why, &[if of == RUNS { runs } else { builds }]);
    }
    // An older row recovers its scope from the request, omitted selectors too.
    let mut row = ask.clone();
    if row.get("expected").is_none() {
        plan(&mut row, ask["kind"].as_str().unwrap_or_default(), &request);
    }
    row["ref"] = json!(work);
    if !unrun {
        row["result"] = json!({"build":result_fields(&build)});
        if let Some(run) = &run {
            row["result"]["test"] = result_fields(run);
        }
    }
    if test
        && !unrun
        && let Some(why) = head_mismatch(&row, msg)
    {
        return no(why, &[asks, runs]);
    }
    if !candidate(&bus.senders, value, &row, msg) {
        let ids = [asks, ("work", &row["ref"])];
        return no(
            "the note is not the result that the request waits for",
            &ids,
        );
    }
    Ok(Ok(row))
}

/// A wait that a reply ends: its snapshot and the document that holds its row.
pub(super) struct Match {
    pub ask: Value,
    pub source: String,
}

/// What admission makes of `msg`: the wait that it ends, among the waits of
/// the document `name` and of `parent`, the control seat's own from before its
/// topics. None: the note waits, being a reply to a build or a test wait that
/// is not proven, or a report that cites an open ask for a helper and is not.
pub(super) async fn admit(
    bus: &Bus,
    (name, value): (&str, &Value),
    parent: Option<(&str, &Value)>,
    msg: &Message,
) -> Result<Option<Option<Match>>> {
    let (refusals, note) = (&bus.bound.refusals, &msg.env.id);
    let mut held = false;
    for (name, value) in std::iter::once((name, value)).chain(parent) {
        let seat = seat::name_of(name);
        for ask in list(value, "asks") {
            match weigh(bus, value, ask, msg).await {
                Ok(Weighed::Proven(snapshot)) => {
                    refusals.clear(note);
                    return Ok(Some(Some(Match {
                        ask: snapshot,
                        source: name.into(),
                    })));
                }
                Ok(Weighed::Unrelated) => {}
                Ok(Weighed::Refused(why)) => {
                    refusals.refuse(note, seat, ask, &why);
                    held = true;
                }
                Err(error) if error.is::<Pending>() => held = true,
                // What cannot be read proves nothing: the reply waits for
                // another look, and the other seats go on.
                Err(error) => {
                    refusals.refuse(note, seat, ask, &refusals::unread(&error));
                    held = true;
                }
            }
        }
    }
    if !held {
        refusals.clear(note);
    }
    Ok((!held).then_some(None))
}

/// Whether `msg` is the release pass of the Ready build that `found` is the wait
/// for. Roles makes Ready of it with no model (units/roles/src/replies.rs, `ready`).
pub(super) fn makes_ready(msg: &Message, found: Option<&Match>) -> bool {
    let body = &msg.body;
    found.is_some_and(|found| found.ask["kind"] == "build" && found.ask["purpose"] == "ready")
        && msg.env.kind == "note.test"
        && body["kind"] == "release"
        && body["purpose"] == "ready"
        && body["status"] == "pass"
}

/// Whether `msg` still ends the wait that it was found to end. The records are
/// the builder's and the tester's: a `fresh` or an `again` can come after the
/// first look, so this is the last read before the note is claimed. What the first look
/// was told of the records is no proof here: this one asks for itself. No write of the
/// hub covers both documents: one that lands between this and the claim is not seen, and
/// where other keys are written all the time, neither is one that comes after what this
/// look was told and that the watch has not given.
pub(super) async fn stands(
    bus: &Bus,
    of: (&str, &Value),
    parent: Option<(&str, &Value)>,
    msg: &Message,
    found: &Match,
) -> Result<bool> {
    let look = Box::pin(admit(bus, of, parent, msg));
    let now = looking(bus, msg, true, look).await?.flatten();
    Ok(now.is_some_and(|now| now.ask == found.ask && now.source == found.source))
}

/// The ids of the asks of `value` that the admission of `msg` ends: those that
/// its closure closes, and the one that its reply was proven to answer.
pub(super) fn ends(name: &str, value: &Value, msg: &Message, found: Option<&Match>) -> Value {
    let mut ids = dispatch::closed(value, msg);
    if let Some(found) = found
        && found.source == name
        && let Some(ids) = ids.as_array_mut()
    {
        ids.push(found.ask["id"].clone());
    }
    ids
}

/// The private reservation of a match by the turn that admits `note`.
pub(super) fn claim(
    name: &str,
    value: &mut Value,
    note: &str,
    at: Option<Revision>,
    found: &Match,
) -> Result<()> {
    value["turn"]["claim"] = json!({"note":note,"at":at.map(|r| r.0),"match":found.ask,
        "source":found.source});
    if found.ask.get("result").is_some() {
        let limit = Revision(u64::MAX);
        let fits = recovery::seat_write_fits(value, limit)?;
        // A topic temporarily keeps both its claim and its committed match.
        let fits = if fits && found.source != name {
            let mut settled = value.clone();
            commit(name, &mut settled);
            recovery::seat_write_fits(&settled, limit)?
        } else {
            fits
        };
        if !fits && let Some(matched) = value["turn"]["claim"]["match"].as_object_mut() {
            matched.remove("result");
        }
    }
    Ok(())
}

/// The claim is proven: keep its snapshot, and retire the waits of this
/// document. A claim on another document's wait stays until that is retired.
pub(super) fn commit(name: &str, value: &mut Value) {
    let claim = value["turn"]["claim"].clone();
    if claim.is_object() {
        // A question's answer is no match that roles reads.
        if claim["match"]["kind"] != "question"
            && let Some(note) = claim["note"].as_str()
        {
            value["turn"]["matched"][note] = public(&claim["match"]);
        }
        if claim["source"] == name
            && let Some(turn) = value["turn"].as_object_mut()
        {
            turn.remove("claim");
        }
    }
    let ids = value["turn"]["answers"].clone();
    dispatch::clear(value, &ids);
}

/// Keep the admitted turn's match and claim in the job, and give the request's
/// notes their matches, which roles reads.
pub(super) fn matched(job: &mut Job, turn: &Value) {
    for key in ["matched", "claim"] {
        if let Some(value) = turn.get(key) {
            job.turn[key] = value.clone();
        }
    }
    let Some(notes) = job.request["notes"].as_array_mut() else {
        return;
    };
    for note in notes {
        if let Some(id) = note["note"]["env"]["id"].as_str()
            && let Some(found) = turn["matched"].get(id)
        {
            note["matched"] = found.clone();
        }
    }
}

/// The ids of every outstanding ask of the seat, as a handoff names them.
pub(super) fn outstanding(value: &Value) -> Value {
    list(value, "asks")
        .iter()
        .map(|ask| ask["id"].clone())
        .collect()
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    const H1: &str = "1111111111111111111111111111111111111111";

    fn layout(per_host: bool) -> Senders {
        let unit = |name: &str| {
            let text = format!("unit = \"{name}\"\nidentity = \"{name}\"\nper_host = {per_host}\n");
            (name.to_owned(), text)
        };
        let common = "operator = \"operator\"\nstream = []\n";
        let files = [
            ("common".to_owned(), common.to_owned()),
            unit("builder"),
            unit("tester"),
        ];
        Senders::of(Layout::from_files(&files).unwrap())
    }

    fn note(kind: &str, sender: &str, to: &str, body: &Value) -> Message {
        let env = json!({"id":"n-1","kind":kind,"v":1,"time":"20261218T000000Z","sender":sender,
            "to":to,"about":{"repo":"demo","issue":12,"ask":"ask-a"}});
        let bytes = serde_json::to_vec(&json!({"env":env,"body":body})).unwrap();
        Message::decode(&bytes, kit::Place::new("notes", 1)).unwrap()
    }

    fn pass(kind: &str) -> Value {
        json!({"status":"pass","kind":kind,"head":H1,"platform":"linux","arch":"x86_64",
            "tests":{"passed":1,"failed":0,"skipped":0},"steps":[{"status":"pass"}]})
    }

    fn row(kind: &str, expected: &str) -> Value {
        json!({"id":"ask-a","kind":kind,"task":{"repo":"demo","issue":12},"head":H1,
            "platform":"linux","arch":"x86_64","expected":expected})
    }

    #[test]
    fn a_reply_is_from_the_configured_identity_of_its_unit() {
        let seat = json!({"seat":{"kind":"control","name":"desk"}});
        for (ask, expected, kind, unit, other) in [
            ("build", "build", "note.build", "builder", "tester"),
            ("build", "release", "note.test", "tester", "builder"),
            ("test", "custom", "note.test", "tester", "builder"),
        ] {
            let body = pass(expected);
            let takes = |by: &Senders, sender: &str| {
                let msg = note(kind, sender, "desk", &body);
                candidate(by, &seat, &row(ask, expected), &msg)
            };
            let at = format!("{unit}.build-a");
            let refused = [
                format!("{unit}.build-a.more"),
                format!("{unit}_build-a"),
                format!("{other}.build-a"),
                other.to_owned(),
                "bridge.build-a".to_owned(),
            ];
            for (per_host, good, bad) in [(false, unit, at.as_str()), (true, at.as_str(), unit)] {
                let by = layout(per_host);
                assert!(takes(&by, good), "{kind} from {good}");
                assert!(!takes(&by, bad), "{kind} from {bad}");
                for sender in &refused {
                    assert!(!takes(&by, sender), "{kind} from {sender}");
                }
            }
            // The right host, answering another wait, or another seat.
            let msg = note(kind, &at, "desk", &body);
            let mut another = row(ask, expected);
            another["id"] = json!("ask-b");
            assert!(!candidate(&layout(true), &seat, &another, &msg));
            let mut another = row(ask, expected);
            another["task"]["issue"] = json!(13);
            assert!(!candidate(&layout(true), &seat, &another, &msg));
            let msg = note(kind, &at, "other", &body);
            assert!(!candidate(&layout(true), &seat, &row(ask, expected), &msg));
        }
    }

    #[test]
    fn a_seat_of_parts_never_answers_to_a_control_name() {
        let msg = note("note.build", "builder", "impl", &pass("build"));
        for seat in [
            json!({"kind":"worker","role":"impl","repo":"demo","issue":12}),
            json!({"kind":"topic","name":"impl","repo":"demo","issue":12}),
        ] {
            let seat = json!({"seat":seat});
            assert!(!candidate(
                &layout(false),
                &seat,
                &row("build", "build"),
                &msg
            ));
        }
        let control = json!({"seat":{"kind":"control","name":"impl"}});
        assert!(candidate(
            &layout(false),
            &control,
            &row("build", "build"),
            &msg
        ));
    }

    #[test]
    fn a_request_says_which_reply_ends_its_wait() {
        for (body, expected) in [
            (json!({"purpose":"iterate"}), "build"),
            (json!({"purpose":"iterate","test":{}}), "custom"),
            (
                json!({"purpose":"iterate","test":{"release":true}}),
                "release",
            ),
            (json!({"purpose":"ready"}), "release"),
            (json!({"purpose":"custom"}), "custom"),
        ] {
            let mut ask = json!({"id":"ask-a","kind":"build"});
            plan(&mut ask, "build", &body);
            assert_eq!(ask["expected"], expected, "{body}");
        }
        // A direct test is a custom run, whatever purpose it names.
        for purpose in ["nightly", "ready"] {
            let mut ask = json!({"id":"ask-a","kind":"test"});
            plan(&mut ask, "test", &json!({"purpose":purpose,"build":"b"}));
            assert_eq!(
                (&ask["expected"], &ask["of_build"]),
                (&json!("custom"), &json!("b"))
            );
        }
        // A successful build that awaits tests keeps the wait; a failure ends any.
        for expected in ["build", "custom", "release"] {
            let ask = row("build", expected);
            assert_eq!(
                built(&ask, &pass("build")),
                expected == "build",
                "{expected}"
            );
            let mut failed = pass("build");
            failed["status"] = json!("fail");
            assert!(built(&ask, &failed), "{expected}");
            failed["status"] = json!("not-run");
            assert!(!built(&ask, &failed), "{expected}");
        }
        // Each requested OS and CPU, and the head.
        let ask = row("build", "release");
        assert!(tested(&ask, &pass("release")));
        for (key, value) in [
            ("platform", json!("macos")),
            ("arch", json!("arm64")),
            ("head", json!("2222222222222222222222222222222222222222")),
            ("kind", json!("custom")),
        ] {
            let mut body = pass("release");
            body[key] = value;
            assert!(!tested(&ask, &body), "{key}");
        }
        let mut body = pass("release");
        body["tests"]["failed"] = json!(1);
        assert!(!tested(&ask, &body));
    }

    #[test]
    fn a_record_of_another_request_is_not_what_the_row_asked() {
        let body = json!({"id":"b-1","repo":"demo","issue":12,"head":H1,"purpose":"ready",
            "unit":"demo","host":"build-a","test":{"release":true}});
        let task = json!({"repo":"demo","issue":12});
        let mut sent = json!({"id":"ask-a","kind":"build","ref":"b-1","task":task});
        plan(&mut sent, "build", &body);
        assert!(as_asked(&sent, &body));
        assert!(public(&sent).get("unit").is_none() && public(&sent).get("host").is_none());
        // A row from before states no scope: until the request is taken its draft does.
        let older = json!({"id":"ask-a","kind":"build","ref":"b-1"});
        let mut draft = older.clone();
        draft["request"] = json!({"body":body});
        assert!(as_asked(&older, &body) && as_asked(&draft, &body));
        for (key, value) in [
            ("repo", json!("other")),
            ("issue", json!(13)),
            ("issue", Value::Null),
            ("unit", json!("other")),
            ("purpose", json!("iterate")),
            ("host", json!("build-b")),
            ("host", Value::Null),
            ("head", json!("2222222222222222222222222222222222222222")),
        ] {
            let mut other = body.clone();
            other[key] = value;
            assert!(!as_asked(&sent, &other), "{key}");
            assert!(!as_asked(&draft, &other), "{key}");
        }
        let ask = json!({"id":"ask-t","kind":"test","expected":"custom","of_build":"b-1",
            "task":task});
        assert!(as_asked(&ask, &json!({"repo":"demo","build":"b-1"})));
        assert!(!as_asked(&ask, &json!({"repo":"demo","build":"b-2"})));
        assert!(!as_asked(&ask, &json!({"repo":"other","build":"b-1"})));
    }

    #[test]
    fn a_helpers_report_matches_the_event_that_asked() {
        let ask = json!({"id":"ask-a","kind":"debug","ref":"b-1","ref_kind":"build"});
        let takes = |role: &str, body: Value| {
            let env = json!({"id":"n-1","kind":"note.report","v":1,"time":"20261218T000000Z",
                "sender":"bridge.host-a","role":role,"to":"desk"});
            let bytes = serde_json::to_vec(&json!({"env":env,"body":body})).unwrap();
            let msg = Message::decode(&bytes, kit::Place::new("notes", 1)).unwrap();
            helper(&ask, &msg)
        };
        let good = json!({"of":"debug","ask":"ask-a","build":"b-1"});
        assert!(takes("debugger", good.clone()));
        assert!(!takes("test-writer", good));
        for body in [
            json!({"of":"tests","ask":"ask-a","build":"b-1"}),
            json!({"of":"debug","ask":"ask-b","build":"b-1"}),
            json!({"of":"debug","ask":"ask-a","build":"b-2"}),
            json!({"of":"debug","ask":"ask-a","run":"b-1"}),
        ] {
            assert!(!takes("debugger", body));
        }
        // A test writer's report states its build and no run beside it.
        let ask = json!({"id":"ask-a","kind":"tests","ref":"b-1","ref_kind":"build"});
        let takes = |body: Value| {
            let env = json!({"id":"n-1","kind":"note.report","v":1,"time":"20261218T000000Z",
                "sender":"bridge.host-a","role":"test-writer","to":"desk"});
            let bytes = serde_json::to_vec(&json!({"env":env,"body":body})).unwrap();
            let msg = Message::decode(&bytes, kit::Place::new("notes", 1)).unwrap();
            helper(&ask, &msg)
        };
        assert!(takes(json!({"of":"tests","ask":"ask-a","build":"b-1"})));
        assert!(!takes(
            json!({"of":"tests","ask":"ask-a","build":"b-1","run":"r-1"})
        ));
    }

    /// The refusal is the coordinator's alone, of the one ask, and no helper's.
    #[test]
    fn only_the_coordinators_own_word_refuses_an_ask() {
        let seat = json!({"kind":"worker","role":"impl","repo":"demo","issue":12});
        let value = json!({"seat":seat});
        let env = json!({"id":"n-1","kind":"note.report","v":3,"time":"20261218T000000Z",
            "sender":"coordinator","about":{"ask":"ask-a"},"to_parts":seat});
        let takes = |kind: &str, env: &Value, body: Value| {
            let ask = json!({"id":"ask-a","kind":kind,"ref":"b-1","ref_kind":"build"});
            let bytes = serde_json::to_vec(&json!({"env":env,"body":body})).unwrap();
            let msg = Message::decode(&bytes, kit::Place::new("notes", 1)).unwrap();
            candidate(&Senders::default(), &value, &ask, &msg)
        };
        for kind in ["debug", "tests"] {
            let body = json!({"of":kind,"ask":"ask-a","build":"b-1","text":"None starts."});
            assert!(takes(kind, &env, body.clone()), "{kind}");
            for (key, other) in [
                ("sender", json!("bridge.host-a")),
                ("sender", json!("builder")),
                ("role", json!("debugger")),
                ("v", json!(1)),
                ("v", json!(2)),
                ("v", json!(4)),
            ] {
                let mut env = env.clone();
                env[key] = other;
                assert!(!takes(kind, &env, body.clone()), "{kind} {key}");
            }
            for (key, other) in [("of", "review"), ("ask", "ask-b")] {
                let mut body = body.clone();
                body[key] = json!(other);
                assert!(!takes(kind, &env, body), "{kind} {key}");
            }
        }
        let body = json!({"of":"debug","ask":"ask-a","text":"None starts."});
        assert!(!takes("build", &env, body));
    }

    /// The word that no report comes ends the wait only where the work that it states,
    /// if any, is the one that was asked about. An older row has that in its event.
    #[tokio::test(start_paused = true)]
    async fn a_word_on_other_work_ends_no_wait() {
        const WORK: &str = "20261218-170500-9c2e41";
        const OTHER: &str = "20261218-170500-aa0000";
        let rig = Rig::new();
        let about = || serde_json::from_value(json!({"repo":"demo","issue":12})).unwrap();
        for (id, body) in [
            (
                "ask-build",
                json!({"ask":"debug","build":WORK,"text":"Look"}),
            ),
            ("ask-run", json!({"ask":"debug","run":WORK,"text":"Look"})),
            (
                "ask-tests",
                json!({"ask":"tests","build":WORK,"text":"Write"}),
            ),
        ] {
            let event = Draft::new("evt.roles.asked", body)
                .id(id)
                .from_seat("desk", "designer")
                .about(about());
            rig.bus.hub.publish(event).await.unwrap();
        }
        // Whether the word ends the wait, and the work of the match.
        let ends = async |v: u32, ask: &Value, work: Value| {
            let sender = if v == 2 { "bridge.two" } else { "coordinator" };
            let mut body = json!({"of":ask["kind"],"ask":ask["id"],"text":"None comes."});
            if v == 2 {
                body["waited_s"] = json!(3600);
            }
            let stated = work.as_object().unwrap().clone();
            body.as_object_mut().unwrap().extend(stated);
            let env = json!({"id":"n-1","kind":"note.report","v":v,
                "time":"20261218T000000Z","sender":sender,"to":"desk",
                "about":{"repo":"demo","issue":12,"ask":ask["id"]}});
            let bytes = serde_json::to_vec(&json!({"env":env,"body":body})).unwrap();
            let msg = Message::decode(&bytes, kit::Place::new("notes", 1)).unwrap();
            let value = changed(&desk(), |d| d["asks"] = json!([ask]));
            let found = admit(&rig.bus, (OF, &value), None, &msg).await.unwrap();
            // What ends no wait is held, and starts no turn.
            found.map(|found| found.expect("a match").ask)
        };
        for v in [2, 3] {
            for (id, kind, field, wrong) in [
                ("ask-build", "debug", "build", "run"),
                ("ask-run", "debug", "run", "build"),
                ("ask-tests", "tests", "build", "run"),
            ] {
                let old = json!({"id":id,"kind":kind});
                let mut untyped = old.clone();
                untyped["ref"] = json!(WORK);
                let mut whole = untyped.clone();
                whole["ref_kind"] = json!(field);
                for ask in [&old, &untyped, &whole] {
                    let case = format!("v{v} {ask}");
                    let found = ends(v, ask, json!({field:WORK})).await.expect(&case);
                    assert_eq!(found["ref"], WORK, "{case}");
                    assert_eq!(found["ref_kind"], field, "{case}");
                    assert!(ends(v, ask, json!({})).await.is_some(), "{case}");
                    for bad in [
                        json!({field:OTHER}),
                        json!({wrong:WORK}),
                        json!({field:WORK,wrong:WORK}),
                    ] {
                        let found = ends(v, ask, bad.clone()).await;
                        assert!(found.is_none(), "{case} {bad}");
                    }
                }
            }
            // The hub has no event of this one: only a word that states no work ends it.
            let lost = json!({"id":"ask-lost","kind":"debug"});
            assert!(ends(v, &lost, json!({"build":WORK})).await.is_none());
            assert!(ends(v, &lost, json!({})).await.is_some());
        }
    }

    /// A dot in a configured identity is not the one before a host.
    #[test]
    fn a_host_is_the_suffix_after_the_configured_identity() {
        for per_host in [false, true] {
            let text =
                format!("unit = \"builder\"\nidentity = \"farm.builder\"\nper_host = {per_host}\n");
            let files = [
                (
                    "common".to_owned(),
                    "operator = \"operator\"\nstream = []\n".to_owned(),
                ),
                ("builder".to_owned(), text),
            ];
            let by = Senders::of(Layout::from_files(&files).unwrap());
            if per_host {
                assert_eq!(by.host("builder", "farm.builder.a"), Some(Some("a")));
                assert_eq!(by.host("builder", "farm.builder"), None);
            } else {
                assert_eq!(by.host("builder", "farm.builder"), Some(None));
                assert_eq!(by.host("builder", "farm.builder.a"), None);
            }
        }
    }

    #[test]
    fn a_frozen_plan_is_the_one_asked_and_built() {
        let event = json!({"purpose":"iterate","unit":"demo","steps":["unit"],"times":2});
        let request = json!({"purpose":"iterate","test":{"steps":["unit"],"times":2}});
        let build = json!({"purpose":"iterate","unit":"demo",
            "test":{"steps":["unit"],"times":2}});
        assert!(frozen(&event, &request, &build));
        for (key, value) in [
            ("steps", json!(["lint"])),
            ("times", json!(1)),
            ("purpose", json!("custom")),
            ("unit", json!("other")),
        ] {
            let mut other = event.clone();
            other[key] = value;
            assert!(!frozen(&other, &request, &build), "{key}");
        }
        // The build's plan and the request's each have to agree.
        for key in ["steps", "times"] {
            let mut built = build.clone();
            built["test"][key] = json!(null);
            assert!(!frozen(&event, &request, &built), "{key}");
            let mut asked = request.clone();
            asked["test"][key] = json!(null);
            assert!(!frozen(&event, &asked, &build), "{key}");
        }
    }

    /// A record that cannot be read proves nothing, and fails no admission: the
    /// reply waits. So does a note of another version than the bridge reads.
    #[tokio::test(start_paused = true)]
    async fn a_reply_that_cannot_be_checked_waits() {
        let contracts = std::path::PathBuf::from("../../contracts");
        let p = kit::testing::player::Player::new(std::slice::from_ref(&contracts)).unwrap();
        let hub = p.connect("bridge.one");
        let memory = p.hub.clone();
        let bus = Bus {
            hub,
            contracts: Arc::new(Mutex::new(p.contracts)),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
        // The bridge reads none of the builder's records.
        memory.reads("bridge", &["evt.roles.>".to_owned()]);
        let value = json!({"seat":{"kind":"control","name":"desk"},
            "asks":[{"id":"ask-a","kind":"build","ref":"20261217-000000-aaaaaa"}]});
        let note = |v: u32| {
            let env = json!({"id":"n-1","kind":"note.build","v":v,"time":"20261218T000000Z",
                "sender":"builder","to":"desk","about":{"ask":"ask-a"}});
            let body = json!({"v":1,"id":"20261217-000000-aaaaaa","repo":"demo","head":H1,
                "host":"build-a","platform":"linux","executor":"local","status":"pass",
                "steps":[],"started_at":"20261217T000000Z","log_dir":""});
            let bytes = serde_json::to_vec(&json!({"env":env,"body":body})).unwrap();
            Message::decode(&bytes, kit::Place::new("notes", 1)).unwrap()
        };
        for v in [1, 3] {
            let msg = note(v);
            let of = ("doc.bridge.seat.control.desk", &value);
            let found = admit(&bus, of, None, &msg).await.unwrap();
            assert!(found.is_none(), "{v}");
        }
        assert!(!memory.refused_reads().is_empty());
    }

    pub const FIRST: &str = "20261217-000000-aaaaaa";
    pub const LATER: &str = "20261217-010000-bbbbbb";
    pub const STRAY: &str = "20261217-020000-cccccc";
    const OF: &str = "doc.bridge.seat.control.desk";

    /// Write a record under `of` on the connection of the unit that has it.
    pub async fn upsert(hub: &dyn Hub, of: &str, record: &Value) {
        let name = format!("{of}{}", record["id"].as_str().unwrap());
        let old = hub.doc_get(&name).await.unwrap().map(|doc| doc.revision);
        let put = match old {
            Some(old) => hub.doc_update(&name, record.clone(), old).await,
            None => hub.doc_create(&name, record.clone()).await,
        };
        put.unwrap();
    }

    /// A bridge with the hub of the builder's and the tester's records.
    struct Rig {
        bus: Bus,
        builder: Arc<dyn Hub>,
        tester: Arc<dyn Hub>,
        memory: kit::hub::memory::MemoryHub,
        clock: kit::ScriptedClock,
    }

    impl Rig {
        fn new() -> Self {
            let contracts = std::path::PathBuf::from("../../contracts");
            let p = kit::testing::player::Player::new(&[contracts]).unwrap();
            let (builder, tester) = (p.identity("builder"), p.identity("tester"));
            Self {
                builder: p.connect(&builder),
                tester: p.connect(&tester),
                memory: p.hub.clone(),
                clock: p.clock.clone(),
                bus: Bus {
                    hub: p.connect("bridge.one"),
                    contracts: Arc::new(Mutex::new(p.contracts)),
                    publications: Default::default(),
                    bound: Default::default(),
                    senders: Default::default(),
                    link: None,
                },
            }
        }

        async fn put(&self, of: &str, record: &Value) {
            let hub = if of == RUNS {
                &self.tester
            } else {
                &self.builder
            };
            upsert(&**hub, of, record).await;
        }

        /// The work that the reply is proven to be of.
        async fn proves(&self, ask: &Value, msg: &Message) -> Option<Value> {
            let found = prove(&self.bus, &desk(), ask, msg).await.unwrap();
            found.map(|row| row["ref"].clone())
        }
    }

    fn desk() -> Value {
        json!({"seat":{"kind":"control","name":"desk"}})
    }

    pub fn changed(value: &Value, change: impl FnOnce(&mut Value)) -> Value {
        let mut next = value.clone();
        change(&mut next);
        next
    }

    fn request(kind: &str, v: u32, body: Value) -> Value {
        json!({"request":{"env":{"id":"ask-a","kind":kind,"v":v,"time":"20261217T000000Z",
            "sender":"bridge.one","about":{"repo":"demo","issue":12},"role":"designer",
            "seat":"desk","reply":"_INBOX.bridge.one.ask","until":"20261217T000500Z"},
            "body":body}})
    }

    /// The builder's record of the seat's build `id`, a pass.
    fn build(id: &str, purpose: &str) -> Value {
        let body = json!({"id":FIRST,"repo":"demo","issue":12,"head":H1,"purpose":purpose,
            "unit":"demo"});
        json!({"v":1,"id":id,"repo":"demo","head":H1,"host":"build-a","platform":"linux",
            "arch":"x86_64","executor":"local","status":"pass",
            "steps":[{"name":"compile","status":"pass"}],"started_at":"20261217T000000Z",
            "log_dir":"","purpose":purpose,"unit":"demo","notify":"desk",
            "asked":request("req.builder.run", 2, body)})
    }

    /// The tester's record of the run `id` of the build FIRST, a pass.
    fn run(id: &str, kind: &str, purpose: &str, asked: Value) -> Value {
        json!({"v":1,"id":id,"repo":"demo","head":H1,"host":"tester-a","platform":"linux",
            "arch":"x86_64","executor":"local","status":"pass",
            "steps":[{"name":"unit","status":"pass","exit":0}],
            "tests":{"passed":1,"failed":0,"skipped":0},"started_at":"20261217T000000Z",
            "log_dir":"","build":FIRST,"kind":kind,"purpose":purpose,"builder":"build-a",
            "unit":"demo","notify":"desk","asked":asked})
    }

    /// A run that the seat asked for itself, by the id `first`.
    fn direct(id: &str, first: &str) -> Value {
        let body = json!({"id":first,"repo":"demo","kind":"custom","build":FIRST,
            "steps":["unit"]});
        run(id, "custom", "iterate", request("req.tester.run", 1, body))
    }

    /// The release tests `id` of the seat's Ready build.
    pub fn release(id: &str) -> Value {
        let event = json!({"kind":"evt.builder.built","id":"built-1","build":FIRST,
            "purpose":"ready","unit":"demo","ask":"ask-a","worktree_trigger":"full",
            "notify":"desk"});
        run(id, "release", "ready", json!({"event":event}))
    }

    pub fn ready_build() -> Value {
        changed(&build(FIRST, "ready"), |b| {
            b["test"] = json!({"release":true});
            b["asked"]["request"]["body"]["test"] = json!({"release":true});
        })
    }

    fn topic() -> Value {
        json!({"kind":"topic","name":"desk","repo":"demo","issue":12})
    }

    /// `msg` with its envelope and its body as `change` makes them.
    fn sent(msg: &Message, change: impl FnOnce(&mut Value)) -> Message {
        let bytes = serde_json::to_vec(&changed(&msg.to_json(), change)).unwrap();
        Message::decode(&bytes, kit::Place::new("notes", 1)).unwrap()
    }

    /// The service's note of `record`, of the task `about`.
    fn told(record: &Value, about: Value) -> Message {
        let test = record.get("kind").is_some();
        let (kind, sender) = if test {
            ("note.test", "tester")
        } else {
            ("note.build", "builder")
        };
        let mut body = record.clone();
        for key in ["asked", "replaced", "retry_of"] {
            body.as_object_mut().unwrap().remove(key);
        }
        let env = json!({"id":"n-1","kind":kind,"v":1,"time":"20261218T000000Z",
            "sender":sender,"to":"desk","about":about});
        let bytes = serde_json::to_vec(&json!({"env":env,"body":body})).unwrap();
        Message::decode(&bytes, kit::Place::new("notes", 1)).unwrap()
    }

    fn about() -> Value {
        json!({"repo":"demo","issue":12,"ask":"ask-a"})
    }

    fn of(record: &Value) -> Message {
        told(
            record,
            changed(&about(), |a| a["head"] = record["head"].clone()),
        )
    }

    struct WorkerAdmission<'a> {
        bus: &'a Bus,
        doc: Document,
        rules: u64,
    }

    impl<'a> WorkerAdmission<'a> {
        async fn new(rig: &Rig, bus: &'a Bus, name: &str) -> Self {
            let rules = rig
                .memory
                .connect("rules")
                .doc_create(RULES, json!({}))
                .await
                .unwrap()
                .0;
            let doc = Arc::new(tokio::sync::Mutex::new(Record::unknown(name)));
            Self { bus, doc, rules }
        }

        async fn begin(&self, msg: &Message, flow: Option<&Value>) -> (work::Begun, Job) {
            let id = "20261218T000000Z-one-impl-demo-12-1-2";
            let mut job = Job {
                id: id.into(),
                turn: json!({"id":id,"binding":1,"started_at":"20261218T000000Z",
                    "notes":[msg.env.id],"end_id":"end-result"}),
                request: json!({"notes":[{"note":msg.to_json()}]}),
                delivered: false,
                ready: false,
                read: None,
                tree: None,
                undo: Default::default(),
            };
            if let Some(flow) = flow {
                job.turn["flow"] = flow.clone();
                job.request["flow"] = flow.clone();
            }
            let begun = work::begin(
                self.bus,
                &self.doc,
                &mut job,
                Some(msg),
                self.rules,
                None,
                &Default::default(),
            )
            .await
            .unwrap();
            (begun, job)
        }
    }

    async fn worker_handoff(prefix: &str, kind: &str, unit: &str, mut result: Value) {
        let rig = Rig::new();
        if prefix == RUNS {
            rig.put(BUILDS, &build(FIRST, "iterate")).await;
        }
        let name = "worker.impl.demo.12";
        let key = seat::document(name);
        let worker = json!({"kind":"worker","role":"impl","repo":"demo","issue":12});
        let id = result["id"].clone();
        let ask = json!({"id":"ask-a","kind":kind,"ref":id});
        let card = json!({"seat":worker,"repo":"demo","issue":12,"asks":[ask],
            "bindings":[{"number":1,"host":"one","account":"login","model":"model-a"}]});
        rig.bus.hub.doc_create(&key, card.clone()).await.unwrap();

        result.as_object_mut().unwrap().remove("notify");
        result["notify_parts"] = worker.clone();
        let request = &mut result["asked"]["request"]["env"];
        request.as_object_mut().unwrap().remove("seat");
        request["seat_parts"] = worker.clone();
        request["role"] = json!("implementor");
        let note = |record: &Value, note_id: &str| {
            sent(&of(record), |m| {
                m["env"]["id"] = json!(note_id);
                m["env"]["sender"] = json!(format!("{unit}.{}", record["host"].as_str().unwrap()));
                m["env"].as_object_mut().unwrap().remove("to");
                m["env"]["to_parts"] = worker.clone();
            })
        };
        let late = note(&result, "late-result");
        let running = changed(&result, |r| {
            r["status"] = json!("running");
            r["steps"] = json!([]);
        });
        rig.put(prefix, &running).await;
        // The service transfers the same record, preserving its original request and work ID.
        let moved = changed(&running, |r| r["host"] = json!("new-host"));
        rig.put(prefix, &moved).await;
        result["host"] = moved["host"].clone();
        rig.put(prefix, &result).await;
        let current = note(&result, "current-result");

        // Restart with an empty seat record and empty bridge indexes on the same hub.
        let bus = Bus {
            bound: Default::default(),
            publications: Default::default(),
            senders: layout(true),
            ..rig.bus.clone()
        };
        let admission = WorkerAdmission::new(&rig, &bus, name).await;
        let begin = async |msg: &Message| admission.begin(msg, None).await;
        assert!(matches!(begin(&late).await.0, work::Begun::Not));
        assert_eq!(bus.hub.doc_get(&key).await.unwrap().unwrap().value, card);
        assert!(
            bus.hub
                .doc_get(&dispatch::note_key(&late.env.id))
                .await
                .unwrap()
                .is_none()
        );

        // Keep the control record locked through both admission proofs.
        // The refresh must still advance its lease before the note claim.
        let (begun, job) = if prefix == RUNS {
            use kit::Clock;
            let control = seat::document("desk");
            let value = desk();
            let at = bus.hub.doc_create(&control, value.clone()).await.unwrap();
            let doc = bus.bound.open("desk");
            {
                let mut r = doc.lock().await;
                r.revision = Some(at);
                r.value = value;
            }
            let guard = bound::Admission::with_control(doc.clone());
            let leases = bound::Leases::new(
                rig.clock.now() + tuning::beat(),
                rig.clock.now() + tuning::beat() + tuning::beat(),
            );
            let renew = [("desk".to_string(), doc)];
            let gates: Vec<_> = (0..4)
                .map(|_| rig.memory.gate(&format!("get:{RUNS}{LATER}")))
                .collect();
            let held = guard.hold(&bus).await.unwrap();
            let pass = guard.during(&bus, &leases, &renew, begin(&current));
            tokio::pin!(pass);
            for gate in gates {
                tokio::select! {
                    ()=gate.reached()=>{rig.clock.advance(tuning::beat());gate.open();}
                    _=&mut pass=>panic!("missed proof read"),
                }
            }
            let result = pass.await.unwrap();
            assert!(leases.expiry() > rig.clock.now());
            drop(held);
            assert!(bus.hub.doc_get(&control).await.unwrap().unwrap().revision > at);
            result
        } else {
            begin(&current).await
        };
        assert!(matches!(begun, work::Begun::Started));
        let admitted = bus.hub.doc_get(&key).await.unwrap().unwrap();
        assert!(outstanding(&admitted.value).as_array().unwrap().is_empty());
        assert_eq!(admitted.value["turn"]["answers"], json!(["ask-a"]));
        let matched = &job.request["notes"][0]["matched"];
        assert_eq!(matched["id"], "ask-a");
        assert_eq!(matched["ref"], id);
        assert_eq!(matched["result"]["build"]["steps"][0]["name"], "compile");
        if kind == "test" {
            assert_eq!(matched["result"]["test"]["steps"][0]["name"], "unit");
        } else {
            assert!(matched["result"].get("test").is_none());
        }
        assert_eq!(
            &admitted.value["turn"]["matched"]["current-result"],
            matched
        );

        // Simulate the seat after the turn ends, keeping the note's durable end.
        let mut idle = admitted.value;
        idle.as_object_mut().unwrap().remove("turn");
        let rev = bus
            .hub
            .doc_update(&key, idle.clone(), admitted.revision)
            .await
            .unwrap();
        assert!(matches!(begin(&current).await.0, work::Begun::Over));
        let newer = changed(&ask, |a| a["id"] = json!("ask-b"));
        idle["asks"] = json!([newer]);
        bus.hub.doc_update(&key, idle.clone(), rev).await.unwrap();
        assert!(matches!(begin(&current).await.0, work::Begun::Unproven));
        assert_eq!(bus.hub.doc_get(&key).await.unwrap().unwrap().value, idle);
    }

    #[tokio::test(start_paused = true)]
    async fn the_original_build_wait_accepts_the_current_host_after_handoff() {
        worker_handoff(BUILDS, "build", "builder", build(FIRST, "iterate")).await;
    }

    #[tokio::test(start_paused = true)]
    async fn the_original_test_wait_accepts_the_current_host_after_handoff() {
        worker_handoff(RUNS, "test", "tester", direct(LATER, LATER)).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_ready_release_uses_the_originating_flow_in_its_request_and_saved_turn() {
        let rule = json!({"id":"demo","rev":17,"needs":["tested-alone"]});
        for (snapshot, current, expected) in [
            (Some(&rule), None, Some(&rule)),
            (Some(&Value::Null), Some(&rule), None),
            (None, Some(&rule), None),
        ] {
            let rig = Rig::new();
            let name = "worker.impl.demo.12";
            let key = seat::document(name);
            let worker = json!({"kind":"worker","role":"impl","repo":"demo","issue":12});
            let target = |record: &mut Value| {
                record.as_object_mut().unwrap().remove("notify");
                record["notify_parts"] = worker.clone();
            };
            let mut build = ready_build();
            target(&mut build);
            let request = &mut build["asked"]["request"]["env"];
            request.as_object_mut().unwrap().remove("seat");
            request["seat_parts"] = worker.clone();
            request["role"] = json!("implementor");
            rig.put(BUILDS, &build).await;
            let mut run = release(LATER);
            target(&mut run);
            target(&mut run["asked"]["event"]);
            rig.put(RUNS, &run).await;
            let msg = sent(&of(&run), |m| {
                m["env"].as_object_mut().unwrap().remove("to");
                m["env"]["to_parts"] = worker.clone();
            });
            let mut ask = json!({"id":"ask-a","kind":"build","ref":FIRST,"purpose":"ready",
                "expected":"release","head":H1,"role":"implementor"});
            if let Some(snapshot) = snapshot {
                ask["ready_flow"] = snapshot.clone();
            }
            let card = json!({"seat":worker,"repo":"demo","issue":12,"asks":[ask],
                "bindings":[{"number":1,"host":"one","account":"login","model":"model-a"}]});
            let bus = &rig.bus;
            bus.hub.doc_create(&key, card.clone()).await.unwrap();
            let admission = WorkerAdmission::new(&rig, bus, name).await;
            // The bridge stops before the command runs, and its hub goes at any write of what
            // follows: the wait and its pass are as before (hgl-ai#7576).
            let of_note = dispatch::note_key(&msg.env.id);
            let note = async || bus.hub.doc_get(&of_note).await.unwrap().unwrap().value;
            for (cut, writes) in [(&key, 0), (&of_note, 0), (&key, 1)] {
                let (begun, job) = admission.begin(&msg, current).await;
                assert!(matches!(begun, work::Begun::Started));
                let id = (job.id.as_str(), job.id.as_str());
                let out = TurnOut::unstarted(job.undo);
                rig.memory.cut(cut, writes);
                let finish = async || work::finish(bus, &admission.doc, id, &out, false).await;
                assert!(finish().await.is_err(), "{cut} {writes}");
                // The worker waits again before the note is open.
                let left = bus.hub.doc_get(&key).await.unwrap().unwrap().value;
                let open = note().await.get("end").is_none();
                assert_eq!(open, writes == 1, "{cut} {writes}");
                assert_eq!(left["asks"] == card["asks"], cut != &key || open);
                // The last one comes with the turn gone, as where only the answer was lost.
                for _ in 0..2 {
                    assert!(finish().await.unwrap(), "{cut} {writes}");
                    let left = bus.hub.doc_get(&key).await.unwrap().unwrap().value;
                    assert_eq!(left, card, "{cut} {writes}");
                    assert!(note().await.get("end").is_none(), "{cut} {writes}");
                }
            }
            // The open note is moved before the last write, which ends the wait: it stays so.
            let (_, job) = admission.begin(&msg, current).await;
            let id = (job.id.as_str(), job.id.as_str());
            let out = TurnOut::unstarted(job.undo);
            rig.memory.cut(&key, 1);
            let finish = async || work::finish(bus, &admission.doc, id, &out, false).await;
            assert!(finish().await.is_err());
            let live = bus.hub.doc_get(&key).await.unwrap().unwrap();
            let moved = changed(&live.value, |v| v["asks"] = json!([]));
            bus.hub
                .doc_update(&key, moved, live.revision)
                .await
                .unwrap();
            assert!(finish().await.unwrap());
            let live = bus.hub.doc_get(&key).await.unwrap().unwrap();
            assert_eq!(live.value, changed(&card, |v| v["asks"] = json!([])));
            let again = bus.hub.doc_update(&key, card.clone(), live.revision).await;
            again.unwrap();

            // The next bridge finds it decided, and goes on with it.
            let (_, job) = admission.begin(&msg, current).await;
            let mut doc = Record::unknown(name);
            seat::read(bus, &mut doc).await.unwrap();
            let decided = give_back::decide(bus, &mut doc, &job.id, &job.undo).await;
            assert!(decided.unwrap());
            work::recover(bus, &admission.doc, &json!({}))
                .await
                .unwrap();
            let left = bus.hub.doc_get(&key).await.unwrap().unwrap().value;
            assert_eq!(left, card);
            let kinds = rig.memory.stored().into_iter();
            let mut kinds = kinds.map(|stored| stored.subject);
            assert!(kinds.all(|kind| kind != "evt.bridge.turn"));

            // A bind takes the turn first: its note is over, and nothing waits for it again.
            let (_, job) = admission.begin(&msg, current).await;
            let id = (job.id.as_str(), job.id.as_str());
            let live = bus.hub.doc_get(&key).await.unwrap().unwrap();
            let taken = changed(&live.value, |v| {
                v.as_object_mut().unwrap().remove("turn");
            });
            let at = bus.hub.doc_update(&key, taken.clone(), live.revision).await;
            let out = TurnOut::unstarted(job.undo);
            let back = work::finish(bus, &admission.doc, id, &out, false).await;
            assert!(!back.unwrap());
            assert_eq!(bus.hub.doc_get(&key).await.unwrap().unwrap().value, taken);
            assert_eq!(note().await["end"]["turn"], id.0);
            bus.hub.doc_update(&key, card, at.unwrap()).await.unwrap();
            let live = bus.hub.doc_get(&of_note).await.unwrap().unwrap();
            let open = changed(&live.value, |v| {
                v.as_object_mut().unwrap().remove("end");
            });
            bus.hub
                .doc_update(&of_note, open, live.revision)
                .await
                .unwrap();

            let (begun, job) = admission.begin(&msg, current).await;
            assert!(matches!(begun, work::Begun::Started));
            let saved = bus.hub.doc_get(&key).await.unwrap().unwrap().value;
            assert_eq!(saved["turn"].get("flow"), expected);
            assert_eq!(job.turn.get("flow"), expected);
            assert_eq!(job.request.get("flow"), expected);
            let matched = &job.request["notes"][0]["matched"];
            assert_eq!(matched["id"], "ask-a");
            assert!(matched.get("ready_flow").is_none());
        }
    }

    /// The tester's retry keeps the request, with the id of the first run in it. A wait
    /// that names the retry ends by it, but only where the first run gave no result.
    #[tokio::test(start_paused = true)]
    async fn a_wait_that_names_the_retry_ends_by_it() {
        let rig = Rig::new();
        rig.put(BUILDS, &build(FIRST, "iterate")).await;
        let first = "20261217-003000-dddddd";
        let stopped = changed(&direct(first, first), |r| r["status"] = json!("not-run"));
        rig.put(RUNS, &stopped).await;
        let retry = changed(&direct(LATER, first), |r| r["retry_of"] = json!(first));
        rig.put(RUNS, &retry).await;
        let ask = |work: &str| json!({"id":"ask-a","kind":"test","ref":work});
        for work in [first, LATER] {
            let found = rig.proves(&ask(work), &of(&retry)).await;
            assert_eq!(found, Some(json!(LATER)), "{work}");
        }
        // A second retry with a result leaves neither current.
        let twin = changed(&retry, |r| r["id"] = json!(STRAY));
        rig.put(RUNS, &twin).await;
        for (work, run) in [(LATER, &retry), (LATER, &twin), (first, &retry)] {
            assert_eq!(rig.proves(&ask(work), &of(run)).await, None, "{work}");
        }
        let gone = changed(&twin, |r| r["status"] = json!("stopped"));
        rig.put(RUNS, &gone).await;
        assert!(rig.proves(&ask(LATER), &of(&retry)).await.is_some());
        // The first run has its own result, so nothing took over from it.
        rig.put(RUNS, &direct(first, first)).await;
        assert_eq!(rig.proves(&ask(LATER), &of(&retry)).await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn only_the_work_that_the_replacement_names_takes_over() {
        let rig = Rig::new();
        let ask = json!({"id":"ask-a","kind":"build","ref":FIRST});
        let old = changed(&build(FIRST, "iterate"), |b| {
            b["replaced"] = json!({"by":LATER,"override":"override-1"});
        });
        rig.put(BUILDS, &old).await;
        let stray = build(STRAY, "iterate");
        rig.put(BUILDS, &stray).await;
        assert_eq!(rig.proves(&ask, &of(&stray)).await, None, "not written");
        let next = |status: &str| {
            let status = json!(status);
            changed(&build(LATER, "iterate"), |b| b["status"] = status)
        };
        rig.put(BUILDS, &next("running")).await;
        assert_eq!(rig.proves(&ask, &of(&stray)).await, None, "under way");
        // The successor gave no result, so an attempt after it can.
        rig.put(BUILDS, &next("stopped")).await;
        assert_eq!(rig.proves(&ask, &of(&stray)).await, Some(json!(STRAY)));
        let stopped = changed(&stray, |b| b["status"] = json!("stopped"));
        rig.put(BUILDS, &stopped).await;
        rig.put(BUILDS, &next("pass")).await;
        assert_eq!(
            rig.proves(&ask, &of(&next("pass"))).await,
            Some(json!(LATER))
        );
    }

    /// The row of an older ask can lack its task. The request in the record has it.
    #[tokio::test(start_paused = true)]
    async fn a_reply_is_of_the_task_and_the_seat_of_the_request() {
        let rig = Rig::new();
        let ask = json!({"id":"ask-a","kind":"build","ref":FIRST});
        let good = build(FIRST, "iterate");
        rig.put(BUILDS, &good).await;
        for (about, taken) in [
            (about(), true),
            (json!({"ask":"ask-a"}), true),
            (json!({"repo":"demo","issue":13,"ask":"ask-a"}), false),
            (json!({"repo":"other","issue":12,"ask":"ask-a"}), false),
        ] {
            let found = rig.proves(&ask, &told(&good, about.clone())).await;
            assert_eq!(found.is_some(), taken, "{about}");
        }
        type Change = fn(&mut Value);
        let wrong: [(&str, Change); 5] = [
            ("kind", |r| r["env"]["kind"] = json!("req.tester.run")),
            ("sender", |r| r["env"]["sender"] = json!("lander")),
            ("role", |r| {
                r["env"].as_object_mut().unwrap().remove("role");
            }),
            ("notify", |r| r["body"]["notify"] = json!("other")),
            ("issue", |r| {
                r["env"]["about"].as_object_mut().unwrap().remove("issue");
            }),
        ];
        for (name, change) in wrong {
            let bad = changed(&good, |b| change(&mut b["asked"]["request"]));
            rig.put(BUILDS, &bad).await;
            assert_eq!(rig.proves(&ask, &of(&bad)).await, None, "{name}");
        }
    }

    #[test]
    fn a_workers_request_is_in_its_own_role_and_task() {
        let seat = json!({"kind":"worker","role":"impl","repo":"demo","issue":12});
        let value = json!({ "seat": seat });
        let ask = json!({"id":"ask-a","kind":"build","ref":FIRST});
        let good = changed(&build(FIRST, "iterate"), |b| {
            let env = b["asked"]["request"]["env"].as_object_mut().unwrap();
            env.remove("seat");
            env.insert("seat_parts".into(), seat.clone());
            env.insert("role".into(), json!("implementor"));
        });
        assert!(asked_by(&good, BUILDS, &value, &ask, None));
        assert!(!asked_by(&good, RUNS, &value, &ask, None));
        for (key, other) in [
            ("role", json!("reviewer")),
            ("about", json!({"repo":"demo","issue":13})),
        ] {
            let bad = changed(&good, |b| b["asked"]["request"]["env"][key] = other);
            assert!(!asked_by(&bad, BUILDS, &value, &ask, None), "{key}");
        }
    }

    /// The seat keeps what it asked for, so records that agree with each other on
    /// something else prove nothing.
    #[tokio::test(start_paused = true)]
    async fn the_artifacts_are_those_that_the_seat_asked_for() {
        let rig = Rig::new();
        let good = build(FIRST, "iterate");
        rig.put(BUILDS, &good).await;
        let mut ask = json!({"id":"ask-a","kind":"build","ref":FIRST,"expected":"build"});
        assert!(rig.proves(&ask, &of(&good)).await.is_some());
        ask["for"] = json!(LATER);
        assert_eq!(rig.proves(&ask, &of(&good)).await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_placed_ready_keeps_whole_pairs_through_admission_and_replay() {
        let rig = Rig::new();
        let mut made = ready_build();
        let body = &mut made["asked"]["request"]["body"];
        body["platform"] = json!("linux");
        body["arch"] = json!("x86_64");
        body["ready_alternatives"] = json!([{"platform":"macos","arch":"aarch64"}]);
        let mut ask = json!({"id":"ask-a","kind":"build","ref":FIRST});
        plan(&mut ask, "build", body);
        let mut good = release(LATER);
        good["host"] = made["host"].clone();
        let pair = |v: &mut Value| {
            v["platform"] = json!("macos");
            v["arch"] = json!("aarch64");
        };
        pair(&mut made);
        pair(&mut good);
        rig.put(BUILDS, &made).await;
        rig.put(RUNS, &good).await;
        assert!(rig.proves(&ask, &of(&good)).await.is_none());
        made["ready_placement"] = json!("room for both queues");
        rig.put(BUILDS, &made).await;
        let matched = prove(&rig.bus, &desk(), &ask, &of(&good))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(matched["platform"], "linux");
        assert_eq!(
            matched["ready_alternatives"],
            json!([{"platform":"macos","arch":"aarch64"}])
        );
        assert_eq!(rig.proves(&matched, &of(&good)).await, Some(json!(FIRST)));
        let mut changed_scope = ask.clone();
        changed_scope["ready_alternatives"]
            .as_array_mut()
            .unwrap()
            .push(json!({"platform":"linux","arch":"aarch64"}));
        assert!(rig.proves(&changed_scope, &of(&good)).await.is_none());
        let mixed = changed(&good, |r| r["platform"] = json!("linux"));
        assert!(!scope(&ask, &mixed));
        let mut pin = ask.clone();
        pin.as_object_mut().unwrap().remove("ready_alternatives");
        assert!(!scope(&pin, &good));
    }

    #[tokio::test(start_paused = true)]
    async fn a_placed_ready_rejects_an_indirect_pack_and_a_fenced_run_source() {
        for of_records in [BUILDS, RUNS] {
            let rig = Rig::new();
            let mut made = ready_build();
            made["ready_placement"] = "room".into();
            let mut good = release(LATER);
            good["host"] = "build-a".into();
            let ask = json!({"id":"ask-a","kind":"build","ref":FIRST,"purpose":"ready","expected":"release","head":H1});
            let row = if of_records == BUILDS {
                &mut made
            } else {
                &mut good
            };
            let mut source = row.clone();
            source["id"] = STRAY.into();
            if of_records == RUNS {
                source["asked"]["event"]["ask"] = "other".into();
            } else {
                source["asked"]["request"]["env"]["id"] = "other".into();
            }
            row["reused"] = json!({"from":STRAY,"host":"build-a","how":"pass"});
            rig.put(BUILDS, &made).await;
            rig.put(RUNS, &good).await;
            rig.put(of_records, &source).await;
            let msg = of(&good);
            assert!(rig.proves(&ask, &msg).await.is_some(), "{of_records}");
            if of_records == BUILDS {
                source["reused"] =
                    json!({"from":"20261217-030000-dddddd","host":"other","how":"pass"});
            } else {
                source["ready_rebuild"] = true.into();
                source["status"] = "not-run".into();
                source.as_object_mut().unwrap().remove("tests");
            }
            rig.put(of_records, &source).await;
            assert!(rig.proves(&ask, &msg).await.is_none(), "{of_records}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_placed_ready_fences_other_retries_before_a_replacement_exists() {
        let rig = Rig::new();
        let mut made = ready_build();
        made["ready_placement"] = "room".into();
        rig.put(BUILDS, &made).await;
        let ask = json!({"id":"ask-a","kind":"build","ref":FIRST,"purpose":"ready","expected":"release","head":H1});
        let mut a = release(LATER);
        a["host"] = "build-a".into();
        a["status"] = "not-run".into();
        a["steps"] = json!([]);
        a.as_object_mut().unwrap().remove("tests");
        rig.put(RUNS, &a).await;
        let mut c = release(STRAY);
        c["host"] = "build-a".into();
        c["retry_of"] = LATER.into();
        rig.put(RUNS, &c).await;
        let msg = of(&c);
        let matched = prove(&rig.bus, &desk(), &ask, &msg).await.unwrap().unwrap();
        let mut b = a;
        b["id"] = "20261217-030000-dddddd".into();
        b["retry_of"] = LATER.into();
        b["ready_rebuild"] = true.into();
        rig.put(RUNS, &b).await;
        for wait in [ask, matched] {
            assert!(rig.proves(&wait, &msg).await.is_none());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_placed_ready_checks_the_actual_pair_even_with_the_switch_off() {
        let rig = Rig::new();
        let mut made = ready_build();
        let b = &mut made["asked"]["request"]["body"];
        b["platform"] = "linux".into();
        b["arch"] = "x86_64".into();
        b["ready_alternatives"] = json!([{"platform":"linux","arch":"aarch64"}]);
        let mut ask = json!({"id":"ask-a","kind":"build","ref":FIRST});
        plan(&mut ask, "build", b);
        rig.put(BUILDS, &made).await;
        let mut good = release(LATER);
        rig.put(RUNS, &good).await;
        assert!(rig.proves(&ask, &of(&good)).await.is_some());
        let mut missing = good.clone();
        missing.as_object_mut().unwrap().remove("arch");
        rig.put(RUNS, &missing).await;
        good["arch"] = "aarch64".into();
        assert!(rig.proves(&ask, &of(&good)).await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_placed_ready_only_follows_a_verified_rebuild_after_tester_loss() {
        let rig = Rig::new();
        let mut made = ready_build();
        made["ready_placement"] = json!("build and test here");
        let rule = json!({"id":"demo","rev":17,"needs":["tested-alone"]});
        let ask = json!({"id":"ask-a","kind":"build","ref":FIRST,"purpose":"ready",
            "expected":"release","head":H1,"ready_flow":rule});
        let mut old = release(LATER);
        old["host"] = made["host"].clone();
        let late = of(&old);
        old["status"] = json!("not-run");
        old["ready_rebuild"] = json!(true);
        old["steps"] = json!([]);
        old.as_object_mut().unwrap().remove("tests");
        rig.put(BUILDS, &made).await;
        rig.put(RUNS, &old).await;
        assert!(!over_without_result(&rig.bus, &desk(), &ask).await.unwrap());
        let mut next = made.clone();
        next["id"] = json!(STRAY);
        next["host"] = json!("build-b");
        next["replaces"] = json!(FIRST);
        made["replaced"] = json!({"by":STRAY,"ready_run":LATER});
        rig.put(BUILDS, &made).await;
        let mut result = release("20261217-030000-dddddd");
        result["host"] = next["host"].clone();
        result["builder"] = next["host"].clone();
        result["build"] = json!(STRAY);
        result["asked"]["event"]["build"] = json!(STRAY);
        result["asked"]["event"]["id"] = json!("built-again");
        rig.put(RUNS, &result).await;
        let msg = of(&result);
        assert!(rig.proves(&ask, &msg).await.is_none());
        rig.put(BUILDS, &next).await;
        let matched = prove(&rig.bus, &desk(), &ask, &msg).await.unwrap().unwrap();
        assert_eq!(matched["ref"], STRAY);
        assert_eq!(matched["ready_flow"], rule);
        assert!(rig.proves(&ask, &late).await.is_none());
        let advanced = changed(&ask, |a| a["ref"] = json!(STRAY));
        assert_eq!(rig.proves(&advanced, &msg).await, Some(json!(STRAY)));
        assert!(rig.proves(&advanced, &late).await.is_none());
        let wrong = changed(&next, |b| b["replaces"] = json!(LATER));
        rig.put(BUILDS, &wrong).await;
        assert!(rig.proves(&ask, &msg).await.is_none());
        let stopped = changed(&wrong, |b| b["status"] = "stopped".into());
        rig.put(BUILDS, &stopped).await;
        assert!(!over_without_result(&rig.bus, &desk(), &ask).await.unwrap());
        rig.put(BUILDS, &next).await;
        let no_fence = changed(&made, |b| b["replaced"] = json!({"by":STRAY}));
        rig.put(BUILDS, &no_fence).await;
        assert!(rig.proves(&ask, &msg).await.is_none());
        let foreign = changed(&made, |b| b["notify"] = "other".into());
        let other = changed(&old, |r| {
            r["notify"] = "other".into();
            r["asked"]["event"]["notify"] = "other".into();
        });
        rig.put(BUILDS, &foreign).await;
        rig.put(RUNS, &other).await;
        assert!(rig.proves(&ask, &msg).await.is_none());
        rig.put(BUILDS, &made).await;
        old.as_object_mut().unwrap().remove("ready_rebuild");
        rig.put(RUNS, &old).await;
        assert!(rig.proves(&ask, &msg).await.is_none());
    }

    /// A placed Ready build of `ask`, and its release run, on one host.
    fn placed(id: &str, run: &str, host: &str) -> (Value, Value) {
        let made = changed(&ready_build(), |b| {
            b["id"] = id.into();
            b["host"] = host.into();
            b["ready_placement"] = "room".into();
        });
        let run = changed(&release(run), |r| {
            for key in ["host", "builder"] {
                r[key] = host.into();
            }
            r["build"] = id.into();
            r["asked"]["event"]["build"] = id.into();
            r["asked"]["event"]["id"] = format!("built-{id}").into();
        });
        (made, run)
    }

    /// The tester was lost: `run` is fenced, and the build `by` takes the place of `made`.
    fn rebuilt(made: &mut Value, run: &mut Value, next: &mut Value) {
        run["status"] = "not-run".into();
        run["ready_rebuild"] = true.into();
        run["steps"] = json!([]);
        run.as_object_mut().unwrap().remove("tests");
        made["replaced"] = json!({"by":next["id"],"ready_run":run["id"]});
        next["replaces"] = made["id"].clone();
    }

    fn placed_wait() -> Value {
        json!({"id":"ask-a","kind":"build","ref":FIRST,"purpose":"ready",
            "expected":"release","head":H1})
    }

    #[tokio::test(start_paused = true)]
    async fn a_rebuilt_ready_never_reuses_a_fenced_build_of_its_own_ask() {
        const THIRD: &str = "20261217-030000-dddddd";
        const OTHER: &str = "20261217-040000-eeeeee";
        let rig = Rig::new();
        let runs = ["20261217-050000-aaaaa1", "20261217-050000-aaaaa2", LATER];
        // The first host came back, and has the pack of the fenced build.
        let (mut one, mut lost) = placed(FIRST, runs[0], "build-a");
        let (mut two, mut again) = placed(STRAY, runs[1], "build-a");
        let (mut three, last) = placed(THIRD, runs[2], "build-a");
        rebuilt(&mut one, &mut lost, &mut two);
        let independent = changed(&one, |b| {
            b["id"] = OTHER.into();
            b["asked"]["request"]["env"]["id"] = "other".into();
            b.as_object_mut().unwrap().remove("replaced");
        });
        for row in [&one, &two, &independent] {
            rig.put(BUILDS, row).await;
        }
        for row in [&lost, &again] {
            rig.put(RUNS, row).await;
        }
        let from = |b: &Value, id: &str| {
            let reused = json!({"from":id,"host":"build-a","how":"pass"});
            changed(b, |b| b["reused"] = reused)
        };
        let wait = placed_wait();
        let matched = prove(&rig.bus, &desk(), &wait, &of(&again)).await;
        let matched = matched.unwrap().unwrap();
        for (source, taken) in [(FIRST, false), (OTHER, true)] {
            rig.put(BUILDS, &from(&two, source)).await;
            for wait in [&wait, &matched] {
                let found = rig.proves(wait, &of(&again)).await;
                assert_eq!(found.is_some(), taken, "{source}");
            }
        }
        // Nor does a later one of the same ask.
        rebuilt(&mut two, &mut again, &mut three);
        rig.put(BUILDS, &two).await;
        rig.put(RUNS, &again).await;
        rig.put(RUNS, &last).await;
        for (source, taken) in [(FIRST, false), (STRAY, false), (OTHER, true)] {
            rig.put(BUILDS, &from(&three, source)).await;
            let found = rig.proves(&wait, &of(&last)).await;
            assert_eq!(found.is_some(), taken, "{source}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_ready_takes_no_result_beside_a_fence_of_its_source() {
        const OTHER: &str = "20261217-040000-eeeeee";
        // The source is of a placed build in both. The borrower need not be.
        for borrower_placed in [true, false] {
            let rig = Rig::new();
            let (mut made, mut good) = placed(FIRST, LATER, "build-a");
            if !borrower_placed {
                made.as_object_mut().unwrap().remove("ready_placement");
            }
            good["reused"] = json!({"from":STRAY,"host":"build-a","how":"pass"});
            // The source is of another ask, and its retry was fenced.
            let (mut lent, mut source) = placed(OTHER, STRAY, "build-a");
            lent["asked"]["request"]["env"]["id"] = "other".into();
            source["asked"]["event"]["ask"] = "other".into();
            for row in [&made, &lent] {
                rig.put(BUILDS, row).await;
            }
            for row in [&good, &source] {
                rig.put(RUNS, row).await;
            }
            let wait = placed_wait();
            let found = prove(&rig.bus, &desk(), &wait, &of(&good)).await;
            let matched = found.unwrap().unwrap();
            let mut sibling = changed(&source, |r| {
                r["id"] = "20261217-030000-dddddd".into();
                r["status"] = "not-run".into();
                r["steps"] = json!([]);
                r.as_object_mut().unwrap().remove("tests");
            });
            rig.put(RUNS, &sibling).await;
            for wait in [&wait, &matched] {
                let found = rig.proves(wait, &of(&good)).await;
                assert!(found.is_some(), "placed: {borrower_placed}");
            }
            // No replacement of the lent build exists yet.
            sibling["ready_rebuild"] = true.into();
            rig.put(RUNS, &sibling).await;
            for wait in [&wait, &matched] {
                let found = rig.proves(wait, &of(&good)).await;
                assert!(found.is_none(), "placed: {borrower_placed}");
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_ready_with_alternatives_checks_the_pair_of_reused_work_with_the_switch_off() {
        for of_records in [BUILDS, RUNS] {
            let rig = Rig::new();
            let mut made = ready_build();
            let body = &mut made["asked"]["request"]["body"];
            body["platform"] = "linux".into();
            body["arch"] = "x86_64".into();
            body["ready_alternatives"] = json!([{"platform":"linux","arch":"aarch64"}]);
            let mut ask = json!({"id":"ask-a","kind":"build","ref":FIRST});
            plan(&mut ask, "build", body);
            let mut good = release(LATER);
            let row = match of_records {
                BUILDS => &mut made,
                _ => &mut good,
            };
            // Without placement the work of any host can be reused.
            let mut source = changed(row, |r| {
                r["id"] = STRAY.into();
                r["host"] = "build-c".into();
            });
            match of_records {
                BUILDS => source["asked"]["request"]["env"]["id"] = "other".into(),
                _ => source["asked"]["event"]["ask"] = "other".into(),
            }
            row["reused"] = json!({"from":STRAY,"host":"build-c","how":"pass"});
            rig.put(BUILDS, &made).await;
            rig.put(RUNS, &good).await;
            rig.put(of_records, &source).await;
            let found = rig.proves(&ask, &of(&good)).await;
            assert!(found.is_some(), "{of_records}");
            source["arch"] = "aarch64".into();
            rig.put(of_records, &source).await;
            let found = rig.proves(&ask, &of(&good)).await;
            assert!(found.is_none(), "{of_records}");
        }
    }

    #[test]
    fn result_rows_keep_public_reasons_and_omit_private_diagnostics() {
        let record = json!({"steps":[
            {"name":"compile","status":"fail",
                "reason":"artifact left out: report.xml exceeds the limit","log_path":"build.log"},
            {"name":"check","status":"fail","reason":"token=private-value"},
            {"name":"slow","status":"skipped","reason":"left out by the landed recipe",
                "trigger_skip":"trigger-mismatch","left_for":"train"}
        ]});
        assert_eq!(
            result_fields(&record)["steps"],
            json!([
                {"name":"compile","status":"fail"},
                {"name":"check","status":"fail"},
                {"name":"slow","status":"skipped","reason":"left out by the landed recipe",
                    "trigger_skip":"trigger-mismatch","left_for":"train"}
            ])
        );
    }

    #[test]
    fn oversized_result_does_not_prevent_claiming_and_retiring_the_wait() {
        let limit = kit::hub::nats::MAX_DOC_BYTES;
        let ask = json!({"id":"ask-a","kind":"build","ref":FIRST});
        let result = json!({"build":{"steps":[{"name":"compile","status":"pass"}]},
            "test":{"steps":[{"name":"suite".repeat(limit / 8),"status":"pass"}]}});
        let found = Match {
            ask: changed(&ask, |ask| ask["result"] = result.clone()),
            source: "source".into(),
        };
        for (destination, existing, keep) in [
            ("source", 0, true),
            ("source", limit / 2, false),
            ("topic", 0, false),
        ] {
            let mut seat = json!({
                "asks":[ask],"existing":"x".repeat(existing),
                "turn":{"id":"turn-a","answers":[]}
            });
            if destination == found.source {
                seat["turn"]["answers"] = json!(["ask-a"]);
            }
            claim(destination, &mut seat, "note-a", None, &found).unwrap();
            assert_eq!(seat["turn"]["claim"]["match"]["ref"], FIRST);
            assert_eq!(seat["turn"]["claim"]["match"].get("result").is_some(), keep);
            assert!(recovery::seat_write_fits(&seat, Revision(u64::MAX)).unwrap());
            commit(destination, &mut seat);
            let matched = &seat["turn"]["matched"]["note-a"];
            assert_eq!(matched["id"], "ask-a");
            assert_eq!(matched.get("result").is_some(), keep);
            assert!(recovery::seat_write_fits(&seat, Revision(u64::MAX)).unwrap());
            if destination == found.source {
                assert_eq!(seat["asks"], json!([]));
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_release_pass_agrees_with_its_run_and_its_build() {
        let rig = Rig::new();
        let ask = json!({"id":"ask-a","kind":"build","ref":FIRST,"purpose":"ready",
            "expected":"release","head":H1});
        let (made, good) = (ready_build(), release(LATER));
        rig.put(BUILDS, &made).await;
        rig.put(RUNS, &good).await;
        assert_eq!(rig.proves(&ask, &of(&good)).await, Some(json!(FIRST)));
        let matched = prove(&rig.bus, &desk(), &ask, &of(&good))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            matched["result"]["build"],
            json!({"id":FIRST,"head":H1,"host":"build-a","platform":"linux","arch":"x86_64",
                "status":"pass","steps":[{"name":"compile","status":"pass"}]})
        );
        assert_eq!(
            matched["result"]["test"],
            json!({"id":LATER,"head":H1,"host":"tester-a","platform":"linux","arch":"x86_64",
                "status":"pass","steps":[{"name":"unit","status":"pass"}]})
        );
        // The times, the tree and the base are there where the record states them.
        let (tree, base) = ("a".repeat(40), "b".repeat(40));
        let timed = |record: &Value, ms: u64| {
            changed(record, |r| {
                r["base_sha"] = json!(base);
                r["wall_ms"] = json!(ms);
                r["steps"][0]["wall_ms"] = json!(ms - 1);
            })
        };
        let timed_build = changed(&timed(&made, 61_000), |b| b["tree"] = json!(tree));
        let timed_run = timed(&good, 8_000);
        rig.put(BUILDS, &timed_build).await;
        rig.put(RUNS, &timed_run).await;
        let matched = prove(&rig.bus, &desk(), &ask, &of(&timed_run))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            matched["result"],
            json!({
                "build":{"id":FIRST,"head":H1,"tree":tree,"base_sha":base,"host":"build-a",
                    "platform":"linux","arch":"x86_64","status":"pass","wall_ms":61_000,
                    "steps":[{"name":"compile","status":"pass","wall_ms":60_999}]},
                "test":{"id":LATER,"head":H1,"base_sha":base,"host":"tester-a",
                    "platform":"linux","arch":"x86_64","status":"pass","wall_ms":8_000,
                    "steps":[{"name":"unit","status":"pass","wall_ms":7_999}]}
            })
        );
        rig.put(BUILDS, &made).await;
        rig.put(RUNS, &good).await;
        for steps in [
            json!([]),
            json!([{"name":"other","status":"pass","exit":0}]),
        ] {
            let said = changed(&good, |r| r["steps"] = steps);
            assert_eq!(rig.proves(&ask, &of(&said)).await, None);
        }
        for (key, other) in [
            ("builder", json!("build-b")),
            ("notify", json!("other")),
            ("times", json!(3)),
            ("worktree_trigger", json!("nightly")),
        ] {
            let said = changed(&good, |r| r[key] = other);
            // The record states a trigger to differ from.
            let kept = changed(&good, |r| r["worktree_trigger"] = json!("full"));
            rig.put(RUNS, &kept).await;
            assert_eq!(rig.proves(&ask, &of(&said)).await, None, "{key}");
        }
        // What the run leaves out is its plan's and its build's.
        let bare = changed(&good, |r| {
            r.as_object_mut().unwrap().remove("builder");
        });
        rig.put(RUNS, &bare).await;
        for (key, stated, taken) in [
            ("worktree_trigger", "full", true),
            ("worktree_trigger", "nightly", false),
            ("builder", "build-a", true),
            ("builder", "build-b", false),
        ] {
            let said = changed(&bare, |r| r[key] = json!(stated));
            let found = rig.proves(&ask, &of(&said)).await;
            assert_eq!(found.is_some(), taken, "{key} {stated}");
        }
        rig.put(RUNS, &good).await;
        // Roles makes no Ready of a pass whose envelope states no head.
        assert_eq!(rig.proves(&ask, &told(&good, about())).await, None);
        let head = "2222222222222222222222222222222222222222";
        for (head, taken) in [(H1, true), (head, false)] {
            let about = changed(&about(), |a| a["head"] = json!(head));
            let found = rig.proves(&ask, &told(&good, about)).await;
            assert_eq!(found.is_some(), taken, "{head}");
        }
        // No test follows a build that failed.
        let failed = changed(&made, |b| b["status"] = json!("fail"));
        rig.put(BUILDS, &failed).await;
        assert_eq!(rig.proves(&ask, &of(&good)).await, None);
        rig.put(BUILDS, &made).await;
        // Two finished runs of one event, with no word of a retry in either.
        let twin = release(STRAY);
        rig.put(RUNS, &twin).await;
        for run in [&good, &twin] {
            assert_eq!(rig.proves(&ask, &of(run)).await, None);
        }
        let gone = changed(&twin, |r| r["status"] = json!("stopped"));
        rig.put(RUNS, &gone).await;
        assert!(rig.proves(&ask, &of(&good)).await.is_some());
    }

    /// A run that replaced another run of its event comes before any that did not.
    #[tokio::test(start_paused = true)]
    async fn a_stray_run_of_an_event_does_not_pass_a_replacement() {
        let rig = Rig::new();
        let ask = json!({"id":"ask-a","kind":"build","ref":FIRST,"purpose":"ready",
            "expected":"release","head":H1});
        rig.put(BUILDS, &ready_build()).await;
        let first = "20261217-003000-dddddd";
        let old = changed(&release(first), |r| {
            r["replaced"] = json!({"by":LATER,"override":"override-1"});
        });
        rig.put(RUNS, &old).await;
        let stray = release(STRAY);
        rig.put(RUNS, &stray).await;
        assert_eq!(rig.proves(&ask, &of(&stray)).await, None, "not written");
        for (status, taken) in [("running", false), ("stopped", true)] {
            let next = changed(&release(LATER), |r| r["status"] = json!(status));
            rig.put(RUNS, &next).await;
            let found = rig.proves(&ask, &of(&stray)).await;
            assert_eq!(found.is_some(), taken, "{status}");
        }
        let gone = changed(&stray, |r| r["status"] = json!("stopped"));
        rig.put(RUNS, &gone).await;
        let next = release(LATER);
        rig.put(RUNS, &next).await;
        assert!(rig.proves(&ask, &of(&next)).await.is_some());
    }

    /// Another asker's `fresh` took the place of the work. The attempt that the builder
    /// or the tester then makes again for this ask answers it, and no other does.
    #[tokio::test(start_paused = true)]
    async fn after_anothers_fresh_only_the_attempt_made_again_answers() {
        for of_runs in [false, true] {
            let rig = Rig::new();
            rig.put(BUILDS, &build(FIRST, "iterate")).await;
            let (of_kind, origin) = if of_runs {
                (RUNS, "20261217-003000-dddddd")
            } else {
                (BUILDS, FIRST)
            };
            let made = |id: &str| match of_runs {
                true => direct(id, origin),
                false => build(id, "iterate"),
            };
            let kind = if of_runs { "test" } else { "build" };
            let ask = json!({"id":"ask-a","kind":kind,"ref":origin});
            let old = changed(&made(origin), |r| {
                r["replaced"] = json!({"by":LATER,"override":"override-1"});
            });
            rig.put(of_kind, &old).await;
            let others = changed(&made(LATER), |r| {
                r["asked"]["request"]["env"]["id"] = json!("ask-z");
                r["asked"]["request"]["body"]["id"] = json!(LATER);
            });
            rig.put(of_kind, &others).await;
            let stray = made(STRAY);
            rig.put(of_kind, &stray).await;
            assert_eq!(rig.proves(&ask, &of(&stray)).await, None, "{kind}");
            let again = answer_id(LATER, "override-1", origin).unwrap();
            let again = |status: &str| {
                changed(&made(&again), |r| {
                    r["status"] = json!(status);
                    if of_runs {
                        r["retry_of"] = json!(origin);
                    }
                })
            };
            rig.put(of_kind, &again("running")).await;
            assert_eq!(rig.proves(&ask, &of(&stray)).await, None, "{kind}");
            let gone = changed(&stray, |r| r["status"] = json!("stopped"));
            rig.put(of_kind, &gone).await;
            let passed = again("pass");
            rig.put(of_kind, &passed).await;
            let found = rig.proves(&ask, &of(&passed)).await;
            assert_eq!(found, Some(passed["id"].clone()), "{kind}");
        }
    }

    /// The id of an attempt says nothing of when it was made.
    #[tokio::test(start_paused = true)]
    async fn an_attempt_with_an_older_id_competes_too() {
        let rig = Rig::new();
        let ask = json!({"id":"ask-a","kind":"build","ref":FIRST});
        let stopped = changed(&build(FIRST, "iterate"), |b| b["status"] = json!("stopped"));
        rig.put(BUILDS, &stopped).await;
        let retry = build(LATER, "iterate");
        rig.put(BUILDS, &retry).await;
        assert!(rig.proves(&ask, &of(&retry)).await.is_some());
        rig.put(BUILDS, &build("20261201-000000-eeeeee", "iterate"))
            .await;
        assert_eq!(rig.proves(&ask, &of(&retry)).await, None);
    }

    /// A stopped build and its retry, the seat that waits, and the note of the retry.
    async fn retried(rig: &Rig) -> (Value, Message) {
        let stopped = changed(&build(FIRST, "iterate"), |b| b["status"] = json!("stopped"));
        rig.put(BUILDS, &stopped).await;
        let retry = build(LATER, "iterate");
        rig.put(BUILDS, &retry).await;
        let ask = json!({"id":"ask-a","kind":"build","ref":FIRST});
        (changed(&desk(), |d| d["asks"] = json!([ask])), of(&retry))
    }

    /// Where the records are followed, no look lists them. One proves nothing before the
    /// follower has found that they are all here, and the loop hears of that. Another
    /// result can come after the first look: the last one asks for itself.
    #[tokio::test(start_paused = true)]
    async fn the_last_look_sees_a_result_that_came_after_the_first() {
        let rig = Rig::new();
        let (value, note) = retried(&rig).await;
        let _index = follow(&rig.bus);
        let first = async || {
            let found = admit(&rig.bus, (OF, &value), None, &note).await;
            found.unwrap().flatten()
        };
        assert!(first().await.is_none(), "nothing is read yet");
        let kin = &rig.bus.bound.kin;
        let requests = *kin.looks.borrow();
        assert!(first().await.is_none());
        assert_eq!(*kin.looks.borrow(), requests);
        assert_eq!(kin.change(BUILDS, |index| index.asks), 1);
        kin.moved().await;
        let found = first().await.unwrap();
        // The watch has not given it yet.
        rig.put(BUILDS, &build(STRAY, "iterate")).await;
        let last = async || {
            let of = (OF, &value);
            stands(&rig.bus, of, None, &note, &found).await.unwrap()
        };
        assert!(!last().await, "not known to be all");
        assert!(first().await.is_none(), "the last look comes first");
        rig.bus.bound.kin.moved().await;
        assert!(first().await.is_none(), "two results");
        assert!(!last().await, "two results");
    }

    /// The builder and the tester write other keys too, and the watch does not give those.
    /// A write of one after each list and before each look keeps no reply waiting, and
    /// neither do lists that take longer than an unused proof is kept.
    #[tokio::test(start_paused = true)]
    async fn a_reply_is_taken_while_other_keys_are_written_all_the_time() {
        for tested in [false, true] {
            let rig = Rig::new();
            let (mut value, mut note) = retried(&rig).await;
            if tested {
                // The release tests of the retry: the runs have to be all there as well.
                let ready = |id: &str, status: &str| {
                    changed(&ready_build(), |b| {
                        b["id"] = json!(id);
                        b["status"] = json!(status);
                    })
                };
                rig.put(BUILDS, &ready(FIRST, "stopped")).await;
                rig.put(BUILDS, &ready(LATER, "pass")).await;
                let run = changed(&release("20261217-030000-eeeeee"), |r| {
                    r["build"] = json!(LATER);
                    r["asked"]["event"]["build"] = json!(LATER);
                });
                rig.put(RUNS, &run).await;
                value["asks"] = json!([{"id":"ask-a","kind":"build","ref":FIRST,
                    "purpose":"ready","expected":"release","head":H1}]);
                note = of(&run);
            }
            let _index = follow(&rig.bus);
            let beats = Cell::new(0);
            let beat = async || {
                beats.set(beats.get() + 1);
                for (hub, unit) in [(&rig.builder, "builder"), (&rig.tester, "tester")] {
                    let other = format!("doc.{unit}.control.other-{}", beats.get());
                    hub.doc_create(&other, json!({})).await.unwrap();
                }
            };
            let of = (OF, &value);
            // For each kind of record one list for the first look and one for the last, and
            // none serves twice.
            let most = if tested { 4 } else { 2 };
            for admission in 1..=2 {
                let mut lists = 0;
                loop {
                    beat().await;
                    let found = admit(&rig.bus, of, None, &note).await.unwrap();
                    if let Some(found) = found.flatten() {
                        beat().await;
                        if stands(&rig.bus, of, None, &note, &found).await.unwrap() {
                            break;
                        }
                    }
                    lists += 1;
                    assert!(lists <= most, "tested: {tested}, {admission} waits on");
                    rig.clock.advance(KEPT + chrono::Duration::seconds(1));
                    rig.bus.bound.kin.moved().await;
                }
                assert_eq!(lists, most, "tested: {tested}, {admission}");
            }
        }
    }

    /// The admission of one note takes a list that is longer than an unused proof is kept.
    /// Another note that every pass looks for keeps its own, and one that none does loses it.
    #[tokio::test(start_paused = true)]
    async fn a_note_that_is_looked_for_keeps_its_proof_through_the_list_of_another() {
        let rig = Rig::new();
        let (value, one) = retried(&rig).await;
        let two = sent(&one, |m| m["env"]["id"] = json!("n-2"));
        let _index = follow(&rig.bus);
        let kin = &rig.bus.bound.kin;
        let beats = Cell::new(0);
        let beat = async || {
            beats.set(beats.get() + 1);
            let other = format!("doc.builder.control.other-{}", beats.get());
            rig.builder.doc_create(&other, json!({})).await.unwrap();
        };
        let of = (OF, &value);
        let first = async |note: &Message| {
            beat().await;
            admit(&rig.bus, of, None, note).await.unwrap().flatten()
        };
        let long = KEPT + chrono::Duration::seconds(1);
        assert!(first(&one).await.is_none() && first(&two).await.is_none());
        kin.moved().await;
        kin.pass();
        assert!(first(&two).await.is_some());
        let found = first(&one).await.unwrap();
        let last = async || {
            beat().await;
            stands(&rig.bus, of, None, &one, &found).await.unwrap()
        };
        assert!(!last().await);
        rig.clock.advance(long);
        kin.moved().await;
        kin.pass();
        assert!(first(&two).await.is_some() && last().await);
        rig.clock.advance(long);
        kin.pass();
        kin.pass();
        assert!(first(&two).await.is_none(), "no pass looked for it");
    }

    /// The seats share the thread of the follower, so a long history is compared in parts.
    #[tokio::test(start_paused = true)]
    async fn other_work_goes_on_while_a_long_history_is_compared() {
        let names: Vec<String> = (0..10 * PART).map(|n| format!("{n:06}")).collect();
        let given = names[1..].iter().cloned().collect();
        let mut look = std::pin::pin!(missing_of(names.clone(), &given));
        // The thread is free for other work after each of these.
        let mut turns = 0;
        let missing = std::future::poll_fn(|cx| {
            turns += 1;
            look.as_mut().poll(cx)
        });
        assert_eq!(missing.await, BTreeSet::from([names[0].clone()]));
        assert_eq!(turns, 11, "ten parts, and the end");
    }

    /// Another asker's `fresh` replaced the run, and was replaced in turn by the run for
    /// this ask: that one took over.
    #[tokio::test(start_paused = true)]
    async fn a_run_takes_over_past_the_replaced_run_of_another_ask() {
        let rig = Rig::new();
        let ask = json!({"id":"ask-a","kind":"build","ref":FIRST,"purpose":"ready",
            "expected":"release","head":H1});
        rig.put(BUILDS, &ready_build()).await;
        let (first, last) = ("20261217-003000-dddddd", "20261217-030000-eeeeee");
        let old = changed(&release(first), |r| {
            r["replaced"] = json!({"by":LATER,"override":"override-1"});
        });
        rig.put(RUNS, &old).await;
        let mut others = changed(&release(LATER), |r| {
            r["asked"]["event"]["ask"] = json!("ask-z");
        });
        rig.put(RUNS, &others).await;
        let next = changed(&release(last), |r| r["replaces"] = json!(LATER));
        rig.put(RUNS, &next).await;
        assert_eq!(rig.proves(&ask, &of(&next)).await, None, "not replaced");
        others["replaced"] = json!({"by":last,"override":"override-2"});
        others["replacement"] = json!({"id":last,"build":FIRST,"asked":next["asked"]});
        rig.put(RUNS, &others).await;
        assert!(rig.proves(&ask, &of(&next)).await.is_some());
        // Without a result of it no reply comes for the wait.
        for (status, over) in [("running", false), ("stopped", true), ("not-run", true)] {
            let next = changed(&next, |r| r["status"] = json!(status));
            rig.put(RUNS, &next).await;
            assert_eq!(fruitless(&rig.bus, &desk(), &ask).await, over, "{status}");
        }
        others.as_object_mut().unwrap().remove("replaced");
        rig.put(RUNS, &others).await;
        assert!(!fruitless(&rig.bus, &desk(), &ask).await, "not replaced");
    }

    /// A new try that the hub has and the index does not is under way all the same, also
    /// in a bucket that was made again and counts from the start.
    #[tokio::test(start_paused = true)]
    async fn work_is_not_over_while_a_try_is_not_in_the_index() {
        for remade in [false, true] {
            let rig = Rig::new();
            let (desk, ask) = (desk(), json!({"id":"ask-a","kind":"build","ref":FIRST}));
            let ended = |id: &str| {
                let ended = json!("not-run");
                changed(&build(id, "iterate"), |b| b["status"] = ended)
            };
            for _ in 0..5 {
                rig.put(BUILDS, &ended(FIRST)).await;
            }
            let _index = follow(&rig.bus);
            // The last look of an `assign`: the try is written after the first one.
            let assign = of(&build(FIRST, "iterate"));
            let over = |last| {
                let look = Box::pin(fruitless(&rig.bus, &desk, &ask));
                looking(&rig.bus, &assign, last, look)
            };
            assert!(!over(false).await, "nothing is read yet");
            rig.bus.bound.kin.moved().await;
            assert!(over(false).await);
            if remade {
                rig.memory.remake_stream("KV_doc_builder");
                rig.put(BUILDS, &ended(FIRST)).await;
            }
            let next = changed(&ended(LATER), |b| b["status"] = json!("running"));
            rig.put(BUILDS, &next).await;
            assert!(!over(true).await, "not in the index, remade: {remade}");
            rig.bus.bound.kin.moved().await;
            assert!(!over(true).await, "under way, remade: {remade}");
            rig.put(BUILDS, &ended(LATER)).await;
            while !over(true).await {
                rig.bus.bound.kin.moved().await;
            }
        }
    }

    /// The wait still names the stopped first attempt, and one of its retries was
    /// replaced: the reply is that of the replacement.
    #[tokio::test(start_paused = true)]
    async fn a_replaced_retry_is_followed_before_a_stray_one_is_taken() {
        for of_runs in [false, true] {
            let rig = Rig::new();
            rig.put(BUILDS, &build(FIRST, "iterate")).await;
            let (of_kind, kind, origin) = if of_runs {
                (RUNS, "test", "20261217-003000-dddddd")
            } else {
                (BUILDS, "build", FIRST)
            };
            let made = |id: &str, status: &str| {
                let record = match of_runs {
                    true => direct(id, origin),
                    false => build(id, "iterate"),
                };
                changed(&record, |r| r["status"] = json!(status))
            };
            let next = "20261217-030000-eeeeee";
            rig.put(of_kind, &made(origin, "stopped")).await;
            let retry = changed(&made(LATER, "pass"), |r| {
                r["replaced"] = json!({"by":next,"override":"override-1"});
            });
            rig.put(of_kind, &retry).await;
            let stray = made(STRAY, "pass");
            rig.put(of_kind, &stray).await;
            let ask = json!({"id":"ask-a","kind":kind,"ref":origin});
            for (status, taken) in [("running", false), ("stopped", true)] {
                rig.put(of_kind, &made(next, status)).await;
                let found = rig.proves(&ask, &of(&stray)).await;
                assert_eq!(found.is_some(), taken, "{kind} {status}");
            }
        }
    }

    /// Two events can name one ask and one build. A run of the other one is no link
    /// between a replaced run and its successor.
    #[tokio::test(start_paused = true)]
    async fn a_run_of_another_event_links_no_replacement() {
        let rig = Rig::new();
        let ask = json!({"id":"ask-a","kind":"build","ref":FIRST,"purpose":"ready",
            "expected":"release","head":H1});
        rig.put(BUILDS, &ready_build()).await;
        let first = "20261217-003000-dddddd";
        let old = changed(&release(first), |r| {
            r["replaced"] = json!({"by":LATER,"override":"override-1"});
        });
        rig.put(RUNS, &old).await;
        let others = changed(&release(LATER), |r| {
            r["asked"]["event"]["ask"] = json!("ask-z");
        });
        rig.put(RUNS, &others).await;
        let foreign = changed(&release("20261217-030000-eeeeee"), |r| {
            r["asked"]["event"]["id"] = json!("built-2");
            r["retry_of"] = json!(first);
            r["status"] = json!("stopped");
        });
        rig.put(RUNS, &foreign).await;
        let stray = release(STRAY);
        rig.put(RUNS, &stray).await;
        assert_eq!(rig.proves(&ask, &of(&stray)).await, None);
        let gone = changed(&stray, |r| r["status"] = json!("stopped"));
        rig.put(RUNS, &gone).await;
        let answer = changed(&release("20261217-040000-ffffff"), |r| {
            r["retry_of"] = json!(first);
        });
        rig.put(RUNS, &answer).await;
        assert!(rig.proves(&ask, &of(&answer)).await.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn a_paused_validation_sees_a_new_fence() {
        let rig = Rig::new();
        let run = direct(LATER, LATER);
        rig.put(RUNS, &run).await;
        let (clear, reads) = tracked(sole(&rig.bus, RUNS, &run)).await;
        assert!(clear.unwrap());
        let gate = rig.memory.gate(&format!("get:{RUNS}{LATER}"));
        let check = reads.current(&rig.bus);
        tokio::pin!(check);
        tokio::select! {
            ()=gate.reached()=>{},
            _=&mut check=>panic!("missed the validation read"),
        }
        let other = changed(&run, |r| {
            r["id"] = json!(STRAY);
            r["ready_rebuild"] = json!(true);
        });
        rig.put(RUNS, &other).await;
        gate.open();
        assert!(!check.await);
    }

    #[tokio::test(start_paused = true)]
    async fn a_validation_without_the_index_sees_a_fence_written_during_its_list() {
        for fenced in [false, true] {
            let rig = Rig::new();
            let run = direct(LATER, LATER);
            let mut known = changed(&run, |r| {
                r["id"] = json!(STRAY);
                r["status"] = json!("stopped");
            });
            rig.put(RUNS, &run).await;
            rig.put(RUNS, &known).await;
            let (clear, reads) = tracked(sole(&rig.bus, RUNS, &run)).await;
            assert!(clear.unwrap());
            let list = rig.memory.gate(&format!("keys:{RUNS}"));
            let check = reads.current(&rig.bus);
            tokio::pin!(check);
            tokio::select! {
                () = list.reached() => {}
                _ = &mut check => panic!("missed the last list"),
            }
            if fenced {
                known["ready_rebuild"] = json!(true);
                rig.put(RUNS, &known).await;
            }
            list.open();
            assert_eq!(check.await, !fenced);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_list_grant_does_not_certify_an_old_competitor_revision() {
        use kit::Clock;
        let rig = Rig::new();
        let run = direct(LATER, LATER);
        let mut old = changed(&run, |r| {
            r["id"] = json!(FIRST);
            r["status"] = json!("stopped");
        });
        rig.put(RUNS, &old).await;
        rig.put(RUNS, &run).await;
        let (clear, reads) = tracked(sole(&rig.bus, RUNS, &run)).await;
        assert!(clear.unwrap());
        // Keep the original index while the update waits on the watch.
        let kin = &rig.bus.bound.kin;
        kin.known.lock().unwrap().followed = true;
        let mut looks = kin.looks.subscribe();
        let gate = rig.memory.gate(&format!("get:{RUNS}{LATER}"));
        let check = reads.current(&rig.bus);
        tokio::pin!(check);
        tokio::select! {
            ()=gate.reached()=>{},
            _=&mut check=>panic!("missed the validation read"),
        }
        old["ready_rebuild"] = json!(true);
        rig.put(RUNS, &old).await;
        gate.open();
        tokio::select! {
            changed=looks.changed()=>changed.unwrap(),
            _=&mut check=>panic!("missed the catch-up request"),
        }
        let state = rig.bus.hub.stream_state(&format!("{RUNS}>")).await.unwrap();
        let asked = kin.change(RUNS, |index| index.asks);
        kin.grant(RUNS, state.created, state.last, asked, rig.clock.now());
        assert!(!check.await);
    }

    #[tokio::test(start_paused = true)]
    async fn validation_gets_its_own_list_after_an_unwatched_write() {
        let rig = Rig::new();
        let run = direct(LATER, LATER);
        rig.put(RUNS, &run).await;
        let (clear, reads) = tracked(sole(&rig.bus, RUNS, &run)).await;
        assert!(clear.unwrap());
        let _index = follow(&rig.bus);
        assert!(
            rig.bus
                .bound
                .kin
                .followed(&rig.bus, RUNS, &kin_of(&run))
                .await
                .is_err()
        );
        rig.bus.bound.kin.moved().await;
        rig.tester
            .doc_create("doc.tester.control.other", json!({}))
            .await
            .unwrap();
        assert!(reads.current(&rig.bus).await);
    }

    #[tokio::test(start_paused = true)]
    async fn a_resumed_proof_rejects_a_new_or_changed_competing_attempt() {
        for existing in [true, false] {
            let rig = Rig::new();
            let run = direct(LATER, LATER);
            rig.put(RUNS, &run).await;
            let mut other = changed(&run, |r| {
                r["id"] = json!(STRAY);
                r["status"] = json!("stopped");
            });
            if existing {
                rig.put(RUNS, &other).await;
            }
            let (clear, reads) = tracked(sole(&rig.bus, RUNS, &run)).await;
            assert!(clear.unwrap());
            other["ready_rebuild"] = json!(true);
            rig.put(RUNS, &other).await;
            assert!(!reads.current(&rig.bus).await);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_interrupted_direct_proof_finishes_and_checks_its_inputs() {
        use kit::Clock;
        for replaced in [false, true] {
            let rig = Rig::new();
            let build = build(FIRST, "iterate");
            let run = direct(LATER, LATER);
            rig.put(BUILDS, &build).await;
            rig.put(RUNS, &run).await;
            let value =
                json!({"seat":desk()["seat"],"asks":[{"id":"ask-a","kind":"test","ref":LATER}]});
            let key = seat::document("desk");
            let at = rig.bus.hub.doc_create(&key, value.clone()).await.unwrap();
            let notes = [of(&run)];
            let mut proof = bound::Judgment::new(&rig.bus, "desk", at, &value, notes.iter());
            let gate = rig.memory.gate(&format!("get:{BUILDS}{FIRST}"));
            let until = rig.clock.now() + tuning::beat();
            {
                let pass = proof.finish(&rig.bus, Some(until));
                tokio::pin!(pass);
                tokio::select! { ()=gate.reached()=>{}, _=&mut pass=>panic!("missed build read") }
                rig.clock.set(until);
                assert!(pass.await.is_none());
            }
            if replaced {
                rig.put(RUNS, &changed(&run, |r| r["status"] = json!("stopped")))
                    .await;
            }
            gate.open();
            // The build read was already in flight. A restarted proof would
            // read it again before it could return to the origin.
            let repeated = rig.memory.gate(&format!("get:{BUILDS}{FIRST}"));
            let origin = rig.memory.gate(&format!("get:{RUNS}{LATER}"));
            let pass = proof.finish(&rig.bus, Some(until + tuning::beat()));
            tokio::pin!(pass);
            tokio::select! { ()=origin.reached()=>{}, ()=repeated.reached()=>panic!("proof restarted"), _=&mut pass=>panic!("missed origin") }
            origin.open();
            repeated.open();
            let (ended, _) = pass.await.unwrap();
            assert_eq!(ended.is_empty(), replaced);
        }
    }

    /// A gate build is of its pull request, and the test of it is of the seat's task.
    #[tokio::test(start_paused = true)]
    async fn a_direct_test_can_run_the_build_of_another_task() {
        let rig = Rig::new();
        let gate = changed(&build(FIRST, "gate"), |b| {
            b.as_object_mut().unwrap().remove("notify");
            b["issue"] = json!(34);
            b["asked"]["request"]["env"] = json!({"id":"gate-1","kind":"req.builder.run","v":2,
                "time":"20261217T000000Z","sender":"lander",
                "about":{"repo":"demo","pr":34,"head":H1}});
            let body = &mut b["asked"]["request"]["body"];
            for (key, value) in [
                ("issue", json!(34)),
                ("base", json!(H1)),
                ("platform", json!("linux")),
                ("arch", json!("x86_64")),
            ] {
                body[key] = value;
            }
        });
        let id = "20261217-003000-dddddd";
        let run = changed(&direct(id, id), |r| r["purpose"] = json!("gate"));
        let ask = json!({"id":"ask-a","kind":"test","ref":id});
        for (repo, taken) in [("demo", true), ("other", false)] {
            let build = changed(&gate, |b| b["repo"] = json!(repo));
            rig.put(BUILDS, &build).await;
            rig.put(RUNS, &run).await;
            let found = rig.proves(&ask, &of(&run)).await;
            assert_eq!(found.is_some(), taken, "{repo}");
        }
    }

    /// A worker's or a topic's result states the whole task, as roles requires, and its
    /// records are of that repository and issue throughout.
    #[tokio::test(start_paused = true)]
    async fn a_topics_result_states_its_whole_task() {
        let rig = Rig::new();
        let ask = json!({"id":"ask-a","kind":"build","ref":FIRST});
        let value = json!({"seat":topic()});
        let good = changed(&build(FIRST, "iterate"), |b| {
            b.as_object_mut().unwrap().remove("notify");
            b["notify_parts"] = topic();
            let env = b["asked"]["request"]["env"].as_object_mut().unwrap();
            env.remove("seat");
            env.insert("seat_parts".into(), topic());
        });
        let proven = async |record: &Value, about: Value| {
            rig.put(BUILDS, record).await;
            let note = sent(&told(record, about), |m| {
                m["env"].as_object_mut().unwrap().remove("to");
                m["env"]["to_parts"] = topic();
            });
            let found = prove(&rig.bus, &value, &ask, &note).await;
            found.unwrap().is_some()
        };
        assert!(proven(&good, about()).await);
        assert!(!proven(&good, json!({"ask":"ask-a"})).await);
        assert!(!proven(&good, json!({"repo":"demo","ask":"ask-a"})).await);
        let foreign = changed(&good, |b| {
            b["repo"] = json!("other");
            b["asked"]["request"]["body"]["repo"] = json!("other");
        });
        assert!(!proven(&foreign, about()).await);
        // The summary alone names another issue.
        let said = changed(&good, |b| b["issue"] = json!(13));
        rig.put(BUILDS, &good).await;
        let note = sent(&told(&said, about()), |m| {
            m["env"].as_object_mut().unwrap().remove("to");
            m["env"]["to_parts"] = topic();
        });
        let found = prove(&rig.bus, &value, &ask, &note).await.unwrap();
        assert_eq!(found, None);
        let issue = changed(&good, |b| {
            b["asked"]["request"]["body"]["issue"] = json!(13);
        });
        assert!(!proven(&issue, about()).await);
    }

    /// A control seat's role is in the row, or for an older one in the start of its turn.
    #[tokio::test(start_paused = true)]
    async fn a_request_is_in_the_role_that_asked() {
        let rig = Rig::new();
        let good = build(FIRST, "iterate");
        rig.put(BUILDS, &good).await;
        let turn = |n: u32| format!("20261217T000000Z-host-desk-1-{n}");
        for (n, role) in [(1, "designer"), (2, "reviewer")] {
            let body = json!({"id":turn(n),"phase":"started","role":role,
                "seat":desk()["seat"]});
            let start = Draft::new("evt.bridge.turn", body).v(2).id(turn(n));
            rig.bus.hub.publish(start).await.unwrap();
        }
        for (key, stated, taken) in [
            ("role", json!("designer"), true),
            ("role", json!("reviewer"), false),
            ("request", json!({"role":"reviewer"}), false),
            ("turn", json!(turn(1)), true),
            ("turn", json!(turn(2)), false),
            // The hub let that start go.
            ("turn", json!(turn(3)), true),
        ] {
            let mut ask = json!({"id":"ask-a","kind":"build","ref":FIRST});
            ask[key] = stated.clone();
            let found = rig.proves(&ask, &of(&good)).await;
            assert_eq!(found.is_some(), taken, "{key} {stated}");
        }
    }

    /// The row of a topic that names neither task nor work: the event that asked is of
    /// the topic's own task.
    #[tokio::test(start_paused = true)]
    async fn the_event_that_asked_is_of_the_topics_task() {
        let rig = Rig::new();
        let value = json!({"seat":topic()});
        let run = "20261218-170500-9c2e41";
        for (id, issue) in [("ask-a", 12), ("ask-b", 13)] {
            let body = json!({"ask":"debug","run":run,"text":"Investigate"});
            let about = serde_json::from_value(json!({"repo":"demo","issue":issue})).unwrap();
            let seat = serde_json::from_value(topic()).unwrap();
            let event = Draft::new("evt.roles.asked", body)
                .id(id)
                .from_parts(seat, "designer")
                .about(about);
            rig.bus.hub.publish(event).await.unwrap();
            let env = json!({"id":"n-1","kind":"note.report","v":1,"time":"20261218T000000Z",
                "sender":"bridge.two","role":"debugger","to_parts":topic(),
                "seat_parts":{"kind":"worker","role":"debug","repo":"demo","issue":12},
                "about":{"repo":"demo","issue":12,"ask":id}});
            let body = json!({"of":"debug","ask":id,"run":run,"text":"Cause: a race."});
            let bytes = serde_json::to_vec(&json!({"env":env,"body":body})).unwrap();
            let msg = Message::decode(&bytes, kit::Place::new("notes", 1)).unwrap();
            let ask = json!({"id":id,"kind":"debug"});
            let found = prove(&rig.bus, &value, &ask, &msg).await.unwrap();
            assert_eq!(found.is_some(), issue == 12, "{issue}");
        }
    }

    /// A report that cites an open ask starts no turn before its event proves it, and
    /// a helper of another task proves nothing.
    #[tokio::test(start_paused = true)]
    async fn a_report_waits_until_the_event_that_asked_proves_it() {
        let rig = Rig::new();
        let run = "20261218-170500-9c2e41";
        let ask = json!({"id":"ask-a","kind":"debug"});
        let value = changed(&desk(), |d| d["asks"] = json!([ask]));
        let report = |issue: u64| {
            let from = json!({"kind":"worker","role":"debug","repo":"demo","issue":issue});
            let env = json!({"id":"n-1","kind":"note.report","v":1,"time":"20261218T000000Z",
                "sender":"bridge.two","role":"debugger","seat_parts":from,"to":"desk",
                "about":about()});
            let body = json!({"of":"debug","ask":"ask-a","run":run,"text":"Cause: a race."});
            let bytes = serde_json::to_vec(&json!({"env":env,"body":body})).unwrap();
            Message::decode(&bytes, kit::Place::new("notes", 1)).unwrap()
        };
        let looked = async |issue: u64| {
            let found = admit(&rig.bus, (OF, &value), None, &report(issue)).await;
            found.unwrap().map(|found| found.is_some())
        };
        assert_eq!(looked(12).await, None, "no event");
        let body = json!({"ask":"debug","run":run,"text":"Investigate"});
        let about = serde_json::from_value(json!({"repo":"demo","issue":12})).unwrap();
        let event = Draft::new("evt.roles.asked", body)
            .id("ask-a")
            .from_seat("desk", "designer")
            .about(about);
        rig.bus.hub.publish(event).await.unwrap();
        assert_eq!(looked(12).await, Some(true));
        assert_eq!(looked(13).await, None, "another task's helper");
        // One citation without the other holds the report too, and proves nothing.
        for cited in [None, Some("ask-z")] {
            let half = sent(&report(12), |m| {
                let about = m["env"]["about"].as_object_mut().unwrap();
                about.remove("ask");
                about.extend(cited.map(|id| ("ask".to_owned(), json!(id))));
            });
            let found = admit(&rig.bus, (OF, &value), None, &half).await;
            assert!(matches!(found, Ok(None)), "{cited:?}");
        }
        // Once the ask is over, a report is a note as any other.
        let found = admit(&rig.bus, (OF, &desk()), None, &report(12)).await;
        assert!(matches!(found, Ok(Some(None))));
    }

    #[test]
    fn a_count_and_a_trigger_are_compared_whole() {
        let plan = |text: &str| -> Value { serde_json::from_str(text).unwrap() };
        assert!(same_times(&plan(r#"{"times":2.0}"#), &json!({"times":2})));
        assert!(same_times(&json!({}), &plan(r#"{"times":1.0}"#)));
        assert!(!same_times(&plan(r#"{"times":2.0}"#), &json!({})));
        for text in [r#"{"times":0}"#, r#"{"times":1.5}"#, r#"{"times":"2"}"#] {
            assert!(!same_times(&plan(text), &plan(text)), "{text}");
        }
        let pull = |full: bool| json!({"worktree_trigger":{"pull_request":{"full":full}}});
        assert_eq!(
            trigger(&json!({})),
            trigger(&json!({"worktree_trigger":"full"}))
        );
        assert_eq!(trigger(&pull(true)), trigger(&pull(true)));
        assert_ne!(trigger(&pull(true)), trigger(&pull(false)));
        assert_ne!(trigger(&pull(true)), trigger(&json!({})));
    }

    /// An example of the contracts, by its path without the ending.
    fn example(path: &str) -> Value {
        let path = format!("../../contracts/{path}.json");
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    fn message(value: &Value) -> Message {
        let bytes = serde_json::to_vec(value).unwrap();
        Message::decode(&bytes, kit::Place::new("notes", 1)).unwrap()
    }

    /// An implementor whose own `iterate` build, or its planned tests, did not run: the
    /// seat's document, the record that ended so and the service's word of it.
    struct Unrun {
        rig: Rig,
        card: Value,
        record: Value,
        word: Value,
    }

    impl Unrun {
        async fn new(of: &'static str) -> Self {
            let rig = Rig::new();
            let (wait, record, word) = if of == RUNS {
                let build = "builder/doc.builder.build.v2.examples/ok/iterate-tests-planned";
                rig.put(BUILDS, &example(build)).await;
                (
                    "wait-iterate-tests-note-owed",
                    "tester/doc.tester.run.v2.examples/ok/iterate-note-owed",
                    "roles/note.test.v2.examples/ok/no-tester",
                )
            } else {
                (
                    "wait-iterate-build-note-owed",
                    "builder/doc.builder.build.v2.examples/ok/iterate-note-owed",
                    "roles/note.build.v2.examples/ok/no-builder",
                )
            };
            let card = example(&format!("bridge/doc.bridge.seat.v3.examples/ok/{wait}"));
            let (record, word) = (example(record), example(word));
            rig.put(of, &record).await;
            Self {
                rig,
                card,
                record,
                word,
            }
        }

        fn ask(&self) -> &Value {
            &self.card["asks"][0]
        }

        async fn takes(&self, card: &Value, word: &Value) -> bool {
            let found = prove(&self.rig.bus, card, &card["asks"][0], &message(word)).await;
            found.unwrap().is_some()
        }

        /// The word of the attempt `id`.
        fn word_of(&self, id: &str) -> Value {
            changed(&self.word, |w| w["body"]["id"] = json!(id))
        }

        async fn given_up(&self) -> bool {
            fruitless(&self.rig.bus, &self.card, self.ask()).await
        }
    }

    /// The `assign` lies before the note in the stream, and the author gets the reason first.
    #[tokio::test(start_paused = true)]
    async fn an_assign_waits_for_the_word_that_is_owed() {
        for of in [BUILDS, RUNS] {
            for owed in [true, false] {
                let mut at = Unrun::new(of).await;
                if !owed {
                    at.record.as_object_mut().unwrap().remove("note_owed");
                    at.rig.put(of, &at.record).await;
                }
                at.card["bindings"][0]["host"] = json!("one");
                let (bus, name) = (&at.rig.bus, "worker.impl.demo.7");
                let key = seat::document(name);
                bus.hub.doc_create(&key, at.card.clone()).await.unwrap();
                let admission = WorkerAdmission::new(&at.rig, bus, name).await;
                let assign = message(&json!({"env":{"id":"assign-1","kind":"note.assign","v":1,
                    "time":"20261221T085900Z","sender":"coordinator",
                    "about":{"repo":"demo","issue":7},"to_parts":at.card["seat"]},
                    "body":{"text":"work"}}));
                if owed {
                    let (begun, _) = admission.begin(&assign, None).await;
                    assert!(matches!(begun, work::Begun::Unproven), "{of}");
                    let doc = bus.hub.doc_get(&key).await.unwrap().unwrap();
                    assert_eq!(doc.value, at.card, "{of}");

                    let (begun, job) = admission.begin(&message(&at.word), None).await;
                    assert!(matches!(begun, work::Begun::Started), "{of}");
                    let matched = &job.request["notes"][0]["matched"];
                    assert_eq!(matched["id"], at.ask()["id"]);
                    assert_eq!(matched["ref"], at.ask()["ref"]);
                    assert_eq!(matched["purpose"], "iterate");
                    assert!(matched.get("result").is_none(), "{matched}");
                    let doc = bus.hub.doc_get(&key).await.unwrap().unwrap();
                    assert_eq!(outstanding(&doc.value), json!([]), "{of}");
                    let idle = changed(&doc.value, |d| {
                        d.as_object_mut().unwrap().remove("turn");
                    });
                    bus.hub.doc_update(&key, idle, doc.revision).await.unwrap();
                }
                let (begun, job) = admission.begin(&assign, None).await;
                assert!(matches!(begun, work::Begun::Started), "{of} {owed}");
                assert!(job.request["notes"][0].get("matched").is_none());
                let doc = bus.hub.doc_get(&key).await.unwrap().unwrap();
                assert_eq!(outstanding(&doc.value), json!([]), "{of} {owed}");
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_word_that_does_not_fit_its_wait_leaves_it() {
        const OTHER: &str = "2222222222222222222222222222222222222222";
        for of in [BUILDS, RUNS] {
            let at = Unrun::new(of).await;
            assert!(at.takes(&at.card, &at.word).await, "{of}");
            for (at_env, key) in [("/env/about", "head"), ("/env", "about")] {
                let word = changed(&at.word, |w| {
                    let holds = w.pointer_mut(at_env).unwrap().as_object_mut().unwrap();
                    holds.remove(key).unwrap();
                });
                assert!(!at.takes(&at.card, &word).await, "{of} without {key}");
            }
            let sender = if of == RUNS { "builder" } else { "tester" };
            for (path, value) in [
                ("/env/sender", json!(sender)),
                ("/env/v", json!(1)),
                ("/env/v", json!(3)),
                ("/env/about/ask", json!("ask-other")),
                ("/env/about/head", json!(OTHER)),
                ("/env/to_parts/role", json!("review")),
                ("/body/id", json!(LATER)),
                ("/body/head", json!(OTHER)),
                ("/body/platform", json!("macos")),
                ("/body/arch", json!("aarch64")),
                ("/body/reason", json!("another reason")),
                ("/body/not_run_cause", json!("ended")),
                ("/body/status", json!("stopped")),
                ("/body/purpose", json!("ready")),
            ] {
                let word = changed(&at.word, |w| *w.pointer_mut(path).unwrap() = value.clone());
                assert!(!at.takes(&at.card, &word).await, "{of} {path} {value}");
            }
            for (path, value) in [
                ("/asks/0/purpose", json!("ready")),
                ("/asks/0/kind", json!("test")),
                ("/asks/0/ref", json!(LATER)),
                ("/seat/role", json!("review")),
            ] {
                let card = changed(&at.card, |c| *c.pointer_mut(path).unwrap() = value.clone());
                // The word is to that seat, so the address alone does not refuse it.
                let word = changed(&at.word, |w| w["env"]["to_parts"] = card["seat"].clone());
                assert!(!at.takes(&card, &word).await, "{of} {path} {value}");
            }
            // What the record says now.
            for status in ["running", "stopped", "fail"] {
                let now = changed(&at.record, |r| r["status"] = json!(status));
                at.rig.put(of, &now).await;
                assert!(!at.takes(&at.card, &at.word).await, "{of} {status}");
            }
        }
    }

    /// What `next` says of its coming after `old`, as its service writes it.
    fn place_after(of: &str, next: &mut Value, old: &Value) {
        if of == RUNS {
            next["retry_of"] = old["id"].clone();
        } else {
            let seen = old["admitted"]["seen"].as_u64().unwrap();
            next["admitted"] = json!({"evt":old["admitted"]["evt"],"seen":seen + 5});
        }
    }

    /// The coordinator asked again before the word was taken. The id of the later attempt
    /// is the lower one: no host's clock says which is the last. Nor does the last write:
    /// a service writes to the record of an attempt that is long over.
    #[tokio::test(start_paused = true)]
    async fn only_the_word_of_the_last_attempt_ends_the_wait() {
        for of in [BUILDS, RUNS] {
            for first_owes in [true, false] {
                let mut at = Unrun::new(of).await;
                at.record["admitted"] = json!({"evt":"2026-12-01T00:00:00.5Z","seen":98});
                if !first_owes {
                    at.record.as_object_mut().unwrap().remove("note_owed");
                }
                at.rig.put(of, &at.record).await;
                let first = at.record.clone();
                let again = "20261201-000000-aaaaaa";
                let next = changed(&first, |r| {
                    r["id"] = json!(again);
                    r["note_owed"] = json!(true);
                    place_after(of, r, &first);
                });
                let running = changed(&next, |r| r["status"] = json!("running"));
                at.rig.put(of, &running).await;
                assert!(!at.takes(&at.card, &at.word).await, "{of}: under way");
                assert!(!at.given_up().await, "{of}: under way");

                at.rig.put(of, &next).await;
                let rewritten = changed(&first, |r| r["published"] = json!(true));
                for late in [false, true] {
                    if late {
                        at.rig.put(of, &rewritten).await;
                    }
                    let case = format!("{of} first owes: {first_owes}, written late: {late}");
                    assert!(!at.takes(&at.card, &at.word).await, "{case}");
                    assert!(at.takes(&at.card, &at.word_of(again)).await, "{case}");
                    assert!(!at.given_up().await, "{case}");
                }

                // The last one owes none, as from a service that does not send it yet.
                let silent = changed(&next, |r| {
                    r.as_object_mut().unwrap().remove("note_owed");
                });
                at.rig.put(of, &silent).await;
                at.rig.put(of, &first).await;
                assert!(at.given_up().await, "{of}: none is owed");

                let passed = changed(&next, |r| r["status"] = json!("pass"));
                at.rig.put(of, &passed).await;
                assert!(!at.takes(&at.card, &at.word).await, "{of}: a result");
            }
        }
    }

    /// The look at the run's other attempts can take a while, and the build is read after it.
    #[tokio::test(start_paused = true)]
    async fn a_build_whose_source_goes_while_the_runs_are_listed_ends_no_wait() {
        let mut lists = 0;
        loop {
            let at = Unrun::new(RUNS).await;
            let id = at.record["build"].as_str().unwrap();
            let build = record(&at.rig.bus, BUILDS, id).await.unwrap().unwrap();
            let source = changed(&build, |b| {
                b["id"] = json!(LATER);
                b["asked"]["request"]["env"]["id"] = json!("other");
            });
            let reused = json!({"from":LATER,"host":build["host"],"how":"pass"});
            at.rig.put(BUILDS, &source).await;
            let borrower = changed(&build, |b| b["reused"] = reused);
            at.rig.put(BUILDS, &borrower).await;
            let point = format!("keys:{RUNS}");
            let mut list = at.rig.memory.gate(&point);
            let takes = at.takes(&at.card, &at.word);
            tokio::pin!(takes);
            let mut taken = None;
            for n in 0..=lists {
                tokio::select! {
                    () = list.reached() => {}
                    found = &mut takes => {
                        taken = Some(found);
                        break;
                    }
                }
                if n < lists {
                    let next = at.rig.memory.gate(&point);
                    std::mem::replace(&mut list, next).open();
                }
            }
            if let Some(taken) = taken {
                assert!(taken, "the source stayed");
                break;
            }
            let name = format!("{BUILDS}{LATER}");
            let doc = at.rig.builder.doc_get(&name).await.unwrap().unwrap();
            let gone = at.rig.builder.doc_delete(&name, doc.revision).await;
            gone.unwrap();
            list.open();
            assert!(!takes.await, "gone at list {lists}");
            lists += 1;
        }
        assert!(lists > 0);
    }

    /// Where the records do not show which attempt is the last, neither word is taken, and
    /// an `assign` does not end the wait past a word that is owed.
    #[tokio::test(start_paused = true)]
    async fn of_attempts_in_no_known_order_none_is_the_last() {
        for of in [BUILDS, RUNS] {
            let at = Unrun::new(of).await;
            let twin = changed(&at.record, |r| r["id"] = json!(LATER));
            at.rig.put(of, &twin).await;
            assert!(!at.takes(&at.card, &at.word).await, "{of}");
            assert!(!at.takes(&at.card, &at.word_of(LATER)).await, "{of}");
            assert!(!at.given_up().await, "{of}");
        }
    }

    #[test]
    fn a_build_comes_after_by_its_place_in_the_hubs_events() {
        let build = |evt: &str, seen: u64| json!({"admitted":{"evt":evt,"seen":seen}});
        let old = build("2026-12-01T00:00:00Z", 98);
        for (next, after) in [
            (build("2026-12-01T00:00:00Z", 103), true),
            (build("2026-12-01T00:00:00Z", 98), false),
            (build("2026-12-01T00:00:00Z", 9), false),
            // The stream was made again, and counts from the start.
            (build("2026-12-01T00:00:00.5Z", 3), true),
            (json!({}), false),
        ] {
            assert_eq!(came_after(BUILDS, &next, &old), after, "{next}");
            assert!(!came_after(BUILDS, &old, &json!({})));
        }
    }

    /// Each reason that a look at the records gives, with the ids that it compared. None of
    /// them ends the wait, and none has a text of the note or of a record.
    #[tokio::test(start_paused = true)]
    async fn each_refusal_has_its_own_reason() {
        type Edit = fn(&mut At);
        struct At {
            ask: Value,
            build: Value,
            run: Value,
            more: Vec<(&'static str, Value)>,
            /// What the note says otherwise than its record.
            said: fn(&mut Value),
            senders: Option<Senders>,
        }
        let test = || At {
            ask: json!({"id":"ask-a","kind":"test","ref":LATER}),
            build: build(FIRST, "iterate"),
            run: direct(LATER, LATER),
            more: Vec::new(),
            said: |_| (),
            senders: None,
        };
        let built = || At {
            ask: json!({"id":"ask-a","kind":"build","ref":FIRST}),
            run: Value::Null,
            ..test()
        };
        let ready = || At {
            ask: json!({"id":"ask-a","kind":"build","ref":FIRST,"expected":"release"}),
            build: ready_build(),
            run: release(LATER),
            ..test()
        };
        const GONE: fn() -> Value =
            || json!({"by":STRAY,"override":"over-1","at":"20261217T030000Z"});
        // A custom build whose tests run the artifacts of another one.
        fn packed(a: &mut At) {
            a.run["for"] = json!(STRAY);
            a.run["purpose"] = json!("custom");
            a.build["for"] = json!(STRAY);
            a.build["purpose"] = json!("custom");
            a.build["test"] = json!({"steps":["unit"]});
            let body = &mut a.build["asked"]["request"]["body"];
            body["for"] = json!(STRAY);
            body["purpose"] = json!("custom");
            body["test"] = json!({"steps":["unit"]});
        }
        // A Ready whose tests run on the host of its build.
        let roomed = || {
            let (build, run) = placed(FIRST, LATER, "build-a");
            At {
                build,
                run,
                ..ready()
            }
        };
        // The run has the result of another ask's run.
        fn reuses(a: &mut At, host: &str, platform: &str) {
            a.run["reused"] = json!({"from":STRAY,"host":host,"how":"pass"});
            let source = changed(&release(STRAY), |r| {
                r["asked"]["event"]["ask"] = json!("ask-b");
                r["host"] = json!(host);
                r["platform"] = json!(platform);
            });
            a.more = vec![(RUNS, source)];
        }
        let rows: Vec<(At, Edit, &str)> = vec![
            (
                built(),
                |a| a.said = |m| m["env"]["v"] = json!(3),
                "the bridge does not know this version of the note (ask ask-a)",
            ),
            (
                built(),
                |a| a.said = |m| m["body"]["steps"] = json!("private"),
                "the note is not by its contract (ask ask-a)",
            ),
            (
                test(),
                |a| a.run["id"] = json!(STRAY),
                "the run has no valid record (run LATER)",
            ),
            (
                ready(),
                |a| a.run["ready_rebuild"] = json!(true),
                "the run is fenced for a rebuild (run LATER, build FIRST)",
            ),
            (
                test(),
                |a| a.said = |m| m["body"]["host"] = json!("tester-b"),
                "the note differs from the run's record (run LATER)",
            ),
            (
                test(),
                |a| a.run["notify"] = json!("other"),
                "the run is for another seat (run LATER)",
            ),
            (
                test(),
                |a| a.run["replaced"] = GONE(),
                "the run's result is not in force (run LATER, successor STRAY)",
            ),
            (
                test(),
                |a| a.build["id"] = json!(STRAY),
                "the build has no valid record (build FIRST)",
            ),
            (
                built(),
                |a| a.build["notify"] = json!("other"),
                "the build is for another seat (build FIRST)",
            ),
            (
                built(),
                |a| a.said = |m| m["body"]["host"] = json!("build-b"),
                "the note differs from the build's record (build FIRST)",
            ),
            (
                test(),
                |a| a.build["status"] = json!("fail"),
                "the build of the run did not pass (run LATER, build FIRST)",
            ),
            (
                built(),
                |a| a.build["replaced"] = GONE(),
                "the build's result is not in force (build FIRST, successor STRAY)",
            ),
            (
                built(),
                |a| {
                    a.senders = Some(layout(true));
                    a.said = |m| m["env"]["sender"] = json!("builder.build-b");
                },
                "the sender is not the host of the work (sender build-b, noted host build-a, \
                recorded host build-a)",
            ),
            (
                test(),
                |a| a.ask["ref"] = json!(STRAY),
                "no record of the awaited run is of this ask (ask ask-a, awaited run STRAY, \
                 run LATER)",
            ),
            (
                test(),
                |a| {
                    a.ask["ref"] = json!(STRAY);
                    a.more = vec![(RUNS, direct(STRAY, STRAY))];
                },
                "the run does not answer for the awaited one (awaited run STRAY, run LATER)",
            ),
            (
                test(),
                |a| a.run["asked"]["request"]["body"]["build"] = json!(STRAY),
                "the test was asked of another build (run LATER, asked build STRAY, build FIRST)",
            ),
            (
                built(),
                |a| a.ask["ref"] = json!(STRAY),
                "no record of the awaited build is of this ask (ask ask-a, awaited build STRAY, \
                 build FIRST)",
            ),
            (
                built(),
                |a| {
                    a.ask["ref"] = json!(STRAY);
                    a.more = vec![(
                        BUILDS,
                        changed(&build(STRAY, "iterate"), |b| {
                            b["asked"]["request"]["body"]["id"] = json!(STRAY);
                        }),
                    )];
                },
                "the build does not answer for the awaited one (awaited build STRAY, build FIRST)",
            ),
            (
                built(),
                |a| a.build["asked"]["request"]["body"]["unit"] = json!("other"),
                "the build is of another target than the request (build FIRST)",
            ),
            (
                ready(),
                |a| a.run["reused"] = json!({"from":STRAY,"host":"tester-a","how":"pass"}),
                "the run's result is not in force (run LATER, reused run STRAY)",
            ),
            (
                ready(),
                |a| {
                    a.run["reused"] = json!({"from":STRAY,"host":"tester-a","how":"pass"});
                    a.more = vec![(
                        RUNS,
                        changed(&release(STRAY), |r| {
                            r["asked"]["event"]["ask"] = json!("ask-b");
                            r["ready_rebuild"] = json!(true);
                        }),
                    )];
                },
                "the reused run is fenced for a rebuild (run LATER, reused run STRAY)",
            ),
            (
                built(),
                |a| a.said = |m| m["env"]["about"]["issue"] = json!(13),
                "the note is of another task than the request (ask ask-a)",
            ),
            (
                built(),
                |a| a.build["asked"]["request"]["body"]["issue"] = json!(13),
                "the work is of another task than the request (ask ask-a, build FIRST)",
            ),
            (
                built(),
                |a| {
                    a.ask["expected"] = json!("build");
                    a.ask["for"] = json!(STRAY);
                },
                "the request is for other artifacts than the wait (ask ask-a, awaited artifacts \
                STRAY)",
            ),
            (
                built(),
                |a| a.ask["unit"] = json!("other"),
                "the request on record is not what the seat asked for (ask ask-a, requested work \
                 FIRST)",
            ),
            (
                test(),
                |a| a.run["unit"] = json!("other"),
                "the run differs from its build or its plan (run LATER, build FIRST)",
            ),
            (
                test(),
                |a| {
                    a.run.as_object_mut().unwrap().remove("builder");
                    a.said = |m| m["body"]["builder"] = json!("build-b");
                },
                "the note names another builder (build FIRST, noted builder build-b, build host \
                build-a)",
            ),
            (
                ready(),
                |a| a.run["asked"]["event"]["ask"] = json!("ask-b"),
                "the run was started for another ask or build (run LATER, ask ask-a, event ask \
                 ask-b, build FIRST, event build FIRST)",
            ),
            (
                ready(),
                |a| {
                    a.run.as_object_mut().unwrap().remove("builder");
                    a.build["asked"]["request"]["body"]["host"] = json!("build-a");
                },
                "the run does not state the host of its build (run LATER, build FIRST, build host \
                build-a)",
            ),
            (
                ready(),
                |a| a.run["asked"]["event"]["unit"] = json!("other"),
                "the run's plan is not the one asked for (run LATER, build FIRST)",
            ),
            (
                ready(),
                |a| a.run["retry_of"] = json!(STRAY),
                "the run did not take over from the one it names (run LATER, retried run STRAY)",
            ),
            (
                ready(),
                |a| a.run["asked"]["event"]["notify"] = json!("other"),
                "the run was started for another seat (run LATER)",
            ),
            (
                ready(),
                |a| a.more = vec![(RUNS, release(STRAY))],
                "the run is not the only result in force for its build (run LATER, build FIRST)",
            ),
            (
                test(),
                |a| a.run["for"] = json!(STRAY),
                "the run is of other artifacts than its build (noted artifacts STRAY, run \
                 artifacts STRAY)",
            ),
            (
                built(),
                |a| a.build["for"] = json!(STRAY),
                "the build is for other artifacts than its request (build FIRST, build artifacts \
                 STRAY)",
            ),
            (
                test(),
                |a| {
                    packed(a);
                },
                "the tested artifacts have no valid record (build FIRST, artifacts STRAY)",
            ),
            (
                test(),
                |a| {
                    packed(a);
                    a.more = vec![(
                        BUILDS,
                        changed(&build(STRAY, "iterate"), |b| {
                            b["replaced"] = changed(&GONE(), |r| r["by"] = json!(LATER));
                        }),
                    )];
                },
                "the tested artifacts are not in force (build FIRST, artifacts STRAY)",
            ),
            (
                built(),
                |a| {
                    let test = json!({"steps":["unit"]});
                    a.build["test"] = test.clone();
                    a.build["asked"]["request"]["body"]["test"] = test;
                },
                "the note is not the result that the request waits for (ask ask-a, work FIRST)",
            ),
            (
                ready(),
                |a| {
                    a.run.as_object_mut().unwrap().remove("tests");
                    a.said = |m| m["body"]["tests"] = json!({"passed":1,"failed":0,"skipped":0});
                },
                "the run's record is no clean release pass (run LATER)",
            ),
            (
                test(),
                |a| a.said = |m| m["body"]["build"] = json!(STRAY),
                "the run is of another build (run LATER, noted build STRAY, its build FIRST)",
            ),
            (
                built(),
                |a| a.said = |m| m["body"]["notify"] = json!("other"),
                "the note's result is for another seat (ask ask-a)",
            ),
            (
                test(),
                |a| a.run["asked"]["request"]["body"]["repo"] = json!("other"),
                "the run is of another repository than the request (run LATER)",
            ),
            (
                roomed(),
                |a| a.run["platform"] = json!("macos"),
                "the build and its tests are not of one platform (build FIRST, run LATER)",
            ),
            (
                roomed(),
                |a| a.run["host"] = json!("tester-a"),
                "the placed build and its tests are not of one host (build FIRST, build host \
                 build-a, noted host tester-a)",
            ),
            (
                roomed(),
                |a| reuses(a, "build-b", "linux"),
                "the reused work is not of the host of the build (work LATER, reused work STRAY)",
            ),
            (
                roomed(),
                |a| reuses(a, "build-a", "macos"),
                "the reused work is of another platform (work LATER, reused work STRAY)",
            ),
            (
                test(),
                |a| {
                    packed(a);
                    a.ask = json!({"id":"ask-a","kind":"build","ref":FIRST,"expected":"custom",
                        "for":STRAY});
                    let event = json!({"kind":"evt.builder.built","id":"built-1","build":FIRST,
                        "purpose":"custom","unit":"demo","ask":"ask-a","steps":["unit"],
                        "for":LATER,"notify":"desk"});
                    a.run["asked"] = json!({ "event": event });
                },
                "the run was started for other artifacts (run LATER, event artifacts LATER, \
                 build artifacts STRAY)",
            ),
        ];
        let mut all = BTreeSet::new();
        let count = rows.len();
        for (mut at, edit, why) in rows {
            edit(&mut at);
            let why = why
                .replace("FIRST", FIRST)
                .replace("LATER", LATER)
                .replace("STRAY", STRAY);
            let mut rig = Rig::new();
            if let Some(senders) = at.senders.take() {
                rig.bus.senders = senders;
            }
            rig.put(BUILDS, &at.build).await;
            let mut reply = of(&changed(&at.build, |b| b["id"] = json!(FIRST)));
            if at.run.is_object() {
                rig.put(RUNS, &at.run).await;
                reply = of(&changed(&at.run, |r| r["id"] = json!(LATER)));
            }
            for (of, record) in &at.more {
                rig.put(of, record).await;
            }
            let reply = sent(&reply, at.said);
            let value = changed(&desk(), |d| d["asks"] = json!([at.ask]));
            match weigh(&rig.bus, &value, &at.ask, &reply).await.unwrap() {
                Weighed::Refused(found) => assert_eq!(found.to_string(), why),
                Weighed::Proven(_) => panic!("proven: {why}"),
                Weighed::Unrelated => panic!("unrelated: {why}"),
            }
            let found = admit(&rig.bus, (OF, &value), None, &reply).await.unwrap();
            assert!(found.is_none(), "{why}");
            let health = rig.bus.bound.refusals.of("n-1").unwrap();
            assert_eq!(health, format!("not proven to answer ask-a: {why}"));
            all.insert(why.split(" (").next().unwrap().to_owned());
        }
        // The result that is replaced, and the one whose source is gone, are one reason.
        assert_eq!(all.len(), count - 1);
    }

    /// A note of another ask has no reason, a look that is not decided gives none, and a
    /// later proof clears the one that there is.
    #[tokio::test(start_paused = true)]
    async fn a_reason_goes_with_its_cause() {
        let rig = Rig::new();
        let refusals = &rig.bus.bound.refusals;
        let record = build(FIRST, "iterate");
        let value = changed(&desk(), |d| {
            d["asks"] = json!([{"id":"ask-a","kind":"build","ref":FIRST}]);
        });
        let look = async |msg: &Message| {
            let found = admit(&rig.bus, (OF, &value), None, msg).await.unwrap();
            found.map(|found| found.is_some())
        };
        let reply = of(&record);
        let other = sent(&reply, |m| m["env"]["about"]["ask"] = json!("ask-z"));
        assert_eq!(look(&other).await, Some(false));
        assert!(refusals.of("n-1").is_none());
        assert_eq!(look(&reply).await, None);
        let why =
            format!("not proven to answer ask-a: the build has no valid record (build {FIRST})");
        assert_eq!(refusals.of("n-1"), Some(why));
        rig.put(BUILDS, &record).await;
        assert_eq!(look(&reply).await, Some(true));
        assert!(refusals.of("n-1").is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_look_that_waits_for_the_index_gives_no_reason() {
        let rig = Rig::new();
        let (ask, good) = (
            json!({"id":"ask-a","kind":"build","ref":FIRST,"expected":"release"}),
            release(LATER),
        );
        rig.put(BUILDS, &ready_build()).await;
        rig.put(RUNS, &good).await;
        let value = changed(&desk(), |d| d["asks"] = json!([ask]));
        let _index = follow(&rig.bus);
        let found = weigh(&rig.bus, &value, &ask, &of(&good)).await;
        assert!(found.is_err_and(|error| error.is::<Pending>()));
        let found = admit(&rig.bus, (OF, &value), None, &of(&good)).await;
        assert!(found.unwrap().is_none());
        assert!(rig.bus.bound.refusals.of("n-1").is_none());
    }

    /// A record that changes while the note is checked is refused by its last read.
    #[tokio::test(start_paused = true)]
    async fn the_last_read_of_the_work_has_its_own_reasons() {
        let ask = json!({"id":"ask-a","kind":"build","ref":FIRST});
        let value = changed(&desk(), |d| d["asks"] = json!([ask]));
        let good = build(FIRST, "iterate");
        let replaced = json!({"by":STRAY,"override":"over-1","at":"20261217T030000Z"});
        for (next, why) in [
            (
                changed(&good, |b| b["id"] = json!(STRAY)),
                "the record of the work went during the check",
            ),
            (
                changed(&good, |b| b["replaced"] = replaced),
                "the work is no longer in force",
            ),
        ] {
            let rig = Rig::new();
            rig.put(BUILDS, &good).await;
            let name = format!("{BUILDS}{FIRST}");
            let at = rig.builder.doc_get(&name).await.unwrap().unwrap().revision;
            // The reads before the last one: the note's work, and the origin of the wait.
            let gates = [(); 2].map(|()| rig.memory.gate(&format!("get:{name}")));
            let reply = of(&good);
            let look = weigh(&rig.bus, &value, &ask, &reply);
            tokio::pin!(look);
            for (i, gate) in gates.iter().enumerate() {
                tokio::select! {
                    () = gate.reached() => {}
                    _ = &mut look => panic!("no read {i}: {why}"),
                }
                if i == 1 {
                    let put = rig.builder.doc_update(&name, next.clone(), at);
                    put.await.unwrap();
                }
                gate.open();
            }
            let Weighed::Refused(found) = look.await.unwrap() else {
                panic!("not refused: {why}");
            };
            assert_eq!(found.to_string(), format!("{why} (build {FIRST})"));
        }
    }

    /// The work that a result is reused from can lose its record after the look that found
    /// it in force.
    #[tokio::test(start_paused = true)]
    async fn a_reused_source_that_goes_has_its_own_reasons() {
        let reused = json!({"from":STRAY,"host":"build-a","how":"pass"});
        let (made, ran) = placed(FIRST, LATER, "build-a");
        let other = |of: &str| {
            let (b, r) = placed(STRAY, STRAY, "build-a");
            if of == BUILDS { b } else { r }
        };
        for (of, build, run, why) in [
            (
                RUNS,
                ready_build(),
                changed(&release(LATER), |r| r["reused"] = reused.clone()),
                format!("the reused run has no valid record (run {LATER}, reused run {STRAY})"),
            ),
            (
                BUILDS,
                changed(&made, |b| b["reused"] = reused.clone()),
                ran,
                format!("the reused work has no valid record (work {FIRST}, reused work {STRAY})"),
            ),
        ] {
            let rig = Rig::new();
            let source = changed(&other(of), |r| {
                let key = if of == BUILDS { "request" } else { "event" };
                if of == BUILDS {
                    r["asked"][key]["env"]["id"] = json!("ask-b");
                } else {
                    r["asked"][key]["ask"] = json!("ask-b");
                }
            });
            rig.put(BUILDS, &build).await;
            rig.put(RUNS, &run).await;
            rig.put(of, &source).await;
            let ask = placed_wait();
            let value = changed(&desk(), |d| d["asks"] = json!([ask]));
            let reply = self::of(&run);
            let gate = rig.memory.gate(&format!("get:{of}{STRAY}"));
            let look = weigh(&rig.bus, &value, &ask, &reply);
            tokio::pin!(look);
            tokio::select! {
                () = gate.reached() => {}
                _ = &mut look => panic!("no read: {why}"),
            }
            let hub = if of == RUNS {
                &rig.tester
            } else {
                &rig.builder
            };
            let name = format!("{of}{STRAY}");
            let at = hub.doc_get(&name).await.unwrap().unwrap().revision;
            let wrong = changed(&source, |r| r["id"] = json!(LATER));
            hub.doc_update(&name, wrong, at).await.unwrap();
            gate.open();
            let Weighed::Refused(found) = look.await.unwrap() else {
                panic!("not refused: {why}");
            };
            assert_eq!(found.to_string(), why);
        }
    }

    /// The word that work did not run is refused where its reason is not the one on record,
    /// and where a later attempt is there.
    #[tokio::test(start_paused = true)]
    async fn a_word_that_work_did_not_run_has_its_own_reasons() {
        for (of, kind) in [(BUILDS, "build"), (RUNS, "run")] {
            let at = Unrun::new(of).await;
            let id = at.record["id"].as_str().unwrap();
            let refused = async |word: &Value| {
                let found = weigh(&at.rig.bus, &at.card, at.ask(), &message(word)).await;
                match found.unwrap() {
                    Weighed::Refused(why) => why.to_string(),
                    _ => panic!("{of}: not refused"),
                }
            };
            let other = changed(&at.word, |w| w["body"]["reason"] = json!("private text"));
            let why = "the record says otherwise why the work did not run";
            assert_eq!(refused(&other).await, format!("{why} (work {id})"));

            let twin = changed(&at.record, |r| r["id"] = json!(LATER));
            at.rig.put(of, &twin).await;
            let why = "the work is not known to be the last attempt";
            assert_eq!(refused(&at.word).await, format!("{why} ({kind} {id})"));
        }
    }

    /// Each reason of a helper's report, with the ids that it compared.
    #[tokio::test(start_paused = true)]
    async fn each_refusal_of_a_report_has_its_own_reason() {
        const WORK: &str = "20261218-170500-9c2e41";
        const OTHER: &str = "20261218-170500-aa0000";
        struct At {
            ask: Value,
            /// The event that asked, and the issue that it is of.
            event: Option<Value>,
            issue: u64,
            said: fn(&mut Value),
        }
        let at = || At {
            ask: json!({"id":"ask-a","kind":"debug"}),
            event: Some(json!({"ask":"debug","run":WORK,"text":"Investigate"})),
            issue: 12,
            said: |_| (),
        };
        let rows = [
            (
                At {
                    ask: json!({"id":"ask-a","kind":"debug","ref":WORK,"ref_kind":"run"}),
                    said: |m| m["env"]["role"] = json!("test-writer"),
                    ..at()
                },
                "the report does not fit the ask that it cites (ask ask-a, asked work WORK, \
                 reported run WORK)",
            ),
            (
                At {
                    ask: json!({"id":"ask-a","kind":"debug","ref":WORK,"ref_kind":"run"}),
                    said: |m| m["body"]["run"] = json!(OTHER),
                    ..at()
                },
                "the report does not fit the ask that it cites (ask ask-a, asked work WORK, \
                 reported run OTHER)",
            ),
            // These pass as IDs of a message, and are none of a build or a run.
            (
                At {
                    ask: json!({"id":"ask-a","kind":"debug","ref":WORK,"ref_kind":"run"}),
                    said: |m| m["body"]["run"] = json!("private_text"),
                    ..at()
                },
                "the report does not fit the ask that it cites (ask ask-a, asked work WORK, \
                 reported run that is no id)",
            ),
            (
                At {
                    ask: json!({"id":"ask-a","kind":"debug","ref":WORK,"ref_kind":"run"}),
                    said: |m| m["body"]["build"] = json!("20261218-170500-secret"),
                    ..at()
                },
                "the report does not fit the ask that it cites (ask ask-a, asked work WORK, \
                 reported build that is no id, reported run WORK)",
            ),
            (
                At {
                    said: |m| m["env"]["v"] = json!(4),
                    ..at()
                },
                "the bridge does not know this version of the report (ask ask-a)",
            ),
            (
                At {
                    said: |m| m["body"]["head"] = json!("private text"),
                    ..at()
                },
                "the report is not by its contract (ask ask-a)",
            ),
            (
                At {
                    event: None,
                    ..at()
                },
                "the hub has no event that asked (ask ask-a)",
            ),
            (
                At {
                    event: Some(json!({"ask":"tests","build":WORK,"text":"Write"})),
                    ..at()
                },
                "the event of that id is not this ask (ask ask-a)",
            ),
            (
                At { issue: 13, ..at() },
                "the report is of another task than the ask (ask ask-a)",
            ),
            (
                At {
                    ask: json!({"id":"ask-a","kind":"debug","ref":OTHER}),
                    ..at()
                },
                "the event that asked names other work than the wait (ask ask-a, awaited work \
                 OTHER, asked work WORK)",
            ),
            (
                At {
                    said: |m| m["body"]["run"] = json!(OTHER),
                    ..at()
                },
                "the report is of other work than the ask (ask ask-a, asked work WORK, reported \
                 run OTHER)",
            ),
        ];
        for (at, why) in rows {
            let why = why.replace("WORK", WORK).replace("OTHER", OTHER);
            let rig = Rig::new();
            if let Some(body) = at.event {
                let about = json!({"repo":"demo","issue":at.issue});
                let event = Draft::new("evt.roles.asked", body)
                    .id("ask-a")
                    .from_seat("desk", "designer")
                    .about(serde_json::from_value(about).unwrap());
                rig.bus.hub.publish(event).await.unwrap();
            }
            let report = json!({"env":{"id":"n-1","kind":"note.report","v":1,
                "time":"20261218T000000Z","sender":"bridge.two","role":"debugger",
                "seat_parts":{"kind":"worker","role":"debug","repo":"demo","issue":12},
                "to":"desk","about":about()},
                "body":{"of":"debug","ask":"ask-a","run":WORK,"text":"private text"}});
            let report = message(&changed(&report, at.said));
            let value = changed(&desk(), |d| d["asks"] = json!([at.ask]));
            let found = admit(&rig.bus, (OF, &value), None, &report).await.unwrap();
            assert!(found.is_none(), "{why}");
            let health = rig.bus.bound.refusals.of("n-1").unwrap();
            assert_eq!(health, format!("not proven to answer ask-a: {why}"));
        }
    }

    /// The list of one command is of an earlier look. A retry can have come since, with a
    /// write to the attempt before it or alone, and also while a look lists and reads.
    #[tokio::test(start_paused = true)]
    async fn a_retry_after_the_list_of_a_snapshot_is_found() {
        #[derive(Debug, Clone, Copy, PartialEq)]
        enum When {
            /// The attempt before it had ended by the list.
            Alone,
            WithTheEnd,
            AfterTheFirstRead,
            /// Between the list of the names and the reads of those that are new.
            AfterTheNames,
        }
        use When::*;
        for of in [BUILDS, RUNS] {
            for when in [Alone, WithTheEnd, AfterTheFirstRead, AfterTheNames] {
                let case = format!("{of} {when:?}");
                let at = Unrun::new(of).await;
                let first = changed(&at.record, |r| {
                    r.as_object_mut().unwrap().remove("note_owed");
                    r["admitted"] = json!({"evt":"2026-12-01T00:00:00.5Z","seen":98});
                });
                let running = |r: &Value| changed(r, |r| r["status"] = json!("running"));
                let next = changed(&first, |r| {
                    r["id"] = json!("20261201-000000-aaaaaa");
                    place_after(of, r, &first);
                });
                let id = first["id"].as_str().unwrap();
                snapshot(&at.rig.bus, 2);
                if when == AfterTheNames {
                    // The list has a record, and not yet this one.
                    let (bus, hub) = (&at.rig.bus, &at.rig.memory);
                    let builds = bus.hub.doc_list(BUILDS, 2).await.unwrap();
                    hub.drop_docs();
                    for build in builds.iter().filter(|_| of == RUNS) {
                        at.rig.put(BUILDS, &build.value).await;
                    }
                    let other = changed(&first, |r| {
                        r["id"] = json!(STRAY);
                        match r["asked"].get_mut("request") {
                            Some(request) => request["env"]["id"] = json!("ask-z"),
                            None => r["asked"]["event"]["ask"] = json!("ask-z"),
                        }
                    });
                    at.rig.put(of, &other).await;
                    bus.bound.kin.listed(bus, of, "none").await.unwrap();
                    at.rig.put(of, &running(&first)).await;
                } else {
                    let ended = when == Alone;
                    let listed = if ended {
                        first.clone()
                    } else {
                        running(&first)
                    };
                    at.rig.put(of, &listed).await;
                    assert_eq!(at.given_up().await, ended, "{case}: this look lists");
                }
                let gate = match when {
                    Alone | WithTheEnd => None,
                    AfterTheFirstRead => Some(format!("get:{of}{id}")),
                    AfterTheNames => Some(format!("keys:{of}")),
                };
                let gate = gate.map(|point| at.rig.memory.gate(&point));
                let moves = async || {
                    if when != Alone {
                        at.rig.put(of, &first).await;
                    }
                    at.rig.put(of, &running(&next)).await;
                };
                let over = if let Some(gate) = gate {
                    let look = at.given_up();
                    tokio::pin!(look);
                    tokio::select! {
                        () = gate.reached() => {}
                        _ = &mut look => panic!("{case}: no such read"),
                    }
                    moves().await;
                    gate.open();
                    look.await
                } else {
                    moves().await;
                    at.given_up().await
                };
                assert!(!over, "{case}");
                at.rig.put(of, &next).await;
                assert!(at.given_up().await, "{case}: the retry is over too");
            }
        }
    }

    /// Where each look finds another attempt, the proof is given up after a few.
    #[tokio::test(start_paused = true)]
    async fn a_group_that_never_settles_proves_nothing() {
        struct Growing {
            inner: Arc<dyn Hub>,
            builder: Arc<dyn Hub>,
            last: Value,
            lists: Mutex<usize>,
        }
        #[async_trait::async_trait]
        impl scripted::Reads for Growing {
            async fn fetch(&self, id: &str) -> kit::hub::Result<Option<Message>> {
                self.inner.fetch(id).await
            }
            async fn doc_get(&self, name: &str) -> kit::hub::Result<Option<Doc>> {
                self.inner.doc_get(name).await
            }
            async fn stream_state(&self, of: &str) -> kit::hub::Result<kit::hub::StreamState> {
                self.inner.stream_state(of).await
            }
            /// Another attempt is there before each list.
            async fn doc_keys(&self, prefix: &str) -> kit::hub::Result<Vec<String>> {
                let n = {
                    let mut lists = self.lists.lock().unwrap();
                    *lists += 1;
                    *lists
                };
                assert!(n < 50, "no end");
                let next = changed(&self.last, |r| {
                    r["id"] = json!(format!("20261202-000000-{n:06}"));
                    r["admitted"]["seen"] = json!(100 + n);
                });
                let name = format!("{prefix}{}", next["id"].as_str().unwrap());
                self.builder.doc_create(&name, next).await?;
                self.inner.doc_keys(prefix).await
            }
        }
        let mut at = Unrun::new(BUILDS).await;
        let first = changed(&at.record, |r| {
            r.as_object_mut().unwrap().remove("note_owed");
            r["admitted"] = json!({"evt":"2026-12-01T00:00:00.5Z","seen":98});
        });
        at.rig.put(BUILDS, &first).await;
        let hub = Arc::new(scripted::Scripted(Growing {
            inner: at.rig.bus.hub.clone(),
            builder: at.rig.builder.clone(),
            last: first,
            lists: Default::default(),
        }));
        at.rig.bus.hub = hub.clone();
        snapshot(&at.rig.bus, 2);
        tuning::tests::capture();
        // Each attempt ended with no result, and one look at them all would say so.
        assert!(!at.given_up().await);
        let log = tuning::tests::captured();
        let why = "the records of its work changed at each look";
        assert!(log.trim_end().ends_with(why), "{log}");
        assert!(*hub.0.lists.lock().unwrap() <= READINGS + 1);
    }

    /// The hub's error can have text of a record, which neither the log nor health repeats.
    #[tokio::test(start_paused = true)]
    async fn an_unreadable_record_is_told_by_its_name_alone() {
        struct Garbled;
        #[async_trait::async_trait]
        impl scripted::Reads for Garbled {
            async fn doc_get(&self, _: &str) -> kit::hub::Result<Option<Doc>> {
                Err(kit::HubError::Invalid("private text".into()))
            }
        }
        let mut rig = Rig::new();
        rig.bus.hub = Arc::new(scripted::Scripted(Garbled));
        let ask = json!({"id":"ask-a","kind":"build","ref":FIRST});
        let value = changed(&desk(), |d| d["asks"] = json!([ask]));
        tuning::tests::capture();
        let reply = of(&build(FIRST, "iterate"));
        let found = admit(&rig.bus, (OF, &value), None, &reply).await.unwrap();
        assert!(found.is_none());
        assert!(!fruitless(&rig.bus, &value, &ask).await);
        let why = format!("a record that it rests on cannot be read (document {BUILDS}{FIRST})");
        let health = rig.bus.bound.refusals.of("n-1").unwrap();
        assert_eq!(health, format!("not proven to answer ask-a: {why}"));
        let log = tuning::tests::captured();
        for said in ["n-1 ends no wait of", "is not known to be over"] {
            let line = log.lines().find(|line| line.contains(said)).expect(said);
            assert!(line.ends_with(&why), "{line}");
        }
        assert!(!log.contains("private text"), "{log}");
    }

    /// A Ready release pass whose envelope omits or mismatches the head is refused with a
    /// reason rather than treated as unrelated.
    #[tokio::test(start_paused = true)]
    async fn a_ready_pass_with_bad_envelope_head_has_a_reason() {
        let rig = Rig::new();
        rig.put(BUILDS, &ready_build()).await;
        let run = release(LATER);
        rig.put(RUNS, &run).await;
        let ask = json!({"id":"ask-a","kind":"build","ref":FIRST,"purpose":"ready",
            "expected":"release","head":H1});
        let value = changed(&desk(), |d| d["asks"] = json!([ask]));
        let other_head = "2222222222222222222222222222222222222222";
        for (about, why) in [
            (
                about(),
                format!("the note states no head in its envelope (ask ask-a, run {LATER})"),
            ),
            (
                changed(&about(), |a| a["head"] = json!(other_head)),
                format!("the note's envelope head differs from its body (ask ask-a, run {LATER})"),
            ),
        ] {
            let reply = told(&run, about);
            let Weighed::Refused(found) = weigh(&rig.bus, &value, &ask, &reply).await.unwrap()
            else {
                panic!("not refused: {why}");
            };
            assert_eq!(found.to_string(), why);
            let admitted = admit(&rig.bus, (OF, &value), None, &reply).await.unwrap();
            assert!(admitted.is_none(), "{why}");
            assert_eq!(
                rig.bus.bound.refusals.of("n-1"),
                Some(format!("not proven to answer ask-a: {why}"))
            );
        }
    }
}
