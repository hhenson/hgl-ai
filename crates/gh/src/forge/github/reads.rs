//! The GitHub provider's REST reads for slice 2b (#830): issues, pull requests by branch or
//! state, conversation comments with ids, pull request identity, and (slice 2d) a submodule's
//! pinned commit.
//! Paths, `per_page`, bounded reads and response schemas stay here.

use serde_json::Value;

use super::{GithubForge, parse_pr};
use crate::bot::Comment;
use crate::exec::{self, Gh};
use crate::forge::{BranchPull, BranchPulls, CommentRecord, IssueSummary, OpenPull, PullIdentity};
use crate::{Error, Result, invalid};

/// The most a listing of open pull requests or comments may read.
const LIST_MAX: usize = 16 << 20;
/// The most an issue read may read.
const ISSUE_MAX: usize = 1 << 20;
/// The most a single issue or pull request read may read.
const ITEM_MAX: usize = 1 << 20;

fn stream(what: &str, text: &str) -> Result<Vec<Value>> {
    let pages = exec::parse_stream(what, text)?;
    if pages.is_empty() || pages.iter().any(|page| !page.is_array()) {
        return Err(invalid(format!("invalid {what} response")));
    }
    Ok(exec::flatten(pages))
}

/// `value` for a URL query: everything but unreserved characters as `%XX`.
fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub(super) async fn issue<G: Gh>(
    forge: &GithubForge<'_, G>,
    repo: &str,
    number: u64,
) -> Result<Option<IssueSummary>> {
    let path = format!("repos/{}/issues/{number}", forge.full(repo));
    let text = match forge.read_bounded(&path, ISSUE_MAX).await {
        Err(Error::BoundedReadNotFound) => return Ok(None),
        other => other?,
    };
    let v: Value = serde_json::from_str(&text)
        .map_err(|_| invalid(format!("invalid issue response from {path}")))?;
    let state = v["state"]
        .as_str()
        .filter(|s| matches!(*s, "open" | "closed"))
        .ok_or_else(|| invalid("invalid issue response"))?;
    if v["number"].as_u64() != Some(number) {
        return Err(invalid("invalid issue response"));
    }
    let labels = match v.get("labels") {
        None => Vec::new(),
        Some(Value::Array(labels)) => labels
            .iter()
            .map(|l| {
                l["name"]
                    .as_str()
                    .map(String::from)
                    .ok_or_else(|| invalid("invalid issue response"))
            })
            .collect::<Result<_>>()?,
        Some(_) => return Err(invalid("invalid issue response")),
    };
    Ok(Some(IssueSummary {
        number,
        title: v["title"].as_str().map(String::from),
        state: state.to_owned(),
        is_pull_request: v.get("pull_request").is_some_and(|p| !p.is_null()),
        labels,
    }))
}

pub(super) async fn branch_pulls<G: Gh>(
    forge: &GithubForge<'_, G>,
    repo: &str,
    branch: &str,
    which: BranchPulls,
) -> Result<Vec<BranchPull>> {
    let slug = forge.full(repo);
    let state = match which {
        BranchPulls::Open => "open",
        BranchPulls::Merged => "closed",
        BranchPulls::Any => "all",
    };
    // Every value percent-encoded: the head ref is untrusted.
    let path = format!(
        "repos/{slug}/pulls?head={}&state={}&per_page=100",
        percent_encode(&format!("{}:{branch}", forge.owner())),
        percent_encode(state)
    );
    // Every page, followed to the end within the bound: absence is proven only by the
    // whole list.
    let text = forge
        .read_bounded_pages(&path, LIST_MAX)
        .await
        .map_err(|_| invalid("PR lookup failed"))?;
    let pulls = stream("PR", &text).map_err(|_| invalid("invalid PR response"))?;
    let mut found = Vec::new();
    for pull in pulls {
        if which == BranchPulls::Merged {
            match pull.get("merged_at") {
                Some(Value::Null) => continue,
                Some(Value::String(at)) if !at.is_empty() => {}
                _ => return Err(invalid("invalid PR response")),
            }
        }
        let field = |path| {
            pull.pointer(path)
                .and_then(Value::as_str)
                .ok_or_else(|| invalid("invalid PR response"))
        };
        let head_repo = field("/head/repo/full_name")?;
        if field("/head/ref")? != branch || !head_repo.eq_ignore_ascii_case(&slug) {
            continue;
        }
        let head = field("/head/sha")?;
        hgl_ai_proto::check_head(head).map_err(|_| invalid("invalid PR response"))?;
        found.push(BranchPull {
            number: pull["number"]
                .as_u64()
                .ok_or_else(|| invalid("invalid PR response"))?,
            head: head.to_owned(),
            branch: branch.to_owned(),
            head_repo: Some(head_repo.to_owned()),
            base: pull["base"]["ref"].as_str().map(String::from),
            body: pull["body"].as_str().unwrap_or("").to_owned(),
        });
    }
    Ok(found)
}

pub(super) async fn open_pulls<G: Gh>(
    forge: &GithubForge<'_, G>,
    repo: &str,
) -> Result<Vec<OpenPull>> {
    let path = format!("repos/{}/pulls?state=open&per_page=100", forge.full(repo));
    let text = forge.read_bounded_pages(&path, LIST_MAX).await?;
    // Every row whole: an open pull request with its number, head, branch, draft flag and
    // source (null only when the forge reports the source repository gone).
    stream("open pull requests", &text)?
        .iter()
        .map(|pr| {
            let bad = || invalid("an open pull request row without its identity");
            let source = pr["head"].get("repo").ok_or_else(bad)?;
            let head_repo = match source {
                Value::Null => None,
                repo => Some(repo["full_name"].as_str().ok_or_else(bad)?.to_owned()),
            };
            let head = pr["head"]["sha"]
                .as_str()
                .filter(|sha| hgl_ai_proto::check_head(sha).is_ok())
                .ok_or_else(bad)?;
            if pr["state"] != "open" {
                return Err(bad());
            }
            Ok(OpenPull {
                number: pr["number"].as_u64().filter(|n| *n != 0).ok_or_else(bad)?,
                head: head.to_owned(),
                branch: pr["head"]["ref"]
                    .as_str()
                    .filter(|b| !b.is_empty())
                    .ok_or_else(bad)?
                    .to_owned(),
                head_repo,
                draft: pr["draft"].as_bool().ok_or_else(bad)?,
            })
        })
        .collect()
}

pub(super) async fn comment_records<G: Gh>(
    forge: &GithubForge<'_, G>,
    repo: &str,
    number: u64,
) -> Result<Vec<CommentRecord>> {
    let path = format!(
        "repos/{}/issues/{number}/comments?per_page=100",
        forge.full(repo)
    );
    let text = forge.read_bounded_pages(&path, LIST_MAX).await?;
    stream("issue comments", &text)?
        .iter()
        .map(|v| {
            let id = v["id"]
                .as_u64()
                .ok_or_else(|| invalid("missing comment id"))?;
            if !v["body"].is_string() {
                return Err(invalid("incomplete comment"));
            }
            Ok(CommentRecord {
                id,
                comment: Comment::from_rest(v),
            })
        })
        .collect()
}

pub(super) async fn pull_identity<G: Gh>(
    forge: &GithubForge<'_, G>,
    repo: &str,
    number: u64,
) -> Result<PullIdentity> {
    let path = format!("repos/{}/pulls/{number}", forge.full(repo));
    let text = forge.read_bounded(&path, ITEM_MAX).await?;
    let raw: Value =
        serde_json::from_str(&text).map_err(|_| invalid("invalid pull request response"))?;
    let pr = parse_pr(&raw)?;
    if pr.number != number {
        return Err(invalid("a pull request read answered for another number"));
    }
    Ok(PullIdentity {
        pr,
        author: raw["user"]["login"].as_str().map(String::from),
        base_repo: raw["base"]["repo"]["full_name"].as_str().map(String::from),
    })
}

pub(super) async fn gitlink<G: Gh>(
    forge: &GithubForge<'_, G>,
    repo: &str,
    path: &str,
    rev: &str,
) -> Result<Option<String>> {
    crate::forge::check_gitlink_query(path, rev)?;
    let v = match forge
        .get(&format!(
            "repos/{}/contents/{path}?ref={rev}",
            forge.full(repo)
        ))
        .await
    {
        Ok(v) => v,
        Err(e) if exec::is_not_found(&e) => return Ok(None),
        Err(Error::Command { msg, .. }) if msg.contains("404") => return Ok(None),
        Err(e) => return Err(e),
    };
    gitlink_of(&v)
}

/// A contents entry's pinned commit (the GitHub and Forgejo contents APIs share the shape): a submodule's full commit id, `None` for another kind of
/// entry; a submodule without a commit id is refused.
pub(crate) fn gitlink_of(v: &Value) -> Result<Option<String>> {
    if v.get("type").and_then(Value::as_str) != Some("submodule") {
        return Ok(None);
    }
    v.get("sha")
        .and_then(Value::as_str)
        .filter(|sha| hgl_ai_proto::check_head(sha).is_ok())
        .map(|sha| Some(sha.to_owned()))
        .ok_or_else(|| invalid("invalid submodule entry"))
}

#[cfg(test)]
mod tests {
    use super::percent_encode;

    /// An untrusted ref cannot add a parameter or end the query.
    #[test]
    fn branch_lookup_encodes_every_reserved_character() {
        assert_eq!(
            percent_encode("o:a&state=x#y z"),
            "o%3Aa%26state%3Dx%23y%20z"
        );
    }
}
