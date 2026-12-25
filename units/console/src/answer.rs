//! The owner's answer to a question: `req.owner.answer.v2` to unit owner, which checks and
//! records it. It has the passkey session, without which that unit takes no yes to a release.
//! The tap on a proposal ([`crate::tap`]) and the change of a way of working ([`crate::ways`])
//! go the same way, and so does a message of the chat ([`crate::chat`]). After v2's
//! `crates/console/src/threads.rs`.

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
    redact::single_line,
    way::{Reply, State as Became},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    schema,
    signin::{self, Session},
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

/// `POST /api/threads/{id}/answer`. Each try has an id of its own: unit owner takes one
/// answer to an open question, so a second one is refused and never counts twice.
pub async fn answer(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    said: Result<Json<Answer>, JsonRejection>,
) -> Response {
    let fail = |status, why: &str| Told::of(status, why).into_response();
    let by = match By::of(&app, &headers) {
        Ok(by) => by,
        Err(told) => return told.into_response(),
    };
    let said = match said {
        Ok(Json(said)) => said,
        Err(e) if e.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            return fail(StatusCode::PAYLOAD_TOO_LARGE, TOO_LONG);
        }
        Err(e) => return fail(e.status(), NO_ANSWER),
    };
    let mut body = json!({
        "type": "answer", "id": id, "choice": said.choice, "user": by.user, "handle": by.handle,
        "session": by.session.name(),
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
    if !schema::accepts("req.owner.answer.v2", &body) {
        return fail(StatusCode::BAD_REQUEST, NO_ANSWER);
    }
    // Looked at here, since an error of the hub does not say whether the answer was sent.
    if body.to_string().len() + ENVELOPE_BYTES > MAX_MESSAGE_BYTES {
        return fail(StatusCode::PAYLOAD_TOO_LARGE, TOO_LONG);
    }
    let words = Words {
        it: "your answer",
        again: "If this card stays open, send it again.",
        ..RECORDED
    };
    match ask(&app, Draft::new(REQUEST, body).v(2), &words).await {
        Ok(_) => {
            tracing::info!(thread = id, by = by.handle, "an answer is recorded");
            Json(json!({})).into_response()
        }
        Err(told) => told.into_response(),
    }
}

/// What the page is told where something was not done, or nobody knows it.
pub(crate) struct Told(pub StatusCode, pub String);

impl Told {
    /// `why` can have what another program said.
    pub fn of(status: StatusCode, why: &str) -> Self {
        Self(status, single_line(why, 300))
    }
}

impl IntoResponse for Told {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

/// Who is at the page, as unit owner's record names them.
pub(crate) struct By {
    pub session: Session,
    pub user: String,
    pub handle: String,
}

impl By {
    /// The user behind a request that speaks for the owner.
    pub fn of(app: &App, headers: &HeaderMap) -> Result<Self, Told> {
        let session = signin::poster(app, headers)
            .map_err(|signin::Refused(status, why)| Told(status, why.into()))?;
        // The record is read without a sign-in, so it never gets the email.
        let handle = app.auth.handle_of(&session.user).ok_or_else(|| {
            let why = "you have no handle to answer under: set one in [console.sign_in] users";
            Told(StatusCode::FORBIDDEN, why.into())
        })?;
        // The host file can give the handle to another user later, but not this id.
        let user = app.auth.id_of(&session.user).ok_or_else(|| {
            let why = "It was not sent: the console cannot read who you are. Try again.";
            Told(StatusCode::SERVICE_UNAVAILABLE, why.into())
        })?;
        Ok(Self {
            session,
            user,
            handle,
        })
    }
}

/// How the page is told of what it sent.
pub(crate) struct Words {
    /// `your answer`.
    pub it: &'static str,
    /// What to do where nobody knows whether it was recorded.
    pub again: &'static str,
    /// `answers`: what the console may not send.
    pub them: &'static str,
    /// What unit owner did with it, once it has said `done`.
    pub done: &'static str,
    /// How a refusal begins.
    pub refused: &'static str,
}

/// The words for what unit owner only records.
pub(crate) const RECORDED: Words = Words {
    it: "",
    again: "",
    them: "answers",
    done: "recorded",
    refused: "It was refused",
};

/// Ask unit owner. `Ok`: it has said `done`, with this value.
pub(crate) async fn ask(app: &App, draft: Draft, words: &Words) -> Result<Value, Told> {
    let until = app.hub.clock().now() + app.live.now().tuning.answer();
    told(app.hub.request(draft, until).await, words)
}

/// What the page is told of what came back from unit owner.
pub(crate) fn told(heard: Result<Heard, HubError>, words: &Words) -> Result<Value, Told> {
    let Words {
        it,
        again,
        them,
        done,
        refused,
    } = words;
    let (status, why) = match heard {
        Ok(Heard::Reply(reply)) => match Reply::of(&reply.body) {
            None => (
                StatusCode::BAD_GATEWAY,
                format!(
                    "The reply of unit owner cannot be read, so it is not known whether {it} \
                     was {done}. {again}"
                ),
            ),
            Some((_, reply)) => match reply.state {
                Became::Done => return Ok(reply.value.unwrap_or_default()),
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
    Err(Told::of(status, &why))
}
