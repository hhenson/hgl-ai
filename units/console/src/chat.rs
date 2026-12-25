//! A message of the chat with the system: `req.owner.answer.v2` to unit owner, as `start` for a
//! new thread and as `owner_message` in one that is there. The deputy answers in the thread,
//! which the page follows like every other document.
//!
//! The page makes the id of a message and keeps its text until it is recorded. The request goes
//! out under that id, and unit owner records one id once. So the page may send the same message
//! as often as it likes: after a lost reply, a reload, or a double tap.

use std::sync::Arc;

use axum::{
    Json,
    extract::{State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use hgl_ai_kit::hub::{Answer as Heard, Draft, nats::MAX_MESSAGE_BYTES};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    answer::{By, ENVELOPE_BYTES, RECORDED, REQUEST, Told, Words, told},
    schema,
    web::App,
};

const TOO_LONG: &str = "It was not sent: your message is longer than the hub takes. Shorten it.";
const NO_MESSAGE: &str = "It was not sent: this is not a message";

/// In a refusal of unit owner after which nobody knows whether it has the message: a step of its
/// own on the hub was not confirmed (units/owner/src/service.rs).
const UNDECIDED: &str = "ask again under the same id";

/// The longest title that a thread gets from its first message.
const TITLE_CHARS: usize = 80;

const WORDS: Words = Words {
    it: "your message",
    again: "It is kept here until it is recorded.",
    them: "messages",
    ..RECORDED
};

/// What the page sends.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Message {
    /// Its id in the thread's record: `say-` and 32 hex digits, made by the page.
    id: String,
    /// `None`: it starts a thread.
    #[serde(default)]
    thread: Option<String>,
    text: String,
    /// The row of the menu that is to answer it.
    #[serde(default)]
    model: Option<String>,
}

fn is_id(id: &str) -> bool {
    id.strip_prefix("say-").is_some_and(|hex| {
        hex.len() == 32 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// The first line of `text` that says something, cut between two words where it is long.
fn title(text: &str) -> String {
    let mut lines = text.lines().map(|line| {
        let words: Vec<&str> = line.split_whitespace().collect();
        words.join(" ")
    });
    let line = lines.find(|line| !line.is_empty()).unwrap_or_default();
    let Some((end, _)) = line.char_indices().nth(TITLE_CHARS) else {
        return line;
    };
    // Room for the mark. One long word is cut inside.
    let last = line[..end].char_indices().next_back().map_or(0, |(i, _)| i);
    let cut = line[..last].rfind(' ').unwrap_or(last);
    format!("{}…", &line[..cut])
}

/// The request's body. The same message always has the same one, also after another sign-in of
/// its user: the hub refuses another body under an id that it knows. So it has no `session`,
/// which unit owner asks of a yes and an act alone.
fn body(said: &Message, by: &By) -> Value {
    let mut body = match &said.thread {
        Some(thread) => json!({ "type": "owner_message", "id": thread }),
        None => json!({ "type": "start", "title": title(&said.text) }),
    };
    body["body"] = json!(said.text);
    body["user"] = json!(by.user);
    body["handle"] = json!(by.handle);
    if let Some(model) = &said.model {
        body["model"] = json!(model);
    }
    body
}

/// `POST /api/chat`. The answer has the message's `thread`, once unit owner has recorded it.
/// With 400, 403, 409, 413 or 422 it is not recorded and will not be; with anything else nobody
/// knows it yet, and the page sends it again under the same id.
pub async fn say(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    said: Result<Json<Message>, JsonRejection>,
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
        Err(e) => return fail(e.status(), NO_MESSAGE),
    };
    let body = body(&said, &by);
    if !is_id(&said.id)
        || said.text.trim().is_empty()
        || !schema::accepts("req.owner.answer.v2", &body)
    {
        return fail(StatusCode::BAD_REQUEST, NO_MESSAGE);
    }
    if body.to_string().len() + ENVELOPE_BYTES > MAX_MESSAGE_BYTES {
        return fail(StatusCode::PAYLOAD_TOO_LARGE, TOO_LONG);
    }

    // The hub keeps the request for a unit owner that is stopped, which takes it when it is
    // back. The page is told sooner, and hears of the record by the thread's document.
    let tuning = app.live.now().tuning;
    let clock = app.hub.clock();
    let now = clock.now();
    let wait = now + tuning.answer();
    let until = wait.max(now + tuning.message());
    let draft = Draft::new(REQUEST, body).v(2).id(said.id.clone());
    let heard = tokio::select! {
        heard = app.hub.request(draft, until) => heard,
        () = clock.until(wait) => Ok(Heard::NoAnswer { id: said.id.clone() }),
    };
    match told(heard, &WORDS) {
        Ok(value) => {
            tracing::info!(message = said.id, by = by.handle, "a message is recorded");
            let thread = value["id"].as_str().or(said.thread.as_deref());
            Json(json!({ "thread": thread })).into_response()
        }
        Err(Told(StatusCode::CONFLICT, why)) if why.contains(UNDECIDED) => {
            Told(StatusCode::SERVICE_UNAVAILABLE, why).into_response()
        }
        Err(told) => told.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_thread_has_its_first_line_as_its_title() {
        assert_eq!(
            title("\n  Which  builds\tgo first?\nAt night."),
            "Which builds go first?"
        );
        assert_eq!(title(&"x".repeat(80)), "x".repeat(80));
        let long = title(&"word ".repeat(40));
        assert!(
            long.ends_with("word…") && long.chars().count() <= 80,
            "{long}"
        );
        assert_eq!(title(&"é".repeat(81)), format!("{}…", "é".repeat(79)));
    }

    #[test]
    fn an_id_is_the_pages_own() {
        assert!(is_id("say-0123456789abcdef0123456789abcdef"));
        for bad in [
            "",
            "say-",
            "say-0123",
            "say-0123456789ABCDEF0123456789abcdef",
            "evt-1",
        ] {
            assert!(!is_id(bad), "{bad}");
        }
    }
}
