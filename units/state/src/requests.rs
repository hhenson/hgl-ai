//! A result answers an envelope, even when a retry changes the work ID.
//! The publisher is the builder or tester. Only the result names the asker.
use super::*;
use hgl_ai_kit::hub::Seat;

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Request {
    pub seat: String,
    task: Option<Task>,
    pub ask: String,
}

impl Request {
    pub fn for_task(&self, t: &Task) -> bool {
        self.task.as_ref() == Some(t)
    }

    pub fn read(e: &Event) -> Result<Option<Self>, ()> {
        let b = e.b;
        let env = &e.msg.env;
        if env.sender.split('.').next() != Some(e.unit) {
            return Err(());
        }
        let parts = b.get("notify_parts");
        let target = match (b.get("notify"), parts) {
            (None, None) => None,
            (Some(Value::String(name)), None) => Some(Seat::Control { name: name.clone() }),
            (None, Some(parts)) if e.kind != "evt.builder.built" || env.v == 2 => {
                let seat = serde_json::from_value::<Seat>(parts.clone()).map_err(|_| ())?;
                if matches!(seat, Seat::Control { .. }) {
                    return Err(());
                }
                Some(seat)
            }
            _ => return Err(()),
        };
        // A custom test can use a gate build's artifacts. Its purpose is
        // inherited from the build, while its kind identifies role work.
        let role = match (e.unit, text(&b["kind"])) {
            ("tester", "custom") => true,
            ("tester", "rehearsal") => false,
            _ => !matches!(
                text(&b["purpose"]),
                "gate" | "release" | "artifact" | "nightly"
            ),
        };
        if !role {
            return if target.is_none() { Ok(None) } else { Err(()) };
        }
        let Some(ask) = e.about["ask"].as_str() else {
            // Some historical control summaries predate ask correlation.
            return if target.is_none() || (parts.is_none() && env.v == 1) {
                Ok(None)
            } else {
                Err(())
            };
        };
        let seat = target.ok_or(())?.key().map_err(|_| ())?;
        Ok(Some(Self {
            seat,
            task: e.task(),
            ask: ask.into(),
        }))
    }
}

struct Pending {
    request: Request,
    wait: Value,
    custom: bool,
    place: u64,
}

struct Build {
    // Tester reports the handed-off ID. Fresh replaces the original work.
    id: String,
    work: String,
}

// The builder can publish a not-run after its retry has already finished.
// Keep the judged work past settlement. Only a fresh replacement can
// reopen it, irrespective of timestamps or the spelling of the IDs.
#[derive(Default)]
struct Attempts {
    build: Option<Build>,
    verdict: Option<String>,
    replaced: BTreeSet<String>,
}

impl Attempts {
    fn accepts(&self, e: &Event, pending: Option<&Pending>) -> bool {
        let b = e.b;
        let work = pipeline::ResultWork::read(e);
        if self.replaced.iter().any(|id| work.uses(id)) {
            return false;
        }
        if e.unit == "builder" {
            return match &self.build {
                Some(build) => b["replaces"] == build.work,
                None => pending.is_some_and(|p| p.wait["on"] == "build"),
            };
        }
        if self
            .build
            .as_ref()
            .is_some_and(|build| b["build"] != build.id)
        {
            return false;
        }
        match pending {
            Some(p) => p.wait["on"] == "test" && p.custom == (b["kind"] == "custom"),
            None => self.verdict.as_ref().is_some_and(|id| b["replaces"] == *id),
        }
    }

    fn record(&mut self, e: &Event) {
        let b = e.b;
        if let Some(id) = b["replaces"].as_str() {
            self.replaced.insert(id.into());
        }
        if e.unit == "builder" {
            if let Some(old) = &self.build {
                self.replaced.insert(old.id.clone());
            }
            self.verdict = None;
            // Again carries the same replaces as a fresh build that did
            // not run. Keep requiring that link until the retry runs.
            if e.kind == "evt.builder.built" {
                self.build = Some(Build {
                    id: text(&b["id"]).into(),
                    work: pipeline::ResultWork::read(e).id,
                });
            }
        } else {
            if self.build.is_none()
                && let Some(id) = b["build"].as_str()
            {
                self.build = Some(Build {
                    id: id.into(),
                    work: id.into(),
                });
            }
            self.verdict =
                (e.kind == "evt.tester.verdict").then(|| pipeline::ResultWork::read(e).id);
        }
    }
}

#[derive(Default)]
pub(super) struct Requests {
    by_seat: BTreeMap<String, Vec<Pending>>,
    attempts: BTreeMap<Request, Attempts>,
    admitted_tests: BTreeSet<String>,
}

impl Requests {
    pub fn get(&self, request: &Request) -> Option<(u64, &Value)> {
        self.by_seat
            .get(&request.seat)?
            .iter()
            .find(|p| p.request == *request)
            .map(|p| (p.place, &p.wait))
    }

    pub fn visible(&self, seat: &str) -> Option<&Value> {
        // The document exposes one wait. Keep every retry reachable ahead
        // of handoffs, newest EVT place first within each group.
        let mut waits = self.by_seat.get(seat)?.iter().rev();
        waits
            .clone()
            .find(|p| p.wait["result"] == "not-run")
            .or_else(|| waits.next())
            .map(|p| &p.wait)
    }

    pub fn clear(&mut self, seat: &str) {
        self.by_seat.remove(seat);
    }

    pub fn admit(&mut self, seat: &str, e: &Event) {
        let task = e.task();
        for note in &e.admitted {
            // A restart can first reveal an admission at turn end. A
            // repeated admission must never settle a later handoff.
            if note["kind"] == "test"
                && self.admitted_tests.insert(text(&note["id"]).into())
                && let Some(waits) = self.by_seat.get_mut(seat)
            {
                waits.retain(|p| {
                    !p.custom || p.request.task != task || note["ask"] != p.request.ask
                });
            }
        }
    }

    pub fn result(&mut self, request: Request, e: &Event) -> bool {
        let b = e.b;
        let waits = self.by_seat.entry(request.seat.clone()).or_default();
        let previous = waits.iter().position(|p| p.request == request);
        if self
            .attempts
            .get(&request)
            .is_some_and(|a| !a.accepts(e, previous.map(|i| &waits[i])))
        {
            return false;
        }
        self.attempts.entry(request.clone()).or_default().record(e);
        let test = e.unit == "tester";
        let retry = e.kind.ends_with("not_run");
        let handoff = !test && b["status"] == "pass" && b["test"].is_object();
        if let Some(i) = previous {
            waits.remove(i);
        }
        if !retry && !handoff {
            return previous.is_some();
        }
        let on = if test || handoff { "test" } else { "build" };
        let mut wait = json!({"on":on, "since":e.stamp, "ask":request.ask, "result":"running"});
        if retry {
            wait["result"] = json!("not-run");
            wait["reason"] = b["reason"].clone();
            wait[if test { "run_id" } else { "build_id" }] = b["id"].clone();
            wait[e.unit] = b["host"].clone();
            if let Some(cause) = b.get("not_run_cause") {
                wait["cause"] = cause.clone();
            }
        }
        waits.push(Pending {
            request,
            wait,
            place: e.msg.place.seq,
            custom: if test {
                b["kind"] == "custom"
            } else {
                handoff && b["test"]["release"] != true
            },
        });
        true
    }
}
