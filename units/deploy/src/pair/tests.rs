use super::*;
use crate::slots::retired;
use Health::{Bad, Good, Unknown};
use Selection::{Active, Starting, Switching};
use Service::{Runs, Stopped, Stopping};
use Slot::{A, B};
use Step::*;

fn slot(release: &str, service: Service, boots: bool, health: Health) -> Found {
    Found {
        release: (!release.is_empty()).then(|| release.into()),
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
            Put(at, release) => self.that(*at, Stopped, step).release = Some(release.clone()),
            Copy(at) => {
                let release = self.slot(at.other()).release.clone();
                assert!(release.is_some(), "{step:?}");
                self.that(*at, Stopped, step).release = release;
            }
            Clear(at) => self.that(*at, Stopped, step).release = None,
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
        };
        for at in [A, B] {
            let found = self.slot(at);
            let runs = found.boots && found.release.is_some() && !retired(at, Some(&text));
            found.service = if runs { Runs } else { Stopped };
            found.health = Unknown;
        }
    }

    /// Mend until nothing is left to mend. A start that fails takes another round.
    fn mended(mut self) -> Seen {
        for _ in 0..4 {
            let steps = mend(&self.seen).unwrap();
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
        Boots(A, false),
        Stop(A),
        Journal(Active(B)),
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
    assert_eq!(steps, [End(A), Copy(A), Start(A), Healthy(A)]);
    let mut world = World::new(ending(), &[]);
    assert!(world.run(&steps));
    assert_eq!(world.seen.a, slot("v1", Runs, true, Good));
    assert_eq!(world.seen.b, ending().b);
    assert_eq!(back(&world.seen), Err(Refused::NoWayBack));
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
            // Only a new slot that was proved takes over.
            let proved = matches!(found.seen.journal, Some(Switching(_)));
            let after = found.mended();
            let (slot, release) = if proved { (B, "v3") } else { (A, "v2") };
            let (now, other) = (after.at(slot), after.at(slot.other()));
            assert_eq!(after.journal, Some(Active(slot)), "{case}");
            assert_eq!(now.release.as_deref(), Some(release), "{case}");
            assert_eq!((now.service, now.boots), (Runs, true), "{case}");
            assert!(other.service != Runs && !other.boots, "{case}");
            // A version that was never in charge is no way back.
            let before = look(&after).before;
            assert_eq!(before.as_deref(), proved.then_some("v2"), "{case}");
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
        for (again, found) in cuts(&found, &steps) {
            let after = found.mended();
            assert_eq!(after.journal, Some(Active(A)), "{cut}, {again}");
            assert_eq!(after.a.release.as_deref(), Some("v2"), "{cut}, {again}");
            assert_eq!(after.a.service, Runs, "{cut}, {again}");
            assert_eq!(after.b.release, None, "{cut}, {again}");
        }
    }
    assert!(seen > 0);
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
    let hand = Needs::Hand;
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
            hand(Refused::NoProgram(A)),
        ),
        (rest_but(|s| s.journal = None), hand(Refused::Journal)),
    ] {
        assert_eq!(look(&seen).needs, needs, "{seen:?}");
    }
}

/// Also what no cut leaves, such as a service that somebody stopped or started by hand.
#[test]
fn mend_settles_or_refuses_whatever_is_found() {
    let mut slots = vec![];
    for release in ["", "v1", "v2"] {
        for service in [Stopped, Runs, Stopping] {
            for boots in [false, true] {
                slots.extend([Unknown, Good, Bad].map(|h| slot(release, service, boots, h)));
            }
        }
    }
    let journals = [A, B].map(|slot| [Active(slot), Starting(slot), Switching(slot)]);
    for journal in journals.into_iter().flatten().map(Some) {
        for (a, b) in slots.iter().flat_map(|a| slots.iter().map(move |b| (a, b))) {
            let (a, b) = (a.clone(), b.clone());
            let found = Seen { a, b, journal };
            let refused = mend(&found).is_err();
            let hand = matches!(look(&found).needs, Needs::Hand(_));
            assert_eq!(refused, hand, "{found:?}");
            if !refused {
                let after = World::new(found, &[]).mended();
                let slot = at_rest(&after).unwrap();
                assert_eq!((after.at(slot).service, after.at(slot).boots), (Runs, true));
            }
        }
    }
}
