//! Map provider facts into contract bodies before acknowledging the delivery.
use super::{
    ForgejoForge,
    risk::{Documents, Subject},
    sync,
};
use crate::fact::{Event, ForgeFact, digest, timestamp};
use axum::http::StatusCode;
use hgl_ai_kit::{
    About, Draft, Hub, Message, Place, Revision, hub::EVENTS, hub::nats::MAX_MESSAGE_BYTES,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub(super) mod anchors;
mod order;
pub(super) use order::{Observation, begin_claim, observe_cursor, published, saved_origin};

const BAD: StatusCode = StatusCode::BAD_REQUEST;
const UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;

// finish_request retries 503 inline. Return unreadable or inaccessible
// documents to the kit instead of trapping the handler in that loop.
fn lookup_error(error: hgl_ai_kit::HubError) -> StatusCode {
    if super::read::transient_lookup(&error) {
        UNAVAILABLE
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    }
}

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

pub(super) fn is_login(login: &str) -> bool {
    let bare = login.strip_suffix("[bot]").unwrap_or(login);
    bare.len() <= 64
        && bare
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && bare
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

fn author(body: &mut Value, login: &Value) {
    if let Some(login) = login.as_str().filter(|s| is_login(s)) {
        body["author"] = json!(login);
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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    historical: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    observed_push: Option<u64>,
    #[serde(default)]
    observed_updates: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    anchor: Option<sync::Anchor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    activity_length: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    activity_first: Option<String>,
    // Of a comment's creation: the digest of its whole text, before any cut.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    kind: String,
    id: String,
    about: About,
    body: Value,
}

// Prefer evidence already bound to this closure. A later reopen can
// move even the stored pull ref.
async fn restore_closed_head(
    hub: &dyn Hub,
    about: &About,
    pull: &Value,
    close_id: Option<u64>,
) -> Outcome<Option<String>> {
    let Some(last) = hub
        .doc_get(&state_key(about, "open"))
        .await
        .map_err(|_| UNAVAILABLE)?
    else {
        return Ok(None);
    };
    let cursor = last.value;
    let same_closure = if let Some(at) = cursor.get("closed_at") {
        cursor["close_id"].as_u64() == close_id
            && pull["closed_at"]
                .as_str()
                .and_then(timestamp)
                .is_some_and(|s| *at == s)
    } else {
        cursor
            .get("merge_commit")
            .is_some_and(|sha| pull["merged"] == true && *sha == pull["merge_commit_sha"])
    };
    Ok(if same_closure {
        crate::sha_at(&cursor, "/closed_head").map(str::to_owned)
    } else {
        None
    })
}

fn mergeable(body: &mut Value, about: &About, pull: &Value) {
    if pull["mergeable"].is_boolean() && pull["head"]["sha"].as_str() == about.head.as_deref() {
        body["mergeable"] = pull["mergeable"].clone();
    }
}

// At the same head, a push already supplies the open snapshot. Keep the
// timeline ID out of the snapshot comparison, but in its receipt.
fn open_value(about: &About, pull: &Value) -> String {
    let mut open = json!(ForgeFact::PullRequestOpened);
    mergeable(&mut open, about, pull);
    let updated = pull["updated_at"].as_str().and_then(timestamp);
    digest(&(open, about, updated))
}

async fn draft(
    hub: &dyn Hub,
    repo: &ForgejoForge,
    event: Event,
    payload: &Value,
    read: Option<&str>,
) -> Result<Record, StatusCode> {
    let mut body = json!(event.forge);
    let mut about = About {
        repo: Some(event.repo),
        pr: event.pr,
        head: event.commit,
        ..Default::default()
    };
    let issue = &payload["issue"];
    use ForgeFact::*;
    let pull = &payload["pull_request"];
    if pull["state"] == "closed"
        && matches!(
            event.forge,
            PullRequestEdited { .. } | PullRequestLabelled { .. } | PullRequestClosed { .. }
        )
    {
        about.head = restore_closed_head(hub, &about, pull, event.close_id).await?;
        if about.head.is_none() {
            let number = event.pr.ok_or(BAD)?;
            let head = repo
                .stored_pull_head(number)
                .await
                .map_err(|_| StatusCode::BAD_GATEWAY)?;
            // A reopen between the timeline and ref reads would bind
            // another revision to this close, even in the same second.
            if let Some(id) = event.close_id
                && sync::close_id(repo, number, pull).await? != id
            {
                return Err(StatusCode::BAD_GATEWAY);
            }
            about.head = Some(head);
        }
    }
    let mut whole = None;
    match &event.forge {
        IssueOpened { .. } | IssueEdited { .. } => {
            details(&mut body, issue, matches!(event.forge, IssueEdited { .. }));
            if issue["title"].as_str().is_some_and(|t| !t.is_empty()) {
                text(&mut body, "title", &issue["title"], 1024, "title_cut");
            }
        }
        IssueLabelled { .. } => labels(&mut body, issue, true)?,
        PullRequestLabelled { .. } => labels(&mut body, &payload["pull_request"], false)?,
        CommentCreated { .. } | CommentEdited { .. } => {
            let row = event.comment.as_ref().unwrap_or(&payload["comment"]);
            let edited = matches!(event.forge, CommentEdited { .. });
            details(&mut body, row, edited);
            if !edited {
                whole = row["body"].as_str().map(|text| digest(&text));
            }
        }
        Review { .. } => {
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
            mergeable(&mut body, &about, pull);
        }
        PullRequestEdited { .. } => {
            if let Some(changed) = event.base_changed {
                body["base_changed"] = json!(changed);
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
        Review { .. } | ReviewThreads { .. } => Some("threads".to_owned()),
        IssueLabelled { .. } | PullRequestLabelled { .. } => Some("labels".to_owned()),
        // A proved push on a now-closed PR is historical. Give it its
        // timeline receipt without replacing the close or merge cursor.
        PullRequestSynchronized { .. } if payload["pull_request"]["state"] == "closed" => None,
        IssueOpened { .. }
        | IssueClosed { .. }
        | PullRequestOpened
        | PullRequestSynchronized { .. }
        | PullRequestClosed { .. }
        | PullRequestMerged { .. } => Some("open".to_owned()),
        IssueEdited { .. } | PullRequestEdited { .. } => Some("edit".to_owned()),
        PullRequestRead { .. } => Some("read".to_owned()),
        CommentEdited { comment, .. } => Some(format!("edit-{comment}")),
        _ => None,
    };
    let updated = match event.forge {
        IssueOpened { .. } => issue["updated_at"].as_str().and_then(timestamp),
        _ => None,
    };
    // A reader drops its read at each opening, push or edit, so the same facts
    // are news again after one. Their cursors name the latest of each.
    let mut since = Vec::new();
    if matches!(event.forge, PullRequestRead { .. }) {
        for field in ["open", "edit"] {
            let last = hub.doc_get(&state_key(&about, field)).await;
            let last = last.map_err(|_| UNAVAILABLE)?;
            since.push(last.map(|doc| doc.value["id"].clone()));
        }
    }
    let state = field.map(|field| State {
        key: state_key(&about, &field),
        close_id: event.close_id,
        open_revision: if matches!(
            event.forge,
            PullRequestOpened | PullRequestSynchronized { .. }
        ) && pull["head"]["sha"].as_str() == about.head.as_deref()
        {
            pull["updated_at"].as_str().and_then(timestamp)
        } else {
            None
        },
        value: match event.forge {
            // A review already states the count at its own head.
            Review { blocking, .. } | ReviewThreads { blocking } => digest(&(blocking, &about)),
            // Ordinary closes have a timeline ID even when timestamps
            // coincide. A merge outside main can close the PR only once.
            PullRequestClosed { .. } if event.close_id.is_some() => {
                digest(&(&body, event.close_id))
            }
            PullRequestClosed { .. } => digest(&body),
            PullRequestOpened | PullRequestSynchronized { .. } => open_value(&about, pull),
            PullRequestRead { .. } => digest(&(&body, &about, event.task, since)),
            _ => digest(&(&body, &about, updated)),
        },
    });
    // A timeline push has one identity across Ready and signed webhooks.
    // Only a same-head supplement needs a separate snapshot ID per request.
    let push_id = matches!(event.forge, PullRequestSynchronized { .. })
        .then(|| digest(&(&event.id, &about, None::<&str>)));
    if let Some(binding) = &event.binding {
        about.issue = Some(binding.issue);
        bind_files(&mut body, &binding.files);
    }
    if event.task.is_some() {
        about.issue = event.task;
    }
    let id = push_id.unwrap_or_else(|| digest(&(event.id, &about, read)));
    let (observed_push, observed_updates, anchor) = event
        .binding
        .map_or((None, 0, None), |b| (b.position, b.updates, b.anchor));
    Ok(Record {
        kind: format!("evt.forge.{kind}"),
        historical: false,
        observed_push,
        observed_updates,
        anchor,
        activity_length: None,
        activity_first: None,
        text: whole,
        body,
        about,
        id: format!("forge-{id}"),
        state,
    })
}

fn state_key(about: &About, field: &str) -> String {
    format!(
        "doc.forge.last.{}",
        digest(&(&about.repo, about.issue, about.pr, field))
    )
}

/// The place in EVT of the last event that said that the issue is open or closed. None:
/// there was none.
pub(super) async fn issue_stated(hub: &dyn Hub, repo: &str, issue: u64) -> Outcome<Option<u64>> {
    let about = About {
        repo: Some(repo.to_owned()),
        issue: Some(issue),
        ..Default::default()
    };
    let last = hub.doc_get(&state_key(&about, "open")).await;
    let Some(last) = last.map_err(lookup_error)? else {
        return Ok(None);
    };
    let id = last.value["id"].as_str().ok_or(BAD)?;
    let seen = hub.doc_get(&format!("doc.forge.seen.{id}")).await;
    let seen = seen.map_err(lookup_error)?.map(|doc| doc.value);
    Ok(seen.and_then(|seen| seen.as_u64().or_else(|| seen["seq"].as_u64())))
}

// Provider comment IDs are permanent. The delete receipt is a tombstone,
// and an edit supersedes a late creation, including across restarts.
pub(super) async fn superseded(
    hub: &dyn Hub,
    repo: &ForgejoForge,
    number: u64,
    pull: bool,
    payload: &Value,
) -> Outcome<bool> {
    let comment = super::normalize::id(&payload["comment"]["id"])?;
    let deleted = ForgeFact::CommentDeleted { number, comment }
        .into_event(&repo.repo, pull.then_some(number), None)
        .map_err(|_| BAD)?;
    let tombstone = draft(hub, repo, deleted, payload, None).await?;
    if hub
        .doc_get(&tombstone.receipt())
        .await
        .map_err(|_| UNAVAILABLE)?
        .is_some()
    {
        return Ok(true);
    }
    let edited = state_key(&tombstone.about, &format!("edit-{comment}"));
    Ok(payload["action"] == "created"
        && hub
            .doc_get(&edited)
            .await
            .map_err(|_| UNAVAILABLE)?
            .is_some())
}

// Whether this is an edit that a read assumes of a comment whose two times are
// equal, and no published text differs from it. After a published edit the
// cursor decides. Before one, the creation's receipt has the digest of its text.
async fn unedited(
    hub: &dyn Hub,
    repo: &ForgejoForge,
    event: &Event,
    payload: &Value,
) -> Outcome<bool> {
    let ForgeFact::CommentEdited {
        number, comment, ..
    } = event.forge
    else {
        return Ok(false);
    };
    let Some(row) = &event.comment else {
        return Ok(false);
    };
    let at = |field: &str| row[field].as_str().and_then(timestamp);
    if at("created_at") != at("updated_at") {
        return Ok(false);
    }
    let mut made = ForgeFact::CommentCreated { number, comment }
        .into_event(&event.repo, event.pr, None)
        .map_err(|_| BAD)?;
    made.comment = Some(row.clone());
    let made = draft(hub, repo, made, payload, None).await?;
    let edit = state_key(&made.about, &format!("edit-{comment}"));
    if hub.doc_get(&edit).await.map_err(lookup_error)?.is_some() {
        return Ok(false);
    }
    // Without a receipt the creation is in this batch, with the text of now.
    let receipt = hub.doc_get(&made.receipt()).await.map_err(lookup_error)?;
    let Some(receipt) = receipt.map(|doc| doc.value) else {
        return Ok(true);
    };
    if let Some(text) = receipt["text"].as_str() {
        return Ok(made.text.as_deref() == Some(text));
    }
    // One from before #4633 has the place alone. Once EVT no longer holds that
    // event, nothing shows an edit.
    let Some(seq) = receipt.as_u64() else {
        return Ok(true);
    };
    let place = Place::new(EVENTS, seq);
    let told = hub.read_at(&place).await.map_err(lookup_error)?;
    // In a stream that was made again the place can be another event's.
    let Some(told) = told.filter(|told| told.env.id == made.id) else {
        return Ok(true);
    };
    let Some(text) = row["body"].as_str() else {
        return Ok(true);
    };
    // As it was cut then: another author's name can leave another room now.
    let (told, cut) = (&told.body, &told.body["wire_cut"]);
    let (prefix, bytes) = match cut["prefix"].as_str() {
        Some(prefix) => (prefix, cut["original_bytes"].as_u64()),
        None => (
            told["body"].as_str().unwrap_or_default(),
            told["cut"].as_u64(),
        ),
    };
    let bytes = bytes.unwrap_or(prefix.len() as u64);
    Ok(text.len() as u64 == bytes && text.starts_with(prefix))
}

#[derive(Serialize, Deserialize)]
struct State {
    key: String,
    value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    close_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    open_revision: Option<String>,
}

pub(super) const PENDING: &str = "doc.forge.pending.";
type Outcome<T> = Result<T, StatusCode>;

pub(super) fn key(repo: &str, number: u64) -> String {
    format!("{PENDING}{}", digest(&(repo, number)))
}

// The items last seen open, by name. Every other key is a digest, and a
// closed item is absent from the forge's open list, so a restart needs
// these to find what closed while the adaptor was down.
const OPEN: &str = "doc.forge.open.";

fn open_key(repo: &str, number: u64) -> String {
    format!("{OPEN}{}", digest(&(repo, number)))
}

async fn track(hub: &dyn Hub, repo: &str, number: u64) -> Outcome<()> {
    let key = open_key(repo, number);
    if hub.doc_get(&key).await.map_err(lookup_error)?.is_none() {
        put(hub, &key, json!({"repo":repo,"number":number}), None).await?;
    }
    Ok(())
}

pub(super) async fn untrack(hub: &dyn Hub, repo: &str, number: u64) -> Outcome<()> {
    let key = open_key(repo, number);
    if let Some(doc) = hub.doc_get(&key).await.map_err(lookup_error)? {
        hub.doc_delete(&key, doc.revision)
            .await
            .map_err(|_| UNAVAILABLE)?;
    }
    Ok(())
}

pub(super) async fn tracked(ingress: &super::Ingress) -> crate::Result<Vec<(String, u64)>> {
    let mut items = Vec::new();
    for key in ingress.list(OPEN).await? {
        let Some(doc) = ingress.get(&key).await? else {
            continue;
        };
        let (Some(repo), Some(number)) = (doc.value["repo"].as_str(), doc.value["number"].as_u64())
        else {
            return Err(crate::invalid(format!("invalid tracked item {key}")));
        };
        items.push((repo.to_owned(), number));
    }
    Ok(items)
}

// Whether the last lifecycle fact published for this PR is its closure.
pub(super) async fn closed(hub: &dyn Hub, repo: &str, pr: u64) -> Outcome<bool> {
    let about = About {
        repo: Some(repo.into()),
        pr: Some(pr),
        ..Default::default()
    };
    let last = hub
        .doc_get(&state_key(&about, "open"))
        .await
        .map_err(lookup_error)?;
    Ok(last.is_some_and(|doc| doc.value.get("closed_head").is_some()))
}

fn read_key(id: &str) -> String {
    format!("doc.forge.read.{}", digest(id))
}

fn bind_files(body: &mut Value, files: &[String]) {
    body["files"] = json!(files);
    body["whole"] = json!(true);
}

// Before creating a PR, reserve the widest possible PR number and
// mergeability value. Use the same wire encoder as publication, including
// the envelope and escaped file names. A whole comparison cannot be cut.
pub(super) fn check_binding(
    hub: &dyn Hub,
    repo: &str,
    issue: u64,
    head: &str,
    files: &[String],
) -> Outcome<()> {
    if files.iter().map(String::len).sum::<usize>() > MAX_MESSAGE_BYTES {
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }
    let mut body = json!(ForgeFact::PullRequestOpened);
    body["mergeable"] = json!(false);
    bind_files(&mut body, files);
    Record {
        state: None,
        historical: false,
        observed_push: None,
        observed_updates: 0,
        anchor: None,
        activity_length: None,
        activity_first: None,
        text: None,
        kind: "evt.forge.pr".into(),
        id: format!("forge-{}", digest(&head)),
        about: About {
            repo: Some(repo.into()),
            issue: Some(issue),
            pr: Some(u64::MAX),
            head: Some(head.into()),
            ..Default::default()
        },
        body,
    }
    .validate(hub)
}

// The bytes of the longest prefix that serde_json writes in `room` bytes.
fn wire_prefix(text: &str, mut room: usize) -> usize {
    for (at, ch) in text.char_indices() {
        let bytes = match ch {
            '"' | '\\' | '\n' | '\r' | '\t' | '\x08' | '\x0c' => 2,
            '\0'..='\x1f' => 6,
            _ => ch.len_utf8(),
        };
        let Some(left) = room.checked_sub(bytes) else {
            return at;
        };
        room = left;
    }
    text.len()
}

impl Record {
    fn cursor(&self, state: &State) -> Value {
        let mut cursor = json!({"value":state.value,"id":self.id});
        if self.body["kind"] == "pull-request-opened" || self.is_push() {
            cursor["open_head"] = json!(self.about.head);
            if let Some(revision) = &state.open_revision {
                cursor["open_revision"] = json!(revision);
            }
        } else if self.body["kind"] == "pull-request-closed" {
            cursor["closed_head"] = json!(self.about.head);
            cursor["closed_at"] = self.body["closed_at"].clone();
            cursor["close_id"] = json!(state.close_id);
        } else if self.body["kind"] == "pull-request-merged" {
            cursor["closed_head"] = json!(self.about.head);
            cursor["merge_commit"] = self.body["merge"]["merge_commit"].clone();
        }
        cursor
    }

    fn is_push(&self) -> bool {
        self.body["kind"] == "pull-request-synchronized"
    }

    fn receipt(&self) -> String {
        format!("doc.forge.seen.{}", self.id)
    }

    fn message(&self) -> Draft {
        Draft::new(&self.kind, self.body.clone())
            .about(self.about.clone())
            .id(&self.id)
    }

    fn encoded_len(&self, hub: &dyn Hub) -> Outcome<usize> {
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
        Ok(message.encode().len())
    }

    fn validate(&self, hub: &dyn Hub) -> Outcome<()> {
        if self.encoded_len(hub)? > MAX_MESSAGE_BYTES {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        Ok(())
    }

    // Keep the original byte length and the longest UTF-8 prefix that fits.
    // `cut` is only for a body over 262144 bytes. A shorter one, too large
    // only by its JSON escapes, goes in `wire_cut`, with no `body`.
    fn fit(&mut self, hub: &dyn Hub) -> Outcome<()> {
        if self.encoded_len(hub)? <= MAX_MESSAGE_BYTES {
            return Ok(());
        }
        let fields = self.body.as_object_mut().ok_or(BAD)?;
        let Some(Value::String(mut text)) = fields.remove("body") else {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        };
        let place = if fields.contains_key("cut") {
            fields.insert("body".into(), json!(""));
            "/body"
        } else {
            let object = json!({"prefix":"","original_bytes":text.len()});
            fields.insert("wire_cut".into(), object);
            "/wire_cut/prefix"
        };
        // The object is longer than the field that it replaces, so its
        // prefix is always shorter than the text.
        let room = MAX_MESSAGE_BYTES
            .checked_sub(self.encoded_len(hub)?)
            .ok_or(StatusCode::PAYLOAD_TOO_LARGE)?;
        text.truncate(wire_prefix(&text, room));
        *self.body.pointer_mut(place).ok_or(BAD)? = Value::String(text);
        self.validate(hub)
    }

    async fn prepare(
        &mut self,
        hub: &dyn Hub,
        repo: &ForgejoForge,
        pull: &Value,
        explicit: bool,
        staged: &mut BTreeMap<String, Value>,
    ) -> Outcome<bool> {
        // Both immutable records also advance a mutable cursor. A replay
        // must leave that cursor alone and let the current snapshot follow.
        let immutable = self.is_push() || self.body["kind"] == "review";
        if (immutable || self.state.is_none())
            && hub
                .doc_get(&self.receipt())
                .await
                .map_err(|_| UNAVAILABLE)?
                .is_some()
        {
            // Ready selected a transition because the published head
            // differs. A spent push cannot prove a return to that SHA.
            if self.is_push() && self.about.issue.is_some() {
                return Err(UNAVAILABLE);
            }
            return Ok(false);
        }
        if self.is_push() && !self.stage_push(hub, repo, pull, staged).await? {
            return Ok(false);
        }
        if let Some(state) = &self.state {
            if !immutable {
                let last = match staged.get(&state.key) {
                    Some(value) => Some((value.clone(), None)),
                    None => hub
                        .doc_get(&state.key)
                        .await
                        .map_err(|_| UNAVAILABLE)?
                        // Claim replay can have saved progress before the
                        // first publication. Only a prior event affects
                        // snapshot identity. Finish still reads the progress.
                        .filter(|d| d.value["unpublished"] != true)
                        .map(|d| (d.value, Some(d.revision))),
                };
                // Ready already supplied both positions from one checked
                // observation. A plain live read can see each history at
                // a different position. Persist both with the batch.
                if self.body["kind"] == "pull-request-opened"
                    && self.about.issue.is_none()
                    && let Some((prior, Some(_))) = &last
                    && prior.get("progress").is_some()
                    && prior["open_head"] != pull["head"]["sha"]
                    && prior["closed_head"] != pull["head"]["sha"]
                {
                    let pr = self.about.pr.ok_or(BAD)?;
                    let progress = order::progress(prior)?;
                    // Leave the resolving hook eligible for publication.
                    if !progress.has_gap() && !progress.needs_sync {
                        self.observed_push = sync::visible_push(repo, pr, pull, &progress).await;
                    }
                    let (position, length, first) =
                        sync::activity_position(repo, pr, pull, &progress.origin()).await?;
                    self.observed_updates = position;
                    self.activity_length = Some(length);
                    self.activity_first = first;
                }
                if let Some((mut last, revision)) = last {
                    if !explicit && last["value"] == state.value {
                        // An unchanged scan proves the missing legacy head.
                        // Save it before a metadata edit changes the digest.
                        if self.body["kind"] == "pull-request-opened"
                            && last.get("open_head").is_none()
                            && let Some(revision) = revision
                        {
                            last["open_head"] = json!(self.about.head);
                            hub.doc_update(&state.key, last, revision)
                                .await
                                .map_err(|_| UNAVAILABLE)?;
                        }
                        return Ok(false);
                    }
                    self.id = format!("forge-{}", digest(&(&self.id, &state.value, &last["id"])));
                } else {
                    self.id = format!("forge-{}", digest(&(&self.id, &state.value)));
                }
            }
            staged.insert(state.key.clone(), self.cursor(state));
        }
        self.fit(hub)?;
        Ok(true)
    }

    // Which documents the event makes old.
    fn concerns(&self) -> Option<Subject> {
        let over = matches!(
            self.body["kind"].as_str(),
            Some("pull-request-closed" | "pull-request-merged")
        );
        // It says nothing that the evidence is made of.
        if self.body["kind"] == "pull-request-read" {
            return None;
        }
        match (self.kind.as_str(), self.about.pr, self.about.issue) {
            ("evt.forge.pr", Some(pr), _) if !over => Some(Subject::Pull(pr)),
            (_, Some(pr), _) => Some(Subject::Text(pr)),
            ("evt.forge.issue", _, Some(issue)) => Some(Subject::Issue(issue)),
            _ => None,
        }
    }

    // Whether a read of the owner's review begins after it.
    fn decides(&self) -> bool {
        match self.kind.as_str() {
            "evt.forge.pr" => self.body["kind"] != "pull-request-read",
            "evt.forge.review" => self.body["kind"] == "review",
            _ => false,
        }
    }

    async fn finish(&self, hub: &dyn Hub, docs: &Documents, recovering: bool) -> Outcome<()> {
        let key = self.receipt();
        let seen = recovering && hub.doc_get(&key).await.map_err(lookup_error)?.is_some();
        if !seen && self.historical {
            let evidence = json!({"historical_push":self.body["push"], "about":self.about});
            hub.doc_create(&key, evidence)
                .await
                .map_err(|_| UNAVAILABLE)?;
            return Ok(());
        }
        // Held until the cursor is saved, which the attempt after it reads too.
        // So it is held also where the event is published already.
        let names = self.body["names"].as_array().map_or(&[][..], Vec::as_slice);
        let _fence = match (self.concerns(), self.about.repo.as_deref()) {
            (Some(about), Some(repo)) => {
                let fences = docs.before(hub, repo, about, names, self.decides()).await;
                Some(fences.map_err(lookup_error)?)
            }
            _ => None,
        };
        if !seen {
            let previous = if recovering {
                hub.fetch(&self.id).await.map_err(lookup_error)?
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
                let sent = hub.publish(self.message()).await;
                sent.map_err(|_| UNAVAILABLE)?.place.seq
            };
            let receipt = match &self.text {
                Some(text) => json!({"seq":seq,"text":text}),
                None => json!(seq),
            };
            hub.doc_create(&key, receipt)
                .await
                .map_err(|_| UNAVAILABLE)?;
        }
        self.finish_order(hub).await?;
        if let Some(state) = &self.state {
            let mut value = self.cursor(state);
            let last = hub.doc_get(&state.key).await.map_err(lookup_error)?;
            if self.is_push() || self.body["kind"] == "pull-request-opened" {
                let previous = last.as_ref().map(|d| &d.value).unwrap_or(&Value::Null);
                self.advance_progress(previous, &mut value)?;
            } else if value.get("closed_head").is_some()
                && let Some(doc) = &last
            {
                order::close_progress(&doc.value, &mut value)?;
            }
            match last {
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
        .map_err(lookup_error)?
        .is_none()
    {
        put(hub, &rejected, value, None).await?;
    }
    tracing::error!(%rejected,"set aside invalid pending forge record");
    Ok(())
}

async fn drain(
    hub: &dyn Hub,
    docs: &Documents,
    key: &str,
    mut value: Value,
    mut revision: Revision,
    recovering: bool,
) -> Outcome<Revision> {
    if value.is_null() {
        return Ok(revision);
    }
    let ticket = super::recovery::ticket(hub, key)
        .await
        .map_err(lookup_error)?;
    while !value.is_null() {
        order::discard_legacy_anchor(&mut value);
        let Ok(pending) = serde_json::from_value::<Pending>(value.clone()) else {
            reject(hub, value).await?;
            revision = put(hub, key, Value::Null, Some(revision)).await?;
            break;
        };
        if pending.record.validate(hub).is_err() {
            // Pre-upgrade pending records can exceed the wire budget.
            // Retain the original for inspection and allow catch-up to run.
            reject(hub, value).await?;
        } else {
            pending.record.finish(hub, docs, recovering).await?;
        }
        value = if let Some((name, at)) = pending.next {
            hub.doc_get_at(&name, at)
                .await
                .map_err(lookup_error)?
                .ok_or(UNAVAILABLE)?
                .value
        } else {
            if let Some(request) = pending.request {
                let name = read_key(&request);
                if hub.doc_get(&name).await.map_err(lookup_error)?.is_none() {
                    put(hub, &name, json!(key), None).await?;
                }
            }
            Value::Null
        };
        revision = put(hub, key, value.clone(), Some(revision)).await?;
    }
    super::recovery::clear(hub, key, ticket).await;
    Ok(revision)
}

// ':' is outside the kit ID alphabet, so a read override cannot
// impersonate a leased request. The same tag follows every batch link.
const UNSKIP: &str = "unskip:";
pub(super) fn unskip_request(id: &str) -> String {
    format!("{UNSKIP}{id}")
}

// A watch starts at the current revision, including a receipt written
// between these reads. The receipt can survive a lost final cursor clear.
pub(super) async fn wait_for_unskip(hub: &dyn Hub, key: &str) -> Outcome<()> {
    use futures::StreamExt;
    if let Some(doc) = hub.doc_get(key).await.map_err(|_| UNAVAILABLE)?
        && let Some(request) = doc.value["request"].as_str()
        && request.starts_with(UNSKIP)
    {
        let mut receipts = hub
            .doc_watch(&read_key(request))
            .await
            .map_err(|_| UNAVAILABLE)?;
        let receipt = receipts
            .next()
            .await
            .ok_or(UNAVAILABLE)?
            .map_err(|_| UNAVAILABLE)?;
        if receipt.value != key {
            return Err(BAD);
        }
    }
    Ok(())
}

pub(super) async fn resume(
    hub: &dyn Hub,
    docs: &Documents,
    key: &str,
) -> Outcome<Option<Revision>> {
    let Some(doc) = hub.doc_get(key).await.map_err(|_| UNAVAILABLE)? else {
        return Ok(None);
    };
    resume_doc(hub, docs, key, doc).await
}

pub(super) async fn resume_doc(
    hub: &dyn Hub,
    docs: &Documents,
    key: &str,
    doc: hgl_ai_kit::Doc,
) -> Outcome<Option<Revision>> {
    // Only the kit's unskip handler may finish this batch. Keep its
    // place in PR order across a restart or a lease takeover. A durable
    // completion receipt means only clearing the last link remains.
    if let Some(request) = doc.value["request"].as_str()
        && request.starts_with(UNSKIP)
    {
        if !recorded(hub, &[key], request).await? {
            return Err(StatusCode::LOCKED);
        }
        let ticket = super::recovery::ticket(hub, key)
            .await
            .map_err(lookup_error)?;
        let revision = put(hub, key, Value::Null, Some(doc.revision)).await?;
        super::recovery::clear(hub, key, ticket).await;
        return Ok(Some(revision));
    }
    drain(hub, docs, key, doc.value, doc.revision, true)
        .await
        .map(Some)
}

pub(super) async fn recorded(hub: &dyn Hub, keys: &[&str], request: &str) -> Outcome<bool> {
    match hub
        .doc_get(&read_key(request))
        .await
        .map_err(lookup_error)?
    {
        Some(doc) if !keys.iter().any(|key| doc.value == *key) => Err(BAD),
        doc => Ok(doc.is_some()),
    }
}

// The kit can replay a completed read after another delivery has taken
// the cursor. Only an unfinished snapshot of this request needs recovery.
pub(super) async fn completed(
    hub: &dyn Hub,
    docs: &Documents,
    key: &str,
    request: &str,
) -> Outcome<bool> {
    completed_in(hub, docs, key, &[key], request).await
}

/// As [`completed`], where the request can be of any pull request in `keys`: its
/// receipt names only the one that it was published for. The caller holds the lock
/// of `key`, whose unfinished snapshot is looked at.
pub(super) async fn completed_in(
    hub: &dyn Hub,
    docs: &Documents,
    key: &str,
    keys: &[&str],
    request: &str,
) -> Outcome<bool> {
    if recorded(hub, keys, request).await? {
        return Ok(true);
    }
    if let Some(doc) = hub.doc_get(key).await.map_err(lookup_error)?
        && doc.value["request"] == request
    {
        drain(hub, docs, key, doc.value, doc.revision, true).await?;
        return recorded(hub, keys, request).await;
    }
    Ok(false)
}

/// As [`completed_in`], of an unskip that the caller is not: only that one, under its
/// lease, may finish the batch. LOCKED: it has yet to.
pub(super) async fn recorded_unskip(
    hub: &dyn Hub,
    key: &str,
    keys: &[&str],
    request: &str,
) -> Outcome<bool> {
    if recorded(hub, keys, request).await? {
        return Ok(true);
    }
    match hub.doc_get(key).await.map_err(lookup_error)? {
        Some(doc) if doc.value["request"] == request => Err(StatusCode::LOCKED),
        _ => Ok(false),
    }
}

pub(super) async fn publish(
    hub: &dyn Hub,
    docs: &Documents,
    repo: &ForgejoForge,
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
    let name = first.repo.clone();
    let key = key(&name, number);
    let revision = resume(hub, docs, &key).await?;
    // Track before the batch commits and stop only after it drains. A
    // crash between leaves an entry that the next startup read clears.
    let open = events.iter().rev().find_map(|event| match event.forge {
        ForgeFact::IssueOpened { .. }
        | ForgeFact::PullRequestOpened
        | ForgeFact::PullRequestSynchronized { .. } => Some(true),
        ForgeFact::IssueClosed { .. }
        | ForgeFact::PullRequestClosed { .. }
        | ForgeFact::PullRequestMerged { .. } => Some(false),
        _ => None,
    });
    let mut batch = Vec::new();
    let mut staged = BTreeMap::new();
    for event in events {
        if unedited(hub, repo, &event, payload).await? {
            continue;
        }
        let terminal = matches!(
            event.forge,
            ForgeFact::PullRequestClosed { .. } | ForgeFact::PullRequestMerged { .. }
        );
        let blocking = event.push_blocking;
        // An explicit read states the item again, but no comment that is
        // published already: it keeps the identity that its webhook gives it.
        let read = read.filter(|_| event.comment.is_none());
        let mut record = draft(hub, repo, event, payload, read).await?;
        if !record
            .prepare(
                hub,
                repo,
                &payload["pull_request"],
                read.is_some(),
                &mut staged,
            )
            .await?
        {
            if terminal {
                // Only delayed pushes and their counts precede a closure.
                // If it was already visible, keep just the push receipts.
                batch.retain(Record::is_push);
                for push in &mut batch {
                    push.historical = true;
                }
            }
            continue;
        }
        if record.is_push() && !record.historical {
            // Every new timeline push exposes a head, even immediately
            // before a close. Stage its count first, never on replay.
            let fact = ForgeFact::ReviewThreads { blocking }
                .into_event(&repo.repo, Some(number), record.about.head.as_deref())
                .map_err(|_| BAD)?;
            let mut threads = draft(hub, repo, fact, payload, read).await?;
            threads
                .prepare(hub, repo, &payload["pull_request"], true, &mut staged)
                .await?;
            batch.push(threads);
        }
        batch.push(record);
    }
    if open == Some(true) {
        track(hub, &name, number).await?;
    }
    let mut next = None;
    for (index, record) in batch.into_iter().enumerate().rev() {
        let value = json!(Pending {
            record,
            next: next.take(),
            request: read.map(str::to_owned)
        });
        if index == 0 {
            super::recovery::mark(hub, &key)
                .await
                .map_err(lookup_error)?;
            let at = put(hub, &key, value.clone(), revision).await?;
            drain(hub, docs, &key, value, at, false).await?;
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
    if open == Some(false) {
        untrack(hub, &name, number).await?;
    }
    Ok(())
}
