//! Owner data for the SPA. Only the console's hub user reads threads and publishes owner events.

use std::{sync::Arc, time::Duration};

use axum::{
    Json,
    extract::{FromRequest, Path, Query, Request, State},
    http::{HeaderMap, StatusCode},
};
use chrono::NaiveDate;
use hgl_ai_bus::Bus;
use hgl_ai_config::OwnerTimeZone;
use hgl_ai_owner::{self as owner, Body, Choice, Thread, ThreadKind};
use hgl_ai_proto::redact::{redact, single_line};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};

use crate::{
    App, Session,
    api::{ApiError, CsrfForm, error, poster, session},
    decisions::{self as log, Filter, Source},
    runbook as rb,
};

type AppState = State<Arc<App>>;
type ApiResult = Result<Json<Value>, ApiError>;

pub(crate) fn unavailable() -> ApiError {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "Could not reach the owner channel.",
    )
}

fn missing() -> ApiError {
    error(StatusCode::NOT_FOUND, "No thread has that id.")
}

pub(crate) fn reader<'a>(app: &'a App, h: &HeaderMap) -> Result<&'a Bus, ApiError> {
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

pub(crate) fn search_date(d: &str) -> Option<NaiveDate> {
    let d = d.trim();
    let b = d.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    NaiveDate::parse_from_str(d, "%Y-%m-%d").ok()
}

pub(crate) fn in_dates(
    stamp: &str,
    since: Option<NaiveDate>,
    until: Option<NaiveDate>,
    timezone: OwnerTimeZone,
) -> bool {
    if since.is_none() && until.is_none() {
        return true;
    }
    hgl_ai_proto::parse_stamp(stamp).is_some_and(|at| {
        // Project each UTC instant to its local date. Some zones skip midnight or an entire date.
        let day = timezone.date(at);
        since.is_none_or(|from| day >= from) && until.is_none_or(|to| day <= to)
    })
}

fn search(threads: &[Thread], f: &Search, timezone: OwnerTimeZone) -> Value {
    let q = f.q.trim().to_lowercase();
    let issue = f.issue.trim().to_lowercase();
    let since = search_date(&f.since);
    let until = search_date(&f.until);
    let mut rows = Vec::new();
    let mut count = 0;
    for t in threads {
        if (f.kind.is_empty() || t.kind.as_str() == f.kind)
            && t.title.to_lowercase().contains(&q)
            && t.issue
                .as_deref()
                .unwrap_or("")
                .to_lowercase()
                .contains(&issue)
            && (f.state.is_empty() || t.state.as_str() == f.state)
            && in_dates(&t.created_at, since, until, timezone)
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
    Ok(Json(search(&threads, &f, app.cfg.owner.timezone)))
}

fn detail(t: &Thread, slack: Option<String>) -> Value {
    let options: Vec<_> = t
        .options
        .iter()
        .map(|o| json!({"label": o.label, "line": redact(&o.line)}))
        .collect();
    let stored_answer = t
        .answer
        .as_ref()
        .map(|a| format!("Answer: {}", t.answer_text(a)));
    let answer = t.answer.as_ref().map(|a| json!({
        "body": redact(&t.answer_content(a)), "author": redact(a.handle.as_deref().unwrap_or("owner")), "at": a.at,
    }));
    let messages: Vec<_> = t.messages.iter().map(|m| {
        let signed_answer = t.answer.as_ref().filter(|a| m.sender == hgl_ai_proto::OWNER
            && m.at == a.at && stored_answer.as_deref() == Some(&m.body));
        let body = match signed_answer {
            Some(a) => format!("Answer: {}", redact(&t.answer_content(a))),
            None => redact(&m.body),
        };
        json!({
            "author": redact(m.handle.as_deref().unwrap_or(if m.sender == hgl_ai_proto::OWNER { "owner" } else { &m.sender })),
            "at": m.at, "owner": m.sender == hgl_ai_proto::OWNER, "source": m.source(), "body": body,
            "signed_answer": signed_answer.is_some(),
        })
    }).collect();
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
        && hgl_ai_config::slack::valid_permalink(&link, &cfg.permalink_origins)
    {
        slack = Some(link);
    }
    Ok(Json(detail(&t, slack)))
}

/// The controller log's query: every field is text so a malformed value never echoes
/// the request in an extractor diagnostic.
#[derive(Deserialize, Default)]
#[serde(default)]
pub struct DecisionSearch {
    source: String,
    since: String,
    until: String,
    issue: String,
    q: String,
    page: String,
    limit: String,
}

/// `GET /api/decisions`: the log newest first, parsed and filtered (hgl-ai#728).
pub async fn decisions(
    State(app): AppState,
    h: HeaderMap,
    Query(f): Query<DecisionSearch>,
) -> ApiResult {
    let bus = reader(&app, &h)?;
    let source = match f.source.trim() {
        "" => None,
        s => Some(Source::parse(s).ok_or_else(|| {
            error(
                StatusCode::BAD_REQUEST,
                "source is owner, controller or other",
            )
        })?),
    };
    let filter = Filter {
        source,
        since: search_date(&f.since),
        until: search_date(&f.until),
        issue: f.issue.trim().to_string(),
        q: f.q.trim().to_string(),
    };
    let lines = owner::decisions_tail(bus, owner::DECISIONS_KEEP)
        .await
        .map_err(|_| unavailable())?;
    let controller = app.controller.to_string();
    let entries: Vec<_> = lines
        .iter()
        .enumerate()
        .map(|(ordinal, line)| {
            let mut e = log::parse_line(line, &controller);
            e.ordinal = ordinal;
            e
        })
        .rev()
        .filter(|e| filter.keep(e, app.cfg.owner.timezone))
        .collect();
    let total = entries.len();
    let limit = f.limit.trim().parse::<usize>().unwrap_or(50).clamp(1, 200);
    let page = f.page.trim().parse::<usize>().unwrap_or(0);
    let rows: Vec<_> = entries
        .into_iter()
        .skip(page.saturating_mul(limit))
        .take(limit)
        .collect();
    Ok(Json(json!({
        "total": total,
        "page": page,
        "pages": total.div_ceil(limit),
        "limit": limit,
        "entries": rows,
    })))
}

/// `GET /api/runbook`: the current runbook and its revision history's metadata.
pub async fn runbook(State(app): AppState, h: HeaderMap) -> ApiResult {
    let bus = reader(&app, &h)?;
    let mut current = None;
    let mut problem = None;
    match bus.state_get(rb::KEY).await {
        Ok(Some(e)) => match rb::parse(rb::KEY, &e.value) {
            Ok(d) => current = Some(d),
            Err(msg) => problem = Some(crate::text::clean(&msg, 512)),
        },
        Ok(None) => {}
        Err(_) => return Err(unavailable()),
    }
    let mut history = Vec::new();
    match bus.state_keys(&format!("{}.", rb::KEY)).await {
        Ok(keys) => {
            for key in keys {
                let Some(revision) = rb::key_revision(&key) else {
                    continue;
                };
                let Ok(Some(e)) = bus.state_get(&key).await else {
                    continue;
                };
                let Ok(doc) = rb::parse(&key, &e.value) else {
                    continue;
                };
                if doc.revision == revision {
                    history.push(doc.meta());
                }
            }
            history.sort_by_key(|a| std::cmp::Reverse(a.revision));
            history.truncate(rb::MAX_HISTORY);
        }
        Err(_) => return Err(unavailable()),
    }
    Ok(Json(
        json!({ "current": current, "history": history, "error": problem }),
    ))
}

/// `GET /api/runbook/{revision}`: one stored revision, with its text, for the diff.
pub async fn runbook_revision(
    State(app): AppState,
    h: HeaderMap,
    Path(revision): Path<String>,
) -> ApiResult {
    let bus = reader(&app, &h)?;
    let parsed = revision
        .bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| revision.parse::<u64>().ok())
        .flatten()
        .filter(|&n| n > 0 && !revision.starts_with('0'));
    let missing = || {
        error(
            StatusCode::NOT_FOUND,
            "No runbook revision has that number.",
        )
    };
    let Some(n) = parsed else {
        return Err(missing());
    };
    let key = rb::revision_key(n);
    match bus.state_get(&key).await {
        Ok(Some(e)) => match rb::parse(&key, &e.value) {
            Ok(doc) if doc.revision == n => Ok(Json(json!(doc))),
            Ok(_) => Err(missing()),
            Err(_) => Err(error(
                StatusCode::SERVICE_UNAVAILABLE,
                "That runbook revision cannot be read.",
            )),
        },
        Ok(None) => Err(missing()),
        Err(_) => Err(unavailable()),
    }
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
    fn conversation_date_bounds_use_owner_dates() {
        let dubai = serde_json::from_str("\"Asia/Dubai\"").unwrap();
        let nov = search_date("2026-11-30");
        let dec = search_date("2026-12-01");
        assert_eq!(dec, NaiveDate::from_ymd_opt(2026, 12, 1));
        assert_eq!(search_date("2026-1-27"), None);
        assert_eq!(search_date("2026-02-30"), None);
        assert_eq!(search_date("abcd-ef-gh"), None);
        let midnight = "20261130T200000Z";
        assert!(in_dates(midnight, dec, None, dubai));
        assert!(!in_dates(midnight, None, nov, dubai));
        assert!(in_dates(midnight, dec, dec, dubai));
        assert!(in_dates("20261130T195959Z", None, nov, dubai));
        assert!(!in_dates("20261201T200000Z", dec, dec, dubai));

        let apia = serde_json::from_str("\"Pacific/Apia\"").unwrap();
        let skipped = search_date("2011-12-30");
        assert!(!in_dates("20111230T095959Z", skipped, skipped, apia));
        assert!(!in_dates("20111230T100000Z", skipped, skipped, apia));
    }

    #[test]
    fn answer_message_separates_only_the_filed_signature_from_message_text() {
        let at = "20261130T220000Z";
        let stored = "Answer: other: <script> [HPH, 30 Nov 22:00]";
        let mut t: Thread = serde_json::from_value(serde_json::json!({
            "id": "q-00000001", "kind": "question", "title": "Question", "state": "answered",
            "seat": "controller", "created_at": at, "updated_at": at, "seq": 2,
            "answer": { "choice": "other", "text": "<script>", "user": "github:owner", "handle": "HPH", "at": at },
            "messages": [{ "sender": "owner", "user": "github:owner", "handle": "HPH", "at": at, "body": stored }],
        }))
        .unwrap();
        let mut reply = t.messages[0].clone();
        reply.body = "Answer: <strong>some other text</strong>".into();
        t.messages.push(reply);
        let result = detail(&t, None);
        assert_eq!(result["answer"]["author"], "HPH");
        assert_eq!(result["messages"][0]["body"], "Answer: other: <script>");
        assert_eq!(result["messages"][0]["signed_answer"], true);
        assert_eq!(result["messages"][1]["body"], t.messages[1].body);
        assert_eq!(result["messages"][1]["signed_answer"], false);
        assert_eq!(t.messages[0].body, stored);
    }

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
        let list = search(rows, &filters, OwnerTimeZone::default());
        assert_eq!(list["count"], 1);
        assert_eq!(list["threads"][0]["title"], "Design <draft> [redacted]");
        assert!(list["threads"][0].get("messages").is_none());
        assert_eq!(
            search(
                rows,
                &Search {
                    since: "2026-11-30".into(),
                    ..filters
                },
                OwnerTimeZone::default()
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
