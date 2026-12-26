//! Operator control travels as a signed, retained note. A sender name on the
//! ordinary inbox subject alone is never authority to signal a process.
use hgl_ai_proto::{Kind, Note, SOFT_LIMIT_REASON_MAX, Seat, turns};
use serde::{Deserialize, Serialize};

use super::{Bridge, BusApi, DeliveryApi, Running, proc};

const PREFIX: &str = "turn-child-v1:";

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Request {
    List,
    Kill(KillChild),
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KillChild {
    pub turn: String,
    pub pid: u32,
    pub start: u64,
    pub reason: String,
}

impl KillChild {
    async fn apply<E, F: Future<Output = Result<(), E>>>(
        &self,
        active: &str,
        signalled: &mut std::collections::HashSet<(u32, u64)>,
        note: &Note,
        seq: u64,
        record: impl FnOnce(String) -> F,
        signal: impl FnOnce() -> bool,
    ) -> Result<String, E> {
        if active != self.turn {
            return Ok("No matching active turn".into());
        }
        let key = (self.pid, self.start);
        let target = format!("PID {} start {} in {}", self.pid, self.start, self.turn);
        if signalled.contains(&key) {
            return Ok(format!("Already signalled {target}"));
        }
        // A failed write must leave the command retryable and the child alone.
        record(format!(
            "{} operator requested kill-child seat {} {target} note {seq} reason {}",
            note.created_at,
            note.recipient,
            turns::sanitize_field(self.reason.trim(), None, SOFT_LIMIT_REASON_MAX)
        ))
        .await?;
        if signal() {
            signalled.insert(key);
            Ok(format!("Sent SIGKILL to {target}"))
        } else {
            Ok(format!(
                "Refused {target}, no verified live child was signalled"
            ))
        }
    }
}

pub fn operator() -> Seat {
    Seat::new("operator").expect("valid operator seat")
}

impl Request {
    fn check(&self) -> Result<(), &'static str> {
        if let Self::Kill(KillChild {
            turn,
            pid,
            start,
            reason,
        }) = self
        {
            if !turns::check_id(turn) || *pid <= 1 || *pid > i32::MAX as u32 || *start == 0 {
                return Err("expected the turn, PID and start token from the bridge");
            }
            if reason.trim().is_empty()
                || reason.len() > SOFT_LIMIT_REASON_MAX
                || reason.chars().any(char::is_control)
                || hgl_ai_proto::redact::redact(reason) != *reason
            {
                return Err("give a short, single-line reason without credentials");
            }
        }
        Ok(())
    }

    pub fn note(&self, seat: Seat) -> Result<Note, &'static str> {
        self.check()?;
        if seat.is_reserved() {
            return Err("expected one active seat");
        }
        let json = serde_json::to_string(self).expect("child request encodes");
        Ok(Note::new(
            operator(),
            seat,
            Kind::Answer,
            format!("{PREFIX}{json}"),
        ))
    }

    pub(crate) fn envelope(note: &Note) -> bool {
        note.kind == Kind::Answer && note.body.trim_start().starts_with(PREFIX)
    }

    fn verified(seat: &Seat, note: &Note, signed: Option<&Note>) -> Option<Self> {
        if signed != Some(note)
            || note.sender != operator()
            || note.recipient != *seat
            || !Self::envelope(note)
            || seat.is_reserved()
        {
            return None;
        }
        let request: Self =
            serde_json::from_str(note.body.trim_start().strip_prefix(PREFIX)?).ok()?;
        request.check().ok()?;
        Some(request)
    }
}

impl<B: BusApi> Bridge<B> {
    pub(super) async fn child_request(
        &self,
        seat: &Seat,
        delivery: &B::Delivery,
        running: Option<&mut Running<B::Delivery>>,
    ) -> hgl_ai_bus::Result<()> {
        let Some(hub) = self.bus.jetstream_hub() else {
            return Ok(());
        };
        let trusted = &self.cfg.bridge.turn_operator_keys;
        if trusted.is_empty() || delivery.note().sender != operator() {
            return Ok(());
        }
        if hub.nkey_public().is_some_and(|key| trusted.contains(&key)) {
            tracing::warn!(%seat, "refusing child request because bridge.turn_operator_keys includes the bridge's own key");
            return Ok(());
        }
        let seq = delivery.seq();
        let signed = hub.signed_note(seq, trusted).await?;
        let Some(request) = Request::verified(seat, delivery.note(), signed.as_ref()) else {
            tracing::warn!(%seat, seq, "refusing unauthenticated turn child request");
            return Ok(());
        };
        let live = running
            .filter(|r| !r.handle.is_finished() && matches!(*r.stop.borrow(), proc::Stop::None));
        let result = if let Some(r) = live {
            match request {
                Request::List => {
                    let info = proc::children::describe(&r.slot, &r.turn_id).await;
                    format!("Turn {}\n{info}", r.turn_id)
                }
                Request::Kill(command) => {
                    command
                        .apply(
                            &r.turn_id,
                            &mut r.signalled,
                            delivery.note(),
                            seq,
                            |line| async move { hub.decision_once(&line).await },
                            || {
                                !r.handle.is_finished()
                                    && matches!(*r.stop.borrow(), proc::Stop::None)
                                    && proc::children::kill(
                                        &r.slot,
                                        &r.turn_id,
                                        command.pid,
                                        command.start,
                                    )
                            },
                        )
                        .await?
                }
            }
        } else {
            "No matching active turn".into()
        };
        let reply = Note::new(
            seat.clone(),
            operator(),
            Kind::Note,
            format!("Child request {seq} for {seat}. {result}"),
        );
        self.bus
            .send_with_id(&reply, &format!("turn-child-result/{seq}"))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> Request {
        Request::Kill(KillChild {
            turn: "20261226T051100Z-test-controller-3-1".into(),
            pid: 42,
            start: 73,
            reason: "  waiting for login  ".into(),
        })
    }

    #[test]
    fn only_the_exact_retained_operator_command_is_accepted() {
        let seat = Seat::new("controller").unwrap();
        let note = request().note(seat.clone()).unwrap();
        note.validate().unwrap();
        assert_eq!(
            Request::verified(&seat, &note, Some(&note)),
            Some(request())
        );
        assert_eq!(Request::verified(&seat, &note, None), None);
        let mut other = note.clone();
        other.body = other.body.replace("42", "43");
        assert_eq!(Request::verified(&seat, &other, Some(&note)), None);
        other.sender = Seat::new("w1").unwrap();
        assert_eq!(Request::verified(&seat, &other, Some(&other)), None);
        assert_eq!(Request::verified(&operator(), &note, Some(&note)), None);
        assert!(request().note(Seat::broadcast()).is_err());
    }

    #[test]
    fn mandatory_reason_and_process_identity_are_checked_on_receipt() {
        let seat = Seat::new("triage").unwrap();
        let note = request().note(seat.clone()).unwrap();
        for (before, after) in [
            ("waiting for login", "  "),
            ("42", "1"),
            ("73", "0"),
            ("2026", "bad"),
        ] {
            let mut bad = note.clone();
            bad.body = bad.body.replace(before, after);
            assert!(Request::envelope(&bad));
            assert_eq!(Request::verified(&seat, &bad, Some(&bad)), None);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_live_request_is_recorded_before_signalling_once() {
        use std::cell::Cell;
        let note = request().note(Seat::new("controller").unwrap()).unwrap();
        let Request::Kill(command) = request() else {
            unreachable!()
        };
        let mut sent = Default::default();
        let recorded = Cell::new(false);
        let record = |line: String| {
            assert!(line.contains("operator requested kill-child seat controller PID 42 start 73"));
            assert!(line.contains(&command.turn));
            assert!(line.ends_with("note 9 reason waiting for login"));
            assert!(!recorded.replace(true));
            std::future::ready(Ok::<_, ()>(()))
        };
        let never = || panic!("unexpected signal");
        command
            .apply("stale", &mut sent, &note, 9, record, never)
            .await
            .unwrap();
        assert!(
            command
                .apply(
                    &command.turn,
                    &mut sent,
                    &note,
                    9,
                    |_| async { Err(()) },
                    never
                )
                .await
                .is_err()
        );
        assert!(sent.is_empty());
        let outcome = command
            .apply(&command.turn, &mut sent, &note, 9, record, || {
                assert!(recorded.get());
                true
            })
            .await
            .unwrap();
        assert!(outcome.contains("Sent SIGKILL"));
        command
            .apply(&command.turn, &mut sent, &note, 9, record, never)
            .await
            .unwrap();
        assert_eq!(sent.len(), 1);
    }
}
