//! The first-stage controller's rules as the console shows them (hgl-ai#1786): the
//! document `hgl-ai screen rule list --markdown` prints, without its counts, so the owner
//! reads what runs. The counts are not read here (hgl-ai#1826). Read-only: rules change
//! through `hgl-ai screen rule`.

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

/// `GET /api/screen-rules`: the listing, generated now from the hub's rules. It reads the
/// rule index and one record per rule, whatever the decision log holds.
pub async fn list(
    State(app): State<Arc<App>>,
    h: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    let bus = reader(&app, &h)?;
    let rules = bus.screen_rules().await.map_err(|_| unavailable())?;
    let now = chrono::Utc::now();
    let (text, truncated) = clean_doc_clipped(&listing::markdown(&rules, None, now), MAX_TEXT);
    Ok(Json(json!({
        "text": text,
        "truncated": truncated,
        "rules": rules.len(),
        "at": hgl_ai_proto::utc_stamp(now),
    })))
}
