//! The writes on Forgejo: v2's `forgejo/write.rs`, each with the read that finds it again,
//! and the two of a dependency, which v2 only reads.
use super::asked::{Asked, Op};
use super::{Record, Sent, Stop};
use crate::adaptor::ForgejoForge;
use crate::{
    Error, MAX_JSON, MAX_LIST, PAGE_LIMIT, Result,
    fact::timestamp,
    http::{self, Method, Request},
    not_found, resp,
};
use hgl_ai_kit::Time;
use serde_json::{Value, json};
use std::collections::BTreeSet;

pub(super) enum Look {
    /// The write is done. What its result has of its own.
    There(Value),
    Absent(Plan),
}

/// The one request that makes the write.
pub(super) struct Plan {
    method: Method,
    path: String,
    body: Option<Value>,
    /// The last record in the issue's timeline before it.
    pub after: u64,
    /// The label that is renamed.
    pub label: Option<u64>,
}

impl Plan {
    fn new(method: Method, path: String, body: Option<Value>) -> Self {
        Self {
            method,
            path,
            body,
            after: 0,
            label: None,
        }
    }
}

pub(super) enum Sending {
    /// The forge took it. Its answer, or null.
    Made(Value),
    /// A comment that this account may not make.
    Declined,
    /// No answer, or one that can follow a write.
    Lost,
}

pub(super) struct Target<'a> {
    pub repo: &'a ForgejoForge,
    pub asked: &'a Asked,
    /// The account of the adaptor's token.
    pub writer: u64,
}

fn unread(error: Error) -> Stop {
    let why = format!("the forge could not be read: {error}");
    match error {
        Error::Auth(_) | Error::Invalid(_) | Error::Unsupported(_) => Stop::Refused(why),
        _ => Stop::Again(why),
    }
}

/// The account that the token is of.
pub(super) async fn writer(repo: &ForgejoForge) -> std::result::Result<u64, Stop> {
    let user = repo.get("forge writer", "user", MAX_JSON).await;
    let user = user.map_err(unread)?;
    user["id"]
        .as_u64()
        .filter(|id| *id > 0)
        .ok_or_else(|| unread(resp("forge writer", "no id")))
}

// A little before, whatever the clocks say.
fn since(at: Time) -> String {
    let at = at - chrono::Duration::minutes(10);
    at.format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

fn number_of(row: &Value, field: &str) -> Option<u64> {
    row[field].as_u64().filter(|n| *n > 0)
}

impl Target<'_> {
    fn api(&self) -> std::result::Result<String, Stop> {
        self.repo.repo_api(&self.repo.repo).map_err(unread)
    }

    fn mine(&self, row: &Value) -> bool {
        row["user"]["id"] == self.writer
    }

    /// The marker is the last line: anyone can quote it, and only this account writes it.
    fn marked(&self, row: &Value) -> bool {
        let last = row["body"]
            .as_str()
            .and_then(|b| b.trim_end().lines().next_back());
        self.mine(row) && last.is_some_and(|l| l.trim_end() == self.asked.marker())
    }

    fn with_marker(&self, body: &str) -> String {
        format!("{}\n\n{}\n", body.trim_end(), self.asked.marker())
    }

    pub async fn look(&self, record: &Record, wrote: bool) -> std::result::Result<Look, Stop> {
        let sent = record.sent.as_ref();
        match &self.asked.op {
            Op::Issue {
                title,
                body,
                labels,
                first_attempt,
            } => {
                let from = record.at.min(*first_attempt);
                if let Some(number) = self.issue(from, sent).await? {
                    return Ok(Look::There(json!({"number":number,"created":wrote})));
                }
                let ids = self.label_ids(labels).await?;
                let body = json!({"title":title,"body":self.with_marker(body),"labels":ids});
                let path = format!("{}/issues", self.api()?);
                Ok(Look::Absent(Plan::new(Method::Post, path, Some(body))))
            }
            Op::Comment { number, body } => {
                if let Some(row) = self.comment(*number, record.at, sent).await? {
                    let mut own = json!({"outcome":"posted"});
                    if let Some(at) = row["created_at"].as_str().and_then(timestamp) {
                        own["created_at"] = json!(at);
                    }
                    return Ok(Look::There(own));
                }
                let path = format!("{}/issues/{number}/comments", self.api()?);
                let body = json!({"body":self.with_marker(body)});
                Ok(Look::Absent(Plan::new(Method::Post, path, Some(body))))
            }
            Op::Label { number, label, add } => self.label(*number, label, *add, sent).await,
            Op::Rename { from, to } => self.rename(from, to, sent).await,
            Op::Wait { number, on, set } => {
                let present = self.waits().await?;
                let there = || Ok(Look::There(json!({"present":present})));
                if present == *set {
                    return there();
                }
                let (after, made) = self.recorded(*number, sent).await?;
                if made {
                    return there();
                }
                let method = if *set { Method::Post } else { Method::Delete };
                let path = format!("{}/issues/{number}/dependencies", self.api()?);
                let body = json!({"owner":self.repo.owner,"repo":on.0,"index":on.1});
                let mut plan = Plan::new(method, path, Some(body));
                plan.after = after;
                Ok(Look::Absent(plan))
            }
        }
    }

    // v2's create_issue: found by its author and its last line.
    async fn issue(
        &self,
        from: Time,
        sent: Option<&Sent>,
    ) -> std::result::Result<Option<u64>, Stop> {
        let issues = format!("{}/issues", self.api()?);
        if let Some(made) = sent.and_then(|s| s.made) {
            let path = format!("{issues}/{made}");
            let row = self.repo.get_opt("issue", &path, MAX_JSON).await;
            return Ok(row
                .map_err(unread)?
                .filter(|row| row["number"] == made && self.mine(row))
                .map(|_| made));
        }
        let path = format!("{issues}?state=all&type=issues&since={}", since(from));
        let rows = self.repo.list("issues", &path).await.map_err(unread)?;
        let own = |row: &&Value| row["pull_request"].is_null() && self.marked(row);
        let Some(row) = rows
            .iter()
            .filter(own)
            .min_by_key(|row| row["number"].as_u64())
        else {
            return Ok(None);
        };
        let number = number_of(row, "number");
        number
            .map(Some)
            .ok_or_else(|| unread(resp("issues", "issue without a number")))
    }

    async fn comment(
        &self,
        number: u64,
        from: Time,
        sent: Option<&Sent>,
    ) -> std::result::Result<Option<Value>, Stop> {
        let issues = format!("{}/issues", self.api()?);
        if let Some(made) = sent.and_then(|s| s.made) {
            let path = format!("{issues}/comments/{made}");
            let row = self.repo.get_opt("issue comment", &path, MAX_JSON).await;
            let row = row.map_err(unread)?;
            return Ok(row.filter(|row| row["id"] == made && self.mine(row)));
        }
        let path = format!("{issues}/{number}/comments?since={}", since(from));
        // With no such issue the write itself is declined.
        let rows = self.repo.list_opt("issue comments", &path).await;
        let rows = rows.map_err(unread)?.unwrap_or_default();
        Ok(rows.into_iter().find(|row| self.marked(row)))
    }

    async fn label(
        &self,
        number: u64,
        label: &str,
        add: bool,
        sent: Option<&Sent>,
    ) -> std::result::Result<Look, Stop> {
        let issue = format!("{}/issues/{number}", self.api()?);
        let row = self.repo.get_opt("issue", &issue, MAX_JSON).await;
        let row = row.map_err(unread)?.ok_or_else(|| self.no_issue(number))?;
        let labels = row["labels"].as_array().filter(|_| row["number"] == number);
        let labels = labels.ok_or_else(|| unread(resp("issue", "no labels")))?;
        let named = |l: &&Value| {
            let name = l["name"].as_str().unwrap_or_default();
            name == label || (!add && name.eq_ignore_ascii_case(label))
        };
        let there = labels.iter().filter(named).collect::<Vec<_>>();
        if there.is_empty() != add {
            return Ok(Look::There(json!({})));
        }
        // Somebody may have changed it back since: then it is not made again.
        let (after, made) = self.recorded(number, sent).await?;
        if made {
            return Ok(Look::There(json!({})));
        }
        let mut plan = if add {
            let ids = self.label_ids(&[label.to_owned()]).await?;
            let body = json!({"labels":ids});
            Plan::new(Method::Post, format!("{issue}/labels"), Some(body))
        } else {
            let [one] = there[..] else {
                return Err(Stop::Refused(format!(
                    "{} has more than one label {label}, ignoring case",
                    self.asked.lane()
                )));
            };
            // By ID: a label named like a number is never taken for another one's ID.
            let id =
                number_of(one, "id").ok_or_else(|| unread(resp("issue", "label without id")))?;
            Plan::new(Method::Delete, format!("{issue}/labels/{id}"), None)
        };
        plan.after = after;
        Ok(Look::Absent(plan))
    }

    async fn rename(
        &self,
        from: &str,
        to: &str,
        sent: Option<&Sent>,
    ) -> std::result::Result<Look, Stop> {
        let refused = |why: String| Err(Stop::Refused(why));
        let known = self.labels().await?;
        if let Some(own) = sent.and_then(|s| s.label) {
            match known.iter().find(|(_, id)| *id == own) {
                Some((name, _)) if name == to => return Ok(Look::There(json!({}))),
                Some((name, _)) if name.eq_ignore_ascii_case(from) => (),
                _ => {
                    return refused(format!(
                        "the label {from} was changed by somebody else since"
                    ));
                }
            }
        }
        // As v2: two that differ only in case are ambiguous, and not guessed at.
        let mut found = known.iter().filter(|(n, _)| n.eq_ignore_ascii_case(from));
        let Some((name, id)) = found.next() else {
            return refused(format!("{} has no label {from}", self.asked.repo));
        };
        if found.next().is_some() {
            return refused(format!(
                "{} has more than one label {from}, ignoring case",
                self.asked.repo
            ));
        }
        if name == to {
            return Ok(Look::There(json!({})));
        }
        if known
            .iter()
            .any(|(n, i)| n.eq_ignore_ascii_case(to) && i != id)
        {
            return refused(format!("{} has a label {to} already", self.asked.repo));
        }
        let path = format!("{}/labels/{id}", self.api()?);
        let mut plan = Plan::new(Method::Patch, path, Some(json!({"name":to})));
        plan.label = Some(*id);
        Ok(Look::Absent(plan))
    }

    fn no_issue(&self, number: u64) -> Stop {
        Stop::Refused(format!("{} has no issue #{number}", self.asked.repo))
    }

    /// Every label of the repository, name and ID.
    async fn labels(&self) -> std::result::Result<Vec<(String, u64)>, Stop> {
        let path = format!("{}/labels", self.api()?);
        let rows = self.repo.list("labels", &path).await.map_err(unread)?;
        let mut out: Vec<(String, u64)> = Vec::with_capacity(rows.len());
        for row in &rows {
            let (Some(name), Some(id)) = (row["name"].as_str(), number_of(row, "id")) else {
                return Err(unread(resp("labels", "label without a name or id")));
            };
            if out.iter().any(|(n, _)| n == name) {
                return Err(Stop::Refused(format!(
                    "{} has two labels with one name",
                    self.asked.repo
                )));
            }
            out.push((name.to_owned(), id));
        }
        Ok(out)
    }

    // The forge skips a name that is not defined with no error, so none is sent.
    async fn label_ids(&self, names: &[String]) -> std::result::Result<BTreeSet<u64>, Stop> {
        if names.is_empty() {
            return Ok(BTreeSet::new());
        }
        let known = self.labels().await?;
        let id = |name: &String| {
            let own = known.iter().find(|(n, _)| n == name);
            own.map(|(_, id)| *id)
                .ok_or_else(|| Stop::Refused(format!("{} has no label {name}", self.asked.repo)))
        };
        names.iter().map(id).collect()
    }

    /// Whether the forge shows the wait that is asked about.
    pub async fn waits(&self) -> std::result::Result<bool, Stop> {
        let Op::Wait { number, on, .. } = &self.asked.op else {
            return Ok(false);
        };
        let rows = self.dependencies(*number).await.map_err(unread)?;
        let rows = rows.ok_or_else(|| self.no_issue(*number))?;
        let full = self.repo.full(&on.0);
        for row in &rows {
            let name = row["repository"]["full_name"].as_str();
            let name = name.ok_or_else(|| unread(resp("issue dependencies", "no repository")))?;
            if row["number"] == on.1 && name.eq_ignore_ascii_case(&full) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    // v2's intake_dependencies. The forge gives no count and no link here: the list ends
    // with an empty page. None: there is no such issue.
    async fn dependencies(&self, number: u64) -> Result<Option<Vec<Value>>> {
        const WHAT: &str = "issue dependencies";
        let api = self.repo.repo_api(&self.repo.repo)?;
        let mut rows = Vec::new();
        let mut seen = BTreeSet::new();
        let mut bytes = 0;
        for page in 1..=http::MAX_PAGES {
            let path = format!("{api}/issues/{number}/dependencies?limit={PAGE_LIMIT}&page={page}");
            let url = self.repo.url(&path);
            let Some(reply) = self.repo.fetch(&url, http::JSON, MAX_JSON, WHAT).await? else {
                return if page == 1 {
                    Ok(None)
                } else {
                    Err(not_found(WHAT))
                };
            };
            bytes += reply.body.len();
            if bytes > MAX_LIST {
                return Err(Error::ResponseTooLarge);
            }
            let batch: Option<Vec<Value>> =
                serde_json::from_str(&reply.body).map_err(|_| resp(WHAT, "invalid list"))?;
            let batch = batch.unwrap_or_default();
            if batch.is_empty() {
                return Ok(Some(rows));
            }
            for row in batch {
                let id = row["id"].as_u64().ok_or_else(|| resp(WHAT, "missing id"))?;
                if !seen.insert(id) {
                    return Err(Error::ListingChanged(WHAT.into()));
                }
                rows.push(row);
            }
        }
        Err(Error::PageLimit(WHAT.into()))
    }

    /// The last record in the issue's timeline, and whether it has this account's own of
    /// the change since the write was sent.
    async fn recorded(
        &self,
        number: u64,
        sent: Option<&Sent>,
    ) -> std::result::Result<(u64, bool), Stop> {
        let path = format!("{}/issues/{number}/timeline", self.api()?);
        let rows = self.repo.list("issue timeline", &path).await;
        let rows = rows.map_err(unread)?;
        let last = rows.iter().filter_map(|row| row["id"].as_u64()).max();
        let made = sent.is_some_and(|sent| {
            let later = |row: &&Value| row["id"].as_u64().is_some_and(|id| id > sent.after);
            let mut later = rows.iter().filter(later);
            later.any(|row| self.mine(row) && self.is_change(row))
        });
        Ok((last.unwrap_or(0), made))
    }

    fn is_change(&self, row: &Value) -> bool {
        match &self.asked.op {
            Op::Label { label, add, .. } => {
                let name = row["label"]["name"].as_str().unwrap_or_default();
                row["type"] == "label"
                    && (row["body"] == "1") == *add
                    && name.eq_ignore_ascii_case(label)
            }
            Op::Wait { on, set, .. } => {
                let kind = if *set {
                    "add_dependency"
                } else {
                    "remove_dependency"
                };
                let other = &row["dependent_issue"];
                let name = other["repository"]["full_name"]
                    .as_str()
                    .unwrap_or_default();
                row["type"] == kind
                    && other["number"] == on.1
                    && name.eq_ignore_ascii_case(&self.repo.full(&on.0))
            }
            _ => false,
        }
    }

    /// An error: nothing was written.
    pub async fn send(&self, plan: &Plan) -> std::result::Result<Sending, Stop> {
        let url = self.repo.url(&plan.path);
        let authorization = self.repo.read_authorization();
        let body = plan.body.as_ref();
        let write = Request::write(plan.method, &url, body, Some(&authorization), MAX_JSON);
        // Only a 201 has a body that is read. The rest is read back.
        let reply = match self.repo.transport.send_create(write).await {
            Ok(reply) => reply,
            Err(Error::NotSent) => {
                return Err(Stop::Again("the forge could not be reached".into()));
            }
            Err(_) => return Ok(Sending::Lost),
        };
        let comment = matches!(self.asked.op, Op::Comment { .. });
        match reply.status {
            200..=299 => Ok(Sending::Made(
                serde_json::from_str(&reply.body).unwrap_or_default(),
            )),
            // v2: no right to comment, the item is gone, or the conversation is locked.
            401 | 403 | 404 | 423 if comment => {
                tracing::warn!(on=%self.asked.lane(), status=reply.status, "the forge declined a comment");
                Ok(Sending::Declined)
            }
            status @ (421 | 425 | 429) => Err(Stop::Again(format!(
                "the forge put the write off (HTTP {status})"
            ))),
            // As for a new pull request: these alone are proof that nothing was written.
            status @ (400..=407
            | 409..=415
            | 417
            | 422..=424
            | 426
            | 428
            | 431
            | 451
            | 501
            | 505) => Err(Stop::Refused(format!(
                "the forge refused the write (HTTP {status})"
            ))),
            _ => Ok(Sending::Lost),
        }
    }

    /// The number of what the forge made, by its answer.
    pub fn made(&self, answer: &Value) -> Option<u64> {
        match self.asked.op {
            Op::Issue { .. } => number_of(answer, "number"),
            Op::Comment { .. } => number_of(answer, "id"),
            _ => None,
        }
    }

    /// The labels that a new issue did not get: the forge leaves them out with no error
    /// where the account may not set them.
    pub fn lacks(&self, answer: &Value) -> Vec<String> {
        let (Op::Issue { labels, .. }, Some(there)) = (&self.asked.op, answer["labels"].as_array())
        else {
            return Vec::new();
        };
        let absent = |label: &&String| !there.iter().any(|l| l["name"] == **label);
        labels.iter().filter(absent).cloned().collect()
    }
}
