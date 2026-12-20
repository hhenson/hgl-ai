//! Map provider facts into contract bodies before acknowledging the delivery.
use crate::fact::{Event, ForgeFact, digest, timestamp};
use axum::http::StatusCode;
use hgl_ai_kit::{About, Draft, Hub, Revision};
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
    // A read requested by the operator is a distinct publication. Replays
    // of that request, webhooks and startup snapshots use stable ids.
    let revision = match event.forge {
        IssueOpened { .. } => issue.get("updated_at"),
        PullRequestOpened => payload["pull_request"].get("updated_at"),
        IssueLabelled { .. } | PullRequestLabelled { .. } => body.get("names"),
        _ => None,
    };
    let id = format!("forge-{}", digest(&(event.id, &about, revision, read)));
    Ok(Record {
        kind: format!("evt.forge.{kind}"),
        body,
        about,
        id,
    })
}

// A singleton receiver serializes each issue's webhook and catch-up reads.
// Persist before publishing. A restart or the next delivery finishes a
// pending record before accepting another one for the same issue.
const PENDING: &str = "doc.forge.pending.";

impl Record {
    fn receipt(&self) -> String {
        format!("doc.forge.seen.{}", self.id)
    }

    async fn finish(self, hub: &dyn Hub, recovering: bool) -> Result<(), StatusCode> {
        let key = self.receipt();
        if recovering && hub.doc_get(&key).await.map_err(|_| UNAVAILABLE)?.is_some() {
            return Ok(());
        }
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
            let draft = Draft::new(self.kind, self.body)
                .about(self.about)
                .id(self.id);
            hub.publish(draft).await.map_err(|_| UNAVAILABLE)?.place.seq
        };
        hub.doc_create(&key, json!(seq))
            .await
            .map_err(|_| UNAVAILABLE)?;
        Ok(())
    }
}

async fn resume(hub: &dyn Hub, key: &str) -> Result<Option<Revision>, StatusCode> {
    let Some(doc) = hub.doc_get(key).await.map_err(|_| UNAVAILABLE)? else {
        return Ok(None);
    };
    if doc.value.is_null() {
        return Ok(Some(doc.revision));
    }
    let record: Record = serde_json::from_value(doc.value).map_err(|_| UNAVAILABLE)?;
    record.finish(hub, true).await?;
    hub.doc_update(key, Value::Null, doc.revision)
        .await
        .map(Some)
        .map_err(|_| UNAVAILABLE)
}

pub(super) async fn recover(hub: &dyn Hub) -> Result<(), StatusCode> {
    for key in hub.doc_keys(PENDING).await.map_err(|_| UNAVAILABLE)? {
        resume(hub, &key).await?;
    }
    Ok(())
}

pub(super) async fn publish(
    hub: &dyn Hub,
    events: Vec<Event>,
    payload: &Value,
    read: Option<&str>,
) -> Result<(), StatusCode> {
    let drafts = events
        .into_iter()
        .map(|e| draft(e, payload, read))
        .collect::<Result<Vec<_>, _>>()?;
    let Some(first) = drafts.first() else {
        return Ok(());
    };
    let about = &first.about;
    let key = format!(
        "{PENDING}{}",
        digest(&(&about.repo, about.pr.or(about.issue)))
    );
    let mut revision = resume(hub, &key).await?;
    for draft in drafts {
        if hub
            .doc_get(&draft.receipt())
            .await
            .map_err(|_| UNAVAILABLE)?
            .is_some()
        {
            continue;
        }
        let value = json!(draft);
        let pending = match revision {
            None => hub.doc_create(&key, value).await,
            Some(r) => hub.doc_update(&key, value, r).await,
        }
        .map_err(|_| UNAVAILABLE)?;
        draft.finish(hub, false).await?;
        revision = Some(
            hub.doc_update(&key, Value::Null, pending)
                .await
                .map_err(|_| UNAVAILABLE)?,
        );
    }
    Ok(())
}
