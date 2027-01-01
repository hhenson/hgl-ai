//! The share of the processors that a build's steps get while others want them too
//! (hgl-ai#6634). On Linux the running steps of each build are in a slice of their own,
//! inside the slice of the builder's start, and both have a CPU weight. It is the build's
//! as it is now, so a gate that joins a running build or leaves it, and a changed setting,
//! change it without another launch. A weight holds nothing back and reserves nothing.
use super::figures::Rules;
use crate::{container::valid_slice, turn::Turn};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, OnceLock, Weak};

/// The build of an admitted step, and the number of its slice.
struct Placed {
    run: String,
    turn: Turn,
    place: usize,
}

/// The admitted steps, by the number of their permit. The steps of one build share a
/// slice. The next build takes the number of one that has no step left, so there are never
/// more slices than builds at a time, and none has to be stopped beside a launch.
#[derive(Default)]
struct Places(BTreeMap<u64, Placed>);

impl Places {
    fn enter(&mut self, step: u64, run: &str, turn: Turn) {
        let known = self.0.values().find(|p| p.run == run).map(|p| p.place);
        let place = known.unwrap_or_else(|| {
            let used: BTreeSet<usize> = self.0.values().map(|p| p.place).collect();
            (0..).find(|n| !used.contains(n)).expect("a free number")
        });
        let run = run.to_owned();
        self.0.insert(step, Placed { run, turn, place });
    }

    fn leave(&mut self, step: u64) {
        self.0.remove(&step);
    }

    /// The slice of `step`'s build in the slice `start`.
    fn slice(&self, step: u64, start: &str) -> Option<String> {
        within(start, self.0.get(&step)?.place)
    }

    /// The weight of each slice that has a step, and of `start` around them. What is beside
    /// `start` competes with it alone, so it has the sum of theirs, as far as systemd takes
    /// it: each build then has its own weight against what is outside, however many run.
    /// With no step it has that of a `build`.
    fn weights(
        &self,
        start: &str,
        (build, gate): (u32, u32),
        is_gate: impl Fn(&str, Turn) -> bool,
    ) -> BTreeMap<String, u32> {
        let mut weights = BTreeMap::new();
        for p in self.0.values() {
            let weight = if is_gate(&p.run, p.turn) { gate } else { build };
            weights.extend(within(start, p.place).map(|name| (name, weight)));
        }
        let sum = match weights.values().sum::<u32>() {
            0 => build,
            sum => sum.min(super::figures::MOST_CPU_WEIGHT),
        };
        weights.insert(start.to_owned(), sum);
        weights
    }
}

/// systemd puts `a-b.slice` in `a.slice`.
fn within(start: &str, place: usize) -> Option<String> {
    let stem = start.strip_suffix(".slice")?;
    Some(format!("{stem}-build_{place}.slice")).filter(|name| valid_slice(name))
}

/// The weights of the running steps' builds. The pool says what starts and ends. Its lock
/// may be held around a call here, and nothing here takes it.
pub(super) struct Weights {
    builds: Mutex<Builds>,
    /// From the first launch in a slice on.
    setter: OnceLock<Setter>,
}

struct Builds {
    places: Places,
    /// The builds that a gate has joined.
    joined: BTreeSet<String>,
    /// The weight of a build and that of a gate.
    figures: (u32, u32),
}

impl Weights {
    pub fn new(rules: &Rules) -> Arc<Self> {
        let builds = Builds {
            places: Places::default(),
            joined: BTreeSet::new(),
            figures: figures(rules),
        };
        Arc::new(Self {
            builds: Mutex::new(builds),
            setter: OnceLock::new(),
        })
    }

    /// `step` is admitted. Its launch sets the weights, in [`Self::slice_in`].
    pub fn enter(&self, step: u64, run: &str, turn: Turn) {
        self.builds.lock().unwrap().places.enter(step, run, turn);
    }

    pub fn leave(&self, step: u64) {
        self.change(|b| b.places.leave(step));
    }

    /// A gate has joined the build `run`, or left it.
    pub fn gate_attached(&self, run: &str, attached: bool) {
        self.change(|b| {
            if attached {
                b.joined.insert(run.to_owned());
            } else {
                b.joined.remove(run);
            }
        });
    }

    pub fn adjust(&self, rules: &Rules) {
        self.change(|b| b.figures = figures(rules));
    }

    /// The slice of `step`'s build, inside `start`, the slice of this start's commands. It
    /// gets its CPU weight while the step runs.
    pub fn slice_in(self: &Arc<Self>, step: u64, start: &str) -> Option<String> {
        let slice = self.builds.lock().unwrap().places.slice(step, start)?;
        let new = || Setter::new(start, Arc::downgrade(self));
        self.setter.get_or_init(new).wake();
        Some(slice)
    }

    /// The CPU weights of the slices with running steps in `start`, as the builds are now.
    pub fn within(&self, start: &str) -> BTreeMap<String, u32> {
        let builds = self.builds.lock().unwrap();
        let is_gate = |run: &str, turn| turn == Turn::Gate || builds.joined.contains(run);
        builds.places.weights(start, builds.figures, is_gate)
    }

    fn change(&self, change: impl FnOnce(&mut Builds)) {
        change(&mut self.builds.lock().unwrap());
        if let Some(setter) = self.setter.get() {
            setter.wake();
        }
    }
}

fn figures(rules: &Rules) -> (u32, u32) {
    (rules.build_cpu_weight, rules.gate_cpu_weight)
}

/// Sets the weights on a thread of its own: the service manager's answer holds up neither
/// a launch nor the pool.
struct Setter {
    /// The slice of the builder's start.
    start: String,
    wake: Sender<()>,
}

impl Setter {
    fn new(start: &str, weights: Weak<Weights>) -> Self {
        let (wake, wakes) = channel();
        if let Err(e) = std::thread::Builder::new()
            .name("cpu-weights".into())
            .spawn(move || follow(&wakes, &weights))
        {
            tracing::warn!("no CPU weights are set: {e}");
        }
        Self {
            start: start.to_owned(),
            wake,
        }
    }

    /// Something that the weights depend on has changed.
    fn wake(&self) {
        let _ = self.wake.send(());
    }
}

fn follow(wakes: &Receiver<()>, weights: &Weak<Weights>) {
    let mut set = BTreeMap::new();
    while wakes.recv().is_ok() {
        // One look answers for all that came meanwhile.
        while wakes.try_recv().is_ok() {}
        let Some(weights) = weights.upgrade() else {
            return;
        };
        let Some(setter) = weights.setter.get() else {
            continue;
        };
        let wanted = weights.within(&setter.start);
        apply(&mut set, wanted, crate::exec::launch::set_cpu_weight);
    }
}

/// Set each weight that is not `set` yet. One that fails is tried again at the next change.
fn apply(
    set: &mut BTreeMap<String, u32>,
    wanted: BTreeMap<String, u32>,
    to: impl Fn(&str, u32) -> bool,
) {
    for (slice, weight) in wanted {
        if set.get(&slice) == Some(&weight) {
            continue;
        }
        if to(&slice, weight) {
            set.insert(slice, weight);
        } else {
            set.remove(&slice);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    const START: &str = "app-hgl_ai_builder_a_1.slice";

    fn name(place: usize) -> String {
        format!("app-hgl_ai_builder_a_1-build_{place}.slice")
    }

    #[test]
    fn a_build_keeps_its_slice_and_the_next_one_takes_a_free_number() {
        let mut places = Places::default();
        places.enter(1, "a", Turn::Asked);
        places.enter(2, "b", Turn::Asked);
        places.enter(3, "a", Turn::Asked);
        let slice = |p: &Places, step| p.slice(step, START);
        assert_eq!(slice(&places, 1), Some(name(0)));
        assert_eq!(slice(&places, 2), Some(name(1)));
        assert_eq!(slice(&places, 3), Some(name(0)));
        places.leave(1);
        places.enter(4, "c", Turn::Asked);
        assert_eq!(slice(&places, 4), Some(name(2)));
        places.leave(3);
        places.enter(5, "d", Turn::Asked);
        assert_eq!(slice(&places, 5), Some(name(0)));
        assert_eq!(slice(&places, 1), None);
        // cap would take no such name.
        assert_eq!(places.slice(5, &format!("{}.slice", "a".repeat(245))), None);
    }

    #[test]
    fn the_slice_around_the_builds_has_the_sum_of_their_weights() {
        let mut places = Places::default();
        let weights = |p: &Places| p.weights(START, (100, 400), |_, turn| turn == Turn::Gate);
        let start = |weight: u32| (START.to_owned(), weight);
        assert_eq!(weights(&places), BTreeMap::from([start(100)]));
        places.enter(1, "a", Turn::Asked);
        assert_eq!(
            weights(&places),
            BTreeMap::from([start(100), (name(0), 100)])
        );
        places.enter(2, "b", Turn::Gate);
        assert_eq!(
            weights(&places),
            BTreeMap::from([start(500), (name(0), 100), (name(1), 400)])
        );
        // Another step of a build adds nothing.
        places.enter(3, "b", Turn::Gate);
        assert_eq!(weights(&places)[START], 500);
        places.leave(2);
        places.leave(3);
        assert_eq!(weights(&places)[START], 100);
    }

    /// All of them want the processors, and so do the authors beside the start.
    #[test]
    fn each_of_many_builds_has_more_than_all_authors_together() {
        const AUTHORS: f64 = 25.0;
        for builds in [1, 4, 5, 40] {
            for joined in [false, true] {
                for (build, gate) in [(100, 400), (10_000, 10_000)] {
                    let mut places = Places::default();
                    for n in 0..builds {
                        places.enter(n, &n.to_string(), Turn::Asked);
                    }
                    let is_gate = |run: &str, _| joined && run == "0";
                    let mut weights = places.weights(START, (build, gate), is_gate);
                    let start = weights.remove(START).unwrap();
                    assert!(start <= 10_000);
                    let inside: u32 = weights.values().sum();
                    // What a build gets for each part of the authors.
                    let share = |place| {
                        let own = f64::from(weights[&name(place)]) / f64::from(inside);
                        f64::from(start) * own / AUTHORS
                    };
                    for n in 0..weights.len() {
                        assert!(share(n) > 1.0, "{builds} {joined} {build}: {}", share(n));
                    }
                    if joined && builds > 1 && gate > build {
                        assert!(share(0) > share(1));
                    }
                }
            }
        }
    }

    #[test]
    fn only_a_changed_weight_is_set_and_a_failed_one_again() {
        let mut set = BTreeMap::new();
        let mut look = |weight: u32, works: bool| {
            let asked = RefCell::new(Vec::new());
            apply(
                &mut set,
                BTreeMap::from([("a".to_owned(), weight)]),
                |_, n| {
                    asked.borrow_mut().push(n);
                    works
                },
            );
            asked.into_inner()
        };
        assert_eq!(look(100, true), [100]);
        assert!(look(100, true).is_empty());
        assert_eq!(look(400, false), [400]);
        assert_eq!(look(400, true), [400]);
        assert!(look(400, true).is_empty());
    }
}
