//! The owner's answer to a question: `req.owner.answer` to unit owner, which checks and
//! records it. After v2's `crates/console/src/threads.rs`. A change of a way of working goes
//! the same way (`ways`), so who asks and what unit owner replied are read here for both.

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

use crate::{
    redact::single_line,
    schema,
    signin::{self, Refused, Session},
    web::App,
};

pub(crate) const REQUEST: &str = "req.owner.answer";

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

/// Who asks, as unit owner is told it.
pub(crate) struct Asker {
    pub session: Session,
    pub user: String,
    pub handle: String,
}

/// The signed-in owner behind a request, under a name that a record may show.
pub(crate) fn asker(app: &App, headers: &HeaderMap) -> Result<Asker, Refused> {
    let session = signin::poster(app, headers)?;
    // The record is read without a sign-in, so it never gets the email.
    let Some(handle) = app.auth.handle_of(&session.user) else {
        let why = "you have no handle to answer under: set one in [console.sign_in] users";
        return Err(Refused(StatusCode::FORBIDDEN, why));
    };
    // The host file can give the handle to another user later, but not this id.
    let Some(user) = app.auth.id_of(&session.user) else {
        let why = "It was not sent: the console cannot read who you are. Try again.";
        return Err(Refused(StatusCode::SERVICE_UNAVAILABLE, why));
    };
    Ok(Asker {
        session,
        user,
        handle,
    })
}

pub(crate) fn fail(status: StatusCode, why: &str) -> Response {
    (status, Json(json!({ "error": single_line(why, 300) }))).into_response()
}

/// How the page is told what became of a request.
pub(crate) struct Words {
    pub it: &'static str,
    pub them: &'static str,
    pub done: &'static str,
    pub refused: &'static str,
    pub again: &'static str,
}

const ANSWER: Words = Words {
    it: "your answer",
    them: "answers",
    done: "recorded",
    refused: "It was refused",
    again: "If this card stays open, send it again.",
};

/// Ask unit owner. `Err` is all but its `done`: the status for the page, and why.
pub(crate) async fn ask(
    app: &App,
    draft: Draft,
    words: &Words,
) -> Result<(), (StatusCode, String)> {
    let Words {
        it,
        them,
        done,
        refused,
        again,
    } = words;
    let wait = app.live.now().tuning.answer();
    let until = app.hub.clock().now() + wait;
    let (status, why) = match app.hub.request(draft, until).await {
        Ok(Heard::Reply(reply)) => match Reply::of(&reply.body) {
            None => (
                StatusCode::BAD_GATEWAY,
                format!(
                    "The reply of unit owner cannot be read, so it is not known whether {it} \
                     was {done}. {again}"
                ),
            ),
            Some((_, reply)) => match reply.state {
                Became::Done => return Ok(()),
                Became::Accepted => (
                    StatusCode::ACCEPTED,
                    format!(
                        "Unit owner has {it}, but has not {done} it yet and can still refuse \
                         it. {again}"
                    ),
                ),
                Became::Refused => {
                    let why = reply.with_reason().reason.unwrap_or_default();
                    (StatusCode::CONFLICT, format!("{refused}: {why}"))
                }
            },
        },
        // It is refused as late if unit owner takes it only now.
        Ok(Heard::NoAnswer { .. }) => (
            StatusCode::GATEWAY_TIMEOUT,
            format!(
                "Unit owner did not reply, so it is not known whether {it} was {done}. {again}"
            ),
        ),
        Err(e @ HubError::Denied { .. }) => (
            StatusCode::BAD_GATEWAY,
            format!("It was not sent: the console may not send {them} yet. {e}"),
        ),
        Err(e) => (
            StatusCode::SERVICE_UNAVAILABLE,
            format!("It is not known whether {it} was {done}: {e}"),
        ),
    };
    Err((status, why))
}

/// `POST /api/threads/{id}/answer`. Each try has an id of its own: unit owner takes one
/// answer to an open question, so a second one is refused and never counts twice.
pub async fn answer(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    said: Result<Json<Answer>, JsonRejection>,
) -> Response {
    let Asker { user, handle, .. } = match asker(&app, &headers) {
        Ok(asker) => asker,
        Err(refused) => return refused.into_response(),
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
    match ask(&app, Draft::new(REQUEST, body), &ANSWER).await {
        Ok(()) => {
            tracing::info!(thread = id, by = handle, "an answer is recorded");
            Json(json!({})).into_response()
        }
        Err((status, why)) => fail(status, &why),
    }
}
