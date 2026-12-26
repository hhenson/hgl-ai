//! `override end FLIGHT`: end the flight that can no longer end by itself, as its unit
//! is broken or its host is gone (hgl-ai#3012). The request waits in the set. A round
//! decides it, and for a broken unit the agent's inspection.
use super::*;
use proof::Flight;
use service::Hosts;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum EndState {
    Pending,
    Done,
    Refused,
}

/// A request to end `flight`. A decided one stays until the kit has its record.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct End {
    pub flight: String,
    pub unit: String,
    pub host: String,
    pub since: String,
    /// The revision of the host's report when the request was taken.
    pub report: u64,
    pub state: EndState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The flight as it was, where it was ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<Value>,
}

/// What the agent found of a broken unit.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Repair {
    /// The request to end it. Absent once the flight has ended without the agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<String>,
    /// Why the unit is still broken.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused: Option<String>,
}

impl Plan {
    fn pending_end(&self) -> Option<(&String, &End)> {
        let mut ends = self.ends.iter();
        ends.find(|(_, end)| end.state == EndState::Pending)
    }

    /// The request that waits for this flight to end.
    pub(crate) fn end_of(&self, flight: &str) -> Option<&str> {
        let (id, end) = self.pending_end()?;
        (end.flight == flight).then_some(id.as_str())
    }

    /// Take a request, once.
    pub(crate) fn take_end(&mut self, id: &str, flight: &str, report: u64, at: &str) -> Result<()> {
        let f = self
            .flight
            .as_ref()
            .with_context(|| format!("{flight} is not under way, no order is"))?;
        let op = f.op();
        ensure!(
            f.id() == flight,
            "{flight} is not under way, the order for {} on {} is {}",
            op.unit,
            op.host,
            f.id()
        );
        if let Some(other) = self.end_of(flight) {
            bail!(
                "{other} already asks to end the order for {} on {}",
                op.unit,
                op.host
            );
        }
        let end = End {
            flight: flight.into(),
            unit: op.unit.clone(),
            host: op.host.clone(),
            since: at.into(),
            report,
            state: EndState::Pending,
            reason: None,
            before: None,
        };
        self.ends.insert(id.into(), end);
        Ok(())
    }

    /// Decide the request that waits, before the round looks at the flight. `hosts` are
    /// the readable reports: an unreadable one says nothing, and is not `gone`.
    pub(crate) fn decide_end(
        &mut self,
        hosts: &Hosts,
        unreadable: &[String],
        now: hgl_ai_kit::Time,
    ) {
        let Some((id, end)) = self.pending_end().map(|(id, e)| (id.clone(), e.clone())) else {
            return;
        };
        let (unit, host) = (&end.unit, &end.host);
        let at = utc_stamp(now);
        let decided = match self.flight.take_if(|f| f.id() == end.flight) {
            None => Some(Err(format!("the order for {unit} on {host} is over"))),
            Some(f) => {
                let report = hosts.get(host);
                let record = report.and_then(|h| h.units.get(unit));
                let before = json!({
                    "flight": end.flight, "unit": unit, "host": host,
                    "version": f.op().version, "build": f.op().build,
                    "state": record.map(|r| r.state),
                });
                let over = record.is_some_and(|r| r.completed.as_deref() == Some(f.id()));
                let gone = !unreadable.contains(host)
                    && (record.is_none() || self.health.missing(host) && !over);
                if gone {
                    self.end_without_agent(f, &id, record.is_some(), &at);
                    Some(Ok(before))
                } else {
                    let decided = record.and_then(|r| decide(&id, &end, r, report));
                    self.flight = Some(f);
                    decided.map(|ended| ended.map(|()| before))
                }
            }
        };
        let decided = decided.or_else(|| {
            let since = hgl_ai_kit::clock::parse_stamp(&end.since);
            let late = since
                .zip(self.requests.wait())
                .is_none_or(|(since, wait)| now - since > wait);
            late.then(|| {
                let wait = &self.requests.wait;
                Err(format!(
                    "waited for {wait}: the agent of {unit} on {host} did not answer"
                ))
            })
        });
        let Some(decided) = decided else { return };
        let end = self.ends.get_mut(&id).expect("pending");
        match decided {
            Ok(before) => {
                end.state = EndState::Done;
                end.before = Some(before);
            }
            Err(why) => {
                end.state = EndState::Refused;
                end.reason = Some(why);
            }
        }
    }

    // The agent is not there to end it. It refuses the order when it is back, and the
    // host gets no other one until then.
    fn end_without_agent(&mut self, f: Flight, by: &str, reported: bool, at: &str) {
        self.unprovided.clear();
        let op = f.op();
        let (host, reason) = (
            op.host.clone(),
            format!(
                "the order for {} was ended by {by}: the host is gone",
                op.host
            ),
        );
        if let Some(id) = &f.request {
            self.close(&id.clone(), &reason, at);
        }
        if reported {
            self.ended.insert(host, f);
        }
    }

    /// Drop each decided request once the kit has its record, and answers by that. A read
    /// that fails drops nothing: the decision is only here.
    pub(crate) async fn drop_ends(&mut self, h: &dyn Hub) -> Result<()> {
        let decided = self.ends.iter();
        let decided = decided.filter(|(_, end)| end.state != EndState::Pending);
        let decided: Vec<_> = decided.map(|(id, _)| id.clone()).collect();
        for id in decided {
            let record = format!("doc.deploy.override.{id}");
            if h.doc_get(&record).await?.is_some() {
                self.ends.remove(&id);
            }
        }
        Ok(())
    }

    /// Forget an ended flight once its host is back and has given the order up.
    pub(crate) fn settle_ended(&mut self, hosts: &Hosts, unreadable: &[String]) {
        self.ended.retain(|host, f| {
            if unreadable.contains(host) {
                return true;
            }
            let unit = &f.op().unit;
            let host = hosts.get(host).filter(|h| h.units.contains_key(unit));
            host.is_some_and(|h| !h.past(unit, f.id()))
        });
    }

    /// A set that was lost or restored no longer has the order that a unit is in the middle
    /// of, and can name another one for that host. The agent first gives up the one that it is
    /// in the middle of, as one that ended while the host was gone.
    pub(crate) fn take_lost(&mut self, hosts: &Hosts, at: &str) {
        for (name, host) in hosts {
            let open = host.units.values().filter(|r| !r.at_rest());
            let open: Vec<_> = open
                .filter_map(|r| r.order.as_ref())
                .filter(|f| f.op().host == *name)
                .collect();
            let known = self.order_of(name).map(|(f, _)| f.id());
            if open.iter().any(|f| Some(f.id()) == known) {
                continue;
            }
            let Some(f) = open.first() else { continue };
            if let Some(id) = &f.request {
                let why = format!("the set was restored without its order for {name}");
                self.close(id, &why, at);
            }
            self.ended.insert(name.clone(), (*f).clone());
        }
    }

    /// The order that this host has to work on, and whether it has to give it up.
    pub(crate) fn order_of(&self, host: &str) -> Option<(&Flight, bool)> {
        let ended = self.ended.get(host).map(|f| (f, true));
        ended.or_else(|| {
            let f = self.flight.as_ref()?;
            (f.op().host == host).then_some((f, false))
        })
    }

    /// Why this host gets no order now.
    pub(crate) fn away(&self, host: &str) -> Option<String> {
        if let Some(f) = self.ended.get(host) {
            return Some(awaiting_agent(host, &f.op().unit, f.id()));
        }
        let gone = self.health.missing(host);
        gone.then(|| format!("{host} gets no order until it reports again"))
    }
}

pub(crate) fn awaiting_agent(host: &str, unit: &str, id: &str) -> String {
    format!("{host} gets no order until its agent has given up {id} and {unit} is not broken")
}

/// Of a host that is not gone: the end of its flight, or why it is refused.
fn decide(id: &str, end: &End, r: &Record, report: Option<&Host>) -> Option<Result<(), String>> {
    let repair = r
        .repair
        .as_ref()
        .filter(|r| r.request.as_deref() == Some(id));
    let (unit, host) = (&end.unit, &end.host);
    if r.completed.as_ref() == Some(&end.flight) {
        return Some(match repair {
            Some(_) => Ok(()),
            None => Err(format!("the order for {unit} on {host} ended by itself")),
        });
    }
    if r.state == State::Broken {
        let why = repair?.refused.as_ref()?;
        return Some(Err(format!("{unit} on {host} is still broken: {why}")));
    }
    // Its outcome still has to go out.
    if repair.is_some() {
        return None;
    }
    // A host at work reports soon after the request was taken.
    let reported = report.is_some_and(|h| h.revision != end.report);
    let state = json!(r.state);
    reported.then(|| {
        Err(format!(
            "{unit} on {host} is {}, not broken, and {host} reports",
            string(&state)
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_failed_read_of_a_record_loses_no_decision() {
        let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        let hub = hub.connect("deploy");
        let end = |state| End {
            flight: "flight".into(),
            unit: "builder".into(),
            host: "demo".into(),
            since: "20261218T020000Z".into(),
            report: 1,
            state,
            reason: None,
            before: None,
        };
        let mut p = Plan::default();
        // The hub refuses to read a document of the second name.
        for (id, state) in [
            ("a-recorded", EndState::Done),
            ("b unreadable", EndState::Done),
            ("c-unrecorded", EndState::Refused),
            ("d-pending", EndState::Pending),
        ] {
            p.ends.insert(id.into(), end(state));
        }
        let record = "doc.deploy.override.a-recorded";
        hub.doc_create(record, json!({})).await.unwrap();
        p.drop_ends(&hub).await.unwrap_err();
        let left: Vec<_> = p.ends.keys().map(String::as_str).collect();
        assert_eq!(left, ["b unreadable", "c-unrecorded", "d-pending"]);

        p.ends.remove("b unreadable");
        p.drop_ends(&hub).await.unwrap();
        let left: Vec<_> = p.ends.keys().map(String::as_str).collect();
        assert_eq!(left, ["c-unrecorded", "d-pending"]);
    }
}
