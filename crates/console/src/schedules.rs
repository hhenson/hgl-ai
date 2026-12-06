//! Console Schedules tab API (design/components/scheduler.md, hgl-ai#1018):
//! lists schedules (last ran, next, misses, overdue) and scheduler heartbeat, and lets the
//! signed-in owner add/remove dynamic schedules or trigger any schedule manually.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use hgl_ai_config::parse_duration;
use hgl_ai_proto::timer::{
    Cron, DEFAULT_GRACE, DEFAULT_NOT_AFTER, HB_STALE, Schedule, ScheduleDef, ScheduleSource,
    ScheduleSpec, Secs, TimerName, TriggerRequest, secs_to_stamp,
};
use hgl_ai_proto::{parse_stamp, utc_now_stamp};
use serde::{Deserialize, Serialize};

use crate::App;
use crate::api::{ApiError, CsrfForm, error, poster, session};
use crate::text::clean;

type AppState = State<Arc<App>>;

#[derive(Debug, Clone, Serialize)]
pub struct HeartbeatOut {
    pub instance: String,
    pub lease: u64,
    pub at: String,
    pub stale: bool,
    pub schedules: u64,
    pub armed: u64,
    pub overdue: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScheduleRow {
    pub name: String,
    pub schedule: String,
    pub source: ScheduleSource,
    pub last_ran: Option<String>,
    pub last_due: Option<String>,
    pub last_manual: Option<String>,
    pub next: Option<String>,
    pub seq: u64,
    pub misses: u64,
    pub grace_secs: Secs,
    pub not_after_secs: Secs,
    pub overdue: bool,
    pub pending: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct SchedulesOut {
    pub heartbeat: Option<HeartbeatOut>,
    pub schedules: Vec<ScheduleRow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct AddScheduleForm {
    #[serde(default)]
    pub csrf: String,
    pub name: String,
    /// `"every"`, `"cron"` or `"at"`.
    pub kind: String,
    pub value: String,
    #[serde(default)]
    pub tz: Option<String>,
    #[serde(default)]
    pub grace: Option<String>,
    #[serde(default)]
    pub not_after: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct AddScheduleOut {
    pub name: String,
    pub schedule: String,
    pub revision: u64,
}

#[derive(Debug, Serialize)]
pub struct RemoveScheduleOut {
    pub name: String,
    pub removed: bool,
}

#[derive(Debug, Serialize)]
pub struct TriggerScheduleOut {
    pub name: String,
    pub trigger_id: String,
    pub revision: u64,
}

fn parse_secs(raw: &str, field: &str) -> Result<Secs, ApiError> {
    let d = parse_duration(raw.trim()).ok_or_else(|| {
        error(
            StatusCode::BAD_REQUEST,
            &format!("invalid {field} duration"),
        )
    })?;
    Secs::try_from(d.as_secs()).map_err(|_| {
        error(
            StatusCode::BAD_REQUEST,
            &format!("{field} duration out of range"),
        )
    })
}

/// Build a [`ScheduleSpec`] from the console's add-schedule form.
pub(crate) fn build_spec(form: &AddScheduleForm) -> Result<ScheduleSpec, ApiError> {
    let value = form.value.trim();
    let schedule = match form.kind.trim() {
        "every" => {
            let period = parse_secs(value, "every")?;
            Schedule::Every { period, offset: 0 }
        }
        "cron" => {
            let tz = form
                .tz
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("UTC");
            let cron = Cron::new(value, tz)
                .map_err(|e| error(StatusCode::BAD_REQUEST, &format!("invalid cron: {e}")))?;
            Schedule::Cron(cron)
        }
        "at" => {
            let dt = parse_stamp(value).ok_or_else(|| {
                error(
                    StatusCode::BAD_REQUEST,
                    "invalid `at` timestamp: expected YYYYMMDDTHHMMSSZ",
                )
            })?;
            Schedule::At { at: dt.timestamp() }
        }
        other => {
            return Err(error(
                StatusCode::BAD_REQUEST,
                &format!("unknown schedule kind {other:?}: use every, cron or at"),
            ));
        }
    };
    let grace = match form
        .grace
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(g) => parse_secs(g, "grace")?,
        None => DEFAULT_GRACE,
    };
    let not_after = match form
        .not_after
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(n) => parse_secs(n, "not_after")?,
        None => DEFAULT_NOT_AFTER,
    };
    let spec = ScheduleSpec {
        schedule,
        not_after,
        grace,
    };
    spec.check()
        .map_err(|e| error(StatusCode::BAD_REQUEST, &e))?;
    Ok(spec)
}

/// `GET /api/schedules`
pub async fn list(State(app): AppState, h: HeaderMap) -> Result<Json<SchedulesOut>, ApiError> {
    session(&app, &h)?;
    let Some(bus) = app.hub() else {
        return Ok(Json(SchedulesOut {
            heartbeat: None,
            schedules: Vec::new(),
            error: Some("The hub is not connected yet.".into()),
        }));
    };
    let now = chrono::Utc::now().timestamp();
    let hb = match bus.scheduler_hb().await {
        Ok(hb) => hb.map(|h| HeartbeatOut {
            instance: clean(&h.instance, 128),
            lease: h.lease,
            at: secs_to_stamp(h.at),
            stale: (now - h.at) > HB_STALE,
            schedules: h.schedules,
            armed: h.armed,
            overdue: h.overdue,
        }),
        Err(e) => {
            tracing::warn!("reading scheduler heartbeat: {e}");
            None
        }
    };
    let mut rows: BTreeMap<TimerName, ScheduleRow> = BTreeMap::new();
    match bus.schedule_list().await {
        Ok(states) => {
            for st in states {
                let overdue = st.is_overdue(now);
                rows.insert(
                    st.name.clone(),
                    ScheduleRow {
                        name: st.name.to_string(),
                        schedule: clean(&st.schedule_text, 128),
                        source: st.source,
                        last_ran: st.last_ran.map(secs_to_stamp),
                        last_due: st.last_due.map(secs_to_stamp),
                        last_manual: st.last_manual.map(secs_to_stamp),
                        next: st.next.map(secs_to_stamp),
                        seq: st.seq,
                        misses: st.misses,
                        grace_secs: st.spec.grace,
                        not_after_secs: st.spec.not_after,
                        overdue,
                        pending: false,
                    },
                );
            }
        }
        Err(e) => {
            tracing::warn!("listing schedules: {e}");
            return Ok(Json(SchedulesOut {
                heartbeat: hb,
                schedules: Vec::new(),
                error: Some("Could not read schedules from the hub.".into()),
            }));
        }
    }
    if let Ok(defs) = bus.schedule_defs().await {
        for def in defs {
            rows.entry(def.name.clone()).or_insert_with(|| ScheduleRow {
                name: def.name.to_string(),
                schedule: clean(&def.spec.schedule.to_string(), 128),
                source: ScheduleSource::Dynamic,
                last_ran: None,
                last_due: None,
                last_manual: None,
                next: None,
                seq: 0,
                misses: 0,
                grace_secs: def.spec.grace,
                not_after_secs: def.spec.not_after,
                overdue: false,
                pending: true,
            });
        }
    }
    Ok(Json(SchedulesOut {
        heartbeat: hb,
        schedules: rows.into_values().collect(),
        error: None,
    }))
}

/// `POST /api/schedules`
pub async fn add(
    State(app): AppState,
    h: HeaderMap,
    Json(form): Json<AddScheduleForm>,
) -> Result<Json<AddScheduleOut>, ApiError> {
    let s = poster(&app, &h, &form.csrf)?;
    let name = TimerName::new(form.name.trim())
        .map_err(|e| error(StatusCode::BAD_REQUEST, &e.to_string()))?;
    let spec = build_spec(&form)?;
    let Some(bus) = app.hub() else {
        return Err(error(
            StatusCode::SERVICE_UNAVAILABLE,
            "The hub is not connected yet.",
        ));
    };
    if let Ok(Some(st)) = bus.schedule_get(&name).await
        && st.source == ScheduleSource::Config
    {
        return Err(error(
            StatusCode::CONFLICT,
            "Configured schedules are edited in config.toml.",
        ));
    }
    let actor: String = app.auth.handle_only(&s.user).chars().take(64).collect();
    let def = ScheduleDef {
        name: name.clone(),
        spec,
        by: if actor.is_empty() {
            "owner".into()
        } else {
            actor
        },
        at: utc_now_stamp(),
    };
    let rev = bus.schedule_def_put(&def).await.map_err(|e| {
        tracing::warn!("saving schedule {name}: {e}");
        error(
            StatusCode::BAD_GATEWAY,
            "Could not save schedule on the hub.",
        )
    })?;
    Ok(Json(AddScheduleOut {
        name: name.to_string(),
        schedule: def.spec.schedule.to_string(),
        revision: rev,
    }))
}

/// `POST /api/schedules/{name}/remove`
pub async fn remove(
    State(app): AppState,
    Path(raw_name): Path<String>,
    h: HeaderMap,
    Json(form): Json<CsrfForm>,
) -> Result<Json<RemoveScheduleOut>, ApiError> {
    poster(&app, &h, &form.csrf)?;
    let name = TimerName::new(raw_name.trim())
        .map_err(|e| error(StatusCode::BAD_REQUEST, &e.to_string()))?;
    let Some(bus) = app.hub() else {
        return Err(error(
            StatusCode::SERVICE_UNAVAILABLE,
            "The hub is not connected yet.",
        ));
    };
    let has_def = bus
        .schedule_def_get(&name)
        .await
        .map_err(|_| {
            error(
                StatusCode::BAD_GATEWAY,
                "Could not read schedule from the hub.",
            )
        })?
        .is_some();
    if !has_def {
        if let Ok(Some(st)) = bus.schedule_get(&name).await
            && st.source == ScheduleSource::Config
        {
            return Err(error(
                StatusCode::CONFLICT,
                "Configured schedules are removed in config.toml.",
            ));
        }
        return Err(error(StatusCode::NOT_FOUND, "Schedule not found."));
    }
    bus.schedule_def_del(&name).await.map_err(|e| {
        tracing::warn!("removing schedule {name}: {e}");
        error(
            StatusCode::BAD_GATEWAY,
            "Could not remove schedule from the hub.",
        )
    })?;
    Ok(Json(RemoveScheduleOut {
        name: name.to_string(),
        removed: true,
    }))
}

/// `POST /api/schedules/{name}/trigger`
///
/// Writes `HGL_STATE/schedule.trigger.<name>` (single coalescing slot per schedule,
/// last-writer-wins: concurrent triggers before the scheduler polls replace each other
/// and produce one manual tick).
pub async fn trigger(
    State(app): AppState,
    Path(raw_name): Path<String>,
    h: HeaderMap,
    Json(form): Json<CsrfForm>,
) -> Result<Json<TriggerScheduleOut>, ApiError> {
    let s = poster(&app, &h, &form.csrf)?;
    let name = TimerName::new(raw_name.trim())
        .map_err(|e| error(StatusCode::BAD_REQUEST, &e.to_string()))?;
    let Some(bus) = app.hub() else {
        return Err(error(
            StatusCode::SERVICE_UNAVAILABLE,
            "The hub is not connected yet.",
        ));
    };
    let exists = bus
        .schedule_get(&name)
        .await
        .map_err(|_| {
            error(
                StatusCode::BAD_GATEWAY,
                "Could not read schedule from the hub.",
            )
        })?
        .is_some()
        || bus
            .schedule_def_get(&name)
            .await
            .map_err(|_| {
                error(
                    StatusCode::BAD_GATEWAY,
                    "Could not read schedule from the hub.",
                )
            })?
            .is_some();
    if !exists {
        return Err(error(StatusCode::NOT_FOUND, "Schedule not found."));
    }
    let at = utc_now_stamp();
    let nanos = chrono::Utc::now().timestamp_subsec_nanos();
    let id = format!("trig-{at}-console-{nanos:09}");
    let actor: String = app.auth.handle_only(&s.user).chars().take(64).collect();
    let req = TriggerRequest {
        id: id.clone(),
        by: if actor.is_empty() {
            "owner".into()
        } else {
            actor
        },
        at,
    };
    let rev = bus.schedule_trigger_put(&name, &req).await.map_err(|e| {
        tracing::warn!("triggering schedule {name}: {e}");
        error(
            StatusCode::BAD_GATEWAY,
            "Could not trigger schedule on the hub.",
        )
    })?;
    Ok(Json(TriggerScheduleOut {
        name: name.to_string(),
        trigger_id: id,
        revision: rev,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_spec_validates_every_cron_and_at_forms() {
        let every = build_spec(&AddScheduleForm {
            csrf: "c".into(),
            name: "watch".into(),
            kind: "every".into(),
            value: "5m".into(),
            tz: None,
            grace: Some("1m".into()),
            not_after: Some("2m".into()),
        })
        .unwrap();
        assert_eq!(
            every.schedule,
            Schedule::Every {
                period: 300,
                offset: 0
            }
        );
        assert_eq!(every.grace, 60);
        assert_eq!(every.not_after, 120);

        let cron = build_spec(&AddScheduleForm {
            csrf: "c".into(),
            name: "digest".into(),
            kind: "cron".into(),
            value: "0 * * * *".into(),
            tz: Some("UTC".into()),
            grace: None,
            not_after: None,
        })
        .unwrap();
        assert!(matches!(cron.schedule, Schedule::Cron(_)));

        let at = build_spec(&AddScheduleForm {
            csrf: "c".into(),
            name: "once".into(),
            kind: "at".into(),
            value: "20261207T120000Z".into(),
            tz: None,
            grace: Some("0s".into()),
            not_after: None,
        })
        .unwrap();
        assert!(matches!(at.schedule, Schedule::At { .. }));

        // Invalid period / kind / cron rejected with BAD_REQUEST.
        for bad in [
            ("every", "5s", None),
            ("cron", "bad cron", Some("UTC")),
            ("at", "not-a-stamp", None),
            ("after", "5m", None),
        ] {
            let err = build_spec(&AddScheduleForm {
                csrf: "c".into(),
                name: "x".into(),
                kind: bad.0.into(),
                value: bad.1.into(),
                tz: bad.2.map(String::from),
                grace: None,
                not_after: None,
            })
            .unwrap_err();
            assert_eq!(err.0, StatusCode::BAD_REQUEST, "{bad:?}");
        }
    }
}
