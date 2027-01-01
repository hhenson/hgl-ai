//! The landings on each main, and which commit of it comes after which (hgl-ai#7985).
//!
//! The place of an event says nothing about the order of main: the lander can tell late of an
//! older merge. So an order is taken only from what the records say of the commits, and what
//! they leave open stays open.

use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use hgl_ai_kit::{
    EventStep, Hub, HubError, Message, Place, Time,
    hub::{EVENTS, is_head},
};

use crate::schema;

pub const LANDED: &str = "evt.lander.landed";

/// Places of the events that one read covers.
const STEPS: std::num::NonZeroUsize = std::num::NonZeroUsize::new(10_000).unwrap();

/// A landing that the lander told of.
#[derive(Clone, Debug, PartialEq)]
struct Landing {
    place: u64,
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
            place: m.place.seq,
            repo: about.repo.clone()?,
            pr: about.pr?,
            merge: sha("merge_commit")?,
            main: sha("resulting_main")?,
            previous: sha("previous_main"),
        })
    }

    fn names(&self, commit: &str) -> bool {
        self.merge == commit || self.main == commit || self.previous.as_deref() == Some(commit)
    }
}

/// The events as a read of the landings needs them.
#[async_trait]
trait Events: Sync {
    /// When their stream was made, and its last place.
    async fn stream(&self) -> Result<(Time, u64), HubError>;
    async fn steps(&self, after: u64, through: u64) -> Result<Vec<EventStep>, HubError>;
}

#[async_trait]
impl Events for &dyn Hub {
    async fn stream(&self) -> Result<(Time, u64), HubError> {
        let state = self.stream_state(LANDED).await?;
        Ok((state.created, state.last))
    }

    async fn steps(&self, after: u64, through: u64) -> Result<Vec<EventStep>, HubError> {
        let [after, through] = [after, through].map(|seq| Place::new(EVENTS, seq));
        let filters = [LANDED.to_owned()];
        self.event_batch(&filters, &after, &through, STEPS).await
    }
}

/// Every landing that the hub still has.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Landings {
    created: Option<Time>,
    /// The last place read.
    at: u64,
    /// The last place at which a landing can be missing.
    unsure: u64,
    all: Vec<Landing>,
    /// The repository, pull request and merge of each, which is what one landing is: several
    /// can share a merge, and the event of one can come twice.
    told: BTreeSet<(String, u64, String)>,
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
                let steps = events.steps(self.at, last).await?;
                let Some(at) = steps.last().and_then(EventStep::place).map(|p| p.seq) else {
                    let why = format!("no event after place {}", self.at);
                    return Err(HubError::Invalid(why));
                };
                steps.iter().for_each(|step| self.take(step));
                self.at = at;
            }
            // Made again between two parts of this read: then they are of two streams.
            (created, last) = events.stream().await?;
            if self.created == Some(created) {
                return Ok(());
            }
        }
    }

    fn take(&mut self, step: &EventStep) {
        let landing = match step {
            EventStep::Passed(_) | EventStep::End => return,
            EventStep::Gap { .. } | EventStep::Unread(_) => None,
            EventStep::Event(m) => Landing::of(m),
        };
        match landing {
            None => self.unsure = step.place().map_or(self.unsure, |p| p.seq),
            Some(new) => self.add(new),
        }
    }

    fn add(&mut self, new: Landing) {
        let one = (new.repo.clone(), new.pr, new.merge.clone());
        if self.told.insert(one) {
            self.all.push(new);
        }
    }
}

/// The tip of main that a builder saw when it took a request: between when that was sent and
/// until when it held, both by the clock of who asked.
#[derive(Clone, Debug, PartialEq)]
pub struct Seen {
    pub main: String,
    pub from: String,
    pub until: String,
}

/// What the records prove of the order of one repository's main.
pub struct Order<'a> {
    /// The landings of the repository. `None`: not read.
    landings: Option<Vec<&'a Landing>>,
    unsure: u64,
    after: BTreeMap<&'a str, BTreeSet<&'a str>>,
    before: BTreeMap<&'a str, BTreeSet<&'a str>>,
}

impl<'a> Order<'a> {
    /// `seen`: the commit of each build of a fixed main, with the tip that its builder saw.
    pub fn new(
        repo: &str,
        landings: Option<&'a Landings>,
        seen: impl Iterator<Item = (&'a str, &'a Seen)>,
    ) -> Self {
        let of = |l: &'a Landings| l.all.iter().filter(|l| l.repo == repo).collect();
        let mut order = Self {
            landings: landings.map(of),
            unsure: landings.map_or(0, |l| l.unsure),
            after: BTreeMap::new(),
            before: BTreeMap::new(),
        };
        for l in order.landings.clone().into_iter().flatten() {
            if let Some(previous) = &l.previous {
                order.follows(previous, &l.merge);
            }
            order.follows(&l.merge, &l.main);
        }
        // Main only goes on. So of two tips the one is not the older that was seen after the
        // other, which is known where the one request was over before the other was sent.
        let mut tips: BTreeMap<&str, (&str, &str)> = BTreeMap::new();
        for (head, at) in seen {
            order.follows(head, &at.main);
            let (first, last) = tips.entry(&at.main).or_insert((&at.until, &at.from));
            *first = (*first).min(&at.until);
            *last = (*last).max(&at.from);
        }
        for (older, (first, _)) in &tips {
            for (newer, _) in tips.iter().filter(|(_, (_, last))| first < last) {
                order.follows(older, newer);
            }
        }
        order
    }

    fn follows(&mut self, older: &'a str, newer: &'a str) {
        if older != newer {
            self.after.entry(older).or_default().insert(newer);
            self.before.entry(newer).or_default().insert(older);
        }
    }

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
            let made: BTreeSet<_> = landings.iter().map(|l| l.merge.as_str()).collect();
            let first = landings
                .iter()
                .find(|l| l.names(commit))
                .map_or(0, |l| l.place);
            let more =
                later + earlier < landings.len() || !after.is_subset(&made) || self.unsure > first;
            Some((later, more))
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
        /// The next event: pull request `pr` landed by `merge`, with what it says of main.
        pub fn land(&mut self, pr: u64, merge: char, main: char, previous: Option<char>) {
            self.at += 10;
            self.add(Landing {
                place: self.at,
                repo: "demo".into(),
                pr,
                merge: sha(merge),
                main: sha(main),
                previous: previous.map(sha),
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
        landings.all[1].main = sha('c');
        for (commit, later) in [('a', 3), ('b', 2), ('c', 1), ('d', 0), ('0', 4)] {
            assert_eq!(landings.count(commit), Some((later, false)), "{commit}");
        }
        assert_eq!(landings.count('e'), None);
        let other = Order::new("other", Some(&landings), std::iter::empty());
        assert_eq!(other.stand(&sha('a')).count(), None);
        // A landing that cannot be read can be missing after `c`, which was main
        // before it, and not after `d`, which came later.
        landings.unsure = 25;
        assert_eq!(landings.count('c'), Some((1, true)));
        assert_eq!(landings.count('d'), Some((0, false)));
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
    fn of_two_tips_the_one_seen_later_is_the_newer() {
        let seen = |main, from: &str, until: &str| Seen {
            main: sha(main),
            from: from.into(),
            until: until.into(),
        };
        let landings = Landings::chain("ab");
        let (b, x) = (sha('b'), sha('x'));
        for (from, known) in [("20270101T010500Z", true), ("20270101T010100Z", false)] {
            let all = [
                seen('b', "20270101T010000Z", "20270101T010200Z"),
                seen('x', from, "20270101T010700Z"),
            ];
            let order = Order::new("demo", Some(&landings), [&*b, &*x].into_iter().zip(&all));
            assert_eq!(order.stand(&b).is_before(&x), known, "{from}");
            assert!(!order.stand(&x).is_before(&b));
            let count = known.then_some((0, false));
            assert_eq!(
                order.stand(&x).count().map(|(n, _)| n),
                count.map(|(n, _)| n)
            );
        }
    }

    fn landed(head: char, merge: char) -> Draft {
        let body = json!({ "mark": "rules", "units": [], "merge": {
            "merge_commit": sha(merge), "resulting_main": sha(merge), "previous_main": sha('9'),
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
        let bad = lander.publish(landed('0', 'b')).await.unwrap();
        let mut landings = Landings::default();
        landings.read(&hub.connect("console")).await.unwrap();
        assert_eq!(landings.all.len(), 1);
        assert_eq!(landings.unsure, bad.place.seq);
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

        async fn steps(&self, after: u64, _: u64) -> Result<Vec<EventStep>, HubError> {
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
        let merges: Vec<_> = landings.all.iter().map(|l| l.merge.clone()).collect();
        assert_eq!(merges, [sha('c'), sha('d')]);
    }
}
