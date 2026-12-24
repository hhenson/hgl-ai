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

/// Host to the command that lifts each restart hold which is not done.
pub(crate) fn restarts(rules: &Value, hosts: &Map<String, Value>) -> Map<String, Vec<String>> {
    let mut found = Map::new();
    for (key, report) in hosts {
        let host = key.strip_prefix("doc.deploy.host.").unwrap_or(key);
        let mut clear = Vec::new();
        for id in restart::holds(rules, host).unwrap_or_default() {
            if report["restarts"][id.to_string()] != "Done" {
                clear.push(format!("hgl-ai hold clear {id} --reason TEXT"));
            }
        }
        if !clear.is_empty() {
            found.insert(host.to_owned(), clear);
        }
    }
    found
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
    pub(crate) fn name_ways(&mut self) {
        let mut ways = Map::new();
        for unit in self.stalled.keys() {
            // An override that waits already is no reason to ask for another one.
            let mut asks = self.asks.values();
            if !self.no_way.contains(unit)
                && !asks.any(|r| r.unit == *unit && r.force.is_some())
                && let Some(way) = self.way_past(unit)
            {
                ways.insert(unit.clone(), way);
            }
        }
        ways.append(&mut self.ways);
        self.ways = ways;
    }

    // An override needs a passed artifact that nothing replaced. Without one the way is
    // the builder's.
    fn way_past(&self, unit: &str) -> Option<String> {
        let version = self.wanted.get(unit)?;
        let platforms = self.landed.get(unit)?.get(version)?;
        for platform in platforms {
            // Not built yet. Builder's own status says what that waits for.
            let (id, a) = self.latest_attempt(unit, version, platform, None)?;
            if !a.passed {
                return Some(match self.retries.contains_key(id) {
                    true => format!("hgl-ai build again {id}"),
                    false => format!("hgl-ai build override without {id} STEP --reason TEXT"),
                });
            }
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
        }
        Some(roll(unit, version))
    }
}
