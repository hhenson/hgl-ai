//! The owner's answer to a question, the one thing that this page sends: `req.owner.answer`
//! to unit owner, which checks and records it. After v2's `crates/console/src/threads.rs`.

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use hgl_ai_kit::{HubError, hub::Answer as Heard, hub::Draft};
use serde::Deserialize;
use serde_json::json;

use crate::{redact::single_line, schema, signin, web::App};

const REQUEST: &str = "req.owner.answer";

/// What the page sends. `csrf` is the session's own, and goes no further.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Answer {
    csrf: String,
    choice: String,
    #[serde(default)]
    option: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    note: String,
}

/// `POST /api/threads/{id}/answer`. Each try has an id of its own: unit owner takes one
/// answer to an open question, so a second one is refused and never counts twice.
pub async fn answer(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(said): Json<Answer>,
) -> Response {
    let fail = |status: StatusCode, why: &str| {
        (status, Json(json!({ "error": single_line(why, 500) }))).into_response()
    };
    let session = match signin::poster(&app, &headers, &said.csrf) {
        Ok(session) => session,
        Err(refused) => return refused.into_response(),
    };
    // The record is read without a sign-in, so it never gets the email.
    let Some(handle) = app.auth.handle_of(&session.user) else {
        let why = "you have no handle to answer under: set one in [console.sign_in] users";
        return fail(StatusCode::FORBIDDEN, why);
    };
    let mut body = json!({
        "type": "answer", "id": id, "choice": said.choice, "user": handle, "handle": handle,
    });
    for (field, text) in [
        ("option", said.option),
        ("text", said.text),
        ("note", said.note),
    ] {
        if !text.trim().is_empty() {
            body[field] = text.into();
        }
    }
    if !schema::accepts("req.owner.answer.v1", &body) {
        return fail(StatusCode::BAD_REQUEST, "this is not an answer");
    }
    let wait = app.live.now().tuning.answer();
    let until = app.hub.clock().now() + wait;
    match app.hub.request(Draft::new(REQUEST, body), until).await {
        Ok(Heard::Reply(reply)) if reply.body["state"] == "refused" => {
            let why = reply.body["reason"].as_str().unwrap_or("no reason given");
            fail(StatusCode::CONFLICT, &format!("It was refused: {why}"))
        }
        Ok(Heard::Reply(_)) => {
            tracing::info!(thread = id, by = handle, "an answer is recorded");
            Json(json!({})).into_response()
        }
        // It is refused as late if unit owner takes it only now.
        Ok(Heard::NoAnswer { .. }) => fail(
            StatusCode::GATEWAY_TIMEOUT,
            "Unit owner did not reply, so it is not known whether your answer was recorded. \
             If this card stays open, send it again.",
        ),
        Err(e @ HubError::Denied { .. }) => fail(
            StatusCode::BAD_GATEWAY,
            &format!("It was not sent: the console may not send answers yet. {e}"),
        ),
        Err(e) => fail(
            StatusCode::SERVICE_UNAVAILABLE,
            &format!("It is not known whether your answer was recorded: {e}"),
        ),
    }
}
