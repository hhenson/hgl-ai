//! What the pair command of Windows decides: `look`, `roll`, `back` and `mend`, each a pure
//! function of the two slots, the journal and health. It does nothing itself, and uses
//! nothing of Unix or of Windows. See `docs/windows.md`.
//!
//! Windows does not let anybody replace the program of a running process, so each slot has
//! a program of its own. Which slot is in charge is the journal's word (`slots.rs`).
//!
//! A command is a list of steps. Its caller does one after the other and stops at the first
//! that fails. Wherever it stopped, `mend` of what is found then gives the steps that are left.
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

/// One slot as it was found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Found {
    /// The release of its program. None: it has no whole one.
    pub release: Option<String>,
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

/// Each is done whole or not at all, and is on the disk before the next.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// Replace the journal by one rename.
    Journal(Selection),
    /// Give the slot, which is stopped, the checked program of this release.
    Put(Slot, String),
    /// Give the slot, which is stopped, the program that the other one has.
    Copy(Slot),
    /// Take away the program of the slot, which is stopped.
    Clear(Slot),
    /// Whether Windows starts it at boot.
    Boots(Slot, bool),
    Start(Slot),
    /// Wait until it is healthy. This fails once health is `Bad`.
    Healthy(Slot),
    /// Tell it to stop, and do not wait for its end.
    Stop(Slot),
    /// Wait until it has ended by itself.
    Ended(Slot),
    /// End it now, with its work. It is told to stop first, or Windows takes its end for a
    /// crash and starts it again.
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
    #[error("slot {} has no program, and nothing here can stand in for it", .0.letter())]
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
    /// The slot in charge is not healthy, and there is no other version here.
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
        (Err(why), _) => Needs::Hand(why),
        (Ok(_), None) => Needs::Hand(Refused::Journal),
        (Ok(steps), Some(_)) if !steps.is_empty() => Needs::Mend,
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
pub fn roll(seen: &Seen, release: &str) -> Result<Vec<Step>, Refused> {
    let now = at_rest(seen)?;
    if seen.at(now).release.as_deref() == Some(release) {
        return Err(Refused::Same(release.into()));
    }
    let new = now.other();
    if seen.at(new).service == Service::Stopping {
        return Err(Refused::Busy(new));
    }
    // The journal comes first: from here on the program of the new slot is not proved.
    let mut steps = vec![Step::Journal(Selection::Starting(new))];
    if seen.at(new).release.as_deref() != Some(release) {
        steps.push(Step::Put(new, release.into()));
    }
    steps.extend([Step::Start(new), Step::Healthy(new)]);
    steps.extend(take_over(seen, new));
    Ok(steps)
}

/// Bring the version before back in charge. If its old process still works, that one is left
/// alone: the slot in charge is ended and starts again with the version before.
pub fn back(seen: &Seen) -> Result<Vec<Step>, Refused> {
    let (now, release) = way_back(seen)?;
    if seen.at(now.other()).service != Service::Stopping {
        return roll(seen, release);
    }
    let mut steps = vec![];
    if seen.at(now).service != Service::Stopped {
        steps.push(Step::End(now));
    }
    steps.extend([Step::Copy(now), Step::Start(now), Step::Healthy(now)]);
    Ok(steps)
}

/// End what was cut off: no step if nothing was. A new slot that was not proved goes, and one
/// that was proved takes over, unless it is unhealthy by now.
pub fn mend(seen: &Seen) -> Result<Vec<Step>, Refused> {
    match seen.journal {
        None | Some(Selection::Legacy) => Err(Refused::Journal),
        Some(Selection::Active(slot)) => settle(seen, slot),
        Some(Selection::Starting(new)) => take_back(seen, new),
        Some(Selection::Switching(new)) => {
            let found = seen.at(new);
            if found.release.is_none() || found.health == Health::Bad {
                // So that the old slot may serve again, and a repeat knows of the failure.
                let mut steps = vec![Step::Journal(Selection::Starting(new))];
                steps.extend(take_back(seen, new)?);
                return Ok(steps);
            }
            let mut steps = up(found.service, new);
            if found.service == Service::Runs && found.health == Health::Unknown {
                steps.push(Step::Healthy(new));
            }
            steps.extend(take_over(seen, new));
            Ok(steps)
        }
    }
}

/// The slot in charge, where no roll is under way and the other slot is idle or on its way
/// there.
fn at_rest(seen: &Seen) -> Result<Slot, Refused> {
    match seen.journal {
        None | Some(Selection::Legacy) => Err(Refused::Journal),
        Some(Selection::Active(slot)) => {
            let other = seen.at(slot.other());
            if other.boots || other.service == Service::Runs {
                return Err(Refused::Mend);
            }
            Ok(slot)
        }
        Some(_) => Err(Refused::Mend),
    }
}

/// The slot in charge and the version before. At rest the other slot has a version that was
/// in charge once, or none: `take_back` removes every other one.
fn way_back(seen: &Seen) -> Result<(Slot, &str), Refused> {
    let now = at_rest(seen)?;
    let before = seen.at(now.other()).release.as_deref();
    let before = before.filter(|release| seen.at(now).release.as_deref() != Some(*release));
    Ok((now, before.ok_or(Refused::NoWayBack)?))
}

/// The new slot is healthy. It starts at boot before the journal selects it, and the old one
/// until after that. So a boot at any moment starts a slot that may serve.
fn take_over(seen: &Seen, new: Slot) -> Vec<Step> {
    let mut steps = vec![];
    if !seen.at(new).boots {
        steps.push(Step::Boots(new, true));
    }
    if seen.journal != Some(Selection::Switching(new)) {
        steps.push(Step::Journal(Selection::Switching(new)));
    }
    steps.extend(retire(seen, new.other()));
    steps.push(Step::Journal(Selection::Active(new)));
    steps
}

/// The new slot goes, with its program, and the old one is in charge.
fn take_back(seen: &Seen, new: Slot) -> Result<Vec<Step>, Refused> {
    let old = new.other();
    let (old_found, found) = (seen.at(old), seen.at(new));
    if old_found.release.is_none() {
        return Err(Refused::NoProgram(old));
    }
    let mut steps = vec![];
    if !old_found.boots {
        steps.push(Step::Boots(old, true));
    }
    if found.boots {
        steps.push(Step::Boots(new, false));
    }
    if found.service != Service::Stopped {
        steps.push(Step::End(new));
    }
    if found.release.is_some() {
        steps.push(Step::Clear(new));
    }
    // Before the start: if the old version does not start either, a roll is possible again.
    steps.push(Step::Journal(Selection::Active(old)));
    steps.extend(up(old_found.service, old));
    Ok(steps)
}

/// The journal is settled. The slots can differ from it, as after a crash.
fn settle(seen: &Seen, slot: Slot) -> Result<Vec<Step>, Refused> {
    let found = seen.at(slot);
    let mut service = found.service;
    let mut steps = vec![];
    if !found.boots {
        steps.push(Step::Boots(slot, true));
    }
    steps.extend(retire(seen, slot.other()));
    if found.release.is_none() {
        if seen.at(slot.other()).release.is_none() {
            return Err(Refused::NoProgram(slot));
        }
        if service != Service::Stopped {
            steps.push(Step::End(slot));
            service = Service::Stopped;
        }
        steps.push(Step::Copy(slot));
    }
    steps.extend(up(service, slot));
    Ok(steps)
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

/// Windows starts no service that is still stopping.
fn up(service: Service, slot: Slot) -> Vec<Step> {
    let start = [Step::Start(slot), Step::Healthy(slot)];
    match service {
        Service::Runs => vec![],
        Service::Stopped => start.into(),
        Service::Stopping => [Step::Ended(slot)].into_iter().chain(start).collect(),
    }
}

#[cfg(test)]
mod tests;
