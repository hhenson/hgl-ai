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

/// `GET /api/screen-rules`: the listing, generated now from the hub's rules and log.
pub async fn list(
    State(app): State<Arc<App>>,
    h: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    let bus = reader(&app, &h)?;
    let rules = bus.screen_rules().await.map_err(|_| unavailable())?;
    // All-time totals, kept: each refresh reads only the log records after those counted.
    let text = {
        let mut tally = app.rule_tally.lock().await;
        bus.screen_rule_tally(&mut tally)
            .await
            .map_err(|_| unavailable())?;
        listing::markdown(&rules, tally.counts(), chrono::Utc::now())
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
