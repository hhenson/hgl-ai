//! Running one lane step, `skip` lookup on held lanes, and the `lanes` health check.

use std::sync::Arc;

use tokio::sync::{RwLockReadGuard, watch};

use super::super::{Fence, Handled, Status, Unit, cost};
use super::{Lanes, Slot, StepDone, Steps};
use crate::hub::{Hub, Message, Result};
use crate::journal::{Cause, Lane};
use crate::way::{Check, short_refusal};

pub(in crate::service) enum SkipTarget {
    Message { key: String, msg: Box<Message> },
    Entry { key: String },
    Busy,
    Doubt(String),
    None,
}

impl Lanes {
    pub(in crate::service) fn start_step<'a, U: Unit>(
        &mut self,
        key: &str,
        unit: Arc<U>,
        guard: RwLockReadGuard<'a, ()>,
        steps: &mut Steps<'a>,
    ) {
        let slot = self.slots.get_mut(key).expect("ready lane");
        (slot.running, slot.again, slot.ticket) = (true, None, None);
        let (lane, hub, unit_name) = (slot.lane.clone(), self.hub.clone(), self.unit.clone());
        let (status, history, key) = (self.status.clone(), self.history, key.to_owned());
        steps.push(Box::pin(async move {
            let _guard = guard;
            let result = run_step(&unit_name, hub, unit, &lane, &key, status, history).await;
            StepDone { key, result }
        }));
    }

    pub(in crate::service) fn skipped_by(&self, request: &str) -> Option<Option<String>> {
        self.slots.values().find_map(|s| s.lane.skipped_by(request))
    }

    pub(in crate::service) async fn find_held(
        &self,
        id: &str,
        is_msg_id: bool,
    ) -> Result<SkipTarget> {
        let mut by_key = None;
        for (key, slot) in self.slots.iter().filter(|(_, s)| s.lane.held().is_some()) {
            let cause = slot.lane.cause().await?;
            match cause {
                Some(Cause::Message(msg)) if is_msg_id && msg.env.id == id => {
                    return Ok(if slot.running {
                        SkipTarget::Busy
                    } else if slot.lane.doubt().is_some() {
                        SkipTarget::Doubt(key.clone())
                    } else {
                        SkipTarget::Message {
                            key: key.clone(),
                            msg: Box::new(msg),
                        }
                    });
                }
                Some(Cause::Message(msg)) if key == id => {
                    by_key = Some((key.clone(), slot, Some(msg)));
                }
                Some(_) if key == id => by_key = Some((key.clone(), slot, None)),
                _ => {}
            }
        }
        Ok(match by_key {
            Some((_, slot, _)) if slot.running => SkipTarget::Busy,
            Some((key, slot, _)) if slot.lane.doubt().is_some() => SkipTarget::Doubt(key),
            Some((key, _, Some(msg))) => SkipTarget::Message {
                key,
                msg: Box::new(msg),
            },
            Some((key, _, None)) => SkipTarget::Entry { key },
            None => SkipTarget::None,
        })
    }

    /// Pop the held entry for `request`. Returns `Ok(false)` if an unsent effect entered
    /// doubt during flush, holding the lane instead of terminating the service.
    pub(in crate::service) async fn skip_done(
        &mut self,
        key: &str,
        request: &str,
        msg: Option<&Message>,
    ) -> Result<bool> {
        let Some(lane) = self.slots.get(key).map(|s| s.lane.clone()) else {
            return Ok(true);
        };
        if let Err(err) = lane
            .skip_done(request, msg.map(|m| m.env.id.as_str()))
            .await
        {
            if lane.doubt().is_some() {
                self.sync_hold(key, &lane);
                return Ok(false);
            }
            return Err(err);
        }
        if let Some(slot) = self.slots.get_mut(key) {
            slot.again = None;
        }
        let record = msg.map(|m| {
            (
                m.place.clone(),
                m.env.id.clone(),
                Handled::Refused("set aside".into()),
            )
        });
        let history = self.history;
        self.status.send_modify(|s| {
            s.held_lanes.remove(key);
            if let Some(entry) = record {
                s.handled.push(entry);
                s.trim(history);
            }
        });
        self.settle_lane(key, lane.take_handed_to()).await?;
        Ok(true)
    }

    pub(in crate::service) fn check(&mut self) -> Option<Check> {
        let refused = self
            .warn_override
            .is_none()
            .then(|| self.warn.reread())
            .flatten();
        if !self.used && refused.is_none() {
            return None;
        }
        let open = self.slots.len();
        let limit = self.warn_override.unwrap_or(self.warn.n as usize);
        let held: Vec<_> = self
            .slots
            .iter()
            .filter_map(|(k, s)| s.lane.held().map(|why| format!("{k}: {why}")))
            .collect();
        let (mut parts, mut fixes) = (vec![format!("{open} open (limit {limit})")], Vec::new());
        if !held.is_empty() {
            parts.push(format!("{} held ({})", held.len(), held.join("; ")));
            fixes.push(format!(
                "mend it, or set it aside: override {} skip",
                self.unit
            ));
        }
        if open > limit {
            parts.push("above [kit] lane_warn".into());
            fixes.push("close finished lanes or raise [kit] lane_warn of the host file".into());
        }
        if let Some(why) = refused {
            parts.push(why);
            fixes.push("mend [kit] lane_warn of the host file".into());
        }
        let detail = parts.join("; ");
        Some(if !held.is_empty() {
            Check::fail("lanes", detail, fixes.join("; "))
        } else if !fixes.is_empty() {
            Check::warn("lanes", detail, fixes.join("; "))
        } else {
            Check::ok("lanes", detail)
        })
    }

    pub(in crate::service) async fn sweep_closed(&mut self) -> Result<()> {
        let closed: Vec<_> = self
            .slots
            .iter()
            .filter(|(_, s)| s.unswept())
            .map(|(k, s)| (k.clone(), s.lane.clone()))
            .collect();
        for (key, lane) in closed {
            lane.sweep().await?;
            self.sync_wait(&key);
        }
        self.schedule_sweep();
        Ok(())
    }

    pub(super) fn schedule_sweep(&mut self) {
        let any = self.slots.values().any(Slot::unswept);
        let delay = self.retry.max(chrono::Duration::seconds(1));
        self.next_sweep = any.then(|| self.hub.clock().now() + delay);
    }
}

async fn run_step<U: Unit>(
    unit_name: &str,
    hub: Arc<dyn Hub>,
    unit: Arc<U>,
    lane: &Lane,
    key: &str,
    status: watch::Sender<Status>,
    history: usize,
) -> Result<()> {
    let Some(cause) = lane.cause().await? else {
        return Ok(());
    };
    let run = cost::Run::new_step(unit_name, Fence::free(hub), &cause, status.clone(), history);
    let handled = run.step(&*unit, lane, &cause).await;
    drop(run);
    if let Some(why) = lane.doubt().and_then(|_| lane.held()) {
        tracing::warn!(unit = %unit_name, lane = %key, %why, "lane held by effect in doubt");
        status.send_modify(|s| _ = s.held_lanes.insert(key.to_owned(), why));
        return Ok(());
    }
    match &handled {
        Handled::Stuck(why) => {
            let why = short_refusal(why);
            tracing::warn!(unit = %unit_name, lane = %key, %why, "cannot get past an entry");
            lane.hold(&why).await?;
            status.send_modify(|s| _ = s.held_lanes.insert(key.to_owned(), why));
        }
        Handled::Done | Handled::Refused(_) => {
            if let Handled::Refused(why) = &handled {
                tracing::warn!(unit = %unit_name, lane = %key, %why, "refused");
            }
            if let Err(err) = lane.done().await {
                if let Some(why) = lane.doubt().and_then(|_| lane.held()) {
                    tracing::warn!(unit = %unit_name, lane = %key, %why, "lane held by effect in doubt");
                    status.send_modify(|s| _ = s.held_lanes.insert(key.to_owned(), why));
                    return Ok(());
                }
                return Err(err);
            }
            let record = match cause {
                Cause::Message(m) => Some((m.place, m.env.id, handled)),
                _ => None,
            };
            status.send_modify(|s| {
                s.held_lanes.remove(key);
                if let Some(entry) = record {
                    s.handled.push(entry);
                    s.trim(history);
                }
            });
        }
    }
    Ok(())
}
