//! A search of the owner's threads, and the messages around a place in one: `req.owner.find`
//! to unit owner, whose result the page shows as it is, less secrets and who a login is.
//! It changes nothing, so it needs no sign-in, as all that the page reads.

use std::sync::Arc;

use axum::{
    Json,
    extract::{State, rejection::JsonRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use hgl_ai_kit::{
    HubError,
    hub::{Answer as Heard, Draft, nats::MAX_MESSAGE_BYTES},
    way::{Reply, State as Became},
};
use serde_json::{Value, json};

use crate::{
    answer::ENVELOPE_BYTES,
    feed::{LOGIN, leave_out, mask},
    redact::{redact, single_line},
    schema,
    web::App,
};

const REQUEST: &str = "req.owner.find";
const RESULT: &str = "find-result.v1";

/// The rows under `name`, none where there are none.
fn rows<'a>(value: &'a mut Value, name: &str) -> impl Iterator<Item = &'a mut Value> {
    let rows = value.get_mut(name).and_then(Value::as_array_mut);
    rows.into_iter().flatten()
}

/// A hit cuts its sentence in three, and with it a secret whose shape no part has. So the
/// sentence is looked at whole, and one with a secret is given masked, with no hit in it.
fn mask_hits(result: &mut Value) {
    for thread in rows(result, "threads") {
        for hit in rows(thread, "hits") {
            let part = |name: &str| hit[name].as_str().unwrap_or_default();
            let whole = [part("before"), part("hit"), part("after")].concat();
            let masked = redact(&whole);
            if masked != whole {
                hit["before"] = masked.into();
                hit["hit"] = "".into();
                hit["after"] = "".into();
            }
        }
    }
}

/// `POST /api/find`, with the body of the request: a search, or a place in a thread. A page
/// of another site cannot send it, since JSON is not a form's.
pub async fn find(
    State(app): State<Arc<App>>,
    asked: Result<Json<Value>, JsonRejection>,
) -> Response {
    let fail = |status: StatusCode, why: &str| {
        (status, Json(json!({ "error": single_line(why, 300) }))).into_response()
    };
    let body = match asked {
        Ok(Json(body)) => body,
        Err(e) => return fail(e.status(), "This is not a search."),
    };
    if !schema::accepts("req.owner.find.v1", &body) {
        return fail(StatusCode::BAD_REQUEST, "This is not a search.");
    }
    if body.to_string().len() + ENVELOPE_BYTES > MAX_MESSAGE_BYTES {
        let why = "The search is longer than the hub takes. Shorten it.";
        return fail(StatusCode::PAYLOAD_TOO_LARGE, why);
    }
    let until = app.hub.clock().now() + app.live.now().tuning.answer();
    let reply = match app.hub.request(Draft::new(REQUEST, body), until).await {
        Ok(Heard::Reply(reply)) => Reply::of(&reply.body).map(|(_, reply)| reply),
        Ok(Heard::NoAnswer { .. }) => {
            let why = "Unit owner, which searches the threads, did not reply.";
            return fail(StatusCode::GATEWAY_TIMEOUT, why);
        }
        Err(e @ HubError::Denied { .. }) => {
            let why = format!("The console may not search the threads yet. {e}");
            return fail(StatusCode::BAD_GATEWAY, &why);
        }
        Err(e) => {
            let why = format!("The hub did not take the search: {e}");
            return fail(StatusCode::SERVICE_UNAVAILABLE, &why);
        }
    };
    match reply {
        Some(reply) if reply.state == Became::Refused => {
            let why = reply.with_reason().reason.unwrap_or_default();
            fail(StatusCode::CONFLICT, &format!("It was refused: {why}"))
        }
        Some(Reply {
            state: Became::Done,
            value: Some(mut value),
            ..
        }) if schema::accepts(RESULT, &value) => {
            mask_hits(&mut value);
            leave_out(&mut value, LOGIN);
            mask(&mut value);
            Json(value).into_response()
        }
        _ => fail(
            StatusCode::BAD_GATEWAY,
            "The reply of unit owner cannot be read.",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_secret_that_a_hit_cuts_is_masked_and_other_hits_stay() {
        let key = ["gh", "p_", "0123456789abcdefghij"].concat();
        let (start, end) = key.split_at(8);
        let secret = json!({ "before": "Use ", "hit": start, "after": format!("{end} now.") });
        let plain = json!({ "before": "Every ", "hit": "two weeks", "after": "." });
        let decision = json!({ "decision": { "line": "Weekly." } });
        let mut result = json!({ "threads": [
            { "id": "q-1" }, { "hits": [secret, plain, decision] },
        ] });
        mask_hits(&mut result);
        let hits = &result["threads"][1]["hits"];
        assert_eq!(
            hits[0],
            json!({ "before": "Use [redacted] now.", "hit": "", "after": "" })
        );
        assert_eq!((&hits[1], &hits[2]), (&plain, &decision));
        assert_eq!(result["threads"][0], json!({ "id": "q-1" }));
    }
}
