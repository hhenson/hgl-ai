//! The GitHub provider's open pull request reads (FORGE-2, 2b): the coordinator's batched
//! GraphQL query over every repository, the train's single-repository query, and the train
//! merge commit read. Queries, cursors, comment windows and `rateLimit` stay here; callers
//! receive [`Round`] and [`OpenPullEvidence`].

use std::collections::HashSet;

use chrono::{DateTime, TimeZone, Utc};
use serde_json::Value;

use crate::exec::{self, Gh};
use crate::forge::{
    CheckSummary, Checks, Comment, Conversation, ConversationGap, HeadCommit, OpenPullEvidence,
    RateLimit, RepoRound, Review, Round,
};
use crate::{Error, Result, Settings};

/// The head commit fields the train recognises its own merges by.
const TRAIN_MERGE_FIELDS: &str = "oid messageHeadline author { user { login } }
    signature { isValid wasSignedByGitHub } parents(first: 1) { totalCount nodes { oid } }";

/// Comments read from each end of a pull request (`early`, `late` in [`batch_query`]).
pub(crate) const EARLY: usize = 10;
pub(crate) const LATE: usize = 30;

/// The coordinator's query: one request for every repository (aliases `r0`, `r1`, ...).
/// Comments are read from both ends, so the bot's early summary comment and its latest
/// word are both seen on a long pull request.
pub fn batch_query(n_repos: usize) -> String {
    let vars: String = (0..n_repos).map(|i| format!(", $r{i}: String!")).collect();
    let repos: String = (0..n_repos)
        .map(|i| format!("  r{i}: repository(owner: $owner, name: $r{i}) {{ ...R }}\n"))
        .collect();
    format!(
        "query CoordinatorScan($owner: String!{vars}, $endCursor: String) {{
  rateLimit {{ cost remaining resetAt limit }}
{repos}}}
fragment R on Repository {{
  name
  main: ref(qualifiedName: \"refs/heads/main\") {{ target {{ oid }} }}
  pullRequests(states: OPEN, first: 50, after: $endCursor, orderBy: {{field: CREATED_AT, direction: ASC}}) {{
    totalCount
    pageInfo {{ hasNextPage endCursor }}
    nodes {{
      number author {{ login }} isDraft headRefOid headRefName isCrossRepository baseRefName updatedAt url additions deletions
      labels(first: 100) {{ nodes {{ name }} pageInfo {{ hasNextPage }} }}
      reviewThreads(first: 100) {{ totalCount nodes {{ isResolved }} }}
      early: comments(first: {EARLY}) {{ totalCount nodes {{ databaseId author {{ login }} body createdAt updatedAt }} }}
      late: comments(last: {LATE}) {{ nodes {{ databaseId author {{ login }} body createdAt updatedAt }} }}
      reviews(last: 30) {{ nodes {{ author {{ login }} commit {{ oid }} state url }} }}
      commits(last: 1) {{ nodes {{ commit {{ {TRAIN_MERGE_FIELDS} statusCheckRollup {{ state contexts(first: 0) {{
        checkRunCount checkRunCountsByState {{ state count }}
        statusContextCount statusContextCountsByState {{ state count }}
      }} }} }} }} }}
    }}
  }}
}}"
    )
}

/// Train discovery needs only the selected repository's heads and authenticated note windows.
pub(crate) fn train_query() -> String {
    format!(
        "query TrainReady($owner: String!, $r0: String!, $endCursor: String) {{
  rateLimit {{ cost remaining resetAt limit }}
  r0: repository(owner: $owner, name: $r0) {{
    pullRequests(states: OPEN, first: 50, after: $endCursor, orderBy: {{field: CREATED_AT, direction: ASC}}) {{
      pageInfo {{ hasNextPage endCursor }}
      nodes {{
        number isDraft headRefOid headRefName baseRefName url
        labels(first: 100) {{ nodes {{ name }} pageInfo {{ hasNextPage }} }}
        commits(last: 1) {{ nodes {{ commit {{ {TRAIN_MERGE_FIELDS} }} }} }}
        early: comments(first: {EARLY}) {{ totalCount nodes {{ databaseId author {{ login }} body createdAt updatedAt }} }}
        late: comments(last: {LATE}) {{ nodes {{ databaseId author {{ login }} body createdAt updatedAt }} }}
      }}
    }}
  }}
}}"
    )
}

/// The `nodes` of the connection at `path`; none when absent.
pub(crate) fn nodes<'a>(v: &'a Value, path: &[&str]) -> &'a [Value] {
    let mut v = v;
    for p in path {
        match v.get(p) {
            Some(x) => v = x,
            None => return &[],
        }
    }
    v.get("nodes")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn resp(msg: impl Into<String>) -> Error {
    Error::Response {
        what: "graphql batch".into(),
        msg: msg.into(),
    }
}

/// The `rateLimit` of a batched response's `data`.
pub fn parse_rate(data: &Value) -> Result<RateLimit> {
    let rl = data.get("rateLimit").ok_or_else(|| resp("no rateLimit"))?;
    Ok(RateLimit {
        limit: rl["limit"].as_u64().unwrap_or(5000),
        cost: rl.get("cost").and_then(Value::as_u64).unwrap_or(0),
        remaining: rl
            .get("remaining")
            .and_then(Value::as_u64)
            .ok_or_else(|| resp("no rateLimit.remaining"))?,
        reset_at: rl
            .get("resetAt")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
    })
}

/// The comments of both windows, once each, and whether a run between them went unread.
/// When the windows do not meet, the comments before the first `late` comment back to the
/// `early` ones were not read. Without `totalCount`, both full windows count as a gap.
fn conversation(p: &Value) -> Conversation {
    let mut seen = HashSet::new();
    let read: Vec<Comment> = nodes(p, &["early"])
        .iter()
        .chain(nodes(p, &["late"]))
        .filter(|c| match c.get("databaseId").and_then(Value::as_u64) {
            Some(id) => seen.insert(id),
            None => true,
        })
        .map(Comment::from_graphql)
        .collect();
    let (early, late) = (nodes(p, &["early"]), nodes(p, &["late"]));
    let total = p
        .get("early")
        .and_then(|e| e.get("totalCount"))
        .and_then(Value::as_u64);
    let gap = match total {
        Some(t) => t > read.len() as u64,
        None => early.len() >= EARLY && late.len() >= LATE,
    };
    let gap = gap.then(|| ConversationGap {
        after: late.iter().map(Comment::from_graphql).collect(),
        resume_at: late
            .iter()
            .filter_map(|c| c.get("createdAt").and_then(Value::as_str))
            .min()
            .map(String::from),
    });
    Conversation { read, gap }
}

fn head_commit(c: &Value) -> HeadCommit {
    HeadCommit {
        sha: c["oid"].as_str().unwrap_or_default().to_owned(),
        headline: c["messageHeadline"].as_str().map(String::from),
        author: c
            .pointer("/author/user/login")
            .and_then(Value::as_str)
            .map(String::from),
        signature_valid: c.pointer("/signature/isValid").and_then(Value::as_bool),
        signed_by_forge: c
            .pointer("/signature/wasSignedByGitHub")
            .and_then(Value::as_bool),
        parent_count: c.pointer("/parents/totalCount").and_then(Value::as_u64),
        first_parent: c
            .pointer("/parents/nodes/0/oid")
            .and_then(Value::as_str)
            .map(String::from),
    }
}

/// Checks passed and in all of a `statusCheckRollup`: check runs that succeeded, were
/// neutral or skipped, and status contexts that succeeded.
pub fn check_counts(rollup: &Value) -> Option<(u64, u64)> {
    let c = rollup.get("contexts")?;
    let n = |k: &str| c.get(k).and_then(Value::as_u64);
    let passed = |k: &str, ok: &[&str]| -> u64 {
        c.get(k)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|s| {
                s.get("state")
                    .and_then(Value::as_str)
                    .is_some_and(|s| ok.contains(&s))
            })
            .filter_map(|s| s.get("count").and_then(Value::as_u64))
            .sum()
    };
    let total = n("checkRunCount")? + n("statusContextCount").unwrap_or(0);
    let ok = passed("checkRunCountsByState", &["SUCCESS", "NEUTRAL", "SKIPPED"])
        + passed("statusContextCountsByState", &["SUCCESS"]);
    Some((ok, total))
}

/// One pull request node as evidence; `None` without a number or a head.
pub fn evidence(p: &Value) -> Option<OpenPullEvidence> {
    let number = p.get("number")?.as_u64()?;
    let head = p.get("headRefOid")?.as_str()?.to_string();
    let commit = nodes(p, &["commits"])
        .first()
        .and_then(|c| c.get("commit"))
        .filter(|c| c.get("oid").and_then(Value::as_str) == Some(head.as_str()));
    let checks = commit
        .and_then(|c| c.get("statusCheckRollup"))
        .map(|rollup| CheckSummary {
            state: Checks::from_rollup(rollup.get("state").and_then(Value::as_str)),
            counts: check_counts(rollup),
        });
    let text = |key: &str| {
        p.get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    Some(OpenPullEvidence {
        author: p["author"]["login"].as_str().map(str::to_owned),
        number,
        draft: p.get("isDraft").and_then(Value::as_bool).unwrap_or(false),
        branch: text("headRefName"),
        cross_repository: p
            .get("isCrossRepository")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        base: text("baseRefName"),
        url: text("url"),
        labels: nodes(p, &["labels"])
            .iter()
            .filter_map(|label| label["name"].as_str().map(String::from))
            .collect(),
        labels_complete: p
            .pointer("/labels/pageInfo/hasNextPage")
            .and_then(Value::as_bool)
            != Some(true),
        unresolved_threads: nodes(p, &["reviewThreads"])
            .iter()
            .filter(|t| t.get("isResolved").and_then(Value::as_bool) == Some(false))
            .count() as u64,
        conversation: conversation(p),
        reviews: nodes(p, &["reviews"])
            .iter()
            .map(Review::from_graphql)
            .collect(),
        head_commit: commit.map(head_commit),
        checks,
        lines: p
            .get("additions")
            .and_then(Value::as_u64)
            .zip(p.get("deletions").and_then(Value::as_u64)),
        head,
    })
}

fn repo_round(repo: &str, r: &Value) -> RepoRound {
    let connection = &r["pullRequests"];
    let listed = connection["nodes"].as_array();
    RepoRound {
        repo: repo.to_owned(),
        main: r
            .pointer("/main/target/oid")
            .and_then(Value::as_str)
            .map(String::from),
        pulls: listed.map(|nodes| nodes.iter().filter_map(evidence).collect()),
        listed: listed.map_or(0, Vec::len),
        // Complete only when the forge says so and every listed pull request was readable
        // and the list holds as many as the forge counts.
        complete: connection["pageInfo"]["hasNextPage"] == false
            && listed.is_some_and(|nodes| {
                let mut seen = HashSet::new();
                nodes
                    .iter()
                    .all(|n| evidence(n).is_some_and(|e| seen.insert(e.number)))
            })
            && connection["totalCount"]
                .as_u64()
                .is_none_or(|total| listed.is_some_and(|nodes| nodes.len() as u64 == total)),
        more: connection["pageInfo"]["hasNextPage"].as_bool() == Some(true),
        total: connection["totalCount"].as_u64(),
    }
}

/// A batched response as a [`Round`], in the order of `repos`.
pub fn parse_round(v: &Value, repos: &[String]) -> Result<Round> {
    let data = v.get("data").ok_or_else(|| resp("no data"))?;
    let allowance = parse_rate(data)?;
    let mut out = Vec::new();
    let mut missing = Vec::new();
    for (i, repo) in repos.iter().enumerate() {
        match data.get(format!("r{i}")).filter(|r| !r.is_null()) {
            Some(r) => out.push(repo_round(repo, r)),
            None => missing.push(repo.clone()),
        }
    }
    Ok(Round {
        repos: out,
        missing,
        allowance,
    })
}

/// The coordinator's batched read: the first page of every repository in one query, then
/// the rest of each train repository's open pull requests page by page.
pub async fn read_batch(gh: &impl Gh, s: &Settings) -> Result<Value> {
    let q = batch_query(s.repos.len());
    let mut vars = vec![("owner".to_string(), s.owner.clone())];
    for (i, r) in s.repos.iter().enumerate() {
        vars.push((format!("r{i}"), r.clone()));
    }
    let vars: Vec<(&str, String)> = vars.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
    let mut pages = exec::graphql_pages(gh, &q, &vars, false, Some(s.hold_below)).await?;
    let mut batch = pages.remove(0);
    let mut cost = parse_rate(&batch["data"])?.cost;
    for (i, repo) in s.repos.iter().enumerate() {
        if !s.train_allowed(repo) {
            continue;
        }
        let path = format!("/data/r{i}/pullRequests");
        let Some(prs) = batch.pointer(&path) else {
            continue;
        };
        if prs
            .pointer("/pageInfo/hasNextPage")
            .and_then(Value::as_bool)
            != Some(true)
        {
            continue;
        }
        parse_rate(&batch["data"])?.before_next_page(s.hold_below)?;
        let cursor = prs
            .pointer("/pageInfo/endCursor")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::Invalid("missing open PR page cursor".into()))?;
        let vars = [
            ("owner", s.owner.clone()),
            ("r0", repo.clone()),
            ("endCursor", cursor.into()),
        ];
        let pages =
            exec::graphql_pages(gh, &batch_query(1), &vars, true, Some(s.hold_below)).await?;
        for page in pages {
            let next = page
                .pointer("/data/r0/pullRequests/nodes")
                .and_then(Value::as_array)
                .ok_or_else(|| Error::Invalid("missing open PR page".into()))?;
            let nodes = batch
                .pointer_mut(&path)
                .and_then(|prs| prs["nodes"].as_array_mut())
                .ok_or_else(|| Error::Invalid("missing open PR list".into()))?;
            nodes.extend_from_slice(next);
            batch["data"][format!("r{i}")]["pullRequests"]["pageInfo"] =
                page["data"]["r0"]["pullRequests"]["pageInfo"].clone();
            cost += parse_rate(&page["data"])?.cost;
            batch["data"]["rateLimit"] = page["data"]["rateLimit"].clone();
        }
    }
    batch["data"]["rateLimit"]["cost"] = cost.into();
    Ok(batch)
}

/// The GraphQL reset time from the REST `rate_limit` endpoint (it costs nothing), when a
/// round was refused and gave none.
pub(crate) async fn graphql_reset<G: Gh>(gh: &G) -> Option<DateTime<Utc>> {
    let v: Value = exec::get(gh, "rate_limit").await.ok()?;
    let epoch = v.pointer("/resources/graphql/reset")?.as_i64()?;
    Utc.timestamp_opt(epoch, 0).single()
}

/// One repository's open pull requests with their note windows, every page.
pub(crate) async fn train_pulls(
    gh: &impl Gh,
    endpoint: &exec::GraphqlEndpoint,
    owner: &str,
    repo: &str,
    reserve: Option<u64>,
) -> Result<Vec<OpenPullEvidence>> {
    let vars = [("owner", owner.to_owned()), ("r0", repo.to_owned())];
    let pages = Box::pin(exec::graphql_pages_at(
        gh,
        endpoint,
        &train_query(),
        &vars,
        true,
        reserve,
    ))
    .await?;
    let mut out = Vec::new();
    let mut more = None;
    for page in pages {
        if !page["data"]["r0"]["pullRequests"]["nodes"].is_array() {
            return Err(Error::Invalid(
                "repository unavailable in train read".into(),
            ));
        }
        parse_rate(page.get("data").ok_or_else(|| resp("no data"))?)?;
        let connection = &page["data"]["r0"]["pullRequests"];
        more = connection["pageInfo"]["hasNextPage"].as_bool();
        if more.is_none() {
            return Err(resp("train read without page information"));
        }
        for node in nodes(&page["data"]["r0"], &["pullRequests"]) {
            if node["number"]
                .as_u64()
                .is_some_and(|n| out.iter().any(|e: &OpenPullEvidence| e.number == n))
            {
                return Err(resp("train read with a pull request listed twice"));
            }
            out.push(
                evidence(node).ok_or_else(|| resp("train read with an unreadable pull request"))?,
            );
        }
    }
    if more != Some(false) {
        return Err(resp("train read stopped before its last page"));
    }
    Ok(out)
}

/// A commit as the train merge check reads it; `None` when the forge has no such commit.
pub(crate) async fn commit_evidence(
    gh: &impl Gh,
    endpoint: &exec::GraphqlEndpoint,
    owner: &str,
    repo: &str,
    sha: &str,
) -> Result<Option<HeadCommit>> {
    let query = format!(
        "query TrainMergeParent($owner: String!, $name: String!, $oid: GitObjectID!) {{
              repository(owner: $owner, name: $name) {{
                object(oid: $oid) {{ ... on Commit {{ {TRAIN_MERGE_FIELDS} }} }}
              }}
            }}"
    );
    let pages = exec::graphql_at(
        gh,
        endpoint,
        &query,
        &[
            ("owner", owner.to_owned()),
            ("name", repo.into()),
            ("oid", sha.into()),
        ],
        false,
    )
    .await
    .map_err(crate::redacted_gh_error(
        "checking the train merge's first parent",
    ))?;
    Ok(pages
        .first()
        .and_then(|page| page.pointer("/data/repository/object"))
        .filter(|commit| commit.is_object())
        .map(head_commit))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn the_scan_reads_the_diff_size_and_the_row_keeps_it() {
        assert!(batch_query(1).contains("url additions deletions"));
        let pull = |extra: Value| {
            let mut p = json!({"number": 1, "headRefOid": "a".repeat(40)});
            p.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            evidence(&p).unwrap()
        };
        assert_eq!(
            pull(json!({"additions": 25, "deletions": 15})).lines,
            Some((25, 15))
        );
        assert_eq!(pull(json!({"additions": 25})).lines, None);
        assert_eq!(pull(json!({})).lines, None);
    }
}
