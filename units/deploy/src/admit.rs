//! Which orders are due, and why the others are not: pure, no hub and no clock. The round
//! tries the picks one after the other, and gives the first order that the hub's records allow.
use super::*;
use proof::Roll;
use service::{Hosts, allowed, pin};

/// What the choice goes by beside the plan, which the round changes as it goes.
#[derive(Clone, Copy)]
pub(crate) struct Fleet<'a> {
    pub hosts: &'a Hosts,
    pub rules: &'a Value,
    pub now: &'a str,
    /// The request that has its turn.
    pub request: Option<(&'a String, &'a Roll)>,
}

/// An order that is due.
#[derive(Debug)]
pub(crate) struct Candidate {
    pub op: Operation,
    pub platform: String,
    pub prior_build: String,
    pub without: Vec<String>,
    /// The build of each platform in this roll.
    pub builds: Map<String, String>,
    /// Why the rules or an earlier failure forbid it.
    pub refused: Option<anyhow::Error>,
}

#[derive(Debug)]
pub(crate) enum Next {
    Order(Box<Candidate>),
    /// No host gets one now. With a reason, a request for it has to end without its roll.
    Nothing(Option<String>),
    /// It ends the round that gets here.
    Fault(anyhow::Error),
}

/// What one unit gets. A unit has at most one order that is due, for its first such host.
#[derive(Debug)]
pub(crate) struct Pick {
    pub unit: String,
    /// The request that this carries out.
    pub request: Option<String>,
    /// Some host has the target already.
    pub started: bool,
    /// Why its last order was cancelled, where the target still has that build. It holds from
    /// the start of the round, also where the round never gets to this unit.
    pub cancelled: Option<String>,
    /// What holds the unit on the hosts before the one of the order.
    pub stalled: Option<String>,
    /// No override gets past that.
    pub no_way: bool,
    /// The first host that is in the middle of something else.
    pub busy: Option<String>,
    /// The hosts that keep their version, see `Plan::all_stay`.
    pub stays: Option<String>,
    pub next: Next,
}

/// `why`, beside what holds on the other hosts: those that keep their version.
pub(crate) fn beside(stays: Option<&str>, why: &str) -> String {
    match stays {
        Some(stays) => format!("{why}. On other hosts, {stays}"),
        None => why.to_owned(),
    }
}

/// The requests that can have their turn, the first one first.
pub(crate) fn requests(plan: &Plan) -> Vec<(&String, &Roll)> {
    // A signed order and an override pin exact builds. Once a retry
    // was accepted for a replaced build, only a new order can name
    // the successor. Keep the original pin out of scheduling.
    let pinned = |id: &str, tests| !plan.retried.contains_key(id) && !plan.waiting_for(id, tests);
    let mut waiting: Vec<_> = plan
        .asks
        .iter()
        .filter(|(_, r)| {
            r.builds.values().all(|id| pinned(id, false))
                && r.signed
                    .as_ref()
                    .is_none_or(|s| pinned(&s.order.operation.build, true))
        })
        .collect();
    // One that could not go lets the other overrides go first.
    waiting.sort_by_key(|(_, r)| (r.force.is_none(), r.put_back));
    waiting
}

/// What each unit with a proven target gets, in the order of their turns. An override is alone.
pub(crate) fn next_orders(plan: &Plan, fleet: &Fleet<'_>) -> Vec<Pick> {
    let hosts = fleet.hosts;
    // The candidate already pins signed orders to the requested build.
    // Overrides carry their own selection outside the release set.
    let targets = match fleet.forced() {
        Some(r) => vec![(&r.unit, &r.version, &r.builds)],
        None => {
            let units = plan.release.units.iter();
            units.map(|(u, e)| (u, &e.version, &e.builds)).collect()
        }
    };
    // Finish a partially rolled unit before considering its successors.
    // One whose order was cancelled lets every other unit go first.
    let mut jobs = Vec::new();
    for (unit, version, builds) in targets {
        let on = |name: &String| fleet.signed().is_none_or(|op| op.host == *name);
        let records = hosts.iter().filter(|(name, _)| on(name));
        let done: Vec<_> = records
            .filter_map(|(_, host)| {
                let r = host.units.get(unit)?;
                let same = r.installed.as_ref() == Some(version);
                Some(same && builds.get(&host.platform) == Some(&r.build))
            })
            .collect();
        let started = done.contains(&true);
        let cancelled = plan.cancelled.get(unit).filter(|last| {
            done.contains(&false) && builds.values().any(|build| *build == last.build)
        });
        let turn = (cancelled.map_or(0, |last| last.order), !started);
        let cancelled = cancelled.map(|last| last.reason.clone());
        jobs.push((turn, unit, version, builds, started, cancelled));
    }
    jobs.sort_by_key(|(turn, ..)| *turn);
    jobs.into_iter()
        .map(|(_, unit, version, builds, started, cancelled)| {
            let request = fleet.request.filter(|(_, r)| r.unit == *unit);
            let requested = request.is_some_and(|(_, r)| r.force.is_some() || r.signed.is_some());
            // Said beside what is found on the other hosts, whichever comes first.
            let stays = match requested {
                true => None,
                false => plan.all_stay(hosts, unit, version),
            };
            let mut pick = Pick {
                unit: unit.clone(),
                request: request.map(|(id, _)| id.clone()),
                started,
                stalled: cancelled
                    .clone()
                    .or_else(|| plan.stalled.get(unit).cloned()),
                cancelled,
                no_way: false,
                busy: None,
                stays,
                next: Next::Nothing(None),
            };
            if let Some(stays) = &pick.stays {
                let why = pick.stalled.as_ref().map(|why| beside(Some(stays), why));
                pick.stalled = why.or_else(|| Some(stays.clone()));
            }
            pick.next = fleet
                .first_host(plan, &mut pick, (version, builds), requested)
                .unwrap_or_else(Next::Fault);
            pick
        })
        .collect()
}

impl Fleet<'_> {
    fn forced(&self) -> Option<&Roll> {
        let request = self.request.map(|(_, r)| r);
        request.filter(|r| r.force.is_some())
    }

    fn signed(&self) -> Option<&Operation> {
        let signed = self.request?.1.signed.as_ref();
        signed.map(|s| &s.order.operation)
    }

    /// Why the request with the turn has to end without an order. An error: it waits.
    pub(crate) fn refusal(&self, p: &Plan) -> Result<Option<String>> {
        let Some((_, r)) = self.request else {
            return Ok(None);
        };
        let hosts = self.hosts;
        ensure!(
            p.landed
                .get(&r.unit)
                .is_some_and(|v| v.contains_key(&r.version)),
            "waiting for landing {}",
            r.version
        );
        let signed = self.signed();
        if let Some(op) = signed {
            let host = hosts
                .get(&op.host)
                .filter(|host| host.units.contains_key(&op.unit))
                .context("unknown signed host or unit")?;
            let (_, artifact) =
                p.artifact(&op.unit, &op.version, &host.platform, Some(&op.build))?;
            if !artifact.without.is_empty() {
                return Ok(Some("marked build requires override".into()));
            }
            // The next tick would undo it for what the fleet wants.
            let mut others = hosts.iter().filter(|(name, _)| **name != op.host);
            if p.wanted.get(&op.unit) != Some(&op.version)
                && others.any(|(_, host)| {
                    let r = host.units.get(&op.unit);
                    r.is_some_and(|r| r.installed.as_ref() != Some(&op.version))
                })
                && pin(self.rules, &op.unit, self.now)
                    .is_none_or(|pin| pin["version"] != op.version)
            {
                return Ok(Some(format!(
                    "other hosts want another version, pin {} at {} first",
                    op.unit, op.version
                )));
            }
        }
        let Some(prior) = &r.prior else {
            return Ok(None);
        };
        let mut asked = hosts
            .iter()
            .filter(|(name, _)| signed.is_none_or(|op| op.host == **name))
            .filter_map(|(_, host)| host.units.get(&r.unit));
        let wrong = asked.any(|rec| {
            rec.installed.as_ref() != Some(prior)
                && (rec.installed.as_ref() != Some(&r.version)
                    || signed.is_some_and(|op| rec.build != op.build))
        });
        Ok(wrong.then(|| "wrong prior version".into()))
    }

    /// Why the unit has no proof for its target, and whether that holds a host. What is wrong with
    /// an older version matters only to the hosts that can still get it.
    pub(crate) fn unproven(&self, plan: &Plan, unit: &str, error: &str) -> (String, bool) {
        let hosts = self.hosts;
        let wanted = plan.wanted.get(unit).filter(|_| self.signed().is_none());
        let Some((wanted, stays)) = wanted.and_then(|v| Some((v, plan.all_stay(hosts, unit, v)?)))
        else {
            let before = plan.stalled.get(unit);
            return (before.map_or(error, String::as_str).into(), true);
        };
        let mut records = hosts.values().filter_map(|h| h.units.get(unit));
        let lacks = records.any(|r| {
            let installed = r.installed.as_ref();
            installed != Some(wanted) && !plan.keeps(unit, installed, &r.build, wanted)
        });
        match lacks {
            true => (beside(Some(&stays), error), true),
            false => (stays, false),
        }
    }

    // The order of the first host that can take one. `pick` gets what holds those before it.
    fn first_host(
        &self,
        p: &Plan,
        pick: &mut Pick,
        (version, builds): (&String, &Map<String, String>),
        requested: bool,
    ) -> Result<Next> {
        let unit = pick.unit.clone();
        let (mut runs, mut away) = (false, None);
        for (name, host) in self.hosts {
            let Some(r) = host.units.get(&unit) else {
                continue;
            };
            if self.signed().is_some_and(|op| op.host != *name) {
                continue;
            }
            runs = true;
            let target = builds
                .get(&host.platform)
                .with_context(|| format!("no build named for {}", host.platform))?;
            let (build, a) = p.artifact(&unit, version, &host.platform, Some(target))?;
            if r.build == build && r.installed.as_ref() == Some(version) {
                continue;
            }
            // A host that has a later one waits for the next landing.
            if !requested && p.stays(name, &unit, r, version).is_some() {
                continue;
            }
            if let Some(why) = p.away(name) {
                if pick.stalled.is_none() || pick.stalled == pick.stays {
                    pick.stalled = Some(beside(pick.stays.as_deref(), &why));
                }
                pick.no_way = true;
                away = Some(why);
                continue;
            }
            // No order is under way, so nothing here ends this. It holds its own host.
            if let Some(why) = host.busy(name) {
                pick.stalled = Some(beside(pick.stays.as_deref(), &why));
                pick.no_way = true;
                pick.busy.get_or_insert_with(|| why.clone());
                away = Some(why);
                continue;
            }
            let op = Operation {
                unit,
                version: version.clone(),
                host: name.clone(),
                prior: r.installed.clone().context("unknown installed version")?,
                build: build.to_owned(),
            };
            let refused = match self.forced() {
                Some(_) => None,
                None => allowed(&op, r, self.rules, self.now).err(),
            };
            return Ok(Next::Order(Box::new(Candidate {
                op,
                platform: host.platform.clone(),
                prior_build: r.build.clone(),
                without: a.without.clone(),
                builds: builds.clone(),
                refused,
            })));
        }
        // An override does not change what is wanted before it moves a host.
        if self.forced().is_some() && !runs {
            away = Some(format!("no host runs {unit}"));
        }
        Ok(Next::Nothing(away))
    }
}

#[cfg(test)]
mod tests;
