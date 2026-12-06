//! The GitHub provider's intake read (FORGE-2, 2b): issues and pull requests changed since
//! the cursor, batched across repositories, with each connection's overflow page by page.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use chrono::{DateTime, Utc};
use serde::Deserialize;

use super::round::parse_rate;
use crate::exec;
use crate::exec::Gh;
use crate::forge::intake::{Event, Item, ItemKind, Node, Reading};
use crate::{Error, Result, Settings};

fn connection(kind: ItemKind) -> &'static str {
    match kind {
        ItemKind::Issue => "issues",
        ItemKind::Pr => "pullRequests",
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GqlEvent {
    id: String,
    #[serde(rename = "createdAt")]
    at: DateTime<Utc>,
}

impl From<GqlEvent> for Event {
    fn from(e: GqlEvent) -> Self {
        Event { id: e.id, at: e.at }
    }
}

#[derive(Deserialize)]
struct Nodes<T> {
    nodes: Vec<T>,
}

#[derive(Deserialize)]
struct Label {
    name: String,
}

#[derive(Deserialize)]
struct Author {
    login: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Count {
    total_count: u64,
}

/// One item of an `issues` or `pullRequests` connection.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GqlNode {
    #[serde(flatten)]
    created: GqlEvent,
    number: u64,
    title: String,
    updated_at: DateTime<Utc>,
    timeline_items: Nodes<GqlEvent>,
    labels: Nodes<Label>,
    assignees: Count,
    review_requests: Option<Count>,
    author: Option<Author>,
    #[serde(default)]
    is_cross_repository: bool,
    head_ref_name: Option<String>,
}

impl From<GqlNode> for Node {
    fn from(n: GqlNode) -> Self {
        Node {
            created: n.created.into(),
            reopened: n.timeline_items.nodes.into_iter().last().map(Event::from),
            number: n.number,
            title: n.title,
            updated_at: n.updated_at,
            labels: n.labels.nodes.into_iter().map(|l| l.name).collect(),
            assigned: n.assignees.total_count > 0,
            review_requested: n.review_requests.is_some_and(|r| r.total_count > 0),
            author: n.author.map(|a| a.login),
            cross_repository: n.is_cross_repository,
            head_branch: n.head_ref_name,
        }
    }
}

struct Scan<'a> {
    repo: &'a str,
    kind: ItemKind,
    after: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageInfo {
    has_next_page: bool,
    end_cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page {
    page_info: PageInfo,
    nodes: Vec<GqlNode>,
}

fn query(scans: &[Scan<'_>]) -> String {
    let mut vars = String::from("$owner: String!");
    let mut fields = String::new();
    for (i, scan) in scans.iter().enumerate() {
        let _ = write!(vars, ", $repo{i}: String!");
        let mut after = String::new();
        if scan.after.is_some() {
            let _ = write!(vars, ", $after{i}: String!");
            after = format!(", after: $after{i}");
        }
        let _ = writeln!(
            fields,
            "  r{i}: repository(owner: $owner, name: $repo{i}) {{
    items: {}(states: OPEN, first: 50, orderBy: {{field: UPDATED_AT, direction: DESC}}{after}) {{
      pageInfo {{ hasNextPage endCursor }}
      nodes {{
        id number title createdAt updatedAt author {{ login }} {}
        assignees {{ totalCount }}
        labels(first: 100) {{ nodes {{ name }} }}
        timelineItems(last: 1, itemTypes: [REOPENED_EVENT]) {{ nodes {{ ... on ReopenedEvent {{ id createdAt }} }} }}
      }}
    }}
  }}",
            connection(scan.kind),
            match scan.kind {
                ItemKind::Issue => "",
                ItemKind::Pr => "isCrossRepository headRefName reviewRequests { totalCount }",
            }
        );
    }
    format!("query Intake({vars}) {{\n  rateLimit {{ cost remaining resetAt limit }}\n{fields}}}")
}

/// Walk both connections down to the cursor, batching the first pages and any
/// overflow. The cursor advances only after every configured repo was read.
pub(crate) async fn read<G: Gh>(gh: &G, s: &Settings, from: DateTime<Utc>) -> Result<Reading> {
    let mut scans: Vec<_> = s
        .repos
        .iter()
        .flat_map(|repo| {
            [ItemKind::Issue, ItemKind::Pr].map(|kind| Scan {
                repo,
                kind,
                after: None,
            })
        })
        .collect();
    let mut items = BTreeMap::new();
    let mut cost = 0;
    loop {
        let q = query(&scans);
        let mut vars = vec![("owner".to_string(), s.owner.clone())];
        for (i, scan) in scans.iter().enumerate() {
            vars.push((format!("repo{i}"), scan.repo.to_string()));
            if let Some(after) = &scan.after {
                vars.push((format!("after{i}"), after.clone()));
            }
        }
        let vars: Vec<_> = vars.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
        let pages = exec::graphql_pages(gh, &q, &vars, false, Some(s.hold_below)).await?;
        let data = &pages[0]["data"];
        let mut rate = parse_rate(data)?;
        cost += rate.cost;
        rate.cost = cost;
        let mut next = Vec::new();
        for (i, mut scan) in scans.into_iter().enumerate() {
            let response = |msg: String| Error::Response {
                what: format!("intake {} {}", s.full(scan.repo), connection(scan.kind)),
                msg,
            };
            let page: Page = serde_json::from_value(data[format!("r{i}")]["items"].clone())
                .map_err(|e| response(e.to_string()))?;
            let recent = page.nodes.last().is_none_or(|n| n.updated_at >= from);
            for node in page.nodes.into_iter().filter(|n| n.updated_at >= from) {
                let key = (scan.repo, node.number);
                let item = Item {
                    repo: scan.repo.into(),
                    kind: scan.kind,
                    node: node.into(),
                };
                items.entry(key).or_insert(item);
            }
            if recent && page.page_info.has_next_page {
                let after = page
                    .page_info
                    .end_cursor
                    .filter(|cursor| !cursor.is_empty() && scan.after.as_ref() != Some(cursor))
                    .ok_or_else(|| response("pagination did not advance".into()))?;
                scan.after = Some(after);
                next.push(scan);
            }
        }
        if next.is_empty() || rate.low(s.hold_below) {
            return Ok(Reading {
                rate,
                items: next.is_empty().then(|| items.into_values().collect()),
            });
        }
        scans = next;
    }
}
