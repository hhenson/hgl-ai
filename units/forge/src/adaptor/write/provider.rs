//! The writes on Forgejo: v2's `forgejo/write.rs`, each with the read that finds it again,
//! the two of a dependency, which v2 only reads, and the close with its reason.
use super::asked::{Asked, Op};
use super::{Record, Sent, Stop};
use crate::adaptor::{ForgejoForge, closes::Bounds};
use crate::{
    Error, MAX_JSON, MAX_LIST, PAGE_LIMIT, Result,
    fact::timestamp,
    http::{self, Method, Request},
    not_found, resp,
};
use hgl_ai_kit::{Hub, Time};
use serde_json::{Value, json};
use std::collections::BTreeSet;

pub(super) enum Look {
    /// The write is done. What its result has of its own. `created` and `closed` say here
    /// whether a request under this key did it, whichever that was.
    There(Value),
    /// The new issue is there and was never given these labels: the forge leaves them out
    /// with no error where the account may not set them.
    Unlabelled(u64, Vec<String>),
    /// The reason of a close is on the issue. The close comes next.
    Commented,
    Absent(Plan),
}

/// The one request that makes the write.
pub(super) struct Plan {
    method: Method,
    path: String,
    body: Option<Value>,
    /// The last record in the issue's timeline before it, or 0 where none is recent.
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
    /// The forge took it, and it can still be to come. So it is looked for and never sent
    /// again: both could be done.
    Accepted,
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
    /// Timeline bounds for confirming an earlier close by this key.
    pub close_bounds: Bounds,
    /// When this attempt began: before it sends anything.
    pub begun: Time,
    /// Clock-skew lookback subtracted from `?since=` timestamps.
    pub skew: chrono::Duration,
    pub hub: &'a dyn Hub,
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

fn whole_second(at: Time) -> String {
    at.format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

fn number_of(row: &Value, field: &str) -> Option<u64> {
    row[field].as_u64().filter(|n| *n > 0)
}

/// A timeline's record that this label was added, or taken off.
fn is_label(row: &Value, label: &str, added: bool) -> bool {
    let name = row["label"]["name"].as_str().unwrap_or_default();
    row["type"] == "label" && (row["body"] == "1") == added && name.eq_ignore_ascii_case(label)
}

impl Target<'_> {
    // A little before, whatever the clocks say.
    pub(super) fn before(&self, at: Time) -> Time {
        at - self.skew
    }

    fn since(&self, at: Time) -> String {
        whole_second(self.before(at))
    }

    fn api(&self) -> std::result::Result<String, Stop> {
        self.repo.repo_api(&self.repo.repo).map_err(unread)
    }

    fn mine(&self, row: &Value) -> bool {
        row["user"]["id"] == self.writer
    }

    fn marked(row: &Value, marker: &str) -> bool {
        let last = row["body"]
            .as_str()
            .and_then(|b| b.trim_end().lines().next_back());
        last.is_some_and(|l| l.trim_end() == marker)
    }

    fn with_marker(&self, body: &str) -> String {
        format!("{}\n\n{}\n", body.trim_end(), self.asked.marker())
    }

    /// The row that this key's write made, of rows whose number or ID is in `id`. An old
    /// marker that another key can have had too proves nothing: such a row is refused,
    /// unless the forge named it in its answer to the other key.
    async fn own(
        &self,
        mut rows: Vec<Value>,
        id: &str,
        writer: u64,
    ) -> std::result::Result<Option<Value>, Stop> {
        // Anyone can quote the marker, so check the account as well.
        rows.retain(|row| row["user"]["id"] == writer);
        let marker = self.asked.marker();
        if let Some(row) = rows.iter().find(|row| Self::marked(row, &marker)) {
            return Ok(Some(row.clone()));
        }
        let marker = self.asked.old_marker();
        rows.retain(|row| Self::marked(row, &marker));
        let Some(clash) = self.asked.clash().filter(|_| !rows.is_empty()) else {
            return Ok(rows.into_iter().next());
        };
        // The number of an issue is of one repository, which no document names.
        if id == "id"
            && let Some(made) = self.comment_of(&clash).await?
        {
            rows.retain(|row| row["id"] != made);
        }
        let Some(row) = rows.first() else {
            return Ok(None);
        };
        Err(Stop::Refused(format!(
            "{} {} on the forge ends with the old marker of this key, which is also another \
             key's, and nothing shows whose it is: if it is not this write, ask under a new key",
            if id == "number" { "issue" } else { "comment" },
            row[id]
        )))
    }

    /// The comment that the forge said it made for the key with this document.
    async fn comment_of(&self, document: &str) -> std::result::Result<Option<u64>, Stop> {
        let doc = self.hub.doc_get(document).await;
        let doc = doc.map_err(|_| Stop::Again(super::HUB.into()))?;
        let record = doc.and_then(|doc| serde_json::from_value::<Record>(doc.value).ok());
        let record = record.filter(|r| matches!(r.op.as_str(), "post_comment" | "close_issue"));
        Ok(record.and_then(|record| record.sent?.made))
    }

    pub async fn look(&self, record: &Record) -> std::result::Result<Look, Stop> {
        let sent = record.sent.as_ref();
        match &self.asked.op {
            Op::Issue {
                title,
                body,
                labels,
                first_attempt,
            } => {
                let from = record.at.min(*first_attempt);
                if let Some(row) = self.issue(from, record).await? {
                    let number = number_of(&row, "number");
                    let number =
                        number.ok_or_else(|| unread(resp("issues", "issue without a number")))?;
                    let lacks = self.lacks(number, &row, labels).await?;
                    return Ok(if lacks.is_empty() {
                        Look::There(json!({"number":number,"created":sent.is_some()}))
                    } else {
                        Look::Unlabelled(number, lacks)
                    });
                }
                let ids = self.label_ids(labels).await?;
                let body = json!({"title":title,"body":self.with_marker(body),"labels":ids});
                let path = format!("{}/issues", self.api()?);
                Ok(Look::Absent(Plan::new(Method::Post, path, Some(body))))
            }
            Op::Comment { number, body } => {
                if let Some(row) = self.comment(*number, record).await? {
                    let mut own = json!({"outcome":"posted"});
                    if let Some(at) = row["created_at"].as_str().and_then(timestamp) {
                        own["created_at"] = json!(at);
                    }
                    return Ok(Look::There(own));
                }
                Ok(Look::Absent(self.new_comment(*number, body)?))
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
                // The forge answers a circle with an error that proves nothing.
                if *set && self.waits_back(*number, on).await? {
                    return Err(Stop::Refused(format!(
                        "{}#{} waits on {}#{number} already, and the forge takes no circle",
                        on.0, on.1, self.asked.repo
                    )));
                }
                let method = if *set { Method::Post } else { Method::Delete };
                let path = format!("{}/issues/{number}/dependencies", self.api()?);
                let body = json!({"owner":self.repo.owner,"repo":on.0,"index":on.1});
                let mut plan = Plan::new(method, path, Some(body));
                plan.after = after;
                Ok(Look::Absent(plan))
            }
            Op::Close { number, comment } => self.close(*number, comment, record).await,
        }
    }

    // v2's create_issue: found by its author and its last line.
    async fn issue(&self, from: Time, record: &Record) -> std::result::Result<Option<Value>, Stop> {
        let issues = format!("{}/issues", self.api()?);
        if let Some(made) = record.sent.as_ref().and_then(|s| s.made) {
            let path = format!("{issues}/{made}");
            let row = self.repo.get_opt("issue", &path, MAX_JSON).await;
            return Ok(row
                .map_err(unread)?
                .filter(|row| row["number"] == made && self.mine(row)));
        }
        let path = format!("{issues}?state=all&type=issues&since={}", self.since(from));
        let mut rows = self.repo.list("issues", &path).await.map_err(unread)?;
        rows.retain(|row| row["pull_request"].is_null());
        rows.sort_by_key(|row| row["number"].as_u64());
        self.own(rows, "number", self.writer).await
    }

    /// The labels that the new issue never got. One that it had and lost since has its
    /// record of this account in the timeline.
    async fn lacks(
        &self,
        number: u64,
        row: &Value,
        labels: &[String],
    ) -> std::result::Result<Vec<String>, Stop> {
        let there = row["labels"].as_array();
        let there = there.ok_or_else(|| unread(resp("issue", "no labels")))?;
        let absent = |label: &&String| !there.iter().any(|l| l["name"] == **label);
        let mut lacks = labels.iter().filter(absent).cloned().collect::<Vec<_>>();
        if !lacks.is_empty() {
            let rows = self.timeline(number).await?;
            let given = |label: &String| {
                let own = |row: &Value| self.mine(row) && is_label(row, label, true);
                rows.iter().any(own)
            };
            lacks.retain(|label| !given(label));
        }
        Ok(lacks)
    }

    async fn comment(
        &self,
        number: u64,
        record: &Record,
    ) -> std::result::Result<Option<Value>, Stop> {
        let issues = format!("{}/issues", self.api()?);
        let sent = record.sent.as_ref();
        let writer = sent.and_then(|sent| sent.writer).unwrap_or(self.writer);
        let legacy_close = self.legacy_close(sent);
        if let Some(made) = sent.and_then(|sent| sent.made) {
            let path = format!("{issues}/comments/{made}");
            let row = self.repo.get_opt("issue comment", &path, MAX_JSON).await;
            let row = row.map_err(unread)?;
            return Ok(row
                .filter(|row| row["id"] == made && (legacy_close || row["user"]["id"] == writer)));
        }
        let path = format!("{issues}/{number}/comments?since={}", self.since(record.at));
        // With no such issue the write itself is declined.
        let rows = self.repo.list_opt("issue comments", &path).await;
        let rows = rows.map_err(unread)?.unwrap_or_default();
        if legacy_close {
            let marker = self.asked.marker();
            let old_marker = self.asked.old_marker();
            let mut other = rows.iter().filter(|row| row["user"]["id"] != writer);
            let mut old = other.clone().filter(|row| Self::marked(row, &old_marker));
            let clashing_comment = match self.asked.clash() {
                Some(clash) if old.clone().next().is_some() => self.comment_of(&clash).await?,
                _ => None,
            };
            if other.any(|row| Self::marked(row, &marker))
                || old.any(|row| !clashing_comment.is_some_and(|id| row["id"] == id))
            {
                return Err(Stop::Refused(
                    "the close reason may already be on the forge, and its writer was not saved"
                        .into(),
                ));
            }
        }
        self.own(rows, "id", writer).await
    }

    fn legacy_close(&self, sent: Option<&Sent>) -> bool {
        matches!(self.asked.op, Op::Close { .. }) && sent.is_some_and(|sent| sent.writer.is_none())
    }

    fn new_comment(&self, number: u64, body: &str) -> std::result::Result<Plan, Stop> {
        let path = format!("{}/issues/{number}/comments", self.api()?);
        let body = json!({"body":self.with_marker(body)});
        Ok(Plan::new(Method::Post, path, Some(body)))
    }

    /// First the comment, then the close.
    async fn close(
        &self,
        number: u64,
        comment: &str,
        record: &Record,
    ) -> std::result::Result<Look, Stop> {
        let issue = format!("{}/issues/{number}", self.api()?);
        let row = self.repo.get_opt("issue", &issue, MAX_JSON).await;
        let row = row.map_err(unread)?.ok_or_else(|| self.no_issue(number))?;
        let state = row["state"].as_str().filter(|_| row["number"] == number);
        let closed = match state {
            Some("open") => false,
            Some("closed") => true,
            _ => return Err(unread(resp("issue", "no state"))),
        };
        if !row["pull_request"].is_null() {
            return Err(Stop::Refused(format!(
                "{} is a pull request, and only an issue is closed here",
                self.asked.lane()
            )));
        }
        let sent = record.sent.as_ref();
        let there = |now: bool| Ok(Look::There(json!({"closed":now})));
        if !record.commented {
            if closed && sent.is_none() {
                return there(false);
            }
            if self.comment(number, record).await?.is_some() {
                return Ok(Look::Commented);
            }
            // Somebody closed it while the comment was looked for.
            if closed {
                return there(false);
            }
            return Ok(Look::Absent(self.new_comment(number, comment)?));
        }
        let (after, made) = self.recorded(number, sent).await?;
        // Somebody may have opened it again since: then it is not closed again.
        if closed || made {
            return there(made);
        }
        let mut plan = Plan::new(Method::Patch, issue, Some(json!({"state":"closed"})));
        plan.after = after;
        Ok(Look::Absent(plan))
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
            let id =
                number_of(one, "id").ok_or_else(|| unread(resp("issue", "label without id")))?;
            // The forge takes what stands in the path as a name first, and then as an ID.
            let named = |(name, own): &(String, u64)| *own != id && *name == id.to_string();
            if self.labels().await?.iter().any(named) {
                return Err(Stop::Refused(format!(
                    "{} has a label named {id}, which the forge would take off in the place of {label}",
                    self.asked.repo
                )));
            }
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
        let repo = &self.asked.repo;
        let known = self.depends((repo, *number), (&on.0, on.1)).await?;
        known.ok_or_else(|| {
            Stop::Refused(format!(
                "{repo} has no issue #{number}, or its dependencies are turned off"
            ))
        })
    }

    /// Whether the other issue is known to wait on this one. Its repository can have
    /// dependencies turned off, and the forge takes this wait all the same. Whether the
    /// other issue is there the forge says to the write.
    async fn waits_back(&self, number: u64, on: &(String, u64)) -> std::result::Result<bool, Stop> {
        let known = self.depends((&on.0, on.1), (&self.asked.repo, number));
        Ok(known.await?.unwrap_or(false))
    }

    /// None: the forge has no such list.
    async fn depends(
        &self,
        issue: (&str, u64),
        on: (&str, u64),
    ) -> std::result::Result<Option<bool>, Stop> {
        let Some(rows) = self.dependencies(issue).await.map_err(unread)? else {
            return Ok(None);
        };
        let full = self.repo.full(on.0);
        for row in &rows {
            let name = row["repository"]["full_name"].as_str();
            let name = name.ok_or_else(|| unread(resp("issue dependencies", "no repository")))?;
            if row["number"] == on.1 && name.eq_ignore_ascii_case(&full) {
                return Ok(Some(true));
            }
        }
        Ok(Some(false))
    }

    // v2's intake_dependencies. The forge gives no count and no link here: the list ends
    // with an empty page. None: there is no such issue, or its repository has dependencies
    // turned off. It can be in a repository that is not this adaptor's: the request's schema
    // holds its name.
    async fn dependencies(&self, (repo, number): (&str, u64)) -> Result<Option<Vec<Value>>> {
        const WHAT: &str = "issue dependencies";
        let api = format!("repos/{}", self.repo.full(repo));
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

    async fn timeline(&self, number: u64) -> std::result::Result<Vec<Value>, Stop> {
        let issue = format!("{}/issues/{number}", self.api()?);
        self.repo.timeline(&issue).await.map_err(unread)
    }

    /// The last record in the issue's timeline, and whether the account that sent the
    /// write made the change.
    ///
    /// Only the records from a little before the write on are read: the whole timeline has no
    /// greatest size, and one too large for an answer would hold the write back for good.
    /// With none in that time the last is 0. That is enough: once the write is sent, the
    /// time that is read begins no earlier, so no older record is taken for it.
    ///
    /// A write can be looked for long after it was sent. Where the records since are too
    /// large for one answer, they are read in spans of time, each in an answer of its own.
    /// The last span has no end, so the forge's clock can be ahead.
    async fn recorded(
        &self,
        number: u64,
        sent: Option<&Sent>,
    ) -> std::result::Result<(u64, bool), Stop> {
        let issue = format!("{}/issues/{number}", self.api()?);
        let mut from = self.before(sent.map_or(self.begun, |sent| sent.at));
        let writer = sent.and_then(|sent| sent.writer).unwrap_or(self.writer);
        let legacy_close = self.legacy_close(sent);
        // In seconds. None: up to the end.
        let mut span: Option<i64> = None;
        let mut last = 0;
        loop {
            let to = span.map(|s| from + chrono::Duration::seconds(s));
            let to = to.filter(|to| *to < self.begun);
            let (first, end) = (whole_second(from), to.map(whole_second));
            let rows = self.repo.timeline_between(&issue, &first, end.as_deref());
            let rows = match rows.await {
                Ok(rows) => rows,
                Err(Error::ResponseTooLarge) => {
                    let half = (to.unwrap_or(self.begun) - from).num_seconds() / 2;
                    if half < 1 {
                        return Err(unread(Error::ResponseTooLarge));
                    }
                    span = Some(half);
                    continue;
                }
                Err(error) => return Err(unread(error)),
            };
            for row in &rows {
                let Some(id) = row["id"].as_u64() else {
                    continue;
                };
                last = last.max(id);
                let later = sent.is_some_and(|sent| id > sent.after);
                if later && self.is_change(row) && self.close_bounds.contains(row) {
                    if row["user"]["id"] == writer
                        || legacy_close && sent.is_some_and(|s| s.answered)
                    {
                        return Ok((last, true));
                    }
                    if legacy_close {
                        return Err(Stop::Refused(
                            "the issue may have been closed by this key, and its writer was not saved"
                                .into(),
                        ));
                    }
                }
            }
            let Some(to) = to else {
                return Ok((last, false));
            };
            // The next one begins with the second that this one ended with.
            from = to;
            span = span.map(|s| s.saturating_mul(2));
        }
    }

    fn is_change(&self, row: &Value) -> bool {
        match &self.asked.op {
            Op::Label { label, add, .. } => is_label(row, label, *add),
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
            Op::Close { .. } => row["type"] == "close",
            _ => false,
        }
    }

    /// An error: nothing was written.
    pub async fn send(
        &self,
        plan: &Plan,
        end: hgl_ai_kit::Time,
    ) -> std::result::Result<Sending, Stop> {
        let url = self.repo.url(&plan.path);
        let authorization = self.repo.read_authorization();
        let body = plan.body.as_ref();
        let write = Request::write(plan.method, &url, body, Some(&authorization), MAX_JSON);
        if self.hub.clock().now() >= end {
            return Err(Stop::Refused(format!(
                "write not confirmed in time. {}",
                super::AGAIN
            )));
        }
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
            202 => Ok(Sending::Accepted),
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
            status if http::unwritten(status) => {
                let mut why = format!("the forge refused the write (HTTP {status})");
                if matches!(self.asked.op, Op::Close { .. }) && plan.method == Method::Patch {
                    let waits = match status {
                        412 => ", since it waits on an open one",
                        _ => "",
                    };
                    why = format!(
                        "the reason is on {}, and the forge refused to close it{waits} (HTTP {status}). \
                         The same key goes on from there",
                        self.asked.lane()
                    );
                }
                Err(Stop::Refused(why))
            }
            _ => Ok(Sending::Lost),
        }
    }

    /// The number of what the forge made, by its answer.
    pub fn made(&self, plan: &Plan, answer: &Value) -> Option<u64> {
        match self.asked.op {
            Op::Issue { .. } => number_of(answer, "number"),
            Op::Comment { .. } => number_of(answer, "id"),
            Op::Close { .. } if plan.method == Method::Post => number_of(answer, "id"),
            _ => None,
        }
    }
}
