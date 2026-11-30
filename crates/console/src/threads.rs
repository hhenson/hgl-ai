//! Owner data for the SPA. Only the console's hub user reads threads and publishes owner events.

use std::{sync::Arc, time::Duration};

use axum::{
    Json,
    extract::{FromRequest, Path, Query, Request, State},
    http::{HeaderMap, StatusCode},
};
use hgl_ai_bus::Bus;
use hgl_ai_owner::{self as owner, Body, Choice, Thread, ThreadKind};
use hgl_ai_proto::redact::{redact, single_line};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};

use crate::{
    App, Session,
    api::{ApiError, CsrfForm, error, poster, session},
};

type AppState = State<Arc<App>>;
type ApiResult = Result<Json<Value>, ApiError>;

fn unavailable() -> ApiError {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "Could not reach the owner channel.",
    )
}

fn missing() -> ApiError {
    error(StatusCode::NOT_FOUND, "No thread has that id.")
}

fn reader<'a>(app: &'a App, h: &HeaderMap) -> Result<&'a Bus, ApiError> {
    session(app, h)?;
    app.hub().map(AsRef::as_ref).ok_or_else(unavailable)
}

/// Avoid echoing malformed or oversized request bodies in extractor diagnostics.
pub struct Input<T>(T);

impl<S: Send + Sync, T: DeserializeOwned> FromRequest<S> for Input<T> {
    type Rejection = ApiError;
    async fn from_request(req: Request, state: &S) -> Result<Self, ApiError> {
        Json::<T>::from_request(req, state)
            .await
            .map(|Json(value)| Self(value))
            .map_err(|e| error(e.status(), "Invalid JSON request."))
    }
}

/// Some Slack and older thread descriptions were not limited at creation.
fn preview(text: &str) -> String {
    let mut clean = redact(text);
    if clean.len() > 512 {
        let mut end = 509;
        while !clean.is_char_boundary(end) {
            end -= 1;
        }
        clean.truncate(end);
        clean.push('…');
    }
    clean
}

fn summary(t: &Thread) -> Value {
    json!({
        "id": t.id, "kind": t.kind, "state": t.state, "priority": t.priority,
        "title": preview(&t.title), "issue": t.issue.as_deref().map(preview), "seat": t.seat,
        "created_at": t.created_at
    })
}

pub async fn questions(State(app): AppState, h: HeaderMap) -> ApiResult {
    let threads = owner::list(reader(&app, &h)?)
        .await
        .map_err(|_| unavailable())?;
    let sorted = owner::by_urgency(
        threads
            .into_iter()
            .filter(|t| t.kind == ThreadKind::Question)
            .collect(),
    );
    let (open, done): (Vec<_>, Vec<_>) = sorted.iter().partition(|t| t.is_open());
    Ok(Json(json!({
        "open": open.into_iter().map(summary).collect::<Vec<_>>(),
        "done": done.into_iter().take(50).map(summary).collect::<Vec<_>>(),
    })))
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct Search {
    q: String,
    issue: String,
    state: String,
    since: String,
    until: String,
    kind: String,
}

fn day_stamp(day: &str) -> Option<String> {
    chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d")
        .ok()
        .map(|d| d.format("%Y%m%d").to_string())
}

fn search(threads: &[Thread], f: &Search) -> Value {
    let q = f.q.trim().to_lowercase();
    let issue = f.issue.trim().to_lowercase();
    let since = day_stamp(&f.since);
    let until = day_stamp(&f.until);
    let mut rows = Vec::new();
    let mut count = 0;
    for t in threads {
        let date = t.created_at.get(..8).unwrap_or("");
        if (f.kind.is_empty() || t.kind.as_str() == f.kind)
            && t.title.to_lowercase().contains(&q)
            && t.issue
                .as_deref()
                .unwrap_or("")
                .to_lowercase()
                .contains(&issue)
            && (f.state.is_empty() || t.state.as_str() == f.state)
            && since.as_deref().is_none_or(|d| date >= d)
            && until.as_deref().is_none_or(|d| date <= d)
        {
            count += 1;
            if rows.len() < 200 {
                rows.push(summary(t));
            }
        }
    }
    json!({ "count": count, "threads": rows })
}

pub async fn conversations(
    State(app): AppState,
    h: HeaderMap,
    Query(f): Query<Search>,
) -> ApiResult {
    let threads = owner::list(reader(&app, &h)?)
        .await
        .map_err(|_| unavailable())?;
    Ok(Json(search(&threads, &f)))
}

fn detail(t: &Thread, slack: Option<String>) -> Value {
    let options: Vec<_> = t
        .options
        .iter()
        .map(|o| json!({"label": o.label, "line": redact(&o.line)}))
        .collect();
    let messages: Vec<_> = t.messages.iter().map(|m| json!({
        "author": redact(m.handle.as_deref().unwrap_or(if m.sender == hgl_ai_proto::OWNER { "owner" } else { &m.sender })),
        "at": m.at, "owner": m.sender == hgl_ai_proto::OWNER, "source": m.source(), "body": redact(&m.body),
    })).collect();
    let answer = t.answer.as_ref().map(|a| json!({
        "body": redact(&t.answer_content(a)), "author": a.handle.as_deref().unwrap_or("owner"), "at": a.at,
    }));
    json!({ "thread": summary(t), "context": redact(&t.context), "question": redact(&t.question),
        "options": options, "suggested": t.suggested, "answer": answer, "messages": messages, "slack": slack })
}

pub async fn thread(State(app): AppState, h: HeaderMap, Path(id): Path<String>) -> ApiResult {
    let bus = reader(&app, &h)?;
    let t = owner::show_full(bus, &id)
        .await
        .map_err(|e| match e {
            owner::Error::Invalid(_) => missing(),
            _ => unavailable(),
        })?
        .ok_or_else(missing)?;
    let mut slack = None;
    if let Some(cfg) = &app.cfg.slack
        && let Ok(Some((link, _))) = bus.slack_get::<String>(&cfg.link_key(&id)).await
        && hgl_ai_config::slack::valid_permalink(&link)
    {
        slack = Some(link);
    }
    Ok(Json(detail(&t, slack)))
}

pub async fn decisions(State(app): AppState, h: HeaderMap) -> ApiResult {
    let lines = owner::decisions_tail(reader(&app, &h)?, 25)
        .await
        .map_err(|_| unavailable())?;
    Ok(Json(json!(
        lines.iter().map(|line| redact(line)).collect::<Vec<_>>()
    )))
}

#[derive(Deserialize)]
pub struct Start {
    csrf: String,
    title: String,
    #[serde(default)]
    issue: String,
    body: String,
}

fn publish_error(e: owner::Error) -> ApiError {
    match e {
        owner::Error::Invalid(reason) => error(StatusCode::BAD_REQUEST, &single_line(&reason, 512)),
        owner::Error::Bus(_) => unavailable(),
    }
}

async fn published(bus: &Bus, id: &str, seq: u64) -> (StatusCode, Json<Value>) {
    let filed = owner::wait_folded(bus, id, seq, Duration::from_secs(5))
        .await
        .ok()
        .flatten()
        .is_some_and(|t| t.seq >= seq);
    let status = if filed {
        StatusCode::OK
    } else {
        StatusCode::ACCEPTED
    };
    (status, Json(json!({"id": id, "filed": filed})))
}

type WriteResult = Result<(StatusCode, Json<Value>), ApiError>;

pub async fn start(State(app): AppState, h: HeaderMap, Input(f): Input<Start>) -> WriteResult {
    let s = poster(&app, &h, &f.csrf)?;
    let bus = app.hub().ok_or_else(unavailable)?;
    let issue = Some(f.issue.trim().to_string()).filter(|i| !i.is_empty());
    let (id, seq) = owner::start_conversation(
        bus,
        &app.controller,
        &s.user,
        app.auth.handle_of(&s.user).as_deref(),
        &f.title,
        issue,
        &f.body,
    )
    .await
    .map_err(publish_error)?;
    Ok(published(bus, &id, seq).await)
}

async fn send(app: &App, s: Session, id: &str, body: Body) -> WriteResult {
    let bus = app.hub().ok_or_else(unavailable)?;
    let seq = owner::owner_event(
        bus,
        &app.controller,
        id,
        &s.user,
        app.auth.handle_of(&s.user).as_deref(),
        body,
    )
    .await
    .map_err(publish_error)?;
    Ok(published(bus, id, seq).await)
}

#[derive(Deserialize)]
pub struct Answer {
    csrf: String,
    choice: Choice,
    option: Option<String>,
    #[serde(default)]
    text: String,
    #[serde(default)]
    note: String,
}

pub async fn answer(
    State(app): AppState,
    h: HeaderMap,
    Path(id): Path<String>,
    Input(f): Input<Answer>,
) -> WriteResult {
    let s = poster(&app, &h, &f.csrf)?;
    send(
        &app,
        s,
        &id,
        Body::Answer {
            choice: f.choice,
            option: f.option.filter(|_| f.choice == Choice::Option),
            text: f.text,
            note: f.note,
        },
    )
    .await
}

#[derive(Deserialize)]
pub struct Message {
    csrf: String,
    body: String,
}

pub async fn message(
    State(app): AppState,
    h: HeaderMap,
    Path(id): Path<String>,
    Input(f): Input<Message>,
) -> WriteResult {
    let s = poster(&app, &h, &f.csrf)?;
    if f.body.trim().is_empty() {
        return Err(error(StatusCode::BAD_REQUEST, "An empty message."));
    }
    send(&app, s, &id, Body::OwnerMessage { body: f.body }).await
}

pub async fn close(
    State(app): AppState,
    h: HeaderMap,
    Path(id): Path<String>,
    Input(f): Input<CsrfForm>,
) -> WriteResult {
    send(&app, poster(&app, &h, &f.csrf)?, &id, Body::Close).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn design_thread_is_searchable_with_its_slack_source_and_redacted_messages() {
        let thread: Thread = serde_json::from_value(json!({
            "id": "c-00000001", "kind": "conversation", "priority": null, "state": "open",
            "title": "Design <draft> token=test-secret", "issue": "repo#42", "seat": "architect",
            "created_at": "20261129T235959Z", "updated_at": "20261129T235959Z", "seq": 1,
            "messages": [{"sender":"owner","user":"slack:private-user","handle":"Owner",
                          "body":"**Review** password=sensitive", "at":"20261129T235959Z"}],
        }))
        .unwrap();
        let filters = Search {
            q: "DESIGN".into(),
            issue: "REPO".into(),
            state: "open".into(),
            kind: "conversation".into(),
            since: "2026-11-29".into(),
            until: "2026-11-29".into(),
        };
        let rows = std::slice::from_ref(&thread);
        let list = search(rows, &filters);
        assert_eq!(list["count"], 1);
        assert_eq!(list["threads"][0]["title"], "Design <draft> [redacted]");
        assert!(list["threads"][0].get("messages").is_none());
        assert_eq!(
            search(
                rows,
                &Search {
                    since: "2026-11-30".into(),
                    ..filters
                }
            )["count"],
            0
        );
        let data = detail(&thread, None);
        assert_eq!(data["thread"]["seat"], "architect");
        assert_eq!(data["messages"][0]["source"], "Slack");
        assert_eq!(data["messages"][0]["body"], "**Review** [redacted]");
        assert!(!data.to_string().contains("private-user"));
        assert!(preview(&"界".repeat(250)).len() <= 512);
    }
}
