//! What the pair command of Windows decides: `look`, `roll`, `back` and `mend`, each a pure
//! function of the two slots, the journal and health. It does nothing itself, and uses
//! nothing of Unix or of Windows. See `docs/windows.md`.
//!
//! Windows does not let anybody replace the program of a running process, so each slot has
//! a program of its own. Which slot is in charge is the journal's word (`slots.rs`).
//!
//! A command is a plan: steps, and at most one slot whose health decides how it goes on.
//! Nothing here waits for health. The caller does the steps one after the other, finds out the
//! health and goes on with the steps that `good` gives, or else with those that the plan has
//! for a slot that is not healthy. It stops at the first step that fails. Wherever it stopped,
//! `mend` of what is found then gives the rest.
use crate::slots::{Selection, Slot};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Service {
    #[default]
    Stopped,
    /// Also while it starts.
    Runs,
    /// Told to stop. It finishes its work, which can take hours.
    Stopping,
}

/// Of the process that a slot runs, or of its last start.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Health {
    /// No answer yet, and its time is not over.
    #[default]
    Unknown,
    Good,
    /// A bad answer, none in time, or an end before it was healthy.
    Bad,
}

/// What is known of a program. It is kept with the program, on the disk.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mark {
    /// It has not been in charge and healthy yet.
    #[default]
    Fresh,
    /// It was in charge and healthy, so it is a version to go back to.
    Proved,
    /// `back` replaces it where it is.
    Rejected,
}

/// One slot as it was found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Found {
    /// The release of its program. None: it has no whole one.
    pub release: Option<String>,
    /// Of that program.
    pub mark: Mark,
    pub service: Service,
    /// Windows starts it at boot.
    pub boots: bool,
    pub health: Health,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seen {
    pub a: Found,
    pub b: Found,
    /// None: it is missing or cannot be read.
    pub journal: Option<Selection>,
}

impl Seen {
    pub fn at(&self, slot: Slot) -> &Found {
        match slot {
            Slot::A => &self.a,
            Slot::B => &self.b,
        }
    }
}

/// What a command does now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Plan {
    pub steps: Vec<Step>,
    /// What the command needs to know after the steps. None: the steps are all.
    pub asks: Option<Ask>,
}

/// Whether the slot, which runs by then, is healthy. If it is, `good` gives the rest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ask {
    pub slot: Slot,
    /// If it is not, the command has failed. These steps come at once, without another look at
    /// the pair, and `mend` does the rest. Where the other slot can stand in, the journal says
    /// that this one failed, so that the failure outlasts a restart.
    pub failed: Vec<Step>,
}

impl Plan {
    pub fn is_empty(&self) -> bool {
        self.steps.is_empty() && self.asks.is_none()
    }

    /// The other slot can stand in for the one that this asks for.
    fn stands_in(mut self) -> Self {
        if let Some(ask) = &mut self.asks {
            ask.failed = failed(ask.slot).into();
        }
        self
    }

    /// Go on with `next`. Only a plan that asks for nothing yet can.
    fn then(&mut self, next: Plan) {
        self.steps.extend(next.steps);
        self.asks = next.asks;
    }
}

/// How a failure is written down. The slot is disabled before the journal says it, as no worker
/// of Windows reads the journal at its start: a boot between the two does not start the slot
/// either. The other slot, if it has a program, starts at boot by then.
fn failed(slot: Slot) -> [Step; 2] {
    [
        Step::Boots(slot, false),
        Step::Journal(Selection::Failed(slot)),
    ]
}

impl From<Vec<Step>> for Plan {
    fn from(steps: Vec<Step>) -> Self {
        Self { steps, asks: None }
    }
}

/// Each is done whole or not at all, and is on the disk before the next.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// Replace the journal by one rename.
    Journal(Selection),
    /// Give the slot, which is stopped, the checked program of this release. It is `Fresh`
    /// from the same moment.
    Put(Slot, String),
    /// Give the slot, which is stopped, the program that the other one has. It is `Fresh`
    /// from the same moment.
    Copy(Slot),
    /// Take away the program of the slot, which is stopped.
    Clear(Slot),
    Mark(Slot, Mark),
    /// Whether Windows starts it at boot.
    Boots(Slot, bool),
    Start(Slot),
    /// Tell it to stop, and do not wait for its end.
    Stop(Slot),
    /// Wait until it has ended by itself.
    Ended(Slot),
    /// End it now, with its work, if it has a process. Windows can take that for a crash, so
    /// the slot does not start at boot then.
    End(Slot),
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Refused {
    #[error("a roll was cut off, or the pair was changed by hand: mend it first")]
    Mend,
    #[error("slot {} still finishes its work: wait for its end", .0.letter())]
    Busy(Slot),
    #[error("{0} is in charge already")]
    Same(String),
    #[error("the other slot has no version to go back to: roll one")]
    NoWayBack,
    #[error("the journal cannot be read, so nobody knows which slot is in charge")]
    Journal,
    #[error("slot {} has no program, and the other one has none either: roll one", .0.letter())]
    NoProgram(Slot),
}

/// What the pair needs next.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Needs {
    Nothing,
    /// The slot in charge has not answered yet.
    Time,
    Mend,
    /// The slot in charge is not healthy, and the other one has a version to go back to.
    Back,
    /// The slot in charge is not healthy or has no program, and there is no other version here.
    Roll,
    /// No command here can settle it.
    Hand(Refused),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Look {
    pub in_charge: Option<Slot>,
    /// What `back` goes to.
    pub before: Option<String>,
    /// This slot still finishes its work. Until its end `roll` is refused.
    pub ending: Option<Slot>,
    pub needs: Needs,
}

pub fn look(seen: &Seen) -> Look {
    let in_charge = match seen.journal {
        None | Some(Selection::Legacy) => None,
        Some(selection) => Some(selection.slot()),
    };
    let before = way_back(seen).ok().map(|(_, release)| release.to_owned());
    let needs = match (mend(seen), in_charge) {
        (Err(Refused::NoProgram(_)), _) => Needs::Roll,
        (Err(why), _) => Needs::Hand(why),
        (Ok(_), None) => Needs::Hand(Refused::Journal),
        (Ok(plan), Some(_)) if !plan.is_empty() => Needs::Mend,
        (Ok(_), Some(slot)) => match seen.at(slot).health {
            Health::Good => Needs::Nothing,
            Health::Unknown => Needs::Time,
            Health::Bad if before.is_some() => Needs::Back,
            Health::Bad => Needs::Roll,
        },
    };
    let other = in_charge.map(Slot::other);
    Look {
        in_charge,
        before,
        ending: other.filter(|slot| seen.at(*slot).service == Service::Stopping),
        needs,
    }
}

/// Bring `release` into the idle slot, and that slot in charge once it is healthy. The slot
/// in charge can be down or unhealthy: a new version can be the way out.
pub fn roll(seen: &Seen, release: &str) -> Result<Plan, Refused> {
    let now = at_rest(seen)?;
    if seen.at(now).release.as_deref() == Some(release) {
        return Err(Refused::Same(release.into()));
    }
    let new = now.other();
    let found = seen.at(new);
    if found.service == Service::Stopping {
        return Err(Refused::Busy(new));
    }
    let mut steps = vec![Step::Journal(Selection::Starting(new))];
    let has = found.mark == Mark::Proved && found.release.as_deref() == Some(release);
    if !has {
        steps.push(Step::Put(new, release.into()));
    }
    steps.push(Step::Start(new));
    // `mend` takes back a new slot that was not healthy yet in any case.
    let failed = vec![];
    let asks = Some(Ask { slot: new, failed });
    Ok(Plan { steps, asks })
}

/// Bring the version before back in charge. If its old process still works, that one is left
/// alone: the slot in charge is ended and starts again with the version before.
pub fn back(seen: &Seen) -> Result<Plan, Refused> {
    let (now, release) = way_back(seen)?;
    if seen.at(now.other()).service != Service::Stopping {
        return roll(seen, release);
    }
    // The mark comes first: by it `mend` goes on with this.
    let mut plan = replace(seen, now);
    plan.steps.insert(0, Step::Mark(now, Mark::Rejected));
    Ok(plan)
}

/// The slot that a plan asked for is healthy: the rest of that command. `seen` is the pair
/// after the steps of the plan, with the healthy process still there.
///
/// Only for the answer to a plan that asked for this slot. The caller sees to that, as the pair
/// alone does not tell it. Refused here is a slot that the journal does not name, or that does
/// not run any more.
pub fn good(seen: &Seen, slot: Slot) -> Result<Vec<Step>, Refused> {
    let steps = match seen.journal {
        None | Some(Selection::Legacy) => return Err(Refused::Journal),
        Some(Selection::Starting(new) | Selection::Switching(new)) if new == slot => {
            take_over(seen, slot)
        }
        Some(Selection::Active(now)) if now == slot => serve(seen, slot),
        Some(_) => return Err(Refused::Mend),
    };
    match seen.at(slot).service {
        Service::Runs => Ok(steps),
        Service::Stopped | Service::Stopping => Err(Refused::Mend),
    }
}

/// End what was cut off: an empty plan if nothing was. A new slot that was not proved goes, and
/// one that was healthy takes over, unless it is unhealthy by now or a cut came within `failed`.
pub fn mend(seen: &Seen) -> Result<Plan, Refused> {
    let (new, switching) = match seen.journal {
        None | Some(Selection::Legacy) => return Err(Refused::Journal),
        Some(Selection::Active(slot)) => return settle(seen, slot),
        Some(Selection::Starting(new) | Selection::Failed(new)) => (new, false),
        Some(Selection::Switching(new)) => (new, true),
    };
    let found = seen.at(new);
    // `take_over` lets it start at boot before the journal says `switch`, and only `failed` takes
    // that away again. So one that does not has failed, and the cut came before the journal said
    // so. Good health by now does not change that.
    if !switching || found.release.is_none() || found.health == Health::Bad || !found.boots {
        return Ok(take_back(seen, new));
    }
    let (old, mut plan) = (new.other(), up(found, new).stands_in());
    // Only after a change by hand. If the new slot is not healthy, a boot has to start the old one.
    if !seen.at(old).boots && seen.at(old).release.is_some() {
        plan.steps.insert(0, Step::Boots(old, true));
    }
    if plan.asks.is_none() {
        plan.steps.extend(take_over(seen, new));
    }
    Ok(plan)
}

/// The slot in charge, where nothing is left to mend but its own start, and the other slot is
/// idle or on its way there. One that is unhealthy needs no proof: a roll is its way out.
fn at_rest(seen: &Seen) -> Result<Slot, Refused> {
    let slot = match seen.journal {
        None | Some(Selection::Legacy) => return Err(Refused::Journal),
        Some(Selection::Active(slot)) => slot,
        Some(_) => return Err(Refused::Mend),
    };
    let (found, other) = (seen.at(slot), seen.at(slot.other()));
    let unproved =
        found.release.is_some() && found.mark != Mark::Proved && found.health != Health::Bad;
    if unproved || replaced(seen, slot) || other.boots || other.service == Service::Runs {
        return Err(Refused::Mend);
    }
    Ok(slot)
}

/// Whether the slot in charge has to get the program of the other one: it has none, or a
/// `back` was cut off.
fn replaced(seen: &Seen, slot: Slot) -> bool {
    let (found, other) = (seen.at(slot), seen.at(slot.other()));
    match (&found.release, &other.release) {
        (_, None) => false,
        (None, Some(_)) => true,
        (Some(_), Some(_)) => found.mark == Mark::Rejected && other.mark == Mark::Proved,
    }
}

/// The slot in charge and the version before.
fn way_back(seen: &Seen) -> Result<(Slot, &str), Refused> {
    let now = at_rest(seen)?;
    let other = seen.at(now.other());
    let before = other.release.as_deref();
    let before = before.filter(|release| {
        other.mark == Mark::Proved && seen.at(now).release.as_deref() != Some(*release)
    });
    Ok((now, before.ok_or(Refused::NoWayBack)?))
}

/// The new slot is healthy. It starts at boot before the journal selects it, and the old one
/// until the switch is over. So a boot at any moment starts a slot that may serve, and
/// `take_back` needs only to disable the new one to change which. The mark of the new slot
/// comes last: a version that fails in the switch is none to go back to.
fn take_over(seen: &Seen, new: Slot) -> Vec<Step> {
    let old = new.other();
    let old_found = seen.at(old);
    let mut steps = vec![];
    if !seen.at(new).boots {
        steps.push(Step::Boots(new, true));
    }
    if seen.journal != Some(Selection::Switching(new)) {
        if !old_found.boots && old_found.release.is_some() {
            steps.push(Step::Boots(old, true));
        }
        steps.push(Step::Journal(Selection::Switching(new)));
    }
    if old_found.service == Service::Runs {
        steps.push(Step::Stop(old));
    }
    steps.push(Step::Journal(Selection::Active(new)));
    // Here or in `mend`, it was turned on if the slot has a program.
    if old_found.boots || old_found.release.is_some() {
        steps.push(Step::Boots(old, false));
    }
    if seen.at(new).mark != Mark::Proved {
        steps.push(Step::Mark(new, Mark::Proved));
    }
    steps
}

/// The new slot goes, and the old one is in charge, also of a pair that had no program: it has
/// none again. The new program goes too, unless it was proved. Once the new slot is disabled,
/// neither a repeat of this nor a boot starts it.
fn take_back(seen: &Seen, new: Slot) -> Plan {
    let old = new.other();
    let (old_found, found) = (seen.at(old), seen.at(new));
    let empty = old_found.release.is_none();
    let mut steps = vec![];
    // Before the journal lets it serve again, so that a boot then starts it. `take_over` left
    // it on, so after a switch this is only for a change by hand.
    if !old_found.boots && !empty {
        steps.push(Step::Boots(old, true));
    }
    if seen.journal != Some(Selection::Failed(new)) {
        steps.extend(failed(new));
    } else if found.boots {
        steps.push(Step::Boots(new, false));
    }
    if found.service != Service::Stopped {
        steps.push(Step::End(new));
    }
    if found.release.is_some() && found.mark != Mark::Proved {
        steps.push(Step::Clear(new));
    }
    // Before the start: if the old version does not start either, a roll is possible again.
    steps.push(Step::Journal(Selection::Active(old)));
    let mut plan = Plan::from(steps);
    if !empty && old_found.service != Service::Runs {
        plan.then(up(old_found, old));
    }
    plan
}

/// The journal is settled. The slots can differ from it, as after a crash or a `back` that was
/// cut off.
fn settle(seen: &Seen, slot: Slot) -> Result<Plan, Refused> {
    let found = seen.at(slot);
    let replaced = replaced(seen, slot);
    if found.release.is_none() && !replaced {
        // The other slot first, or a roll would be refused.
        let steps = retire(seen, slot.other());
        return match steps.is_empty() {
            true => Err(Refused::NoProgram(slot)),
            false => Ok(steps.into()),
        };
    }
    if replaced {
        return Ok(replace(seen, slot));
    }
    let other = seen.at(slot.other());
    let can_serve = other.release.is_some() && other.mark == Mark::Proved;
    if can_serve && (other.boots || other.service == Service::Runs) {
        return Ok(relieve(seen, slot));
    }
    let mut steps = vec![];
    if !found.boots {
        steps.push(Step::Boots(slot, true));
    }
    steps.extend(retire(seen, slot.other()));
    let mut plan = Plan::from(steps);
    let unproved = found.mark != Mark::Proved;
    if found.service != Service::Runs || (unproved && found.health != Health::Bad) {
        plan.then(up(found, slot));
        if unproved && plan.asks.is_none() {
            plan.steps.push(Step::Mark(slot, Mark::Proved));
        }
    }
    Ok(plan)
}

/// The other slot serves, or would after a boot, as in a `replace` that was cut off. It does so
/// until the slot in charge is proved, and is in charge itself if that one fails.
fn relieve(seen: &Seen, slot: Slot) -> Plan {
    let (mut plan, other) = (up(seen.at(slot), slot).stands_in(), slot.other());
    if plan.asks.is_none() {
        return serve(seen, slot).into();
    }
    // Once the slot is found not healthy, a boot has to start the other one.
    if !seen.at(other).boots {
        plan.steps.insert(0, Step::Boots(other, true));
    }
    plan
}

/// The slot in charge is healthy, so it serves alone and is proved.
fn serve(seen: &Seen, slot: Slot) -> Vec<Step> {
    let (found, mut steps) = (seen.at(slot), vec![]);
    if !found.boots {
        steps.push(Step::Boots(slot, true));
    }
    steps.extend(retire(seen, slot.other()));
    if found.mark != Mark::Proved {
        steps.push(Step::Mark(slot, Mark::Proved));
    }
    steps
}

/// The slot in charge goes on with the program of the other one. Until it has that, nothing
/// may start it, neither a boot nor Windows after a crash. So a boot starts the other slot,
/// which has the right program already, until this one is proved.
fn replace(seen: &Seen, slot: Slot) -> Plan {
    let (other, mut steps) = (slot.other(), vec![]);
    if !seen.at(other).boots {
        steps.push(Step::Boots(other, true));
    }
    if seen.at(slot).boots {
        steps.push(Step::Boots(slot, false));
    }
    steps.extend([
        // Also if it was found stopped: Windows can have started it again until now.
        Step::End(slot),
        Step::Copy(slot),
        Step::Start(slot),
    ]);
    let failed = vec![];
    let asks = Some(Ask { slot, failed });
    Plan { steps, asks }.stands_in()
}

fn retire(seen: &Seen, slot: Slot) -> Vec<Step> {
    let mut steps = vec![];
    if seen.at(slot).boots {
        steps.push(Step::Boots(slot, false));
    }
    if seen.at(slot).service == Service::Runs {
        steps.push(Step::Stop(slot));
    }
    steps
}

/// Until the slot runs, and its health unless that is good already. Windows starts no service
/// that is still stopping.
fn up(found: &Found, slot: Slot) -> Plan {
    let mut steps = vec![];
    if found.service == Service::Stopping {
        steps.push(Step::Ended(slot));
    }
    if found.service != Service::Runs {
        steps.push(Step::Start(slot));
    }
    let known = steps.is_empty() && found.health == Health::Good;
    let failed = vec![];
    let asks = (!known).then_some(Ask { slot, failed });
    Plan { steps, asks }
}

// By its path, as the program of Windows takes this file by its own.
#[cfg(test)]
#[path = "pair/tests.rs"]
mod tests;
