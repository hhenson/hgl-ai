//! Map provider facts into contract bodies before acknowledging the delivery.
use crate::fact::{Event, ForgeFact, digest, timestamp};
use axum::http::StatusCode;
use hgl_ai_kit::{About, Draft, Hub, Message, Place, Revision, hub::nats::MAX_MESSAGE_BYTES};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

const BAD: StatusCode = StatusCode::BAD_REQUEST;
const UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;

fn text(body: &mut Value, field: &str, value: &Value, max: usize, cut: &str) {
    if let Some(s) = value.as_str() {
        let mut n = s.len().min(max);
        while !s.is_char_boundary(n) {
            n -= 1;
        }
        body[field] = json!(&s[..n]);
        if n < s.len() {
            body[cut] = json!(s.len());
        }
    }
}

fn author(body: &mut Value, login: &Value) {
    if let Some(login) = login.as_str() {
        let bare = login.strip_suffix("[bot]").unwrap_or(login);
        if bare.len() <= 64
            && bare
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
            && bare
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        {
            body["author"] = json!(login);
        }
    }
}

fn details(body: &mut Value, item: &Value, edited: bool) {
    text(body, "body", &item["body"], 262144, "cut");
    if !edited {
        author(body, &item["user"]["login"]);
    }
    let field = if edited { "updated_at" } else { "created_at" };
    if let Some(at) = item[field].as_str().and_then(timestamp) {
        body["at"] = json!(at);
    }
}

fn labels(body: &mut Value, item: &Value, issue: bool) -> Result<(), StatusCode> {
    let mut names = BTreeMap::new();
    for label in item["labels"].as_array().ok_or(BAD)? {
        let id = label["id"].as_u64().ok_or(BAD)?;
        let name = label["name"].as_str().ok_or(BAD)?;
        if names.insert(id, name).is_some() {
            return Err(BAD);
        }
    }
    body["names"] = json!(names.into_values().collect::<Vec<_>>());
    if issue {
        body["created_at"] = json!(item["created_at"].as_str().and_then(timestamp).ok_or(BAD)?);
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
struct Record {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    state: Option<State>,
    kind: String,
    id: String,
    about: About,
    body: Value,
}

fn draft(event: Event, payload: &Value, read: Option<&str>) -> Result<Record, StatusCode> {
    let mut body = json!(event.forge);
    let mut about = About {
        repo: Some(event.repo),
        pr: event.pr,
        head: event.commit,
        ..Default::default()
    };
    let issue = &payload["issue"];
    use ForgeFact::*;
    match &event.forge {
        IssueOpened { .. } | IssueEdited { .. } => {
            details(&mut body, issue, matches!(event.forge, IssueEdited { .. }));
            if issue["title"].as_str().is_some_and(|t| !t.is_empty()) {
                text(&mut body, "title", &issue["title"], 1024, "title_cut");
            }
        }
        IssueLabelled { .. } => labels(&mut body, issue, true)?,
        PullRequestLabelled { .. } => labels(&mut body, &payload["pull_request"], false)?,
        CommentCreated { .. } | CommentEdited { .. } => details(
            &mut body,
            &payload["comment"],
            matches!(event.forge, CommentEdited { .. }),
        ),
        Review { .. } => {
            // Never infer a clean head from a review alone.
            body["blocking"] = Value::Null;
            if let Some(row) = event.review {
                details(&mut body, &row, false);
                if row["body"].is_null() {
                    text(&mut body, "body", &row["content"], 262144, "cut");
                }
                if row["user"].is_null() {
                    author(&mut body, &payload["sender"]["login"]);
                }
                if let Some(at) = row["submitted_at"].as_str().and_then(timestamp) {
                    body["at"] = json!(at);
                }
            }
        }
        PullRequestOpened | PullRequestSynchronized { .. } => {
            let mergeable = &payload["pull_request"]["mergeable"];
            if mergeable.is_boolean() {
                body["mergeable"] = mergeable.clone();
            }
        }
        Push { .. } => return Err(BAD),
        _ => {}
    }
    if about.pr.is_none() {
        about.issue = body["number"].as_u64();
    }
    let kind = event.forge.kind();
    // A replay matches the last observation of a mutable field. A later
    // return to that value, even within the same second, is a new fact.
    let field = match event.forge {
        IssueLabelled { .. } | PullRequestLabelled { .. } => Some("labels".to_owned()),
        IssueOpened { .. }
        | IssueClosed { .. }
        | PullRequestOpened
        | PullRequestClosed { .. }
        | PullRequestMerged { .. } => Some("open".to_owned()),
        IssueEdited { .. } | PullRequestEdited { .. } => Some("edit".to_owned()),
        CommentEdited { comment, .. } => Some(format!("edit-{comment}")),
        _ => None,
    };
    let updated = match event.forge {
        IssueOpened { .. } => issue.get("updated_at"),
        PullRequestOpened => payload["pull_request"].get("updated_at"),
        _ => None,
    }
    .and_then(Value::as_str)
    .and_then(timestamp);
    let state = field.map(|field| State {
        key: format!(
            "doc.forge.last.{}",
            digest(&(&about.repo, about.issue, about.pr, field))
        ),
        value: digest(&(&body, &about, updated)),
    });
    let id = format!("forge-{}", digest(&(event.id, &about, read)));
    Ok(Record {
        kind: format!("evt.forge.{kind}"),
        body,
        about,
        id,
        state,
    })
}

#[derive(Serialize, Deserialize)]
struct State {
    key: String,
    value: String,
}

pub(super) const PENDING: &str = "doc.forge.pending.";
type Outcome<T> = Result<T, StatusCode>;

pub(super) fn key(repo: &str, number: u64) -> String {
    format!("{PENDING}{}", digest(&(repo, number)))
}

fn read_key(id: &str) -> String {
    format!("doc.forge.read.{}", digest(id))
}

impl Record {
    fn receipt(&self) -> String {
        format!("doc.forge.seen.{}", self.id)
    }

    fn message(&self) -> Draft {
        Draft::new(&self.kind, self.body.clone())
            .about(self.about.clone())
            .id(&self.id)
    }

    fn validate(&self, hub: &dyn Hub) -> Outcome<()> {
        if !matches!(
            self.kind.as_str(),
            "evt.forge.issue" | "evt.forge.pr" | "evt.forge.review" | "evt.forge.comment"
        ) {
            return Err(BAD);
        }
        let (env, body) = self.message().stamp(hub.identity(), hub.clock().as_ref());
        env.check().map_err(|_| BAD)?;
        let message = Message {
            env,
            body,
            place: Place::new("", 0),
        };
        if message.encode().len() > MAX_MESSAGE_BYTES {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        Ok(())
    }

    async fn prepare(&mut self, hub: &dyn Hub, explicit: bool) -> Outcome<bool> {
        if let Some(state) = &self.state {
            let last = hub.doc_get(&state.key).await.map_err(|_| UNAVAILABLE)?;
            if let Some(last) = last {
                if !explicit && last.value["value"] == state.value {
                    return Ok(false);
                }
                self.id = format!(
                    "forge-{}",
                    digest(&(&self.id, &state.value, &last.value["id"]))
                );
            } else {
                self.id = format!("forge-{}", digest(&(&self.id, &state.value)));
            }
        } else if hub
            .doc_get(&self.receipt())
            .await
            .map_err(|_| UNAVAILABLE)?
            .is_some()
        {
            return Ok(false);
        }
        // Optional text has a decoded byte bound, but JSON escapes can
        // expand that prefix beyond the wire budget. Preserve the fact,
        // including the original edit fingerprint, without the optional text.
        match self.validate(hub) {
            Err(StatusCode::PAYLOAD_TOO_LARGE) if self.body.get("body").is_some() => {
                let fields = self.body.as_object_mut().ok_or(BAD)?;
                fields.remove("body");
                fields.remove("cut");
                tracing::warn!(kind=%self.kind,"omitted forge text exceeding the hub message limit");
                self.validate(hub)?;
            }
            result => result?,
        }
        Ok(true)
    }

    async fn finish(&self, hub: &dyn Hub, recovering: bool) -> Outcome<()> {
        let key = self.receipt();
        let seen = recovering && hub.doc_get(&key).await.map_err(|_| UNAVAILABLE)?.is_some();
        if !seen {
            let previous = if recovering {
                hub.fetch(&self.id).await.map_err(|_| UNAVAILABLE)?
            } else {
                None
            };
            let seq = if let Some(found) = previous {
                if found.env.sender != "forge"
                    || found.env.kind != self.kind
                    || found.env.about.as_ref() != Some(&self.about)
                    || found.body != self.body
                {
                    return Err(UNAVAILABLE);
                }
                found.place.seq
            } else {
                hub.publish(self.message())
                    .await
                    .map_err(|_| UNAVAILABLE)?
                    .place
                    .seq
            };
            hub.doc_create(&key, json!(seq))
                .await
                .map_err(|_| UNAVAILABLE)?;
        }
        if let Some(state) = &self.state {
            let value = json!({"value":state.value,"id":self.id});
            match hub.doc_get(&state.key).await.map_err(|_| UNAVAILABLE)? {
                Some(doc) if doc.value == value => return Ok(()),
                Some(doc) => hub.doc_update(&state.key, value, doc.revision).await,
                None => hub.doc_create(&state.key, value).await,
            }
            .map_err(|_| UNAVAILABLE)?;
        }
        Ok(())
    }
}

// A batch can exceed a KV value. Stage its tail in reverse order,
// pinning each link by revision. The one CAS of the first record commits
// the entire chain. The same part slots are reused on the next delivery.
#[derive(Serialize, Deserialize)]
struct Pending {
    #[serde(flatten)]
    record: Record,
    #[serde(default)]
    next: Option<(String, Revision)>,
    #[serde(default)]
    request: Option<String>,
}

async fn put(
    hub: &dyn Hub,
    key: &str,
    value: Value,
    revision: Option<Revision>,
) -> Outcome<Revision> {
    match revision {
        Some(r) => hub.doc_update(key, value, r).await,
        None => hub.doc_create(key, value).await,
    }
    .map_err(|_| UNAVAILABLE)
}

async fn reject(hub: &dyn Hub, value: Value) -> Outcome<()> {
    let rejected = format!("doc.forge.rejected.{}", digest(&value));
    if hub
        .doc_get(&rejected)
        .await
        .map_err(|_| UNAVAILABLE)?
        .is_none()
    {
        put(hub, &rejected, value, None).await?;
    }
    tracing::error!(%rejected,"set aside invalid pending forge record");
    Ok(())
}

async fn drain(
    hub: &dyn Hub,
    key: &str,
    mut value: Value,
    mut revision: Revision,
    recovering: bool,
) -> Outcome<Revision> {
    while !value.is_null() {
        let Ok(pending) = serde_json::from_value::<Pending>(value.clone()) else {
            reject(hub, value).await?;
            return put(hub, key, Value::Null, Some(revision)).await;
        };
        if pending.record.validate(hub).is_err() {
            // Pre-upgrade pending records can exceed the wire budget.
            // Retain the original for inspection and allow catch-up to run.
            reject(hub, value).await?;
        } else {
            pending.record.finish(hub, recovering).await?;
        }
        value = if let Some((name, at)) = pending.next {
            hub.doc_get_at(&name, at)
                .await
                .map_err(|_| UNAVAILABLE)?
                .ok_or(UNAVAILABLE)?
                .value
        } else {
            if let Some(request) = pending.request {
                let name = read_key(&request);
                if hub.doc_get(&name).await.map_err(|_| UNAVAILABLE)?.is_none() {
                    put(hub, &name, json!(key), None).await?;
                }
            }
            Value::Null
        };
        revision = put(hub, key, value.clone(), Some(revision)).await?;
    }
    Ok(revision)
}

pub(super) async fn resume(hub: &dyn Hub, key: &str) -> Outcome<Option<Revision>> {
    let Some(doc) = hub.doc_get(key).await.map_err(|_| UNAVAILABLE)? else {
        return Ok(None);
    };
    drain(hub, key, doc.value, doc.revision, true)
        .await
        .map(Some)
}

// Check this before the REST read. A retry of the same override must
// finish the original snapshot even if the forge has since changed.
pub(super) async fn completed(hub: &dyn Hub, key: &str, request: &str) -> Outcome<bool> {
    resume(hub, key).await?;
    match hub
        .doc_get(&read_key(request))
        .await
        .map_err(|_| UNAVAILABLE)?
    {
        Some(doc) if doc.value != key => Err(BAD),
        doc => Ok(doc.is_some()),
    }
}

pub(super) async fn publish(
    hub: &dyn Hub,
    events: Vec<Event>,
    payload: &Value,
    read: Option<&str>,
) -> Outcome<()> {
    let Some(first) = events.first() else {
        return Ok(());
    };
    let number = first
        .pr
        .or_else(|| payload["issue"]["number"].as_u64())
        .ok_or(BAD)?;
    let key = key(&first.repo, number);
    let revision = resume(hub, &key).await?;
    let mut batch = Vec::new();
    for event in events {
        let mut record = draft(event, payload, read)?;
        if record.prepare(hub, read.is_some()).await? {
            batch.push(record);
        }
    }
    let mut next = None;
    for (index, record) in batch.into_iter().enumerate().rev() {
        let value = json!(Pending {
            record,
            next: next.take(),
            request: read.map(str::to_owned)
        });
        if index == 0 {
            let at = put(hub, &key, value.clone(), revision).await?;
            drain(hub, &key, value, at, false).await?;
        } else {
            let name = format!("doc.forge.part.{}.{index}", digest(&key));
            let previous = hub
                .doc_get(&name)
                .await
                .map_err(|_| UNAVAILABLE)?
                .map(|doc| doc.revision);
            let at = put(hub, &name, value, previous).await?;
            next = Some((name, at));
        }
    }
    Ok(())
}
