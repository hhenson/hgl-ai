//! The hourly gate-speed report, and the page at the first hour that ends the freeze. From
//! v2's `crates/gh/src/coord/gate_speed.rs`. The scheduler's `gate-speed` tick names the hour.
//! It is written down and acknowledged, and [`Speed`] reads the records beside the handler: an
//! hour whose gates still run waits, and holds back no urgent event.

use std::sync::Arc;

use chrono::Duration;
use hgl_ai_kit::{
    Check, Doc, Hub, HubError, Time,
    clock::{compact, parse_stamp, utc_stamp},
    hub,
};
use serde::{Deserialize, Serialize};
use serde_json::to_value;

use crate::{
    build_speed::{History, Windows},
    item::{Item, ItemState},
    sender::Queue,
    settings::{Live, Settings, Tuning},
};

/// The scheduler's job that asks for it.
pub const SCHEDULE: &str = "gate-speed";
/// This unit's own record.
pub const NAME: &str = "doc.notifier.gate-speed";
/// The page's item: there is one for a hub, ever.
pub const PAGE: &str = "gate-speed-lift";
const HOUR: i64 = 3600;
/// How long until an hour that waits, or a hub that failed, is tried again.
const RETRY: Duration = Duration::seconds(60);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Hour {
    #[serde(with = "compact")]
    pub end: Time,
    pub body: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Lift {
    #[serde(with = "compact")]
    pub end: Time,
    pub repo: String,
    /// The page has its item, which is delivered as any other.
    pub told: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct State {
    /// The last hour that a tick asked for.
    #[serde(with = "compact")]
    pub asked: Time,
    /// The last hour that was reported.
    #[serde(with = "compact")]
    pub through: Time,
    /// The newest last.
    pub reports: Vec<Hour>,
    /// The first hour that passed the freeze-lift test. Never cleared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lift: Option<Lift>,
}

/// The completed UTC hour of a tick that was due at `due`.
pub fn hour_ending(due: Time) -> Time {
    due - Duration::seconds(due.timestamp().rem_euclid(HOUR))
        - Duration::nanoseconds(due.timestamp_subsec_nanos().into())
}

fn pending_hours(through: Time, end: Time) -> impl Iterator<Item = Time> {
    (1..)
        .map_while(move |n| through.checked_add_signed(Duration::hours(n)))
        .take_while(move |hour| *hour <= end)
}

fn read(doc: &Doc) -> hub::Result<State> {
    serde_json::from_value(doc.value.clone())
        .map_err(|e| HubError::Invalid(format!("{NAME} is not readable: {e}")))
}

pub async fn state(hub: &dyn Hub) -> hub::Result<Option<State>> {
    hub.doc_get(NAME).await?.as_ref().map(read).transpose()
}

/// Change the record, by its revision. `change` gives `false` where there is nothing to do.
async fn change(hub: &dyn Hub, change: impl Fn(&mut State) -> bool) -> hub::Result<()> {
    loop {
        let Some(doc) = hub.doc_get(NAME).await? else {
            return Ok(());
        };
        let mut state = read(&doc)?;
        if !change(&mut state) {
            return Ok(());
        }
        let value = to_value(&state).expect("the record is JSON");
        match hub.doc_update(NAME, value, doc.revision).await {
            Ok(_) => return Ok(()),
            Err(HubError::Conflict { .. }) => {}
            Err(e) => return Err(e),
        }
    }
}

/// Write down that a tick due at `due` asks for its hour. The first one begins the record.
pub async fn ask(hub: &dyn Hub, due: &str) -> hub::Result<()> {
    let due = parse_stamp(due).ok_or_else(|| HubError::Invalid("a tick without a time".into()))?;
    let end = hour_ending(due);
    if hub.doc_get(NAME).await?.is_none() {
        let first = State {
            asked: end,
            through: end - Duration::hours(1),
            reports: Vec::new(),
            lift: None,
        };
        match hub.doc_create(NAME, to_value(first).expect("JSON")).await {
            Ok(_) => return Ok(()),
            Err(HubError::Conflict { .. }) => {}
            Err(e) => return Err(e),
        }
    }
    change(hub, |state| {
        let later = end > state.asked;
        state.asked = state.asked.max(end);
        later
    })
    .await
}

/// Report each hour that was asked for, in order. `true`: one waits for its gates.
pub async fn round(hub: &dyn Hub, repos: &[String]) -> hub::Result<bool> {
    round_with(hub, repos, &Tuning::default(), &mut History::default()).await
}

async fn round_with(
    hub: &dyn Hub,
    repos: &[String],
    tuning: &Tuning,
    history: &mut History,
) -> hub::Result<bool> {
    let Some(state) = state(hub).await? else {
        return Ok(false);
    };
    for end in pending_hours(state.through, state.asked) {
        let now = hub.clock().now();
        if now < end {
            // The scheduler's clock is ahead of this one: the hour is not over here.
            return Ok(true);
        }
        let report = history
            .read(hub, Windows::hour(end), now, repos, tuning.target_ms)
            .await?;
        if report.awaiting() {
            return Ok(true);
        }
        let body = format!("Hourly gate speed\n\n{}", report.markdown());
        // The report, the place in the hours and the page are one write.
        change(hub, |state| {
            if state.through >= end {
                return false;
            }
            state.through = end;
            state.reports.push(Hour {
                end,
                body: body.clone(),
            });
            let over = state
                .reports
                .len()
                .saturating_sub(tuning.gate_speed_hours as usize);
            state.reports.drain(..over);
            if report.freeze_lift() && state.lift.is_none() {
                state.lift = repos.first().map(|repo| Lift {
                    end,
                    repo: repo.clone(),
                    told: false,
                });
            }
            fit_reports(state);
            true
        })
        .await?;
    }
    Ok(false)
}

// Keep the newest reports that fit the hub document even when the hour limit is high.
fn fit_reports(state: &mut State) {
    let mut bytes = serde_json::to_vec(state).expect("the record is JSON").len();
    let mut drop = 0;
    for hour in &state.reports {
        if bytes <= hgl_ai_kit::hub::nats::MAX_MESSAGE_BYTES {
            break;
        }
        drop += 1;
        let separator = usize::from(drop < state.reports.len());
        bytes -= serde_json::to_vec(hour).expect("the hour is JSON").len() + separator;
    }
    state.reports.drain(..drop);
}

/// Hand the page to the sender, once. A stop between the two writes finds the item there.
async fn page(hub: &dyn Hub, settings: &Settings, queue: &Queue) -> hub::Result<()> {
    let lift = state(hub).await?.and_then(|state| state.lift);
    let Some(lift) = lift.filter(|lift| !lift.told) else {
        return Ok(());
    };
    let now = hub.clock().now();
    let text = format!(
        "Freeze-lift test passed for {} on Linux and macOS for the hour ending {}",
        lift.repo,
        utc_stamp(lift.end)
    );
    let mut item = Item::own(PAGE, &text, settings, now);
    let name = item.name();
    match hub.doc_create(&name, to_value(&item).expect("JSON")).await {
        Ok(_) => {}
        Err(HubError::Conflict { .. }) => {
            let there = hub.doc_get(&name).await?;
            if let Some(there) = there.and_then(|d| serde_json::from_value(d.value).ok()) {
                item = there;
            }
        }
        Err(e) => return Err(e),
    }
    if item.state == ItemState::Unsent {
        queue.add(&item, now, None);
    }
    change(hub, |state| match &mut state.lift {
        Some(lift) if !lift.told => {
            lift.told = true;
            true
        }
        _ => false,
    })
    .await
}

/// The task beside the handler.
pub(crate) struct Speed {
    pub(crate) hub: Arc<dyn Hub>,
    pub(crate) live: Arc<Live>,
    pub(crate) queue: Arc<Queue>,
    /// A tick has asked for an hour.
    pub(crate) stir: Arc<tokio::sync::Notify>,
}

impl Speed {
    pub(crate) async fn run(&self) {
        let clock = self.hub.clock();
        let mut history = History::default();
        loop {
            let again = self.once(&mut history).await.unwrap_or_else(|e| {
                tracing::warn!("the gate-speed report: {e}; tried again");
                true
            });
            if !again {
                history = History::default();
            }
            let next = clock.now() + RETRY;
            tokio::select! {
                () = self.stir.notified() => {}
                () = clock.until(next), if again => {}
            }
        }
    }

    async fn once(&self, history: &mut History) -> hub::Result<bool> {
        let settings = self.live.effective(self.hub.as_ref()).await;
        if settings.gate_speed.is_empty() {
            return Ok(false);
        }
        let hub = self.hub.as_ref();
        // Neither holds the other: a page of an earlier hour goes while a later one waits.
        let waits = round_with(hub, &settings.gate_speed, &settings.tuning, history).await;
        page(hub, &settings, &self.queue).await?;
        waits
    }
}

/// `None`: no repository is set, so there is no such report.
pub(crate) async fn check(hub: &dyn Hub, settings: &Settings) -> Option<Check> {
    if settings.gate_speed.is_empty() {
        return None;
    }
    let state = match state(hub).await {
        Err(e) => {
            let fix = "see doc.notifier.gate-speed";
            return Some(Check::warn("gate-speed", e.to_string(), fix));
        }
        Ok(state) => state,
    };
    let detail = match state {
        None => format!("no tick of the schedule {SCHEDULE} yet"),
        Some(s) if s.through < s.asked => format!(
            "reported to {}, asked to {}: an hour waits for the results of its gates",
            utc_stamp(s.through),
            utc_stamp(s.asked)
        ),
        Some(s) => format!("reported to {}", utc_stamp(s.through)),
    };
    Some(Check::ok("gate-speed", detail))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(stamp: &str) -> Time {
        parse_stamp(stamp).unwrap()
    }

    /// v2's test of this name.
    #[test]
    fn tick_uses_the_completed_utc_hour() {
        let tick = at("20261215T100100Z");
        let expected = at("20261215T100000Z");
        assert_eq!(hour_ending(tick), expected);
        assert_eq!(hour_ending(tick + Duration::minutes(30)), expected);
        assert_eq!(hour_ending(expected), expected);
    }

    /// v2's test of this name.
    #[test]
    fn recovers_every_unevaluated_hour_through_the_new_tick() {
        let through = at("20261215T080000Z");
        let end = at("20261215T110000Z");
        let recovered: Vec<_> = pending_hours(through, end).map(utc_stamp).collect();
        assert_eq!(
            recovered,
            ["20261215T090000Z", "20261215T100000Z", "20261215T110000Z"]
        );
        assert_eq!(pending_hours(end, end).count(), 0);
    }
}
