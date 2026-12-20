//! Repository intake incidents use the existing coordinator round as their clock source.
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use hgl_ai_bus::{Bus, BusError, TickClock};
use hgl_ai_proto::{Kind, Note, Seat};
use serde::{Deserialize, Serialize};

use crate::forge::intake::Inventory;
use crate::{Error, Result, Settings, invalid};
use hgl_ai_proto::capacity::Snapshot;

mod evidence;
use evidence::{Fleet, Seats};
pub mod report;

#[derive(Default, Serialize, Deserialize)]
struct Cursor {
    checked: Option<DateTime<Utc>>,
    active: Option<Incident>,
}

#[derive(Serialize, Deserialize)]
struct Incident {
    since: DateTime<Utc>,
    id: u64,
    stage: Stage,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
enum Stage {
    Waiting,
    SendingController,
    ControllerSent(DateTime<Utc>),
    SendingOperator,
    Finished,
}

impl Incident {
    fn next(&self, now: DateTime<Utc>, interval: TimeDelta) -> Option<Stage> {
        match self.stage {
            Stage::Waiting if now - self.since >= interval => Some(Stage::SendingController),
            Stage::ControllerSent(at) if now - at >= interval => Some(Stage::SendingOperator),
            s @ (Stage::SendingController | Stage::SendingOperator) => Some(s),
            _ => None,
        }
    }
}

impl Cursor {
    fn observe(
        &mut self,
        now: DateTime<Utc>,
        active: bool,
        max_gap: Duration,
        revision: u64,
    ) -> bool {
        if self.checked.is_some_and(|t| t >= now) {
            return false;
        }
        if !active
            || self
                .checked
                .is_some_and(|t| (now - t).to_std().is_ok_and(|d| d > max_gap))
        {
            self.active = None;
        }
        if active {
            self.active.get_or_insert(Incident {
                since: now,
                id: revision + 1,
                stage: Stage::Waiting,
            });
        }
        self.checked = Some(now);
        true
    }

    async fn save(&self, bus: &Bus, key: &str, revision: u64) -> Result<u64> {
        Ok(bus
            .state_replace(
                key,
                &serde_json::to_string(self).expect("cursor encodes"),
                revision,
            )
            .await?)
    }
}

struct Capacity<'a> {
    open: usize,
    cap: u32,
    fleet: &'a Fleet,
    seats: Seats,
}

struct Check<'a, C> {
    bus: &'a Bus,
    settings: &'a Settings,
    clock: &'a C,
    observed: DateTime<Utc>,
    max_gap: Duration,
}

impl<C: TickClock> Check<'_, C> {
    async fn repo<I: Inventory>(
        &self,
        repo: &str,
        capacity: Option<Capacity<'_>>,
        inventory: &impl Fn(&str) -> Result<I>,
    ) -> Result<()> {
        let bus = self.bus;
        let token = hgl_ai_proto::routing::repo_token(repo)?;
        let key = format!("idle-intake.{token}");
        let (entry, revision) = bus.state_last(&key).await?;
        let mut cursor = match entry {
            Some(e) => serde_json::from_str::<Cursor>(&e.value)
                .map_err(|_| invalid("invalid idle-intake cursor"))?,
            None => Cursor::default(),
        };
        if capacity.is_none() && cursor.active.is_none() {
            return Ok(());
        }
        if !cursor.observe(self.observed, capacity.is_some(), self.max_gap, revision) {
            return Ok(());
        }
        let interval = TimeDelta::minutes(i64::from(self.settings.idle_intake_minutes.get()));
        let due = cursor
            .active
            .as_ref()
            .and_then(|i| i.next(self.observed, interval));
        let (Some(stage), Some(i), Some(capacity)) = (due, &mut cursor.active, capacity) else {
            cursor.save(bus, &key, revision).await?;
            return Ok(());
        };
        let ack = format!("idle-intake-ack.{token}");
        let operator = matches!(stage, Stage::SendingOperator);
        let incident = i.id;
        let since = i.since;
        if operator && acknowledged(bus, &ack, incident).await? {
            i.stage = Stage::Finished;
            cursor.save(bus, &key, revision).await?;
            return Ok(());
        }
        let retry = matches!(i.stage, Stage::SendingController | Stage::SendingOperator);
        i.stage = stage;
        // Reserve before publishing. On recovery look up this incident's ID even outside
        // the broker duplicate window, then complete the interrupted transition.
        let revision = cursor.save(bus, &key, revision).await?;
        let (recipient, audience) = if operator {
            (Seat::new("operator")?, "escalation")
        } else {
            (self.settings.controller.clone(), "initial")
        };
        let id = format!("idle-intake/{repo}/{incident}/{audience}");
        let retained = if retry {
            bus.retained_note_on(&recipient.subject(), 1, &id).await?
        } else {
            None
        };
        let published = if let Some(retained) = retained {
            hgl_ai_proto::parse_stamp(&retained.note.created_at)
                .ok_or_else(|| invalid("invalid idle-intake delivery time"))?
        } else {
            let detail = evidence::report(
                bus,
                self.settings,
                repo,
                capacity.fleet,
                &capacity.seats,
                &inventory(repo)?,
                since,
            )
            .await?;
            // The controller may have acknowledged or a newer round cleared the incident
            // while the forge was paging through the evidence.
            if bus.state_last(&key).await?.1 != revision
                || (operator && acknowledged(bus, &ack, incident).await?)
            {
                return Ok(());
            }
            let escalation = if operator {
                " The controller acknowledgement is overdue."
            } else {
                ""
            };
            let body = format!(
                "[coord] Idle intake for {repo} since {since}. At coordinator observation: {} of {} counted.{escalation}\n{detail}Controller acknowledgement: hgl-ai state put {ack} {incident}",
                capacity.open, capacity.cap,
            );
            let published = datetime(self.clock)?;
            let mut note = Note::new(
                self.settings.coord_seat.clone(),
                recipient,
                Kind::Note,
                body,
            );
            note.created_at = hgl_ai_proto::utc_stamp(published);
            bus.send_with_id(&note, &id).await?;
            published
        };
        cursor.active.as_mut().expect("active delivery").stage = if operator {
            Stage::Finished
        } else {
            Stage::ControllerSent(published)
        };
        cursor.save(bus, &key, revision).await?;
        Ok(())
    }
}

fn datetime(clock: &impl TickClock) -> Result<DateTime<Utc>> {
    DateTime::from_timestamp(clock.now_secs(), 0).ok_or_else(|| invalid("invalid observation time"))
}

async fn acknowledged(bus: &Bus, key: &str, id: u64) -> Result<bool> {
    Ok(bus
        .state_get(key)
        .await?
        .is_some_and(|e| e.value.trim().parse() == Ok(id)))
}

pub(super) async fn round<I: Inventory>(
    bus: &Bus,
    s: &Settings,
    round: Option<&(Snapshot, crate::cap::Work)>,
    clock: &impl TickClock,
    cadence: Duration,
    inventory: impl Fn(&str) -> Result<I>,
) -> Result<()> {
    if s.open_pr_caps.is_empty() {
        return Ok(());
    }
    let check = Check {
        bus,
        settings: s,
        clock,
        observed: datetime(clock)?,
        max_gap: cadence.saturating_mul(2),
    };
    let draining = bus
        .state_get("mode")
        .await?
        .is_some_and(|m| m.value.trim() == "drain");
    let mut fleet = None;
    let mut last_error = None;
    for (repo, &cap) in &s.open_pr_caps {
        let capacity = if let Some((snapshot, work)) = round
            && let Some(row) = snapshot.repos.get(repo)
            && row.cap == Some(cap)
            && row.available()
            && !draining
        {
            let open = row.count;
            let fleet = match &fleet {
                Some(f) => f,
                None => fleet.insert(Fleet::read(bus, s, check.observed).await?),
            };
            let seats = fleet.seats(s, repo, snapshot, work);
            (!seats.free.is_empty()).then_some(Capacity {
                open,
                cap,
                fleet,
                seats,
            })
        } else {
            None
        };
        match check.repo(repo, capacity, &inventory).await {
            Err(Error::Bus(BusError::Conflict { .. })) | Ok(()) => (),
            Err(e) => {
                tracing::warn!("observing idle intake for {repo}: {e}");
                last_error = Some(e);
            }
        }
    }
    last_error.map_or(Ok(()), Err)
}

#[cfg(all(test, feature = "integration-tests"))]
mod live_tests;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn interrupted_observations_do_not_count_toward_an_alert() {
        let start = DateTime::UNIX_EPOCH;
        let minute = TimeDelta::minutes(1);
        let gap = Duration::from_secs(120);
        let mut cursor = Cursor::default();
        assert!(cursor.observe(start, true, gap, 1));
        assert!(cursor.observe(start + minute, false, gap, 2));
        assert!(cursor.active.is_none());
        assert!(!cursor.observe(start, true, gap, 1));
        assert!(cursor.observe(start + minute * 2, true, gap, 3));
        assert!(cursor.observe(start + minute * 5, true, gap, 4));
        assert_eq!(cursor.active.unwrap().since, start + minute * 5);
    }
}
