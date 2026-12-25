//! The page "How you work" (hgl-ai#3987): the owner's ways of working, `ways` in the rules. The
//! lines themselves come with the feed. Here are their earlier versions, from the rules'
//! archive, and the change of a line, which goes to unit owner as a plain act.

use std::{collections::BTreeMap, sync::Arc};

use axum::{
    Json,
    extract::{Path, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use hgl_ai_kit::{
    Hub, HubError,
    clock::utc_stamp,
    hub::Draft,
    redact::{redact, single_line},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::{
    answer::{By, REQUEST, Told, Words, ask},
    feed, schema,
    web::App,
};

const RULES: &str = "doc.rules.rules";
const CONTRACT: &str = "doc.rules.v2";
/// Each revision of the rules for good, as `{document, event}` (units/rules/README.md).
const ARCHIVE: &str = "doc.rules.archive.r";

const NO_CHANGE: &str = "It was not sent: this is not a line that can be kept";
const MASKED: &str = "It was not sent: a part of this line is masked on this page, and would be \
                      lost. Give the change to the operator.";
const MEANWHILE: &str = "Nothing was sent: this line was changed meanwhile. It is shown \
                         again as it is now. Look at it, then try again.";

const CHANGE: Words = Words {
    it: "your change",
    them: "changes",
    done: "made",
    refused: "It was not taken",
    again: "If the line stays as it was, try again.",
};

/// The lines of a rules document as the page has them: checked, and secrets masked,
/// keyed by each line's original id for internal comparison and history tracking.
fn lines(document: &Value) -> BTreeMap<String, Value> {
    let ways = document["ways"].as_object().into_iter().flatten();
    ways.filter_map(|(id, line)| {
        let alone = json!({ "ways": { id: line } });
        if !schema::accepts(CONTRACT, &alone) {
            return None;
        }
        let mut line = line.clone();
        feed::mask(&mut line);
        Some((id.clone(), line))
    })
    .collect()
}

/// The versions of each line, kept once read: the archive never changes.
#[derive(Default)]
pub struct Past(Mutex<Kept>);

#[derive(Default)]
struct Kept {
    /// The last revision that was read.
    upto: u64,
    /// By a line's id, the oldest first: `at`, and the `line`, null where it was taken out.
    versions: BTreeMap<String, Vec<Value>>,
}

impl Kept {
    fn add(&mut self, archived: &Value) {
        let now = lines(&archived["document"]);
        let at = &archived["event"]["stamp"];
        for (id, line) in &now {
            let versions = self.versions.entry(id.clone()).or_default();
            if versions.last().is_none_or(|last| last["line"] != *line) {
                versions.push(json!({ "at": at, "line": line }));
            }
        }
        for (id, versions) in &mut self.versions {
            let there = versions.last().is_some_and(|last| !last["line"].is_null());
            if there && !now.contains_key(id) {
                versions.push(json!({ "at": at, "line": null }));
            }
        }
    }
}

impl Past {
    async fn read(&self, hub: &dyn Hub) -> Result<Value, HubError> {
        let mut kept = self.0.lock().await;
        let names = hub.doc_keys("doc.rules.archive.").await?;
        let mut all: Vec<u64> = (names.iter())
            .filter_map(|name| name.strip_prefix(ARCHIVE)?.parse().ok())
            .collect();
        all.sort_unstable();
        // The bucket was made again, and counts anew.
        if kept.upto > 0 && !all.contains(&kept.upto) {
            *kept = Kept::default();
        }
        let upto = kept.upto;
        for n in all.into_iter().filter(|n| *n > upto) {
            if let Some(doc) = hub.doc_get(&format!("{ARCHIVE}{n}")).await? {
                kept.add(&doc.value);
                kept.upto = n;
            }
        }
        let mut out = json!(kept.versions);
        feed::mask(&mut out);
        Ok(out)
    }
}

/// `GET /api/ways`: every version that each line had, also of those that were taken out.
pub async fn past(State(app): State<Arc<App>>) -> Response {
    match app.past.read(app.hub.as_ref()).await {
        Ok(lines) => Json(json!({ "lines": lines })).into_response(),
        Err(e) => {
            let why = single_line(&e.to_string(), 300);
            (StatusCode::BAD_GATEWAY, Json(json!({ "why": why }))).into_response()
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Line {
    text: String,
    roles: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    thread: Option<String>,
    /// Absent: the owner says it now. An earlier version that is put back has its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    at: Option<String>,
}

/// What the page sends. Both fields must be there: a null takes a line out.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Change {
    /// The line as it stood on the page at the tap; null where there was none.
    shown: Value,
    #[serde(deserialize_with = "Option::deserialize")]
    line: Option<Line>,
}

/// The id of a line, as the rules take it.
fn is_id(id: &str) -> bool {
    (1..=100).contains(&id.len())
        && !id.starts_with(['.', '='])
        && (id.chars()).all(|c| c.is_ascii_alphanumeric() || "_.=-".contains(c))
}

/// `POST /api/ways/{id}`. The rules are asked to write only at the revision that was looked at
/// here, so a change of the line in between is never lost, and a second try does nothing twice.
pub async fn change(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    said: Result<Json<Change>, JsonRejection>,
) -> Response {
    let fail = |status, why: &str| Told::of(status, why).into_response();
    let By {
        session,
        user,
        handle,
    } = match By::of(&app, &headers) {
        Ok(by) => by,
        Err(told) => return told.into_response(),
    };
    let Change { shown, mut line } = match said {
        Ok(Json(said)) => said,
        Err(e) => return fail(e.status(), NO_CHANGE),
    };
    if id.contains("[redacted]") {
        return fail(StatusCode::BAD_REQUEST, MASKED);
    }
    if let Some(line) = &mut line {
        if line.text.contains("[redacted]") {
            return fail(StatusCode::BAD_REQUEST, MASKED);
        }
        let now = || utc_stamp(app.hub.clock().now());
        line.at.get_or_insert_with(now);
    }
    let good = || schema::accepts(CONTRACT, &json!({ "ways": { &id: line } }));
    if !is_id(&id) || (line.is_some() && !good()) {
        return fail(StatusCode::BAD_REQUEST, NO_CHANGE);
    }
    let rules = match app.hub.doc_get(RULES).await {
        Ok(Some(rules)) => rules,
        Ok(None) => {
            let why = "It was not sent: the hub has no rules yet";
            return fail(StatusCode::SERVICE_UNAVAILABLE, why);
        }
        Err(e) => {
            let why = format!("It was not sent: the rules cannot be read. {e}");
            return fail(StatusCode::SERVICE_UNAVAILABLE, &why);
        }
    };
    if lines(&rules.value).remove(&id).unwrap_or_default() != shown {
        return fail(StatusCode::CONFLICT, MEANWHILE);
    }
    let reason = match (&shown, &line) {
        (_, None) => "The owner took out a way of working on the page",
        (Value::Null, _) => "The owner added a way of working on the page",
        _ => "The owner corrected a way of working on the page",
    };
    let body = json!({
        "type": "act", "act": "way",
        "request": { "kind": "req.rules.set", "body": {
            "key": format!("ways.{id}"), "value": line, "reason": reason, "by": "owner",
            "if_revision": rules.revision,
        } },
        "user": user, "handle": handle, "session": session.name(),
    });
    if !schema::accepts("req.owner.answer.v2", &body) {
        return fail(StatusCode::BAD_REQUEST, NO_CHANGE);
    }
    match ask(&app, Draft::new(REQUEST, body).v(2), &CHANGE).await {
        Ok(_) => {
            tracing::info!(
                way = redact(&id),
                by = handle,
                "a way of working is changed"
            );
            Json(json!({})).into_response()
        }
        Err(told) => told.into_response(),
    }
}
