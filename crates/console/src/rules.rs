//! The first-stage controller's rule listing as the console shows it (hgl-ai#1786): the
//! same Markdown `hgl-ai screen rule list --markdown` prints, so the owner reads what
//! runs. Read-only: rules change through `hgl-ai screen rule`.

use std::sync::Arc;

use axum::{Json, extract::State, http::HeaderMap};
use hgl_ai_proto::screen::listing;
use serde_json::json;

use crate::{
    App,
    api::ApiError,
    text::clean_doc_clipped,
    threads::{reader, unavailable},
};

/// The most Markdown bytes one response carries.
const MAX_TEXT: usize = 256 * 1024;

/// Reads of the log are spaced past the counter consumer's idle life: it has one fixed
/// name, which the hub refuses to make again until the last one has expired.
const MIN_READ_GAP: std::time::Duration = hgl_ai_bus::COUNTER_IDLE.saturating_mul(2);

/// The log counts and when they were last brought up to date.
#[derive(Default)]
pub(crate) struct Counted {
    tally: hgl_ai_bus::RuleTally,
    read_at: Option<tokio::time::Instant>,
}

/// `GET /api/screen-rules`: the listing, generated now from the hub's rules and log.
pub async fn list(
    State(app): State<Arc<App>>,
    h: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    let bus = reader(&app, &h)?;
    let rules = bus.screen_rules().await.map_err(|_| unavailable())?;
    // All-time totals, kept: each refresh reads only the log records after those counted.
    let text = {
        let mut counted = app.rule_tally.lock().await;
        if counted
            .read_at
            .is_none_or(|at| at.elapsed() >= MIN_READ_GAP)
        {
            bus.screen_rule_tally(&mut counted.tally)
                .await
                .map_err(|_| unavailable())?;
            counted.read_at = Some(tokio::time::Instant::now());
        }
        listing::markdown(&rules, counted.tally.counts(), chrono::Utc::now())
    };
    let (text, truncated) = clean_doc_clipped(&text, MAX_TEXT);
    let now = chrono::Utc::now();
    Ok(Json(json!({
        "text": text,
        "truncated": truncated,
        "rules": rules.len(),
        "at": hgl_ai_proto::utc_stamp(now),
    })))
}
