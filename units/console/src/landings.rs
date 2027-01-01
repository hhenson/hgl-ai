//! The landings on each main, and which commit of it comes after which (hgl-ai#7985).
//!
//! The place of an event says nothing about the order of main: the lander can tell late of an
//! older merge. So an order is taken only from what the records say of the commits, and what
//! they leave open stays open.

use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroUsize,
};

use async_trait::async_trait;
use hgl_ai_kit::{
    EventStep, Hub, HubError, Message, Place, Time,
    hub::{EVENTS, is_head},
};

use crate::schema;

pub const LANDED: &str = "evt.lander.landed";

/// Places of the events that one read covers.
const STEPS: NonZeroUsize = NonZeroUsize::new(10_000).unwrap();

/// A landing that the lander told of.
#[derive(Clone, Debug, PartialEq)]
struct Landing {
    repo: String,
    pr: u64,
    merge: String,
    /// A later main, or the merge itself.
    main: String,
    previous: Option<String>,
}

impl Landing {
    /// `None`: not as its contract has it.
    fn of(m: &Message) -> Option<Self> {
        let merge = &m.body["merge"];
        let sha = |field: &str| merge[field].as_str().map(str::to_owned);
        let about = m.env.about.as_ref()?;
        // The schema of the body cannot see the head that landed.
        let head = about.head.as_deref()?;
        let whole = is_head(head) && head.bytes().any(|b| b != b'0');
        if !whole || !schema::accepts(&format!("{LANDED}.v{}", m.env.v), &m.body) {
            return None;
        }
        Some(Self {
            repo: about.repo.clone()?,
            pr: about.pr?,
            merge: sha("merge_commit")?,
            main: sha("resulting_main")?,
            previous: sha("previous_main"),
        })
    }
}

/// The events as a read of the landings needs them.
#[async_trait]
trait Events: Sync {
    /// When their stream was made, and its last place.
    async fn stream(&self) -> Result<(Time, u64), HubError>;
    async fn steps(
        &self,
        after: u64,
        through: u64,
        limit: NonZeroUsize,
    ) -> Result<Vec<EventStep>, HubError>;
}

#[async_trait]
impl Events for &dyn Hub {
    async fn stream(&self) -> Result<(Time, u64), HubError> {
        let state = self.stream_state(LANDED).await?;
        Ok((state.created, state.last))
    }

    async fn steps(
        &self,
        after: u64,
        through: u64,
        limit: NonZeroUsize,
    ) -> Result<Vec<EventStep>, HubError> {
        let [after, through] = [after, through].map(|seq| Place::new(EVENTS, seq));
        let filters = [LANDED.to_owned()];
        self.event_batch(&filters, &after, &through, limit).await
    }
}

/// The landings read. One goes when its event expires from the start of the stream, so that a
/// running console then counts as a new one does (hgl-ai#8064).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Landings {
    created: Option<Time>,
    /// The last place read.
    at: u64,
    /// An event is gone or cannot be read, so a landing can be missing. Nothing in the other
    /// events says that it was not a later one: the lander can have told of them late.
    missing: bool,
    /// Each by the place of its event. The event of one landing can come twice, and the second
    /// stays when the hub drops the first.
    all: BTreeMap<u64, Landing>,
}

impl Landings {
    /// Read on to the last event. It goes on from where a read that failed has stopped.
    pub async fn read(&mut self, hub: &dyn Hub) -> Result<(), HubError> {
        self.read_from(&hub).await
    }

    async fn read_from(&mut self, events: &impl Events) -> Result<(), HubError> {
        let (mut created, mut last) = events.stream().await?;
        loop {
            // The stream was made again.
            if self.created != Some(created) || self.at > last {
                *self = Self {
                    created: Some(created),
                    ..Self::default()
                };
            }
            while self.at < last {
                let steps = events.steps(self.at, last, STEPS).await?;
                let Some(at) = steps.last().and_then(EventStep::place).map(|p| p.seq) else {
                    let why = format!("no event after place {}", self.at);
                    return Err(HubError::Invalid(why));
                };
                steps.iter().for_each(|step| self.take(step));
                self.at = at;
            }
            self.drop_gone(events).await?;
            // Made again between two parts of this read: then they are of two streams.
            (created, last) = events.stream().await?;
            if self.created == Some(created) {
                return Ok(());
            }
        }
    }

    /// Let go of what the hub has dropped from the start of the stream since it was read.
    async fn drop_gone(&mut self, events: &impl Events) -> Result<(), HubError> {
        let first = events.steps(0, self.at, NonZeroUsize::MIN).await?;
        if let Some(EventStep::Gap { last, .. }) = first.first() {
            self.missing = true;
            while self
                .all
                .first_key_value()
                .is_some_and(|(at, _)| *at <= last.seq)
            {
                self.all.pop_first();
            }
        }
        Ok(())
    }

    fn take(&mut self, step: &EventStep) {
        let landing = match step {
            EventStep::Passed(_) | EventStep::End => return,
            EventStep::Gap { .. } | EventStep::Unread(_) => None,
            EventStep::Event(m) => Landing::of(m).map(|landing| (m.place.seq, landing)),
        };
        match landing {
            None => self.missing = true,
            Some((at, new)) => _ = self.all.insert(at, new),
        }
    }
}

/// What the records prove of the order of one repository's main.
pub struct Order<'a> {
    /// The landings of the repository. `None`: not read.
    landings: Option<Vec<&'a Landing>>,
    missing: bool,
    /// The merges that landings made.
    made: BTreeSet<&'a str>,
    /// Each commit with those that a record puts next after it, and next before it.
    after: BTreeMap<&'a str, BTreeSet<&'a str>>,
    before: BTreeMap<&'a str, BTreeSet<&'a str>>,
}

impl<'a> Order<'a> {
    /// `seen`: the commit of each build of a fixed main, with the tip that its builder saw. Two
    /// tips have no order by that: the times in a request are by the sender's clock.
    pub fn new(
        repo: &str,
        landings: Option<&'a Landings>,
        seen: impl Iterator<Item = (&'a str, &'a str)>,
    ) -> Self {
        // One landing is a pull request and a merge: several can share a merge.
        let of = |l: &'a Landings| -> Vec<_> {
            let mut told = BTreeSet::new();
            (l.all.values())
                .filter(|l| l.repo == repo && told.insert((l.pr, l.merge.as_str())))
                .collect()
        };
        let all = landings.map(of);
        let mut order = Self {
            missing: landings.is_some_and(|l| l.missing),
            made: all.iter().flatten().map(|l| l.merge.as_str()).collect(),
            after: BTreeMap::new(),
            before: BTreeMap::new(),
            landings: all.clone(),
        };
        for l in all.into_iter().flatten() {
            if let Some(previous) = &l.previous {
                order.follows(previous, &l.merge);
            }
            order.follows(&l.merge, &l.main);
        }
        seen.for_each(|(head, tip)| order.follows(head, tip));
        order
    }

    fn follows(&mut self, older: &'a str, newer: &'a str) {
        if older != newer {
            self.after.entry(older).or_default().insert(newer);
            self.before.entry(newer).or_default().insert(older);
        }
    }

    /// Whether any record gives the commit a place.
    pub fn knows(&self, commit: &str) -> bool {
        let steps = [&self.after, &self.before];
        self.made.contains(commit) || steps.iter().any(|of| of.contains_key(commit))
    }

    /// For each commit what was `tested` on later ones. It goes over the history once, from the
    /// newest commits back. What leads to records that contradict each other is not in it.
    pub fn tested_later(
        &self,
        tested: &BTreeMap<&'a str, BTreeSet<&'a str>>,
    ) -> BTreeMap<&'a str, BTreeSet<&'a str>> {
        let mut found: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        let mut left: BTreeMap<_, _> = self.after.iter().map(|(c, of)| (*c, of.len())).collect();
        let newest = self.before.keys().filter(|c| !left.contains_key(*c));
        let mut open: Vec<&str> = newest.copied().collect();
        while let Some(commit) = open.pop() {
            let mut units = found.get(commit).cloned().unwrap_or_default();
            units.extend(tested.get(commit).into_iter().flatten());
            for older in self.before.get(commit).into_iter().flatten() {
                found.entry(older).or_default().extend(&units);
                let waits = left.get_mut(older).expect("it has a later one");
                *waits -= 1;
                if *waits == 0 {
                    open.push(older);
                }
            }
        }
        found.retain(|commit, _| left.get(commit) == Some(&0));
        found
    }

    /// It goes over all that is before and after the commit: for the few that are shown.
    pub fn stand(&self, commit: &str) -> Stand<'a> {
        let (up, down) = (reach(&self.after, commit), reach(&self.before, commit));
        // Records that contradict each other prove nothing.
        let after: BTreeSet<_> = up.difference(&down).copied().collect();
        let count = self.landings.as_ref().and_then(|landings| {
            let later = landings.iter().filter(|l| after.contains(&*l.merge));
            let earlier = landings.iter().filter(|l| {
                l.merge == commit || (down.contains(&*l.merge) && !up.contains(&*l.merge))
            });
            let (later, earlier) = (later.count(), earlier.count());
            // No landing has a known place before or after it.
            if later + earlier == 0 {
                return None;
            }
            // A later commit that no landing made can be of one that was not told of.
            let open = later + earlier < landings.len() || !after.is_subset(&self.made);
            Some((later, open || self.missing))
        });
        Stand { after, count }
    }
}

/// Where a commit stands on its main.
pub struct Stand<'a> {
    after: BTreeSet<&'a str>,
    count: Option<(usize, bool)>,
}

impl Stand<'_> {
    /// Whether `other` is known to come after it.
    pub fn is_before(&self, other: &str) -> bool {
        self.after.contains(other)
    }

    /// The landings known to come after it, and whether there can be more. `None`: not known.
    pub fn count(&self) -> Option<(usize, bool)> {
        self.count
    }
}

/// Each commit to which `from` leads. Itself only where it leads back.
fn reach<'a>(steps: &BTreeMap<&'a str, BTreeSet<&'a str>>, from: &str) -> BTreeSet<&'a str> {
    let next = |of: &str| steps.get(of).into_iter().flatten().copied();
    let mut found = BTreeSet::new();
    let mut open: Vec<&str> = next(from).collect();
    while let Some(commit) = open.pop() {
        if found.insert(commit) {
            open.extend(next(commit));
        }
    }
    found
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Mutex;

    use hgl_ai_kit::{About, Draft, hub::memory::MemoryHub};
    use serde_json::json;

    use super::*;

    pub fn sha(c: char) -> String {
        c.to_string().repeat(40)
    }

    impl Landings {
        fn add(&mut self, new: Landing) {
            let last = self.all.keys().next_back();
            self.all.insert(last.map_or(1, |at| at + 1), new);
        }

        /// The next event: pull request `pr` landed by `merge`, with what it says of main.
        pub fn land(&mut self, pr: u64, merge: char, main: char, previous: Option<char>) {
            self.add(Landing {
                repo: "demo".into(),
                pr,
                merge: sha(merge),
                main: sha(main),
                previous: previous.map(sha),
            });
        }

        /// A landing of one merge onto another.
        pub fn follow(&mut self, pr: u64, merge: &str, previous: &str) {
            self.add(Landing {
                repo: "demo".into(),
                pr,
                merge: merge.into(),
                main: merge.into(),
                previous: Some(previous.into()),
            });
        }

        /// Landings `a`, `b`, `c` and so on, one onto the other.
        pub fn chain(commits: &str) -> Self {
            let mut landings = Self::default();
            let mut previous = '0';
            for (pr, c) in (1..).zip(commits.chars()) {
                landings.land(pr, c, c, Some(previous));
                previous = c;
            }
            landings
        }

        fn count(&self, commit: char) -> Option<(usize, bool)> {
            let order = Order::new("demo", Some(self), std::iter::empty());
            order.stand(&sha(commit)).count()
        }
    }

    #[test]
    fn landings_are_counted_from_any_commit_that_they_name() {
        let mut landings = Landings::chain("abcd");
        // `b` and `c` landed as one train, which ended at `c`.
        landings.all.get_mut(&2).unwrap().main = sha('c');
        for (commit, later) in [('a', 3), ('b', 2), ('c', 1), ('d', 0), ('0', 4)] {
            assert_eq!(landings.count(commit), Some((later, false)), "{commit}");
        }
        assert_eq!(landings.count('e'), None);
        let other = Order::new("other", Some(&landings), std::iter::empty());
        assert_eq!(other.stand(&sha('a')).count(), None);
        // One that cannot be read can have come after any of them.
        landings.missing = true;
        assert_eq!(landings.count('b'), Some((2, true)));
        assert_eq!(landings.count('d'), Some((0, true)));
    }

    #[test]
    fn an_older_merge_that_is_told_of_late_has_its_own_place() {
        let mut landings = Landings::default();
        landings.land(2, 'b', 'b', None);
        landings.land(1, 'a', 'b', None);
        assert_eq!(landings.count('a'), Some((1, false)));
        assert_eq!(landings.count('b'), Some((0, false)));
    }

    #[test]
    fn what_the_events_leave_open_is_told() {
        // Nothing says how the two are to each other.
        let mut landings = Landings::default();
        landings.land(1, 'a', 'a', None);
        landings.land(2, 'b', 'b', None);
        assert_eq!(landings.count('a'), Some((0, true)));
        assert_eq!(landings.count('b'), Some((0, true)));
        // `c` is later than `b`, and no landing that made it is told of.
        let mut landings = Landings::default();
        landings.land(1, 'b', 'c', None);
        assert_eq!(landings.count('b'), Some((0, true)));
        // Two that each are said to be the older prove nothing.
        let mut landings = Landings::default();
        landings.land(1, 'a', 'b', None);
        landings.land(2, 'b', 'a', None);
        assert_eq!(landings.count('a'), Some((0, true)));
    }

    #[test]
    fn pull_requests_that_share_a_merge_are_each_a_landing() {
        let mut landings = Landings::chain("a");
        for pr in [7, 8, 8] {
            landings.land(pr, 'b', 'b', Some('a'));
        }
        assert_eq!(landings.count('a'), Some((2, false)));
    }

    #[test]
    fn what_was_tested_later_is_found_over_the_whole_history() {
        let landings = Landings::chain("abcd");
        let commits = ['a', 'b', 'c', 'd', 'x'].map(sha);
        let [a, b, c, d, x] = commits.each_ref().map(String::as_str);
        // A builder saw `c` while it was given `x`, which no landing names.
        let order = Order::new("demo", Some(&landings), [(x, c)].into_iter());
        let units = |of: &[&'static str]| BTreeSet::from_iter(of.iter().copied());
        let tested = BTreeMap::from([(b, units(&["cli"])), (d, units(&["kit"]))]);
        let later = order.tested_later(&tested);
        assert_eq!(later[a], units(&["cli", "kit"]));
        for commit in [b, c, x] {
            assert_eq!(later[commit], units(&["kit"]), "{commit}");
        }
        assert!(!later.contains_key(d));
        assert!(order.knows(x) && !order.knows(&sha('e')));

        // `c` is said to be both: nothing before it is known to be older than `d`.
        let order = Order::new("demo", Some(&landings), [(d, c)].into_iter());
        assert!(order.tested_later(&tested).is_empty());
    }

    fn landed(head: char, merge: char) -> Draft {
        landing(head, merge, '9')
    }

    fn landed_on(merge: char, previous: char) -> Draft {
        landing('1', merge, previous)
    }

    fn landing(head: char, merge: char, previous: char) -> Draft {
        let body = json!({ "mark": "rules", "units": [], "merge": {
            "merge_commit": sha(merge), "resulting_main": sha(merge),
            "previous_main": sha(previous),
        } });
        Draft::new(LANDED, body).about(About {
            repo: Some("demo".into()),
            pr: Some(7),
            head: Some(sha(head)),
            ..About::default()
        })
    }

    #[tokio::test]
    async fn an_event_whose_head_is_all_zeros_is_no_landing() {
        let hub = MemoryHub::scripted().0;
        let lander = hub.connect("lander");
        lander.publish(landed('1', 'a')).await.unwrap();
        lander.publish(landed('0', 'b')).await.unwrap();
        let mut landings = Landings::default();
        landings.read(&hub.connect("console")).await.unwrap();
        assert_eq!(landings.all.len(), 1);
        assert!(landings.missing);
    }

    #[tokio::test]
    async fn a_late_event_does_not_hide_that_one_is_missing() {
        // `a` landed, then `b`, whose event is gone, and only then `a` is told of.
        let hub = MemoryHub::scripted().0;
        let lander = hub.connect("lander");
        let gone = lander.publish(landed('1', 'b')).await.unwrap();
        lander.publish(landed('1', 'a')).await.unwrap();
        hub.remove(&gone.place);
        let mut landings = Landings::default();
        landings.read(&hub.connect("console")).await.unwrap();
        assert_eq!(landings.count('a'), Some((0, true)));
    }

    #[tokio::test]
    async fn a_console_that_read_an_event_before_the_hub_dropped_it_counts_as_a_new_one() {
        let hub = MemoryHub::scripted().0;
        let lander = hub.connect("lander");
        let console = hub.connect("console");
        let mut places = Vec::new();
        // `a` is told of twice, the second time with another main before it.
        let second = landed_on('a', '8');
        let sent = [
            landed('1', 'a'),
            landed_on('b', 'a'),
            second,
            landed_on('c', 'b'),
        ];
        for event in sent {
            places.push(lander.publish(event).await.unwrap().place);
        }
        let mut running = Landings::default();
        running.read(&console).await.unwrap();
        assert_eq!(running.count('a'), Some((2, false)));

        // No new event comes: what is read already is let go of all the same.
        for (gone, a, held) in [
            (0, Some((2, true)), 3),
            (1, Some((0, true)), 2),
            (2, None, 1),
            (3, None, 0),
        ] {
            hub.remove(&places[gone]);
            running.read(&console).await.unwrap();
            let mut new = Landings::default();
            new.read(&console).await.unwrap();
            assert_eq!(running, new, "{gone}");
            assert_eq!(running.count('a'), a, "{gone}");
            assert_eq!(running.all.len(), held, "{gone}");
        }

        // It goes on with the next one.
        lander.publish(landed_on('d', 'c')).await.unwrap();
        running.read(&console).await.unwrap();
        assert_eq!(running.count('c'), Some((1, true)));
    }

    /// A stream that is made again after its first part is read.
    struct Remade(Mutex<usize>, [Vec<EventStep>; 2]);

    #[async_trait]
    impl Events for Remade {
        async fn stream(&self) -> Result<(Time, u64), HubError> {
            let made = usize::from(*self.0.lock().unwrap() > 0);
            let created = Time::UNIX_EPOCH + chrono::Duration::seconds(made as i64);
            Ok((created, self.1[made].len() as u64))
        }

        async fn steps(
            &self,
            after: u64,
            _: u64,
            _: NonZeroUsize,
        ) -> Result<Vec<EventStep>, HubError> {
            let mut reads = self.0.lock().unwrap();
            let of = &self.1[usize::from(*reads > 0)];
            *reads += 1;
            Ok(vec![of[after as usize].clone()])
        }
    }

    #[tokio::test]
    async fn a_stream_that_is_made_again_during_a_read_is_read_from_its_start() {
        let mut streams = [Vec::new(), Vec::new()];
        for (stream, merges) in streams.iter_mut().zip([['a', 'b'], ['c', 'd']]) {
            let hub = MemoryHub::scripted().0;
            for merge in merges {
                let sent = hub.connect("lander").publish(landed('1', merge)).await;
                let found = hub.connect("console").read_at(&sent.unwrap().place).await;
                stream.push(EventStep::Event(Box::new(found.unwrap().unwrap())));
            }
        }
        let mut landings = Landings::default();
        let events = Remade(Mutex::default(), streams);
        landings.read_from(&events).await.unwrap();
        let merges: Vec<_> = landings.all.values().map(|l| l.merge.clone()).collect();
        assert_eq!(merges, [sha('c'), sha('d')]);
    }
}
