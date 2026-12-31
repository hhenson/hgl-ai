//! The command past each state that holds a roll, for deploy status.
use super::*;

pub(crate) fn end(flight: &str) -> String {
    format!("hgl-ai deploy override end {flight} --reason TEXT")
}

fn roll(unit: &str, version: &str) -> String {
    format!("hgl-ai deploy override roll {unit}@{version} --reason TEXT")
}

/// The pin that a roll-back leaves, set by the operator.
pub(crate) fn pin(unit: &str, version: &str, build: &str, at: &str) -> String {
    let pin = json!({"version":version,"build":build,"reason":"rolled back",
        "by":"operator","at":at});
    format!("hgl-ai rules set pins.{unit} '{pin}' --reason TEXT")
}

/// Host to the command that lifts each restart hold which is not done. A host without a
/// report has not done it.
pub(crate) fn restarts(rules: &Value, hosts: &Map<String, Value>) -> Map<String, Vec<String>> {
    let rows = rules["dispatch_hold"]["holds"].as_array();
    let names: Set<&str> = rows
        .into_iter()
        .flatten()
        .filter_map(|hold| hold["host"].as_str())
        .collect();
    let mut found = Map::new();
    for host in names {
        let report = hosts.get(&host_key(host));
        let mut clear = Vec::new();
        for id in restart::holds(rules, host).unwrap_or_default() {
            if report.is_none_or(|r| r["restarts"][id.to_string()] != "Done") {
                clear.push(format!("hgl-ai hold clear {id} --reason TEXT"));
            }
        }
        if !clear.is_empty() {
            found.insert(host.to_owned(), clear);
        }
    }
    found
}

/// What an override of a stalled unit can take, see `Proof::fitting`.
pub(crate) struct Fit {
    /// Platform to the build to select, also one that was made without a step.
    pub chosen: Map<String, String>,
    /// The passed builds that an override refuses now.
    pub refused: Map<String, Refused>,
    /// Each platform has one in `chosen`.
    pub together: bool,
}

/// Why an override refuses a passed build, with the build to make again.
pub(crate) enum Refused {
    Replaced(String),
    /// Its record is there, and shows that the work is not complete.
    Spoilt(String),
    /// Also a read that failed. `stalled` has the reason.
    Other,
}

impl Plan {
    /// The override that had its turn goes behind the others.
    pub(crate) fn put_back_override(&mut self) {
        let at = self.seq;
        if let Some(roll) = self.turn.take().and_then(|id| self.asks.get_mut(&id)) {
            roll.put_back = at;
        }
    }

    /// Name the way past what holds each unit. The round has named the one of its flight.
    /// `fits`: the units whose version can be installed on their hosts, see `Proof::fitting`.
    pub(crate) fn name_ways(&mut self, fits: &Map<String, Fit>) {
        // An end command for the active flight can supersede a pin repair.
        self.pin_orders.retain(|unit, _| {
            self.ways
                .get(unit)
                .is_some_and(|cmd| cmd.starts_with("hgl-ai rules set pins."))
        });
        let mut ways = Map::new();
        for unit in self.stalled.keys() {
            // An override that waits already is no reason to ask for another one.
            let mut asks = self.asks.values();
            if let Some(fit) = fits.get(unit)
                && !self.no_way.contains(unit)
                && (self.stalled_orders.contains_key(unit) || !self.staying.contains(unit))
                && !asks.any(|r| r.unit == *unit && r.force.is_some())
                && let Some(way) = self.way_past(unit, fit)
            {
                ways.insert(unit.clone(), way);
            }
        }
        ways.append(&mut self.ways);
        self.ways = ways;
    }

    /// The version that a stalled unit waits for: that of its signed order, which can be
    /// another one than the fleet wants.
    pub(crate) fn stalled_version(&self, unit: &str) -> Option<&String> {
        let ordered = self.stalled_orders.get(unit);
        ordered.or_else(|| self.wanted.get(unit))
    }

    // An override needs a passed artifact that nothing replaced, for each platform on which
    // a host runs the unit. Without one the way is the builder's.
    fn way_past(&self, unit: &str, fit: &Fit) -> Option<String> {
        let version = self.stalled_version(unit)?;
        let (mut builds, mut named) = (Vec::new(), false);
        for platform in self.targets.get(unit)? {
            let last = self.latest_attempt(unit, version, platform, None);
            let complete = last.filter(|(_, a)| a.passed);
            if let Some(id) = fit.chosen.get(platform)
                && complete.is_none_or(|(complete, _)| complete != id)
            {
                named = true;
                builds.push(id);
                continue;
            }
            let Some((id, a)) = complete else {
                // Not built yet. Builder's own status says what that waits for.
                let (id, _) = last?;
                return Some(match self.retries.contains_key(id) {
                    true => format!("hgl-ai build again {id}"),
                    false => format!("hgl-ai build override without {id} STEP --reason TEXT"),
                });
            };
            match self.waiting.get(id) {
                Some(cause) if cause == id => {
                    return Some(format!("hgl-ai build override fresh {id} --reason TEXT"));
                }
                Some(_) => return Some(format!("hgl-ai deploy recover {id} --reason TEXT")),
                None => {}
            }
            let run = self.runs.get(id);
            if let Some(run) = run
                && self.waiting.get(run).is_some_and(|cause| cause != run)
            {
                return Some(format!("hgl-ai deploy recover {run} --reason TEXT"));
            }
            match fit.refused.get(id) {
                // Deploy asks for it, too. Once builder has accepted, a new one is on its way.
                Some(Refused::Replaced(id)) => {
                    let again = !self.retried.contains_key(id);
                    return again.then(|| format!("hgl-ai build again {id}"));
                }
                Some(Refused::Spoilt(id)) => {
                    return Some(format!("hgl-ai build override fresh {id} --reason TEXT"));
                }
                Some(Refused::Other) => return None,
                None => {}
            }
            // Only by its name, where a later one is no longer kept.
            named |= self.build_gap(a);
            builds.push(id);
        }
        if !fit.together {
            return None;
        }
        let mut way = roll(unit, version);
        if named {
            for id in builds {
                way.push_str(" --build ");
                way.push_str(id);
            }
        }
        Some(way)
    }
}
