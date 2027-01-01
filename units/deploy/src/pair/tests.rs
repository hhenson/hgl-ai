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

/// A host. The releases in `bad` never get healthy, and nothing does in the slot `broken`.
#[derive(Clone)]
struct World {
    seen: Seen,
    bad: Vec<&'static str>,
    broken: Option<Slot>,
}

impl World {
    fn new(seen: Seen, bad: &[&'static str]) -> Self {
        let bad = bad.to_vec();
        Self {
            seen,
            bad,
            broken: None,
        }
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

    /// One that Windows could not do is a panic.
    fn step(&mut self, step: &Step) {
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
            Stop(at) => self.that(*at, Runs, step).service = Stopping,
            Ended(at) | End(at) => {
                let found = self.slot(*at);
                // Windows would start it again after a kill.
                assert!(*step == Ended(*at) || !found.boots, "{step:?}");
                (found.service, found.health) = (Stopped, Unknown);
            }
        }
    }

    /// Whether the slot, which runs, gets healthy.
    fn health(&mut self, at: Slot) -> bool {
        let (bad, broken) = (self.bad.clone(), self.broken);
        let found = self.slot(at);
        assert_eq!(found.service, Runs, "{at:?}");
        let good = !bad.contains(&found.release.as_deref().unwrap()) && broken != Some(at);
        found.health = if good { Good } else { Bad };
        good
    }

    /// Do a command as its caller does, and tell `after` of each state on the way. False if
    /// the slot that it asks for is not healthy. What the plan has for that is done at once.
    fn play(&mut self, plan: &Plan, mut after: impl FnMut(String, &Self)) -> bool {
        for step in &plan.steps {
            self.step(step);
            after(format!("{step:?}"), self);
        }
        let Some(Ask { slot, failed }) = &plan.asks else {
            return true;
        };
        let slot = *slot;
        if !self.health(slot) {
            for step in failed {
                self.step(step);
            }
            after(format!("bad health of {slot:?}"), self);
            return false;
        }
        after(format!("good health of {slot:?}"), self);
        for step in good(&self.seen, slot).unwrap() {
            self.step(&step);
            after(format!("{step:?}"), self);
        }
        true
    }

    fn run(&mut self, plan: &Plan) -> bool {
        self.play(plan, |_, _| ())
    }

    /// Windows starts what boots, and a slot that the journal retired ends by itself. But one
    /// that did not fail serves where the slot in charge does not start.
    fn reboot(&mut self) {
        let journal = self.seen.journal.unwrap();
        let text = journal.text().unwrap();
        let starts = |found: &Found| found.boots && found.release.is_some();
        let alone = matches!(journal, Active(slot) if !starts(self.seen.at(slot)));
        for at in [A, B] {
            let found = self.slot(at);
            let runs = starts(found) && (alone || !retired(at, Some(&text)));
            found.service = if runs { Runs } else { Stopped };
            found.health = Unknown;
        }
    }

    /// Mend until nothing is left to mend. A start that fails takes another round, and it can
    /// fail in each of the slots. With no program at all only a roll helps.
    fn mended(mut self) -> Seen {
        for _ in 0..6 {
            let plan = mend(&self.seen).unwrap_or_else(|why| {
                assert!(matches!(why, Refused::NoProgram(_)), "{why}");
                Plan::default()
            });
            if plan.is_empty() {
                return self.seen;
            }
            self.run(&plan);
        }
        panic!("no end: {:?}", self.seen);
    }
}

/// Where a cut can leave the host: after each step but the last and after the word on health.
/// Each with and without a restart of the host.
fn cuts(world: &World, plan: &Plan) -> Vec<(String, World)> {
    let mut all = states(world, plan);
    if world.clone().run(plan) {
        all.truncate(all.len().saturating_sub(2));
    }
    all
}

/// The same, and also after the last step.
fn states(world: &World, plan: &Plan) -> Vec<(String, World)> {
    let mut all = vec![];
    world.clone().play(plan, |what, now| {
        let mut booted = now.clone();
        booted.reboot();
        all.push((format!("cut after {what}"), now.clone()));
        all.push((format!("restart after {what}"), booted));
    });
    all
}

/// `stands_in`: the failure of the slot is written down, as the other one can stand in.
fn asks(slot: Slot, stands_in: bool) -> Option<Ask> {
    let failed = stands_in.then_some(Journal(Failed(slot)));
    let failed = failed.into_iter().collect();
    Some(Ask { slot, failed })
}

/// Each command that is possible at the start.
fn commands(start: &Seen) -> Vec<Plan> {
    let plans = [roll(start, "v3"), back(start)];
    let plans: Vec<_> = plans.into_iter().flatten().collect();
    assert!(!plans.is_empty());
    plans
}

#[test]
fn a_roll_retires_the_old_slot_once_the_new_one_is_healthy() {
    let plan = roll(&rest(), "v3").unwrap();
    let want = [Journal(Starting(B)), Put(B, "v3".into()), Start(B)];
    assert_eq!((&plan.steps[..], &plan.asks), (&want[..], &asks(B, false)));
    let mut world = World::new(rest(), &[]);
    plan.steps.iter().for_each(|step| world.step(step));
    let want = [
        Boots(B, true),
        Journal(Switching(B)),
        Stop(A),
        Journal(Active(B)),
        Boots(A, false),
        Mark(B, Proved),
    ];
    assert_eq!(good(&world.seen, B).unwrap(), want);
    let mut world = World::new(rest(), &[]);
    assert!(world.run(&plan));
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
    let plan = back(&rest()).unwrap();
    assert_eq!(plan.steps, [Journal(Starting(B)), Start(B)]);
    let mut world = World::new(rest(), &[]);
    assert!(world.run(&plan));
    assert_eq!(world.seen.journal, Some(Active(B)));
    assert_eq!(world.seen.b, slot("v1", Runs, true, Good));
}

/// Workflow 6 of the design: a roll-back does not wait for the old process.
#[test]
fn back_leaves_an_old_process_that_still_works_alone() {
    let plan = back(&ending()).unwrap();
    let want = [
        Mark(A, Rejected),
        Boots(B, true),
        Boots(A, false),
        End(A),
        Copy(A),
        Start(A),
    ];
    assert_eq!((&plan.steps[..], &plan.asks), (&want[..], &asks(A, true)));
    let mut world = World::new(ending(), &[]);
    plan.steps.iter().for_each(|step| world.step(step));
    let want = [Boots(A, true), Boots(B, false), Mark(A, Proved)];
    assert_eq!(good(&world.seen, A).unwrap(), want);
    let mut world = World::new(ending(), &[]);
    assert!(world.run(&plan));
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
            // One that fails gives way to the other slot, which has the same version.
            let good = bad.is_empty();
            let slot = if good { A } else { B };
            assert_eq!(after.journal, Some(Active(slot)), "{cut}");
            assert_eq!(after.at(slot).release.as_deref(), Some("v1"), "{cut}");
            assert_eq!(after.at(slot).mark, Proved, "{cut}");
            // One that still ran is not asked before the next look.
            let needs = match after.at(slot).health {
                Good => Needs::Nothing,
                Bad => Needs::Roll,
                Unknown => Needs::Time,
            };
            assert_eq!(look(&after).needs, needs, "{cut}");
            assert!(!good || needs == Needs::Nothing, "{cut}");
            // Once the old process has ended, a roll is possible in any case.
            if good {
                after.b.service = Stopped;
            }
            assert!(roll(&after, "v3").is_ok(), "{cut}");
        }
    }
}

/// That a plan asked for the slot is the caller's part.
#[test]
fn good_is_refused_for_a_slot_that_the_journal_does_not_name_or_that_does_not_run() {
    for (journal, why) in [
        (Some(Active(A)), Refused::Mend),
        (Some(Starting(A)), Refused::Mend),
        (Some(Switching(A)), Refused::Mend),
        (Some(Failed(B)), Refused::Mend),
        (None, Refused::Journal),
    ] {
        let seen = rest_but(|s| (s.journal, s.b.service) = (journal, Runs));
        assert_eq!(good(&seen, B), Err(why), "{journal:?}");
    }
    for journal in [Active(B), Starting(B), Switching(B)] {
        for service in [Stopped, Runs, Stopping] {
            let seen = rest_but(|s| (s.journal, s.b.service) = (Some(journal), service));
            assert_eq!(good(&seen, B).is_ok(), service == Runs, "{seen:?}");
        }
    }
}

/// A start of the slot in charge alone has nothing to fall back on.
#[test]
fn a_failure_is_written_down_only_where_the_other_slot_can_stand_in() {
    let down = rest_but(|s| s.a.service = Stopped);
    assert_eq!(mend(&down).unwrap().asks, asks(A, false));
    let relieved = rest_but(|s| (s.a.service, s.b.boots) = (Stopped, true));
    assert_eq!(mend(&relieved).unwrap().asks, asks(A, true));
}

/// The version before is good, and does not get up in the slot that `back` gives it to.
#[test]
fn a_replacement_that_fails_never_takes_the_working_slot_with_it() {
    let check = |case: &str, before: Service, found: &World| {
        let b = &found.seen.b;
        assert!(before != Runs || b.service == Runs, "{case}");
        assert!(b.boots || found.seen.a.mark == Rejected, "{case}");
        let (mut booted, after) = (found.clone(), found.clone().mended());
        booted.reboot();
        assert!(
            [&booted.seen.a, &booted.seen.b]
                .iter()
                .any(|s| s.service == Runs)
        );
        assert_eq!(after.journal, Some(Active(B)), "{case}");
        assert_eq!(after.b, slot("v1", Runs, true, after.b.health), "{case}");
        assert!(after.a.service == Stopped && !after.a.boots, "{case}");
        assert!(roll(&after, "v3").is_ok(), "{case}");
    };
    let mut world = World::new(ending(), &[]);
    world.broken = Some(A);
    // It ends with the word on health, so these are on both sides of `Copy`.
    for (cut, found) in states(&world, &back(&ending()).unwrap()) {
        let plan = mend(&found.seen).unwrap();
        for (again, next) in states(&found, &plan) {
            let before = found.seen.b.service;
            check(&format!("{cut}, {again}"), before, &next);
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
            let plan = mend(&found.seen).unwrap();
            if !took_over {
                let starts = |s: &Step| matches!(s, Start(_) | Copy(_));
                assert!(!plan.steps.iter().any(starts));
            }
            let mut ends = vec![found.clone()];
            ends.extend(cuts(&found, &plan).into_iter().map(|(_, found)| found));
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

/// Slot b fails once the journal says `switch b`, at each cut of `plan` there: before the
/// `mend`, or when that asks for its health. `want` is the pair after the repair. No restart
/// starts b from the first step on, also in a second `mend` and once the repair is complete.
fn fails_in_the_switch(start: &Seen, plan: &Plan, bad: &'static str, want: &Seen) {
    let same = |found: &Found, want: &Found| {
        assert_eq!(found.release, want.release);
        assert_eq!((found.service, found.boots), (want.service, want.boots));
        assert!(found.release.is_none() || found.mark == want.mark);
    };
    let check = |case: &str, found: &World| {
        println!("{case}");
        if case.contains("restart") {
            assert_eq!(found.seen.a.service, want.a.service);
            assert_eq!(found.seen.b.service, Stopped);
        }
        let next = mend(&found.seen).unwrap_or_default();
        assert!(!next.steps.iter().any(|s| matches!(s, Start(B) | Copy(_))));
        let after = found.clone().mended();
        assert_eq!(after.journal, want.journal);
        same(&after.a, &want.a);
        same(&after.b, &want.b);
        next
    };
    let mut seen = 0;
    for (cut, mut world) in cuts(&World::new(start.clone(), &[]), plan) {
        if world.seen.journal != Some(Switching(B)) {
            continue;
        }
        seen += 1;
        world.bad.push(bad);
        for health in [Bad, Unknown] {
            world.seen.b.health = health;
            let plan = mend(&world.seen).unwrap();
            if health == Bad {
                assert_eq!(plan.steps[0], Journal(Failed(B)), "{cut}");
            } else {
                assert_eq!(
                    (&plan.steps[..], &plan.asks),
                    (&[][..], &asks(B, true)),
                    "{cut}"
                );
            }
            for (again, found) in states(&world, &plan) {
                println!("{cut}, {health:?}:");
                let next = check(&again, &found);
                for (third, found) in states(&found, &next) {
                    check(&third, &found);
                }
            }
        }
    }
    assert!(seen > 0);
}

#[test]
fn a_version_that_fails_in_the_switch_goes_and_no_restart_starts_it_again() {
    let gone = rest_but(|s| s.b.release = None);
    // The slot in charge did not start at boot before.
    let off = rest_but(|s| s.a.boots = false);
    for (start, plan, bad, want) in [
        (empty(), roll(&empty(), "v3"), "v3", empty()),
        (rest(), roll(&rest(), "v3"), "v3", gone.clone()),
        (off.clone(), roll(&off, "v3"), "v3", gone),
        // It was proved, and stays so.
        (rest(), back(&rest()), "v1", rest()),
        (off.clone(), back(&off), "v1", rest()),
    ] {
        fails_in_the_switch(&start, &plan.unwrap(), bad, &want);
    }
}

/// Somebody turned it off during the switch.
#[test]
fn mend_turns_on_the_start_of_the_old_slot_before_it_asks_for_the_new_one() {
    let mut seen = rest_but(|s| (s.a.boots, s.a.service) = (false, Stopping));
    seen.b = slot("v3", Runs, true, Unknown);
    (seen.b.mark, seen.journal) = (Fresh, Some(Switching(B)));
    let plan = mend(&seen).unwrap();
    assert_eq!(
        (&plan.steps[..], &plan.asks),
        (&[Boots(A, true)][..], &asks(B, true))
    );
    let mut world = World::new(seen.clone(), &["v3"]);
    assert!(!world.run(&plan));
    world.reboot();
    assert_eq!(
        (world.seen.a.service, world.seen.b.service),
        (Runs, Stopped)
    );
    let mut world = World::new(seen, &[]);
    assert!(world.run(&plan));
    assert!(!world.seen.a.boots);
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
