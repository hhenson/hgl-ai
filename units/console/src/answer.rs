//! The owner's answer to a question, the one thing that this page sends to be recorded: `req.owner.answer`
//! to unit owner, which checks and records it. After v2's `crates/console/src/threads.rs`.

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use hgl_ai_kit::{
    HubError,
    hub::{Answer as Heard, Draft, nats::MAX_MESSAGE_BYTES},
    way::{Reply, State as Became},
};
use serde::Deserialize;
use serde_json::json;

use crate::{redact::single_line, schema, signin, web::App};

const REQUEST: &str = "req.owner.answer";

/// Room in the hub's largest message for the envelope around the answer, which has no text
/// of the owner's.
pub(crate) const ENVELOPE_BYTES: usize = 4 << 10;

const TOO_LONG: &str = "It was not sent: your answer is longer than the hub takes. Shorten it.";
const NO_ANSWER: &str = "It was not sent: this is not an answer";

/// What the page sends.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Answer {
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
    said: Result<Json<Answer>, JsonRejection>,
) -> Response {
    let fail = |status: StatusCode, why: &str| {
        (status, Json(json!({ "error": single_line(why, 300) }))).into_response()
    };
    let session = match signin::poster(&app, &headers) {
        Ok(session) => session,
        Err(refused) => return refused.into_response(),
    };
    // The record is read without a sign-in, so it never gets the email.
    let Some(handle) = app.auth.handle_of(&session.user) else {
        let why = "you have no handle to answer under: set one in [console.sign_in] users";
        return fail(StatusCode::FORBIDDEN, why);
    };
    // The host file can give the handle to another user later, but not this id.
    let Some(user) = app.auth.id_of(&session.user) else {
        let why = "It was not sent: the console cannot read who you are. Try again.";
        return fail(StatusCode::SERVICE_UNAVAILABLE, why);
    };
    let said = match said {
        Ok(Json(said)) => said,
        Err(e) if e.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            return fail(StatusCode::PAYLOAD_TOO_LARGE, TOO_LONG);
        }
        Err(e) => return fail(e.status(), NO_ANSWER),
    };
    let mut body = json!({
        "type": "answer", "id": id, "choice": said.choice, "user": user, "handle": handle,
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
        return fail(StatusCode::BAD_REQUEST, NO_ANSWER);
    }
    // Looked at here, since an error of the hub does not say whether the answer was sent.
    if body.to_string().len() + ENVELOPE_BYTES > MAX_MESSAGE_BYTES {
        return fail(StatusCode::PAYLOAD_TOO_LARGE, TOO_LONG);
    }
    let wait = app.live.now().tuning.answer();
    let until = app.hub.clock().now() + wait;
    match app.hub.request(Draft::new(REQUEST, body), until).await {
        Ok(Heard::Reply(reply)) => {
            let Some((_, reply)) = Reply::of(&reply.body) else {
                return fail(
                    StatusCode::BAD_GATEWAY,
                    "The reply of unit owner cannot be read, so it is not known whether your \
                     answer was recorded. If this card stays open, send it again.",
                );
            };
            match reply.state {
                Became::Done => {
                    tracing::info!(thread = id, by = handle, "an answer is recorded");
                    Json(json!({})).into_response()
                }
                Became::Accepted => fail(
                    StatusCode::ACCEPTED,
                    "Unit owner has your answer, but has not recorded it yet and can still \
                     refuse it. If this card stays open, send it again.",
                ),
                Became::Refused => {
                    let why = reply.with_reason().reason.unwrap_or_default();
                    fail(StatusCode::CONFLICT, &format!("It was refused: {why}"))
                }
            }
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
