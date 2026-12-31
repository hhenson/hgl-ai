use super::Mark::{Fresh, Proved, Rejected};
use super::*;
use crate::slots::retired;
use Health::{Bad, Good, Unknown};
use Selection::{Active, Failed, Starting, Switching};
use Service::{Runs, Stopped, Stopping};
use Slot::{A, B};
use Step::*;

fn slot(release: &str, service: Service, boots: bool, health: Health) -> Found {
    Found {
        release: (!release.is_empty()).then(|| release.into()),
        mark: Proved,
        service,
        boots,
        health,
    }
}

/// Slot a is in charge with `v2`, and `v1` was before it.
fn rest() -> Seen {
    Seen {
        a: slot("v2", Runs, true, Good),
        b: slot("v1", Stopped, false, Unknown),
        journal: Some(Active(A)),
    }
}

/// The same just after its roll: the old process still works.
fn ending() -> Seen {
    rest_but(|seen| seen.b.service = Stopping)
}

fn rest_but(change: impl Fn(&mut Seen)) -> Seen {
    let mut seen = rest();
    change(&mut seen);
    seen
}

/// A host. The releases in `bad` never get healthy.
#[derive(Clone)]
struct World {
    seen: Seen,
    bad: Vec<&'static str>,
}

impl World {
    fn new(seen: Seen, bad: &[&'static str]) -> Self {
        let bad = bad.to_vec();
        Self { seen, bad }
    }

    fn slot(&mut self, slot: Slot) -> &mut Found {
        match slot {
            A => &mut self.seen.a,
            B => &mut self.seen.b,
        }
    }

    /// The slot, for a step that needs it so.
    fn that(&mut self, slot: Slot, service: Service, step: &Step) -> &mut Found {
        let found = self.slot(slot);
        assert_eq!(found.service, service, "{step:?}");
        found
    }

    /// False if the step fails. One that Windows could not do is a panic.
    fn step(&mut self, step: &Step) -> bool {
        match step {
            Journal(selection) => self.seen.journal = Some(*selection),
            Put(at, release) => {
                let found = self.that(*at, Stopped, step);
                (found.release, found.mark) = (Some(release.clone()), Fresh);
            }
            Mark(at, mark) => {
                let found = self.slot(*at);
                assert!(*mark != Proved || found.health == Good, "{step:?}");
                found.mark = *mark;
            }
            Copy(at) => {
                let release = self.slot(at.other()).release.clone();
                assert!(release.is_some(), "{step:?}");
                let found = self.that(*at, Stopped, step);
                (found.release, found.mark) = (release, Fresh);
            }
            Clear(at) => {
                let found = self.that(*at, Stopped, step);
                (found.release, found.mark) = (None, Fresh);
            }
            Boots(at, boots) => self.slot(*at).boots = *boots,
            Start(at) => {
                let found = self.that(*at, Stopped, step);
                assert!(found.release.is_some(), "{step:?}");
                (found.service, found.health) = (Runs, Unknown);
            }
            Healthy(at) => {
                let release = self.that(*at, Runs, step).release.clone().unwrap();
                let good = !self.bad.contains(&release.as_str());
                self.slot(*at).health = if good { Good } else { Bad };
                return good;
            }
            Stop(at) => self.that(*at, Runs, step).service = Stopping,
            Ended(at) | End(at) => {
                let found = self.slot(*at);
                (found.service, found.health) = (Stopped, Unknown);
            }
        }
        true
    }

    fn run(&mut self, steps: &[Step]) -> bool {
        steps.iter().all(|step| self.step(step))
    }

    /// Windows starts what boots, and a slot that the journal retired ends by itself.
    fn reboot(&mut self) {
        let text = match self.seen.journal.unwrap() {
            Selection::Legacy => unreachable!(),
            Active(slot) => slot.letter().to_owned(),
            Starting(slot) => format!("start {}", slot.letter()),
            Switching(slot) => format!("switch {}", slot.letter()),
            Failed(slot) => format!("fail {}", slot.letter()),
        };
        for at in [A, B] {
            let found = self.slot(at);
            let runs = found.boots && found.release.is_some() && !retired(at, Some(&text));
            found.service = if runs { Runs } else { Stopped };
            found.health = Unknown;
        }
    }

    /// Mend until nothing is left to mend. A start that fails takes another round. With no
    /// program at all only a roll helps.
    fn mended(mut self) -> Seen {
        for _ in 0..4 {
            let steps = mend(&self.seen).unwrap_or_else(|why| {
                assert!(matches!(why, Refused::NoProgram(_)), "{why}");
                vec![]
            });
            if steps.is_empty() {
                return self.seen;
            }
            self.run(&steps);
        }
        panic!("no end: {:?}", self.seen);
    }
}

/// Where a cut can leave the host: after each step but the last, or after the one that failed.
/// Each with and without a restart of the host.
fn cuts(world: &World, steps: &[Step]) -> Vec<(String, World)> {
    let mut all = vec![];
    let mut now = world.clone();
    for (n, step) in steps.iter().enumerate() {
        let went_on = now.step(step);
        if n + 1 < steps.len() || !went_on {
            let mut booted = now.clone();
            booted.reboot();
            all.push((format!("cut after {step:?}"), now.clone()));
            all.push((format!("restart after {step:?}"), booted));
        }
        if !went_on {
            break;
        }
    }
    all
}

/// Each command that is possible at the start.
fn commands(start: &Seen) -> Vec<Vec<Step>> {
    let plans = [roll(start, "v3"), back(start)];
    let plans: Vec<_> = plans.into_iter().flatten().collect();
    assert!(!plans.is_empty());
    plans
}

#[test]
fn a_roll_retires_the_old_slot_once_the_new_one_is_healthy() {
    let steps = roll(&rest(), "v3").unwrap();
    let want = [
        Journal(Starting(B)),
        Put(B, "v3".into()),
        Start(B),
        Healthy(B),
        Boots(B, true),
        Journal(Switching(B)),
        Stop(A),
        Journal(Active(B)),
        Boots(A, false),
        Mark(B, Proved),
    ];
    assert_eq!(steps, want);
    let mut world = World::new(rest(), &[]);
    assert!(world.run(&steps));
    let want = Look {
        in_charge: Some(B),
        before: Some("v2".into()),
        ending: Some(A),
        needs: Needs::Nothing,
    };
    assert_eq!(look(&world.seen), want);
}

#[test]
fn back_starts_the_version_before_beside_the_one_in_charge() {
    let steps = back(&rest()).unwrap();
    assert_eq!(steps[..2], [Journal(Starting(B)), Start(B)]);
    let mut world = World::new(rest(), &[]);
    assert!(world.run(&steps));
    assert_eq!(world.seen.journal, Some(Active(B)));
    assert_eq!(world.seen.b, slot("v1", Runs, true, Good));
}

/// Workflow 6 of the design: a roll-back does not wait for the old process.
#[test]
fn back_leaves_an_old_process_that_still_works_alone() {
    let steps = back(&ending()).unwrap();
    let want = [
        Mark(A, Rejected),
        End(A),
        Copy(A),
        Start(A),
        Healthy(A),
        Mark(A, Proved),
    ];
    assert_eq!(steps, want);
    let mut world = World::new(ending(), &[]);
    assert!(world.run(&steps));
    assert_eq!(world.seen.a, slot("v1", Runs, true, Good));
    assert_eq!(world.seen.b, ending().b);
    assert_eq!(back(&world.seen), Err(Refused::NoWayBack));
}

#[test]
fn each_cut_of_a_back_beside_an_old_process_leads_to_mend_which_ends_it() {
    for bad in [&[][..], &["v1"]] {
        let world = World::new(ending(), bad);
        for (cut, found) in cuts(&world, &back(&ending()).unwrap()) {
            if found.seen.a.health != Bad {
                assert_eq!(look(&found.seen).needs, Needs::Mend, "{cut}");
                assert_eq!(roll(&found.seen, "v3"), Err(Refused::Mend), "{cut}");
                assert_eq!(back(&found.seen), Err(Refused::Mend), "{cut}");
            }
            let mut after = found.mended();
            assert_eq!(after.journal, Some(Active(A)), "{cut}");
            assert_eq!(after.a.release.as_deref(), Some("v1"), "{cut}");
            let good = bad.is_empty();
            assert_eq!(after.a.mark == Proved, good, "{cut}");
            let needs = if good { Needs::Nothing } else { Needs::Roll };
            assert_eq!(look(&after).needs, needs, "{cut}");
            // Once the old process has ended, a roll is possible in any case.
            after.b.service = Stopped;
            assert!(roll(&after, "v3").is_ok(), "{cut}");
        }
    }
}

/// The version before is on the host until something else is in its place.
#[test]
fn a_cut_of_a_back_keeps_the_version_before() {
    for bad in [&[][..], &["v1"]] {
        let world = World::new(rest(), bad);
        for (cut, found) in cuts(&world, &back(&rest()).unwrap()) {
            assert_eq!(look(&found.seen).needs, Needs::Mend, "{cut}");
            let after = found.mended();
            let slot = after.journal.unwrap().slot();
            let before = if slot == A { "v1" } else { "v2" };
            assert_eq!(look(&after).before.as_deref(), Some(before), "{cut}");
        }
    }
}

#[test]
fn a_slot_in_charge_without_a_program_does_not_strand_the_pair() {
    let gone = rest_but(|s| (s.a.release, s.a.service) = (None, Stopped));
    assert_eq!(roll(&gone, "v3"), Err(Refused::Mend));
    assert_eq!(back(&gone), Err(Refused::Mend));
    let after = World::new(gone.clone(), &[]).mended();
    assert_eq!(after.a, slot("v1", Runs, true, Good));
}

/// Nothing serves on an empty pair, so there is nothing to go back to.
fn empty() -> Seen {
    let none = slot("", Stopped, false, Unknown);
    Seen {
        a: none.clone(),
        b: none,
        journal: Some(Active(A)),
    }
}

#[test]
fn a_roll_of_an_empty_pair_that_is_cut_off_takes_over_or_leaves_it_empty() {
    assert_eq!(look(&empty()).needs, Needs::Roll);
    for bad in [&[][..], &["v3"]] {
        let world = World::new(empty(), bad);
        for (cut, found) in cuts(&world, &roll(&empty(), "v3").unwrap()) {
            let case = format!("{cut}, bad {bad:?}");
            assert_eq!(look(&found.seen).needs, Needs::Mend, "{case}");
            // A restart starts the new version from the moment that it is healthy and set to
            // start at boot, and nothing before that.
            if cut.starts_with("restart") {
                let boots = found.seen.b.boots;
                assert_eq!(found.seen.b.service == Runs, boots, "{case}");
                assert!(boots || found.seen.journal == Some(Starting(B)), "{case}");
            }
            let took_over = found.seen.journal != Some(Starting(B));
            let steps = mend(&found.seen).unwrap();
            if !took_over {
                assert!(!steps.iter().any(|s| matches!(s, Start(_) | Copy(_))));
            }
            let mut ends = vec![found.clone()];
            ends.extend(cuts(&found, &steps).into_iter().map(|(_, found)| found));
            for found in ends {
                let after = found.mended();
                if took_over {
                    assert_eq!(after.journal, Some(Active(B)), "{case}");
                    assert_eq!(after.b.release.as_deref(), Some("v3"), "{case}");
                    assert_eq!((after.b.service, after.b.mark), (Runs, Proved), "{case}");
                } else {
                    assert_eq!(after.journal, Some(Active(A)), "{case}");
                    assert_eq!((&after.a.release, &after.b.release), (&None, &None));
                    assert_eq!(look(&after).needs, Needs::Roll, "{case}");
                    assert!(roll(&after, "v4").is_ok(), "{case}");
                }
            }
        }
    }
}

/// It is healthy at first, and fails once the journal has selected it.
#[test]
fn no_mend_starts_a_first_version_again_that_failed_in_the_switch() {
    let mut seen = 0;
    let world = World::new(empty(), &[]);
    for (cut, mut found) in cuts(&world, &roll(&empty(), "v3").unwrap()) {
        if found.seen.journal != Some(Switching(B)) {
            continue;
        }
        seen += 1;
        found.bad.push("v3");
        found.seen.b.health = Bad;
        let steps = mend(&found.seen).unwrap();
        assert_eq!(steps[0], Journal(Failed(B)), "{cut}");
        for (again, found) in cuts(&found, &steps) {
            if again.starts_with("restart") {
                assert_eq!(found.seen.b.service, Stopped, "{cut}, {again}");
            }
            let steps = mend(&found.seen).unwrap_or_default();
            assert!(
                !steps.iter().any(|s| matches!(s, Start(_) | Copy(_))),
                "{again}"
            );
            for (third, found) in cuts(&found, &steps) {
                if third.starts_with("restart") {
                    assert_eq!(found.seen.b.service, Stopped, "{again}, {third}");
                }
                let after = found.mended();
                assert_eq!((&after.a.release, &after.b.release), (&None, &None));
            }
            let after = found.mended();
            assert_eq!((&after.a.release, &after.b.release), (&None, &None));
        }
    }
    assert!(seen > 0);
}

#[test]
fn each_cut_of_a_roll_leads_to_mend_and_mend_to_one_slot_in_charge() {
    for bad in [&[][..], &["v3"]] {
        let world = World::new(rest(), bad);
        for (cut, found) in cuts(&world, &roll(&rest(), "v3").unwrap()) {
            let case = format!("{cut}, bad {bad:?}");
            assert_eq!(look(&found.seen).needs, Needs::Mend, "{case}");
            assert_eq!(roll(&found.seen, "v4"), Err(Refused::Mend), "{case}");
            assert_eq!(back(&found.seen), Err(Refused::Mend), "{case}");
            // Only a new slot that was healthy takes over.
            let proved = matches!(found.seen.journal, Some(Switching(_) | Active(B)));
            // The version before stays until the new one is in its place.
            let old = found.seen.b.release.clone().filter(|b| b == "v1");
            let want = if proved { Some("v2".into()) } else { old };
            let after = found.mended();
            let (slot, release) = if proved { (B, "v3") } else { (A, "v2") };
            let (now, other) = (after.at(slot), after.at(slot.other()));
            assert_eq!(after.journal, Some(Active(slot)), "{case}");
            assert_eq!(now.release.as_deref(), Some(release), "{case}");
            assert_eq!((now.service, now.boots), (Runs, true), "{case}");
            assert!(other.service != Runs && !other.boots, "{case}");
            // A version that was never in charge is no way back.
            let before = look(&after).before;
            assert_eq!(before.as_deref(), want.as_deref(), "{case}");
        }
    }
}

/// The new version is healthy at first and fails after the journal has selected it.
#[test]
fn a_new_slot_that_fails_in_the_switch_goes_and_the_old_one_serves_again() {
    let mut seen = 0;
    let world = World::new(rest(), &[]);
    for (cut, mut found) in cuts(&world, &roll(&rest(), "v3").unwrap()) {
        if !matches!(found.seen.journal, Some(Switching(_))) {
            continue;
        }
        seen += 1;
        found.bad.push("v3");
        found.seen.b.health = Bad;
        let steps = mend(&found.seen).unwrap();
        assert_eq!(steps[0], Journal(Failed(B)), "{cut}");
        for (again, found) in cuts(&found, &steps) {
            // From the first step on a restart starts the old slot, and not the bad one.
            if again.starts_with("restart") {
                let services = (found.seen.a.service, found.seen.b.service);
                assert_eq!(services, (Runs, Stopped), "{cut}, {again}");
            }
            let next = mend(&found.seen).unwrap();
            assert!(!next.contains(&Start(B)), "{cut}, {again}");
            let after = found.mended();
            assert_eq!(after.journal, Some(Active(A)), "{cut}, {again}");
            assert_eq!(after.a.release.as_deref(), Some("v2"), "{cut}, {again}");
            assert_eq!(after.a.service, Runs, "{cut}, {again}");
            assert_eq!(after.b.release, None, "{cut}, {again}");
        }
    }
    assert!(seen > 0);
}

/// `back` to a version that was proved, which fails in the switch. It stays proved.
#[test]
fn a_failure_in_the_switch_does_not_cost_a_version_its_proof() {
    // Also where the slot in charge did not start at boot before.
    for boots in [true, false] {
        let start = rest_but(|s| s.a.boots = boots);
        let world = World::new(start.clone(), &[]);
        let mut seen = 0;
        for (cut, mut found) in cuts(&world, &back(&start).unwrap()) {
            if found.seen.journal != Some(Switching(B)) {
                continue;
            }
            seen += 1;
            found.bad.push("v1");
            found.seen.b.health = Bad;
            let steps = mend(&found.seen).unwrap();
            assert_eq!(steps[0], Journal(Failed(B)), "{cut}");
            for (again, found) in cuts(&found, &steps) {
                if again.starts_with("restart") {
                    let services = (found.seen.a.service, found.seen.b.service);
                    assert_eq!(services, (Runs, Stopped), "{cut}, {again}");
                }
                let after = found.mended();
                assert_eq!(after.journal, Some(Active(A)), "{cut}, {again}");
                // After a restart nobody has asked for its health yet.
                let a = Found {
                    health: Good,
                    ..after.a
                };
                assert_eq!(a, rest().a, "{cut}, {again}");
                assert_eq!(after.b, rest().b, "{cut}, {again}");
            }
        }
        assert!(seen > 0);
    }
}

#[test]
fn a_mend_that_is_cut_off_ends_the_same_way_once_it_is_repeated() {
    for bad in [&[][..], &["v3"]] {
        for start in [rest(), ending()] {
            let world = World::new(start.clone(), bad);
            for (cut, found) in commands(&start).iter().flat_map(|s| cuts(&world, s)) {
                let whole = found.clone().mended();
                let slot = whole.journal.unwrap().slot();
                for (again, found) in cuts(&found, &mend(&found.seen).unwrap()) {
                    let after = found.mended();
                    assert_eq!(after.journal, whole.journal, "{cut}, {again}");
                    let release = &after.at(slot).release;
                    assert_eq!(release, &whole.at(slot).release, "{cut}, {again}");
                }
            }
        }
    }
}

/// Nobody may be there to mend it.
#[test]
fn a_restart_of_the_host_at_any_cut_starts_a_slot_that_may_serve() {
    let serves = |seen: &Seen| seen.a.service == Runs || seen.b.service == Runs;
    for start in [rest(), ending()] {
        let world = World::new(start.clone(), &[]);
        for (cut, found) in commands(&start).iter().flat_map(|s| cuts(&world, s)) {
            assert!(!cut.starts_with("restart") || serves(&found.seen), "{cut}");
            for (again, found) in cuts(&found, &mend(&found.seen).unwrap()) {
                let booted = again.starts_with("restart");
                assert!(!booted || serves(&found.seen), "{cut}, {again}");
            }
        }
    }
}

#[test]
fn a_command_is_refused_with_its_reason() {
    use Refused::{Busy, Mend, NoWayBack};
    let unread = Refused::Journal;
    for (seen, rolled, went_back) in [
        (rest(), Ok(()), Ok(())),
        (ending(), Err(Busy(B)), Ok(())),
        (rest_but(|s| s.b.release = None), Ok(()), Err(NoWayBack)),
        (rest_but(|s| s.b.service = Runs), Err(Mend), Err(Mend)),
        (rest_but(|s| s.b.boots = true), Err(Mend), Err(Mend)),
        (rest_but(|s| s.a.mark = Fresh), Err(Mend), Err(Mend)),
        (rest_but(|s| s.b.mark = Fresh), Ok(()), Err(NoWayBack)),
        (
            rest_but(|s| s.journal = None),
            Err(unread.clone()),
            Err(unread),
        ),
        // A version that does not even start must not hold up the way out.
        (rest_but(|s| s.a.service = Stopped), Ok(()), Ok(())),
        (rest_but(|s| s.a.health = Bad), Ok(()), Ok(())),
    ] {
        assert_eq!(roll(&seen, "v3").map(drop), rolled, "{seen:?}");
        assert_eq!(back(&seen).map(drop), went_back, "{seen:?}");
    }
    assert_eq!(roll(&rest(), "v2"), Err(Refused::Same("v2".into())));
}

#[test]
fn look_says_what_the_pair_needs() {
    for (seen, needs) in [
        (rest(), Needs::Nothing),
        (ending(), Needs::Nothing),
        (rest_but(|s| s.a.health = Unknown), Needs::Time),
        (rest_but(|s| s.a.health = Bad), Needs::Back),
        (
            rest_but(|s| (s.a.health, s.b.release) = (Bad, None)),
            Needs::Roll,
        ),
        (rest_but(|s| s.a.service = Stopped), Needs::Mend),
        (rest_but(|s| s.a.boots = false), Needs::Mend),
        (rest_but(|s| s.b.service = Runs), Needs::Mend),
        (rest_but(|s| s.a.release = None), Needs::Mend),
        (
            rest_but(|s| (s.a.release, s.b.release) = (None, None)),
            Needs::Roll,
        ),
        (
            rest_but(|s| s.journal = None),
            Needs::Hand(Refused::Journal),
        ),
    ] {
        assert_eq!(look(&seen).needs, needs, "{seen:?}");
    }
}

/// Also what no cut leaves, such as a service that somebody stopped or started by hand.
#[test]
fn mend_settles_whatever_is_found_and_a_roll_is_possible_then() {
    let mut slots = vec![];
    for (release, mark) in [
        ("", Fresh),
        ("v1", Fresh),
        ("v1", Proved),
        ("v2", Proved),
        ("v2", Rejected),
    ] {
        for service in [Stopped, Runs, Stopping] {
            for boots in [false, true] {
                for health in [Unknown, Good, Bad] {
                    let found = slot(release, service, boots, health);
                    slots.push(Found { mark, ..found });
                }
            }
        }
    }
    let journals = [A, B].map(|slot| [Active(slot), Starting(slot), Switching(slot), Failed(slot)]);
    for journal in journals.into_iter().flatten().map(Some) {
        for (a, b) in slots.iter().flat_map(|a| slots.iter().map(move |b| (a, b))) {
            let (a, b) = (a.clone(), b.clone());
            let found = Seen { a, b, journal };
            for bad in [&[][..], &["v1"]] {
                let mut after = World::new(found.clone(), bad).mended();
                let slot = at_rest(&after).unwrap_or_else(|e| panic!("{e}: {found:?} {after:?}"));
                let now = after.at(slot);
                if now.release.is_some() {
                    assert_eq!((now.service, now.boots), (Runs, true), "{found:?}");
                }
                match slot {
                    A => after.b.service = Stopped,
                    B => after.a.service = Stopped,
                }
                assert!(roll(&after, "v3").is_ok(), "{found:?}");
            }
        }
    }
}
