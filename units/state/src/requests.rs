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

enum Successor {
    Verdict(String),
    NotRun(Value),
}

fn retry_wait(e: &Event) -> Value {
    let b = e.b;
    let test = e.unit == "tester";
    let on = if test { "test" } else { "build" };
    let mut wait = json!({"on":on, "since":e.stamp, "ask":e.about["ask"],
        "result":"not-run", "reason":b["reason"]});
    wait[if test { "run_id" } else { "build_id" }] = b["id"].clone();
    wait[e.unit] = b["host"].clone();
    if let Some(cause) = b.get("not_run_cause") {
        wait["cause"] = cause.clone();
    }
    wait
}

// Either producer can publish a not-run after its retry has finished.
// Keep judged work past settlement so only a fresh replacement can reopen it.
#[derive(Default)]
struct Attempts {
    build: Option<Build>,
    verdict: Option<String>,
    replaced: BTreeSet<String>,
    successors: BTreeMap<String, Successor>,
}

impl Attempts {
    fn accept_or_defer(&mut self, e: &Event, pending: Option<&Pending>) -> bool {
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
            || b["replaces"]
                .as_str()
                .is_some_and(|id| self.replaced.contains(id))
        {
            return false;
        }
        if let Some(p) = pending {
            return p.wait["on"] == "test" && p.custom == (b["kind"] == "custom");
        }
        let Some(current) = &self.verdict else {
            return false;
        };
        if b["kind"] != "release" || work.id == *current {
            return false;
        }
        let Some(parent) = b["replaces"].as_str() else {
            // Tester again drops replaces. Its verdict can supersede the
            // old one before the intervening fresh not-run arrives.
            return e.kind == "evt.tester.verdict";
        };
        if parent == current {
            return true;
        }
        // Tester can accept fresh against a saved verdict before that
        // verdict reaches EVT. Keep the link within this request and build.
        self.successors.entry(parent.into()).or_insert_with(|| {
            if e.kind == "evt.tester.verdict" {
                Successor::Verdict(work.id)
            } else {
                Successor::NotRun(retry_wait(e))
            }
        });
        false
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
            self.successors.clear();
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
            if let Some(old) = self.verdict.take() {
                self.replaced.insert(old);
            }
            self.verdict =
                (e.kind == "evt.tester.verdict").then(|| pipeline::ResultWork::read(e).id);
        }
    }

    fn resolve_successors(&mut self) -> Option<Value> {
        // Each link is consumed once. A chain can arrive in reverse order.
        while let Some(parent) = &self.verdict
            && let Some(next) = self.successors.remove(parent)
        {
            self.replaced.insert(parent.clone());
            match next {
                Successor::Verdict(id) => self.verdict = Some(id),
                Successor::NotRun(wait) => {
                    self.verdict = None;
                    return Some(wait);
                }
            }
        }
        None
    }
}

struct TestRun {
    seat: Option<String>,
    task: Option<Task>,
    ask: Option<String>,
    build: Option<String>,
}

struct TestAdmission {
    seat: String,
    place: u64,
    applied: bool,
}

impl TestRun {
    fn matches(&self, request: &Request, attempts: &Attempts) -> bool {
        self.seat.as_ref() == Some(&request.seat)
            && self.task == request.task
            && self.ask.as_ref().is_none_or(|ask| ask == &request.ask)
            && attempts
                .build
                .as_ref()
                .is_none_or(|b| self.build.as_ref() == Some(&b.id))
    }
}

#[derive(Default)]
pub(super) struct Requests {
    by_seat: BTreeMap<String, Vec<Pending>>,
    attempts: BTreeMap<Request, Attempts>,
    test_notes: BTreeMap<String, TestRun>,
    admissions: BTreeMap<String, TestAdmission>,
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

    pub fn started(&mut self, e: &Event) {
        let b = e.b;
        if matches!(text(&b["kind"]), "named" | "custom")
            && e.msg.env.sender.split('.').next() == Some("tester")
        {
            // Tester publishes note.test with this stable envelope ID.
            // The ended event has counts but no build or asker.
            self.test_notes.insert(
                format!("test-{}", text(&b["run"])),
                TestRun {
                    seat: serde_json::from_value::<Seat>(b["asker"].clone())
                        .ok()
                        .and_then(|s| s.key().ok()),
                    task: e.task(),
                    ask: e.about["ask"].as_str().map(str::to_owned),
                    build: b["build"].as_str().map(str::to_owned),
                },
            );
        }
    }

    pub fn admit(&mut self, seat: &str, e: &Event) {
        let task = e.task();
        for note in &e.admitted {
            if note["kind"] != "test" {
                continue;
            }
            // The end may supply the first ask. It can only answer a
            // wait that already existed at the first admission.
            let id = text(&note["id"]);
            let first = self
                .admissions
                .entry(id.into())
                .or_insert_with(|| TestAdmission {
                    seat: seat.into(),
                    place: e.msg.place.seq,
                    applied: false,
                });
            if first.applied || first.seat != seat {
                continue;
            }
            let Some(waits) = self.by_seat.get_mut(seat) else {
                continue;
            };
            let Some(i) = waits.iter().position(|p| {
                p.custom
                    && p.place < first.place
                    && p.request.task == task
                    && note["ask"] == p.request.ask
            }) else {
                continue;
            };
            // After fresh, the same ask covers multiple builds.
            // A late first admission needs positive build evidence.
            let request = &waits[i].request;
            let attempts = &self.attempts[request];
            if self.test_notes.get(id).map_or_else(
                || attempts.replaced.is_empty(),
                |run| run.matches(request, attempts),
            ) {
                waits.remove(i);
                first.applied = true;
            }
        }
    }

    pub fn result(&mut self, request: Request, e: &Event) -> bool {
        let b = e.b;
        let waits = self.by_seat.entry(request.seat.clone()).or_default();
        let previous = waits.iter().position(|p| p.request == request);
        if self
            .attempts
            .get_mut(&request)
            .is_some_and(|a| !a.accept_or_defer(e, previous.map(|i| &waits[i])))
        {
            return false;
        }
        let attempts = self.attempts.entry(request.clone()).or_default();
        attempts.record(e);
        let test = e.unit == "tester";
        let handoff = !test && b["status"] == "pass" && b["test"].is_object();
        if let Some(i) = previous {
            waits.remove(i);
        }
        let wait = if handoff {
            json!({"on":"test", "since":e.stamp, "ask":request.ask, "result":"running"})
        } else if e.kind.ends_with("not_run") {
            retry_wait(e)
        } else if let Some(wait) = attempts.resolve_successors() {
            // Both projections learn of the retry at this EVT place,
            // but its time, reason and run ID belong to the earlier event.
            wait
        } else {
            return previous.is_some();
        };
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
