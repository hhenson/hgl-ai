//! The GitHub provider's backlog read (FORGE-2, 2b): one batched GraphQL query of every
//! configured repository's open issues and the day's searches, then each queue class's
//! later pages. Cursors and `rateLimit` stay here; callers receive [`Reading`].

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use hgl_ai_config::{WorkLabel, WorkLabels};
use hgl_ai_proto::{MetricsSample, utc_stamp};
use serde_json::Value;

use super::round::{nodes, parse_rate};
use crate::exec::{self, Gh};
use crate::forge::backlog::{Backlog, Candidate, Reading, clean_title, order, prioritise};
use crate::forge::parse_time;
use crate::{Error, Result, Settings};

/// The backlog query: one request for every repository (aliases `r0`, `r1`, ...), with the
/// day's issue searches beside each (`opened0`, `closed0`, ...).
pub fn batch_query(n_repos: usize, screen: bool) -> String {
    let vars: String = (0..n_repos)
        .map(|i| format!(", $r{i}: String!, $opened{i}: String!, $closed{i}: String!, $priority{i}: String!, $ready{i}: String!"))
        .collect();
    let fields: String = (0..n_repos)
        .map(|i| {
            format!(
                "  r{i}: repository(owner: $owner, name: $r{i}) {{
    ...B
    priority: issues(states: OPEN, labels: [$priority{i}], first: 100, orderBy: {{field: CREATED_AT, direction: ASC}}) {{ ...Q }}
    claimable: issues(states: OPEN, labels: [$ready{i}], first: 100, orderBy: {{field: CREATED_AT, direction: ASC}}) {{ ...Q }}
  }}
  opened{i}: search(query: $opened{i}, type: ISSUE, first: 1) {{ issueCount }}
  closed{i}: search(query: $closed{i}, type: ISSUE, first: 1) {{ issueCount }}
"
            )
        })
        .collect();
    let open = if screen {
        "issues(states: OPEN, first: 100, orderBy: {field: UPDATED_AT, direction: DESC}) {
    totalCount
    nodes { number labels(first: 30) { totalCount nodes { name } } }
  }"
    } else {
        "issues(states: OPEN) { totalCount }"
    };
    format!(
        "query Backlog($owner: String!{vars}) {{
  rateLimit {{ cost remaining resetAt limit }}
{fields}}}
fragment B on Repository {{
  open: {open}
  labels(first: 100) {{ nodes {{ name issues(states: OPEN) {{ totalCount }} }} }}
  legacyPriority: issues(states: OPEN, labels: [\"{legacy_priority}\"], first: 100, orderBy: {{field: CREATED_AT, direction: ASC}}) {{ ...Q }}
  legacyReady: issues(states: OPEN, labels: [\"{legacy_ready}\"], first: 100, orderBy: {{field: CREATED_AT, direction: ASC}}) {{ ...Q }}
}}
fragment Q on IssueConnection {{
  pageInfo {{ hasNextPage endCursor }}
  nodes {{ ...IssueQueueRow }}
}}
{QUEUE_ROW_FIELDS}",
        legacy_priority = WorkLabel::Priority.legacy(),
        legacy_ready = WorkLabel::Ready.legacy(),
    )
}

const QUEUE_ROW_FIELDS: &str = "fragment IssueQueueRow on Issue {
  number title createdAt labels(first: 30) { nodes { name } }
  assignees(first: 1) { totalCount }
}";

/// The later pages of one repository's issues with `label`, page by page.
pub fn page_query() -> String {
    "query Page($owner: String!, $name: String!, $label: String!, $endCursor: String) {
  rateLimit { cost remaining resetAt limit }
  repository(owner: $owner, name: $name) {
    issues(states: OPEN, labels: [$label], first: 100, after: $endCursor, orderBy: {field: CREATED_AT, direction: ASC}) {
      pageInfo { hasNextPage endCursor }
      nodes { ...IssueQueueRow }
    }
  }
}"
    .to_string()
        + "\n"
        + QUEUE_ROW_FIELDS
}

/// The query's variables for the UTC day of `now`.
pub fn variables(s: &Settings, now: DateTime<Utc>) -> Vec<(String, String)> {
    let day = now.format("%Y-%m-%d");
    let mut vars = vec![("owner".to_string(), s.owner.clone())];
    for (i, r) in s.repos.iter().enumerate() {
        let full = s.full(r);
        let labels = s.work_labels(r);
        vars.push((
            format!("priority{i}"),
            labels.name(WorkLabel::Priority).into(),
        ));
        vars.push((format!("ready{i}"), labels.name(WorkLabel::Ready).into()));
        vars.push((format!("r{i}"), r.clone()));
        vars.push((
            format!("opened{i}"),
            format!("repo:{full} is:issue created:{day}"),
        ));
        vars.push((
            format!("closed{i}"),
            format!("repo:{full} is:issue closed:{day}"),
        ));
    }
    vars
}

fn resp(msg: impl Into<String>) -> Error {
    Error::Response {
        what: "graphql backlog".into(),
        msg: msg.into(),
    }
}

/// A queue candidate: (number, priority, created, title), or `None` when not claimable.
fn candidate(n: &Value, work: &WorkLabels) -> Option<(u64, bool, DateTime<Utc>, String)> {
    let number = n.get("number")?.as_u64()?;
    let labels = nodes(n, &["labels"])
        .iter()
        .filter_map(|l| l["name"].as_str());
    let priority = work.queue_class(labels)? == WorkLabel::Priority;
    let created = parse_time(n.get("createdAt")?.as_str()?)?;
    let title = n.get("title").and_then(Value::as_str).unwrap_or("");
    Some((number, priority, created, clean_title(title)))
}

fn count(v: &Value, path: &[&str]) -> Option<u64> {
    let mut v = v;
    for p in path {
        v = v.get(p)?;
    }
    v.as_u64()
}

/// The reading of one batched response at `now` (the `# read` stamp, the samples' day and
/// `taken_at`). A repository counts as missing unless its repository and both searches
/// came. Whether any configured repository answered is the fleet's rule
/// (`forge::merge_backlogs`): this provider's subset may be silent while another answers.
/// Queue classes with more than one page: repository, label, the cursor after page one.
type More = Vec<(String, String, String)>;

fn parse_batch(v: &Value, s: &Settings, now: DateTime<Utc>) -> Result<(Reading, More)> {
    let repos = &s.repos;
    let data = v.get("data").ok_or_else(|| resp("no data"))?;
    let rate = parse_rate(data)?;
    let read = utc_stamp(now);
    let date = now.format("%Y%m%d").to_string();
    let mut b = Backlog {
        read: read.clone(),
        ..Backlog::default()
    };
    let mut samples = Vec::new();
    let mut missing = Vec::new();
    let mut more = Vec::new();
    let mut queue = Vec::new();
    for (i, repo) in repos.iter().enumerate() {
        let r = data.get(format!("r{i}")).filter(|r| !r.is_null());
        let got = r.and_then(|r| {
            Some((
                r,
                count(r, &["open", "totalCount"])?,
                count(data, &[&format!("opened{i}"), "issueCount"])?,
                count(data, &[&format!("closed{i}"), "issueCount"])?,
            ))
        });
        let Some((r, open, opened, closed)) = got else {
            missing.push(repo.clone());
            continue;
        };
        let mut labels = BTreeMap::new();
        for l in nodes(r, &["labels"]) {
            if let (Some(name), Some(n)) = (
                l.get("name").and_then(Value::as_str),
                count(l, &["issues", "totalCount"]),
            ) && n > 0
            {
                labels.insert(name.to_string(), n);
                b.labels.insert((repo.clone(), name.to_string()), n);
            }
        }
        b.open.insert(repo.clone(), open);
        b.screenable.extend(
            nodes(r, &["open"])
                .iter()
                .filter_map(non_security_issue)
                .map(|number| (repo.clone(), number)),
        );
        let work = s.work_labels(repo);
        for (alias, kind, label) in [
            (
                "priority",
                WorkLabel::Priority,
                work.name(WorkLabel::Priority),
            ),
            ("claimable", WorkLabel::Ready, work.name(WorkLabel::Ready)),
            (
                "legacyPriority",
                WorkLabel::Priority,
                WorkLabel::Priority.legacy(),
            ),
            ("legacyReady", WorkLabel::Ready, WorkLabel::Ready.legacy()),
        ] {
            // The first page of every queue class: its connection, issues and continuation flag.
            let connection = r
                .get(alias)
                .filter(|c| c.is_object())
                .ok_or_else(|| resp(format!("no {alias} queue in the first page")))?;
            if !connection["nodes"].is_array()
                || connection
                    .pointer("/pageInfo/hasNextPage")
                    .and_then(Value::as_bool)
                    .is_none()
            {
                return Err(resp(format!("an incomplete first {alias} queue page")));
            }
            if kind == WorkLabel::Ready {
                b.unassigned.extend(
                    nodes(r, &[alias])
                        .iter()
                        .filter_map(unassigned)
                        .map(|number| (repo.clone(), number)),
                );
            }
            queue.extend(
                nodes(r, &[alias])
                    .iter()
                    .filter_map(|n| candidate(n, work))
                    .map(|(number, priority, created, title)| {
                        (i, number, priority, created, title)
                    }),
            );
            let page = r.get(alias).and_then(|c| c.get("pageInfo"));
            if page
                .and_then(|p| p.get("hasNextPage"))
                .and_then(Value::as_bool)
                == Some(true)
            {
                let cur = page
                    .and_then(|p| p.get("endCursor"))
                    .and_then(Value::as_str)
                    .filter(|c| !c.is_empty())
                    .ok_or_else(|| resp("a queue page promised more without a cursor"))?;
                more.push((repo.clone(), label.to_owned(), cur.to_string()));
            }
        }
        samples.push(MetricsSample {
            repo: repo.clone(),
            date: date.clone(),
            open,
            opened,
            closed,
            labels,
            taken_at: read.clone(),
        });
    }
    b.queue = order(queue, repos);
    Ok((
        Reading {
            backlog: b,
            samples,
            rate,
            missing,
        },
        more,
    ))
}

fn non_security_issue(issue: &Value) -> Option<u64> {
    let labels = issue.get("labels")?;
    let names = labels.get("nodes")?.as_array()?;
    if labels.get("totalCount")?.as_u64()? != names.len() as u64
        || names.iter().any(|node| {
            node.get("name")
                .and_then(Value::as_str)
                .is_none_or(|name| name.eq_ignore_ascii_case("security"))
        })
    {
        return None;
    }
    issue.get("number")?.as_u64()
}

fn unassigned(issue: &Value) -> Option<u64> {
    let number = issue.get("number")?.as_u64()?;
    (number > 0 && count(issue, &["assignees", "totalCount"]) == Some(0)).then_some(number)
}

/// Add the later pages `read` fetched to the queue.
fn add_pages(r: &mut Reading, s: &Settings, pages: &[(String, String, Vec<Value>)]) -> Result<()> {
    let repos = &s.repos;
    let index = |repo: &str| repos.iter().position(|x| x == repo);
    let mut queue: Vec<Candidate> = r
        .backlog
        .queue
        .iter()
        .filter_map(|q| {
            Some((
                index(&q.repo)?,
                q.number,
                q.priority,
                parse_time(&q.created).or_else(|| hgl_ai_proto::parse_stamp(&q.created))?,
                q.title.clone(),
            ))
        })
        .collect();
    for (repo, label, pp) in pages {
        let Some(i) = index(repo) else { continue };
        let work = s.work_labels(repo);
        let mut more = None;
        for p in pp {
            let conn = p
                .pointer("/data/repository/issues")
                .ok_or_else(|| resp("a later queue page without its repository"))?;
            more = conn
                .pointer("/pageInfo/hasNextPage")
                .and_then(Value::as_bool);
            let listed = conn
                .get("nodes")
                .and_then(Value::as_array)
                .ok_or_else(|| resp("a later queue page without its issues"))?;
            for n in listed {
                if work.kind(label) == Some(WorkLabel::Ready)
                    && let Some(number) = unassigned(n)
                {
                    r.backlog.unassigned.insert((repo.clone(), number));
                }
                if let Some((number, priority, created, title)) = candidate(n, work) {
                    queue.push((i, number, priority, created, title));
                }
            }
        }
        if more != Some(false) {
            return Err(resp("a queue stopped before its last page"));
        }
    }
    r.backlog.queue = order(queue, repos);
    Ok(())
}

/// Read the backlog of every configured repository from GitHub, as at `now`.
pub(crate) async fn read<G: Gh>(gh: &G, s: &Settings, now: DateTime<Utc>) -> Result<Reading> {
    Ok(read_with_more(gh, s, now).await?.0)
}

async fn read_with_more<G: Gh>(
    gh: &G,
    s: &Settings,
    now: DateTime<Utc>,
) -> Result<(Reading, More)> {
    let q = batch_query(s.repos.len(), s.screen_intake);
    let vars = variables(s, now);
    let vars: Vec<(&str, String)> = vars.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
    let pages = exec::graphql_pages(gh, &q, &vars, false, Some(s.hold_below)).await?;
    let (mut r, more) = parse_batch(&pages[0], s, now)?;
    // A class with more than a page: the rest, page by page, from after the first.
    let mut later = Vec::new();
    for (repo, label, cursor) in more.clone() {
        let vars = [
            ("owner", s.owner.clone()),
            ("name", repo.clone()),
            ("label", label.to_string()),
            ("endCursor", cursor),
        ];
        r.rate.before_next_page(s.hold_below)?;
        let pages = exec::graphql_pages(gh, &page_query(), &vars, true, Some(s.hold_below)).await?;
        for page in &pages {
            let mut rate = parse_rate(&page["data"])?;
            rate.cost += r.rate.cost;
            r.rate = rate;
        }
        later.push((repo, label, pages));
    }
    add_pages(&mut r, s, &later)?;
    prioritise(&mut r.backlog, &s.queue_priority);
    Ok((r, more))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forge::RateLimit;
    use crate::forge::backlog::*;
    use crate::testutil::{fixture, json, settings};
    use std::time::{Duration, Instant};

    fn repos() -> Vec<String> {
        ["alpha", "beta", "gamma"].map(String::from).to_vec()
    }

    #[test]
    fn screen_uses_only_complete_non_security_label_observations() {
        for (issue, expected) in [
            (
                serde_json::json!({"number": 1, "labels": {"totalCount": 0, "nodes": []}}),
                Some(1),
            ),
            (
                serde_json::json!({"number": 2, "labels": {"totalCount": 1, "nodes": [{"name": "Security"}]}}),
                None,
            ),
            (
                serde_json::json!({"number": 3, "labels": {"totalCount": 1, "nodes": []}}),
                None,
            ),
            (serde_json::json!({"number": 4}), None),
        ] {
            assert_eq!(non_security_issue(&issue), expected);
        }
        assert!(batch_query(1, true).contains("nodes { number labels(first: 30)"));
        assert!(!batch_query(1, false).contains("nodes { number labels(first: 30)"));
    }

    fn now() -> DateTime<Utc> {
        parse_time("2026-01-05T12:00:00Z").unwrap()
    }

    fn with_repos(repos: Vec<String>) -> Settings {
        let mut s = settings();
        s.repos = repos;
        s
    }

    fn reading() -> Reading {
        parse_batch(&json("backlog-batch.json"), &with_repos(repos()), now())
            .unwrap()
            .0
    }

    #[test]
    fn query_and_variables() {
        let q = batch_query(3, false);
        assert!(q.starts_with("query Backlog($owner: String!, $r0: String!, $opened0: String!"));
        assert!(q.contains("$r2: String!, $opened2: String!, $closed2: String!, $priority2: String!, $ready2: String!)"));
        assert!(!q.contains("$r3"));
        assert!(q.contains("r2: repository(owner: $owner, name: $r2) {"));
        assert!(
            q.contains("opened2: search(query: $opened2, type: ISSUE, first: 1) { issueCount }")
        );
        assert!(
            q.contains("closed2: search(query: $closed2, type: ISSUE, first: 1) { issueCount }")
        );
        assert!(q.contains("rateLimit { cost remaining resetAt limit }"));
        assert!(q.contains("open: issues(states: OPEN) { totalCount }"));
        // Each class has its own connection: newer priority issues are never crowded
        // out by a hundred older `codex` ones.
        assert!(q.contains(
            "legacyPriority: issues(states: OPEN, labels: [\"codex-priority\"], first: 100, orderBy: {field: CREATED_AT, direction: ASC}) { ...Q }"
        ));
        assert!(q.contains(
            "legacyReady: issues(states: OPEN, labels: [\"codex\"], first: 100, orderBy: {field: CREATED_AT, direction: ASC}) { ...Q }"
        ));
        assert!(q.contains("pageInfo { hasNextPage endCursor }"));
        assert!(!q.trim_start().starts_with("mutation"));

        let mut s = settings();
        s.repos = repos();
        let v = variables(&s, now());
        let get = |k: &str| v.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
        assert_eq!(v.len(), 1 + 5 * 3);
        assert_eq!(get("owner"), Some("hhenson"));
        assert_eq!(get("r1"), Some("beta"));
        assert_eq!(
            get("opened1"),
            Some("repo:hhenson/beta is:issue created:2026-01-05")
        );
        assert_eq!(
            get("closed2"),
            Some("repo:hhenson/gamma is:issue closed:2026-01-05")
        );
    }

    #[test]
    fn a_batch_parses() {
        let r = reading();
        assert_eq!(
            r.rate,
            RateLimit {
                limit: 5000,
                cost: 10,
                remaining: 4930,
                reset_at: "2026-01-05T12:55:49Z".into()
            }
        );
        assert!(r.missing.is_empty());
        assert_eq!(r.backlog.render(), fixture("backlog-batch.backlog"));
        let open: Vec<(&str, u64)> = r
            .backlog
            .open
            .iter()
            .map(|(k, v)| (k.as_str(), *v))
            .collect();
        assert_eq!(open, [("alpha", 9), ("beta", 5), ("gamma", 3)]);
        assert_eq!(
            r.backlog
                .labels
                .get(&("alpha".into(), "good first issue".into())),
            Some(&2)
        );
        assert!(
            !r.backlog
                .labels
                .contains_key(&("alpha".into(), "wontfix".into())),
            "no open issue"
        );
    }

    /// A class with a second page: the rest comes page by page from after the first page's
    /// cursor, and joins the queue in order.
    #[tokio::test]
    async fn a_long_queue_is_read_to_the_end() {
        let mut first = json("backlog-batch.json");
        let items = first
            .pointer_mut("/data/r0/legacyReady/nodes")
            .unwrap()
            .as_array_mut()
            .unwrap();
        items[0]["assignees"] = serde_json::json!({ "totalCount": 0 });
        items[1]["assignees"] = serde_json::json!({ "totalCount": 1 });
        let first_unassigned = items[0]["number"].as_u64().unwrap();
        first["data"]["r0"]["legacyPriority"]["nodes"][0]["assignees"] =
            serde_json::json!({ "totalCount": 0 });
        let alpha = first.pointer_mut("/data/r0/legacyReady/pageInfo").unwrap();
        *alpha = serde_json::json!({ "hasNextPage": true, "endCursor": "Y3Vyc29y" });
        let page2 = serde_json::json!({ "data": { "rateLimit": {"cost":1,"remaining":4929,"resetAt":"2026-01-05T12:55:49Z"}, "repository": { "issues": {
            "pageInfo": { "hasNextPage": false, "endCursor": null },
            "nodes": [{ "number": 999, "title": "Late", "createdAt": "2026-03-01T00:00:00Z",
                        "assignees": { "totalCount": 0 },
                        "labels": { "nodes": [{ "name": "codex" }] } }]
        }}}});
        let mut s = settings();
        s.repos = ["alpha", "beta", "gamma"].map(String::from).to_vec();
        let gh = crate::exec::fake::FakeGh::default()
            .on("query=query Page", &page2.to_string())
            .on("graphql", &first.to_string());
        let (r, more) = read_with_more(&gh, &s, chrono::Utc::now()).await.unwrap();
        assert_eq!(
            more,
            [(
                "alpha".to_string(),
                "codex".to_string(),
                "Y3Vyc29y".to_string()
            )]
        );
        let last = r.backlog.queue.last().unwrap();
        assert_eq!((last.repo.as_str(), last.number), ("alpha", 999));
        assert_eq!(
            r.backlog.unassigned,
            [("alpha".into(), first_unassigned), ("alpha".into(), 999)].into()
        );
        assert_eq!(Backlog::parse(&r.backlog.render()), r.backlog);
        let calls = gh.calls();
        let page = calls
            .iter()
            .find(|c| c.contains("query=query Page"))
            .unwrap();
        assert!(
            page.contains("-f endCursor=Y3Vyc29y") && page.contains("-f label=codex"),
            "{page}"
        );
        let n = r.backlog.queue.len();
        let mut seen = std::collections::BTreeSet::new();
        assert!(
            r.backlog
                .queue
                .iter()
                .all(|q| seen.insert((q.repo.clone(), q.number))),
            "no duplicates"
        );
        assert!(n > 1);
    }

    #[tokio::test]
    async fn configured_and_legacy_connections_share_one_queue() {
        use serde_json::json;
        let mut s = with_repos(repos());
        s.work_labels.insert(
            "alpha".into(),
            serde_json::from_value(json!({
                "ready": "Up next", "priority": "First", "blocked": "Waiting"
            }))
            .unwrap(),
        );
        let mut batch = json("backlog-batch.json");
        let row = |number: u64, labels: &[&str]| {
            json!({
                "number": number, "createdAt": "2026-01-01T00:00:00Z",
                "labels": {"nodes": labels.iter().map(|name| json!({"name": name})).collect::<Vec<_>>()},
                "assignees": {"totalCount": 0}
            })
        };
        batch["data"]["r0"]["priority"] = json!({"nodes": [row(105, &["First", "codex"])],
            "pageInfo": {"hasNextPage": false}});
        batch["data"]["r0"]["claimable"] = json!({
            "nodes": [row(201, &["Up next"]), row(202, &["Up next", "codex-ready"]),
                      row(203, &["Up next", "Waiting"])],
            "pageInfo": {"hasNextPage": true, "endCursor": "more"}
        });
        batch["data"]["r1"]["claimable"] = json!({"nodes": [row(204, &["READY"])],
            "pageInfo": {"hasNextPage": false}});
        let page = json!({"data": {"rateLimit": {"cost":1,"remaining":4929},
            "repository": {"issues": {"nodes": [row(205, &["up next"])],
                "pageInfo": {"hasNextPage": false}}}}});
        let gh = crate::exec::fake::FakeGh::default()
            .on("query=query Page", &page.to_string())
            .on("query=query Backlog", &batch.to_string());
        let result = read(&gh, &s, now()).await.unwrap();
        let calls = gh.calls();
        assert!(calls[0].contains("-f ready0=Up next") && calls[0].contains("-f priority0=First"));
        assert!(calls[0].contains("-f ready1=ready"));
        assert!(
            calls[0].contains("labels: [$ready0]") && calls[0].contains("labels: [$priority1]")
        );
        assert!(calls[1].contains("-f label=Up next"));
        let queue = &result.backlog.queue;
        assert_eq!(
            queue
                .iter()
                .filter(|q| q.number == 105 && q.priority)
                .count(),
            1
        );
        for number in [101, 201, 204, 205] {
            assert!(queue.iter().any(|q| q.number == number && !q.priority));
        }
        assert!(!queue.iter().any(|q| matches!(q.number, 202 | 203)));
        assert!(result.backlog.unassigned.contains(&("alpha".into(), 205)));
    }

    #[test]
    fn the_queue_in_order() {
        let r = reading();
        let q: Vec<(&str, u64, &str)> = r
            .backlog
            .queue
            .iter()
            .map(|x| (x.repo.as_str(), x.number, x.class()))
            .collect();
        // Priority first, oldest first; the tie at 2026-01-01T10:00 in the configured order.
        // Out: alpha#102 claimed, beta#4 blocked, beta#6 needs-owner, gamma#20 ready.
        assert_eq!(
            q,
            [
                ("alpha", 105, "priority"),
                ("beta", 8, "priority"),
                ("alpha", 101, "ready"),
                ("beta", 3, "ready"),
                ("gamma", 21, "ready"),
                ("alpha", 107, "ready"),
            ]
        );
        let first = &r.backlog.queue[2];
        assert_eq!(first.created, "20260101T100000Z");
        assert_eq!(first.title, "Fix the parser for tabs");
        assert_eq!(r.backlog.queue[4].title, "Line one  line two");
        // A tie in another configured order follows it.
        let swapped = ["beta", "alpha", "gamma"].map(String::from).to_vec();
        let mut v = json("backlog-batch.json");
        let d = v["data"].as_object_mut().unwrap();
        let (r0, r1) = (d["r0"].clone(), d["r1"].clone());
        d.insert("r0".into(), r1);
        d.insert("r1".into(), r0);
        let r = parse_batch(&v, &with_repos(swapped), now()).unwrap().0;
        let tie: Vec<(&str, u64)> = r.backlog.queue[2..5]
            .iter()
            .map(|x| (x.repo.as_str(), x.number))
            .collect();
        assert_eq!(tie, [("beta", 3), ("alpha", 101), ("gamma", 21)]);
    }

    /// `github.queue_priority` puts its repositories first within each class, and the
    /// backlog names it.
    #[test]
    fn the_queue_by_repository_priority() {
        let mut b = reading().backlog;
        prioritise(&mut b, &["gamma".into(), "beta".into()]);
        let q: Vec<(&str, u64)> = b
            .queue
            .iter()
            .map(|x| (x.repo.as_str(), x.number))
            .collect();
        assert_eq!(
            q,
            [
                ("beta", 8),
                ("alpha", 105),
                ("gamma", 21),
                ("beta", 3),
                ("alpha", 101),
                ("alpha", 107),
            ]
        );
        let text = b.render();
        assert!(text.contains("\n# priority gamma beta\n"), "{text}");
        assert_eq!(Backlog::parse(&text), b);
        prioritise(&mut b, &[]);
        assert!(!b.render().contains("# priority"));
    }

    #[test]
    fn titles() {
        assert_eq!(clean_title("a\tb\r\nc"), "a b  c");
        let long = "é".repeat(TITLE_MAX + 50);
        let t = clean_title(&long);
        assert_eq!(t.chars().count(), TITLE_MAX);
        assert_eq!(t.len(), 2 * TITLE_MAX);
        assert_eq!(clean_title("short"), "short");
    }

    #[test]
    fn backlog_round_trip() {
        let text = fixture("backlog-batch.backlog");
        let b = Backlog::parse(&text);
        assert_eq!(b, reading().backlog);
        assert_eq!(b.render(), text);
        assert_eq!(b.queue.len(), 6);
        assert_eq!(b.read, "20260105T120000Z");
        let legacy = text
            .replace("\tready\t", "\tcodex\t")
            .replace("\tpriority\t", "\tcodex-priority\t");
        assert_eq!(Backlog::parse(&legacy), b);
        let junk = "garbage\n# open alpha\n# label alpha 3\nalpha\tx\tcodex\tt\tx\nalpha\t1\tother\tt\tx\n";
        let j = Backlog::parse(junk);
        assert!(
            j.open.is_empty() && j.labels.is_empty() && j.queue.is_empty(),
            "{j:?}"
        );
        // A pull request table is not a backlog.
        assert!(Backlog::parse(&fixture("coord-batch.prs")).queue.is_empty());
    }

    #[test]
    fn metrics_samples() {
        let r = reading();
        let got: Vec<(String, u64, u64, u64)> = r
            .samples
            .iter()
            .map(|m| (m.key(), m.open, m.opened, m.closed))
            .collect();
        assert_eq!(
            got,
            [
                ("alpha.20260105".to_string(), 9, 2, 1),
                ("beta.20260105".to_string(), 5, 0, 3),
                ("gamma.20260105".to_string(), 3, 1, 0),
            ]
        );
        let alpha = &r.samples[0];
        assert_eq!(alpha.taken_at, "20260105T120000Z");
        assert_eq!(alpha.labels.get("codex"), Some(&4));
        assert_eq!(alpha.labels.get("good first issue"), Some(&2));
        assert!(!alpha.labels.contains_key("needs-owner"), "zero omitted");
        assert_eq!(
            r.dry_run().lines().last(),
            Some("would write HGL_METRICS/gamma.20260105: open 3 opened 1 closed 0")
        );
        assert!(r.dry_run().starts_with(&fixture("backlog-batch.backlog")));
    }

    #[test]
    fn a_repository_without_an_answer() {
        let mut v = json("backlog-batch.json");
        v["data"]["r1"] = Value::Null;
        v["data"].as_object_mut().unwrap().remove("closed2");
        let r = parse_batch(&v, &with_repos(repos()), now()).unwrap().0;
        assert_eq!(r.missing, ["beta", "gamma"]);
        assert_eq!(r.samples.len(), 1);
        assert!(r.backlog.queue.iter().all(|q| q.repo == "alpha"));
        assert_eq!(r.backlog.open.keys().collect::<Vec<_>>(), ["alpha"]);
        assert!(parse_batch(&serde_json::json!({}), &with_repos(repos()), now()).is_err());
        // A pull request batch answers none of it: every repository is missing (the fleet
        // then refuses the backlog; `forge::merge_backlogs`).
        let none = parse_batch(&json("coord-batch.json"), &with_repos(repos()), now())
            .unwrap()
            .0;
        assert_eq!(none.missing, repos());
    }

    #[test]
    fn every_fifteen_minutes() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        assert!(due(None, t0, BACKLOG_EVERY), "the first round");
        assert!(!due(Some(t0), t0, BACKLOG_EVERY));
        assert!(!due(Some(t0), at(5 * 60), BACKLOG_EVERY));
        assert!(!due(Some(t0), at(15 * 60 - 1), BACKLOG_EVERY));
        assert!(due(Some(t0), at(15 * 60), BACKLOG_EVERY));
        assert!(due(Some(t0), at(16 * 60), BACKLOG_EVERY));
        assert!(!due(Some(at(60)), t0, BACKLOG_EVERY), "a clock behind");
        // Rounds every five minutes, each taking a few seconds: every third runs it.
        let mut last = None;
        let mut ran = Vec::new();
        for k in 0..7u64 {
            let t = at(k * (5 * 60 + 3));
            if due(last, t, BACKLOG_EVERY) {
                last = Some(t);
                ran.push(k);
            }
        }
        assert_eq!(ran, [0, 3, 6]);
    }
}
