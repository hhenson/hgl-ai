use hgl_ai_kit::hub::is_repo;
use http::{Reply, Request, Transport};
use serde_json::Value;
use std::{collections::BTreeSet, sync::Arc};
pub mod adaptor;
pub mod command;
mod comparison;
mod fact;
pub mod http;
mod merge_event;
mod private_text;
pub mod program;
/// Git's hook on the forge's host. It holds processes and files by calls that Linux alone has.
#[cfg(target_os = "linux")]
pub mod receiver;
mod schema;
mod text;
pub mod way;

type Result<T> = std::result::Result<T, Error>;
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Auth(String),
    #[error("rate limited: {0}")]
    RateLimited(String),
    /// The request failed before transmission.
    #[error("forge request was not sent")]
    NotSent,
    #[error("{what}: {msg}")]
    Response { what: String, msg: String },
    #[error("{0} changed during pagination")]
    ListingChanged(String),
    #[error("{0} exceeded the page limit")]
    PageLimit(String),
    #[error("incomplete comparison: {0}")]
    IncompleteComparison(String),
    #[error("response too large")]
    ResponseTooLarge,
    #[error("unsupported: {0}")]
    Unsupported(String),
    #[error("{0}")]
    Io(#[from] std::io::Error),
}

fn invalid(msg: impl Into<String>) -> Error {
    Error::Invalid(msg.into())
}

const PAGE_LIMIT: usize = 50;
/// Where a Forgejo with the usual settings would cut a list: its page without a `limit`,
/// and its largest one.
const FORGE_PAGES: [usize; 2] = [30, PAGE_LIMIT];
const TIMELINE: &str = "issue timeline";
const MAX_JSON: usize = 8 << 20;
const MAX_LIST: usize = 64 << 20;

fn resp(what: &str, msg: &str) -> Error {
    Error::Response {
        what: what.into(),
        msg: msg.into(),
    }
}

fn not_found(what: &str) -> Error {
    resp(what, "HTTP 404 not found")
}

/// A read's status: `Ok(true)` for 200, `Ok(false)` for 404, an error for any other.
fn read_status(what: &str, reply: &Reply) -> Result<bool> {
    match reply.status {
        200 => Ok(true),
        404 => Ok(false),
        401 | 403 => Err(Error::Auth(format!(
            "the forge refused the read credential for {what} (HTTP {})",
            reply.status
        ))),
        429 => Err(Error::RateLimited(format!("forge {what}"))),
        status => Err(resp(what, &format!("HTTP {status}"))),
    }
}

fn sha_at<'a>(v: &'a Value, pointer: &str) -> Option<&'a str> {
    v.pointer(pointer)
        .and_then(Value::as_str)
        .filter(|s| fact::exact_commit(s))
}

/// Where Forgejo keeps a pull request's head.
fn pull_ref(number: u64) -> String {
    format!("refs/pull/{number}/head")
}

/// Distinguishes per-page and total byte-budget refusals in [`ForgejoForge::list_bounded`].
enum ListError {
    Other(Error),
    PageTooLarge,
    ListTooLarge(usize),
}

impl From<Error> for ListError {
    fn from(err: Error) -> Self {
        Self::Other(err)
    }
}

#[derive(Clone)]
struct ForgejoForge {
    owner: String,
    repo: String,
    api_base: String,
    transport: Arc<dyn Transport>,
    token: String,
}

impl ForgejoForge {
    fn full(&self, repo: &str) -> String {
        format!("{}/{repo}", self.owner)
    }

    /// `repos/OWNER/REPO` for `repo` under the resolved owner, validated.
    fn repo_api(&self, repo: &str) -> Result<String> {
        if !is_repo(repo) || repo != self.repo {
            return Err(invalid("invalid repository name"));
        }
        Ok(format!("repos/{}", self.full(repo)))
    }

    fn url(&self, relative: &str) -> String {
        format!("{}/{}", self.api_base, relative.trim_start_matches('/'))
    }

    /// The `Authorization` header's value for a read.
    fn read_authorization(&self) -> String {
        format!("token {}", self.token)
    }

    /// One authenticated read. `Ok(None)` is HTTP 404; any status but 200 and 404 is an
    /// error (a partial 206 included). Errors carry no reply body.
    async fn fetch(
        &self,
        url: &str,
        accept: &str,
        max: usize,
        what: &str,
    ) -> Result<Option<Reply>> {
        let authorization = self.read_authorization();
        let reply = self
            .transport
            .send(Request::get(url, accept, Some(&authorization), max))
            .await?;
        Ok(read_status(what, &reply)?.then_some(reply))
    }

    async fn get_opt(&self, what: &str, relative: &str, max: usize) -> Result<Option<Value>> {
        match self
            .fetch(&self.url(relative), http::JSON, max, what)
            .await?
        {
            None => Ok(None),
            Some(reply) => serde_json::from_str(&reply.body)
                .map(Some)
                .map_err(|_| resp(what, "invalid JSON")),
        }
    }

    /// As [`Self::get`]; `Ok(None)` when the forge has the record and no body
    /// for it (HTTP 204).
    async fn get_unless_empty(
        &self,
        what: &str,
        relative: &str,
        max: usize,
    ) -> Result<Option<Value>> {
        let url = self.url(relative);
        let authorization = self.read_authorization();
        let reply = self
            .transport
            .send(Request::get(&url, http::JSON, Some(&authorization), max))
            .await?;
        if reply.status == 204 {
            return Ok(None);
        }
        if !read_status(what, &reply)? {
            return Err(not_found(what));
        }
        serde_json::from_str(&reply.body)
            .map(Some)
            .map_err(|_| resp(what, "invalid JSON"))
    }

    async fn get(&self, what: &str, relative: &str, max: usize) -> Result<Value> {
        self.get_opt(what, relative, max)
            .await?
            .ok_or_else(|| not_found(what))
    }

    async fn list(&self, what: &str, relative: &str) -> Result<Vec<Value>> {
        self.list_opt(what, relative)
            .await?
            .ok_or_else(|| not_found(what))
    }

    /// As [`Self::list`]; `Ok(None)` when the first page is HTTP 404. Not for a timeline,
    /// whose count is of the page alone: [`Self::timeline_opt`] reads that.
    async fn list_opt(&self, what: &str, relative: &str) -> Result<Option<Vec<Value>>> {
        self.list_bounded(what, relative, http::MAX_PAGES, MAX_JSON, MAX_LIST)
            .await
            .map_err(|err| match err {
                ListError::PageTooLarge | ListError::ListTooLarge(_) => Error::ResponseTooLarge,
                ListError::Other(err) => err,
            })
    }

    async fn list_bounded(
        &self,
        what: &str,
        relative: &str,
        max_pages: usize,
        max_page_bytes: usize,
        max_bytes: usize,
    ) -> std::result::Result<Option<Vec<Value>>, ListError> {
        let path = relative.split('?').next().unwrap_or_default();
        if path.trim_end_matches('/').ends_with("/timeline") {
            return Err(invalid("a timeline cannot be read as a counted list").into());
        }
        let sep = if relative.contains('?') { '&' } else { '?' };
        let first = self.url(&format!("{relative}{sep}limit={PAGE_LIMIT}"));
        let authorization = self.read_authorization();
        let mut items = Vec::new();
        let mut ids = BTreeSet::new();
        let mut total: Option<usize> = None;
        // Forgejo builds Link URLs from the public web base, which can
        // differ from this private API endpoint. Never follow those URLs.
        let mut bytes = 0usize;
        for page_number in 1..=max_pages {
            let url = if page_number == 1 {
                first.clone()
            } else {
                format!("{first}&page={page_number}")
            };
            let reply = self
                .transport
                .send(Request::get(
                    &url,
                    http::JSON,
                    Some(&authorization),
                    max_page_bytes,
                ))
                .await
                .map_err(|err| match err {
                    Error::ResponseTooLarge => ListError::PageTooLarge,
                    other => ListError::Other(other),
                })?;
            if !read_status(what, &reply)? {
                if page_number != 1 {
                    return Err(Error::ListingChanged(what.into()).into());
                }
                return Ok(None);
            }
            bytes = bytes.saturating_add(reply.body.len());
            if bytes > max_bytes {
                return Err(ListError::ListTooLarge(bytes));
            }
            let count = reply
                .header("x-total-count")
                .and_then(|t| t.trim().parse::<usize>().ok())
                .ok_or_else(|| resp(what, "no X-Total-Count; the list cannot be shown complete"))?;
            if total.replace(count).is_some_and(|prev| prev != count) {
                return Err(Error::ListingChanged(what.into()).into());
            }
            let page = match serde_json::from_str::<Value>(&reply.body) {
                Ok(Value::Array(page)) => page,
                // Some endpoints give an empty list as `null`.
                Ok(Value::Null) if count == 0 => Vec::new(),
                _ => return Err(resp(what, "page is not a JSON array").into()),
            };
            if page.is_empty() && items.len() < count {
                return Err(Error::ListingChanged(what.into()).into());
            }
            for item in page {
                if let Some(id) = item.get("id").and_then(Value::as_u64)
                    && !ids.insert(id)
                {
                    return Err(Error::ListingChanged(what.into()).into());
                }
                items.push(item);
            }
            if items.len() > count {
                return Err(Error::ListingChanged(what.into()).into());
            }
            if items.len() == count {
                break;
            }
        }
        if Some(items.len()) != total {
            let err = Error::PageLimit(format!(
                "{what} ({} of {} after {max_pages} pages)",
                items.len(),
                total.unwrap_or(0),
            ));
            return Err(err.into());
        }
        Ok(Some(items))
    }

    /// The whole timeline of `issue`, which is `repos/OWNER/REPO/issues/NUMBER` also for a
    /// pull request. A record that the forge cannot show is `null` in it.
    async fn timeline(&self, issue: &str) -> Result<Vec<Value>> {
        self.timeline_opt(issue)
            .await?
            .ok_or_else(|| not_found(TIMELINE))
    }

    /// As [`Self::timeline`]; `Ok(None)` when the forge has no such issue.
    ///
    /// Page zero is all of it. Forgejo counts only the rows of the answer, so a cut list
    /// would look whole: at the size of a page, the next page is asked for too. That page
    /// can have rows of a whole list, since Forgejo leaves out hidden rows after it cuts
    /// the pages. Only a row that is not in the list counts.
    ///
    /// The limit of this check: a list that is cut and also has hidden rows is shorter
    /// than a page, and is taken as whole. Forgejo 15 does not cut page zero, and to ask
    /// for the next page of every short timeline would double the reads of nearly all.
    async fn timeline_opt(&self, issue: &str) -> Result<Option<Vec<Value>>> {
        self.timeline_seen(issue, &mut BTreeSet::new()).await
    }

    /// As [`Self::timeline_opt`]. `seen` gets each id that an answer had, also where
    /// the read then fails.
    async fn timeline_seen(
        &self,
        issue: &str,
        seen: &mut BTreeSet<u64>,
    ) -> Result<Option<Vec<Value>>> {
        self.timeline_part(issue, "", seen).await
    }

    /// The records of [`Self::timeline`] that were made or changed from `since` on, and up to
    /// `before`, both included. In one answer too: pages would shift where a record is
    /// deleted between two reads.
    async fn timeline_between(
        &self,
        issue: &str,
        since: &str,
        before: Option<&str>,
    ) -> Result<Vec<Value>> {
        let mut filter = format!("&since={since}");
        if let Some(before) = before {
            filter = format!("{filter}&before={before}");
        }
        let rows = self
            .timeline_part(issue, &filter, &mut BTreeSet::new())
            .await?;
        rows.ok_or_else(|| not_found(TIMELINE))
    }

    async fn timeline_part(
        &self,
        issue: &str,
        filter: &str,
        seen: &mut BTreeSet<u64>,
    ) -> Result<Option<Vec<Value>>> {
        let mut note = |rows: &[Value]| {
            seen.extend(rows.iter().filter_map(|row| row["id"].as_u64()));
        };
        let whole = format!("{issue}/timeline?page=0{filter}");
        let Some(rows) = self.timeline_rows(&whole).await? else {
            return Ok(None);
        };
        note(&rows);
        let size = rows.len();
        if !FORGE_PAGES.contains(&size) {
            return Ok(Some(rows));
        }
        let changed = || Error::ListingChanged(TIMELINE.into());
        let next = format!("{issue}/timeline?limit={size}&page=2{filter}");
        let next = self.timeline_rows(&next).await?.ok_or_else(changed)?;
        note(&next);
        let has_next = |rows: &[Value]| {
            let mut next = next.iter().filter(|row| !row.is_null());
            next.all(|row| rows.iter().any(|own| own["id"] == row["id"]))
        };
        if has_next(&rows) {
            return Ok(Some(rows));
        }
        // It can have come between the two reads. Then it is in the list now.
        let rows = self.timeline_rows(&whole).await?.ok_or_else(changed)?;
        note(&rows);
        if !has_next(&rows) {
            return Err(resp(TIMELINE, "the forge gave only a part of it"));
        }
        Ok(Some(rows))
    }

    async fn timeline_rows(&self, relative: &str) -> Result<Option<Vec<Value>>> {
        match self.get_opt(TIMELINE, relative, MAX_LIST).await? {
            None => Ok(None),
            Some(Value::Array(rows)) => Ok(Some(rows)),
            // So Forgejo gives an empty one.
            Some(Value::Null) => Ok(Some(Vec::new())),
            Some(_) => Err(resp(TIMELINE, "not a list")),
        }
    }

    async fn pr_value(&self, repo: &str, number: u64, max: usize) -> Result<Value> {
        let api = self.repo_api(repo)?;
        self.get("pull request", &format!("{api}/pulls/{number}"), max)
            .await
    }
}

#[cfg(test)]
fn provider(script: Arc<http::scripted::Scripted>) -> ForgejoForge {
    ForgejoForge {
        owner: "Owner".into(),
        repo: "alpha".into(),
        api_base: script.base().into(),
        transport: script,
        token: "fixture-token".into(),
    }
}

include!("../../../ci/v3-unit.rs");

/// Run the Ready file comparison against the forge used by the integration suite.
#[cfg(feature = "integration")]
pub async fn integration_compare_files(
    api_base: String,
    owner: &str,
    repo: &str,
    token: String,
    base: &str,
    head: &str,
) -> Result<Vec<String>> {
    let forge = ForgejoForge {
        owner: owner.into(),
        repo: repo.into(),
        api_base,
        transport: Arc::new(http::Http::new()?),
        token,
    };
    forge
        .compare_files(repo, base, head, comparison::Figures::default())
        .await
}
