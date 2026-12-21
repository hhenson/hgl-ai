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
    build: Option<String>,
    place: u64,
}

#[derive(Default)]
pub(super) struct Requests {
    by_seat: BTreeMap<String, Vec<Pending>>,
    replaced: BTreeMap<Request, Vec<Value>>,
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
        let Some(waits) = self.by_seat.get_mut(seat) else {
            return;
        };
        let task = e.task();
        waits.retain(|p| {
            !p.custom
                || p.request.task != task
                || !e
                    .admitted
                    .iter()
                    .any(|n| n["kind"] == "test" && n["ask"] == p.request.ask)
        });
    }

    pub fn result(&mut self, request: Request, e: &Event) -> bool {
        let b = e.b;
        if self
            .replaced
            .get(&request)
            .is_some_and(|ids| pipeline::ResultWork::read(e).replaced(ids))
        {
            return false;
        }
        let waits = self.by_seat.entry(request.seat.clone()).or_default();
        let previous = waits.iter().position(|p| p.request == request);
        let test = e.unit == "tester";
        let retry = e.kind.ends_with("not_run");
        let handoff = !test && b["status"] == "pass" && b["test"].is_object();
        if let Some(i) = previous {
            let old = &waits[i];
            // A late build cannot settle a test. A verdict belongs to the
            // build handed off, never to another attempt of the same ask.
            let matches = if old.wait["on"] == "build" {
                !test
            } else if test {
                old.custom == (b["kind"] == "custom")
                    && old
                        .build
                        .as_deref()
                        .zip(b["build"].as_str())
                        .is_none_or(|(a, b)| a == b)
            } else {
                old.build.as_ref().is_some_and(|id| b["replaces"] == *id)
            };
            if !matches {
                return false;
            }
            waits.remove(i);
        }
        if b["replaces"].is_string() {
            self.replaced
                .entry(request.clone())
                .or_default()
                .push(b["replaces"].clone());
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
            build: if handoff {
                b["id"].as_str()
            } else {
                b["build"].as_str()
            }
            .map(str::to_owned),
        });
        true
    }
}
