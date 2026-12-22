//! GitHub request counts by caller and endpoint (hgl-ai#753).
//!
//! Every `gh` run of [`crate::exec::GhCli`] is counted once, under the process's caller label,
//! the stage that made it, and a bounded endpoint template. Nothing from a request is kept
//! except that template: owners, repositories, numbers, branches, queries and bodies never
//! reach a key. A `304 Not Modified` is counted apart: it does not cost REST quota.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use tokio::time::Instant;

/// Most distinct keys held; later ones count under [`OVERFLOW`].
const MAX_KEYS: usize = 512;
const OVERFLOW: &str = "other";

/// What GitHub answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Outcome {
    Ok,
    /// A conditional request answered `304`: no quota used.
    NotModified,
    Failed,
}

impl Outcome {
    fn name(self) -> &'static str {
        match self {
            Outcome::Ok => "ok",
            Outcome::NotModified => "not_modified",
            Outcome::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    caller: String,
    stage: &'static str,
    call: String,
    outcome: Outcome,
}

/// One line of a report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub caller: String,
    pub stage: &'static str,
    pub call: String,
    pub outcome: &'static str,
    pub count: u64,
}

#[derive(Default)]
struct Counts {
    total: BTreeMap<Key, u64>,
    reported: BTreeMap<Key, u64>,
}

fn counts() -> &'static Mutex<Counts> {
    static COUNTS: OnceLock<Mutex<Counts>> = OnceLock::new();
    COUNTS.get_or_init(Mutex::default)
}

static CALLER: OnceLock<String> = OnceLock::new();

tokio::task_local! {
    static STAGE: &'static str;
}

/// The label of this process's calls, once: a role and a command, from a fixed vocabulary
/// (`controller gh coord`), never from request data. A later call is ignored.
pub fn set_caller(label: &str) {
    let clean: String = label
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '-' | '_'))
        .take(48)
        .collect();
    let _ = CALLER.set(clean);
}

/// Count the calls `work` makes under `stage` (a fixed name such as `routing`).
pub async fn stage<F: Future>(stage: &'static str, work: F) -> F::Output {
    STAGE.scope(stage, work).await
}

/// Calls and time by sub-phase and repository.
type Spent = BTreeMap<(&'static str, String), (u32, Duration)>;

/// Time by sub-phase and repository in one pass of a round phase (hgl-ai#3047). Each gets
/// one line when the pass ends, also when it fails or is cancelled.
pub struct Spans {
    phase: &'static str,
    /// Shorter spans are not logged: a loop that looks every few seconds stays quiet.
    least: Duration,
    spent: Mutex<Spent>,
}

struct Span<'a> {
    spans: &'a Spans,
    key: (&'static str, String),
    started: Instant,
}

impl Drop for Span<'_> {
    fn drop(&mut self) {
        let mut spent = self.spans.spent.lock().unwrap_or_else(|e| e.into_inner());
        let (calls, total) = spent.entry(self.key.clone()).or_default();
        *calls += 1;
        *total += self.started.elapsed();
    }
}

impl Spans {
    pub fn new(phase: &'static str, least: Duration) -> Spans {
        Spans {
            phase,
            least,
            spent: Mutex::default(),
        }
    }

    /// Charge `work` to `part` of `repo` (`-`: work for every repository). Boxed by the
    /// caller: a debug build would copy an inline future into its poll frame more than once.
    pub async fn time<F: Future>(
        &self,
        part: &'static str,
        repo: &str,
        work: Pin<Box<F>>,
    ) -> F::Output {
        let _span = Span {
            spans: self,
            key: (part, repo.to_owned()),
            started: Instant::now(),
        };
        work.await
    }

    /// Sub-phase, repository, calls and time of each span to log, longest first.
    pub fn lines(&self) -> Vec<(&'static str, String, u32, Duration)> {
        let spent = self.spent.lock().unwrap_or_else(|e| e.into_inner());
        let mut lines: Vec<_> = spent
            .iter()
            .filter(|(_, (_, total))| *total >= self.least)
            .map(|((part, repo), (calls, total))| (*part, repo.clone(), *calls, *total))
            .collect();
        lines.sort_by_key(|line| std::cmp::Reverse(line.3));
        lines
    }
}

impl Drop for Spans {
    fn drop(&mut self) {
        for (part, repo, calls, total) in self.lines() {
            tracing::info!(
                target: "hgl_ai_gh::meter",
                phase = self.phase,
                part,
                repo,
                calls,
                elapsed_ms = total.as_millis() as u64,
                "coordinator sub-phase"
            );
        }
    }
}

/// Count one run of `gh` with these arguments.
pub fn record(args: &[String], outcome: Outcome) {
    let call = label(args);
    let caller = CALLER.get().map_or("-", String::as_str);
    let stage = STAGE.try_with(|s| *s).unwrap_or("-");
    let Ok(mut c) = counts().lock() else { return };
    let mut key = Key {
        caller: caller.into(),
        stage,
        call,
        outcome,
    };
    if !c.total.contains_key(&key) && c.total.len() >= MAX_KEYS {
        key.call = OVERFLOW.into();
    }
    *c.total.entry(key).or_default() += 1;
}

/// What this process has counted in all for `call` with `outcome`.
#[cfg(any(test, feature = "test-util"))]
pub fn total(call: &str, outcome: Outcome) -> u64 {
    let c = counts().lock().unwrap();
    c.total
        .iter()
        .filter(|(k, _)| k.call == call && k.outcome == outcome)
        .map(|(_, n)| n)
        .sum()
}

/// The counts since the last report, largest first.
pub fn take_report() -> Vec<Line> {
    let Ok(mut c) = counts().lock() else {
        return Vec::new();
    };
    let mut lines: Vec<Line> = c
        .total
        .iter()
        .filter_map(|(k, n)| {
            let count = n - c.reported.get(k).copied().unwrap_or(0);
            (count > 0).then(|| Line {
                caller: k.caller.clone(),
                stage: k.stage,
                call: k.call.clone(),
                outcome: k.outcome.name(),
                count,
            })
        })
        .collect();
    c.reported = c.total.clone();
    lines.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.call.cmp(&b.call)));
    lines
}

/// Log the counts since the last report at `info` (target `hgl_ai_gh::meter`): the top
/// `limit` keys, then one total line, as quota-costing and free (`304`) calls.
pub fn log_report(limit: usize) {
    let lines = take_report();
    if lines.is_empty() {
        return;
    }
    let free: u64 = lines
        .iter()
        .filter(|l| l.outcome == "not_modified")
        .map(|l| l.count)
        .sum();
    let all: u64 = lines.iter().map(|l| l.count).sum();
    for l in lines.iter().take(limit) {
        tracing::info!(
            target: "hgl_ai_gh::meter",
            caller = %l.caller, stage = l.stage, call = %l.call, outcome = l.outcome,
            count = l.count, "GitHub calls"
        );
    }
    tracing::info!(
        target: "hgl_ai_gh::meter",
        total = all, not_modified = free, keys = lines.len(), "GitHub calls since the last report"
    );
}

/// The words of a call that name no private data: `GET repos/:o/:r/pulls/:n`,
/// `graphql SeatClosingIssues`, `cli run view`.
fn label(args: &[String]) -> String {
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    if a.first() != Some(&"api") {
        let words: Vec<&str> = a
            .iter()
            .take(2)
            .copied()
            .filter(|w| w.bytes().all(|b| b.is_ascii_lowercase() || b == b'-'))
            .collect();
        return format!("cli {}", words.join(" ")).trim_end().to_string();
    }
    let mut method = None;
    let mut has_fields = false;
    let mut path = None;
    let mut query = None;
    let mut i = 1;
    while i < a.len() {
        match a[i] {
            "-X" | "--method" => {
                method = a.get(i + 1).map(|m| m.to_ascii_uppercase());
                i += 1;
            }
            "-f" | "-F" | "--field" | "--raw-field" => {
                if let Some(q) = a.get(i + 1).and_then(|v| v.strip_prefix("query=")) {
                    query = Some(q);
                }
                has_fields = true;
                i += 1;
            }
            "--input" => {
                has_fields = true;
                i += 1;
            }
            "-H" | "--header" | "--hostname" | "-q" | "--jq" | "-t" | "--template" | "--cache"
            | "--preview" | "-p" => i += 1,
            "--" => {
                path = a.get(i + 1).copied();
                break;
            }
            s if s.starts_with('-') => {}
            s => path = path.or(Some(s)),
        }
        i += 1;
    }
    let Some(path) = path else {
        return "api".into();
    };
    if path == "graphql" {
        return format!("graphql {}", operation(query.unwrap_or("")));
    }
    let method = method.unwrap_or_else(|| if has_fields { "POST" } else { "GET" }.into());
    format!("{method} {}", endpoint(path))
}

/// The operation name of a GraphQL query, or `anonymous`.
fn operation(query: &str) -> String {
    let name = query
        .trim_start()
        .strip_prefix("query ")
        .or_else(|| query.trim_start().strip_prefix("mutation "))
        .map(|q| q.split(['(', '{', ' ']).next().unwrap_or(""))
        .unwrap_or("");
    if !name.is_empty() && name.len() <= 40 && name.bytes().all(|b| b.is_ascii_alphanumeric()) {
        name.into()
    } else {
        "anonymous".into()
    }
}

/// Words that may appear in an endpoint template as they are.
const WORDS: &[&str] = &[
    "repos",
    "issues",
    "pulls",
    "comments",
    "labels",
    "commits",
    "check-runs",
    "check-suites",
    "status",
    "statuses",
    "compare",
    "branches",
    "git",
    "ref",
    "refs",
    "heads",
    "tags",
    "trees",
    "blobs",
    "merge",
    "merge-async",
    "update-branch",
    "reviews",
    "files",
    "timeline",
    "events",
    "actions",
    "runs",
    "jobs",
    "artifacts",
    "logs",
    "contents",
    "releases",
    "assets",
    "latest",
    "rate_limit",
    "user",
    "orgs",
    "search",
    "dispatches",
    "requested_reviewers",
    "assignees",
    "collaborators",
    "permission",
    "protection",
    "rulesets",
    "rules",
    "hooks",
    "deployments",
    "milestones",
    "installation",
    "repositories",
    "app",
    "installations",
    "access_tokens",
    "attempts",
    "rerun",
    "cancel",
    "workflows",
    "pages",
    "branch-protection",
    "reactions",
];

/// An endpoint with its owner, repository, numbers, hashes and names replaced:
/// `repos/:o/:r/pulls/:n/files`. Only words of [`WORDS`] and the query's parameter names
/// (never their values) are kept.
pub fn endpoint(path: &str) -> String {
    let path = path
        .strip_prefix("https://api.github.com/")
        .unwrap_or(path)
        .trim_start_matches('/');
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    let mut out: Vec<String> = Vec::new();
    let mut segments = path.split('/').filter(|s| !s.is_empty());
    for (i, seg) in segments.by_ref().take(MAX_SEGMENTS).enumerate() {
        let after_repos = out.first().is_some_and(|f| f == "repos");
        out.push(match (i, after_repos) {
            (1, true) => ":o".into(),
            (2, true) => ":r".into(),
            _ if WORDS.contains(&seg) => seg.into(),
            _ if seg.bytes().all(|b| b.is_ascii_digit()) => ":n".into(),
            _ if seg.len() >= 7 && seg.bytes().all(|b| b.is_ascii_hexdigit()) => ":sha".into(),
            _ => ":x".into(),
        });
    }
    if segments.next().is_some() {
        out.push("…".into());
    }
    // A name outside the list is one `*`, however many there are.
    let mut names: Vec<&str> = query
        .split('&')
        .filter_map(|p| p.split('=').next())
        .filter(|n| !n.is_empty())
        .map(|n| if QUERY_KEYS.contains(&n) { n } else { "*" })
        .collect();
    names.sort_unstable();
    names.dedup();
    let mut text = out.join("/");
    if !names.is_empty() {
        text.push('?');
        text.push_str(&names.join("&"));
    }
    // The bounds above keep it far below this; the cap is the last word.
    text.chars().take(MAX_LABEL).collect()
}

/// Most path segments of an endpoint kept, and most characters of a label.
const MAX_SEGMENTS: usize = 8;
const MAX_LABEL: usize = 120;

/// The query parameters whose names a key may carry.
const QUERY_KEYS: &[&str] = &[
    "per_page",
    "page",
    "state",
    "head",
    "base",
    "sort",
    "direction",
    "since",
    "event",
    "ref",
    "sha",
    "path",
    "branch",
    "status",
    "name",
    "labels",
    "creator",
    "assignee",
    "milestone",
    "q",
    "order",
    "filter",
    "per",
];

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn endpoints_keep_words_and_drop_names() {
        assert_eq!(
            endpoint("repos/acme/widgets/pulls/7/files?per_page=100&page=2"),
            "repos/:o/:r/pulls/:n/files?page&per_page"
        );
        assert_eq!(
            endpoint("https://api.github.com/repos/acme/widgets/git/ref/heads/secret-branch"),
            "repos/:o/:r/git/ref/heads/:x"
        );
        assert_eq!(
            endpoint("repos/acme/widgets/commits/0123456789abcdef0123456789abcdef01234567/status"),
            "repos/:o/:r/commits/:sha/status"
        );
        // A value is never kept, even where a parameter name is.
        assert_eq!(
            endpoint("repos/acme/widgets/pulls?head=acme:secret&state=open"),
            "repos/:o/:r/pulls?head&state"
        );
    }

    /// A deep path with an unlisted query name is one short key (review of #757, P2).
    #[test]
    fn a_label_is_bounded_and_its_query_names_listed() {
        let deep = format!(
            "repos/o/r/{}?privatefixture=1&per_page=1&other=2",
            "x/".repeat(1000)
        );
        let e = endpoint(&deep);
        assert!(e.chars().count() <= MAX_LABEL, "{e}");
        assert!(!e.contains("privatefixture") && !e.contains("other"), "{e}");
        assert_eq!(
            endpoint("repos/o/r/pulls?privatefixture=1&per_page=1"),
            "repos/:o/:r/pulls?*&per_page"
        );
        let long: String = "a".repeat(5000);
        assert!(label(&args(&["api", "-X", "PUT", &long])).chars().count() <= MAX_LABEL + 8);
    }

    #[test]
    fn labels_name_method_and_operation_only() {
        assert_eq!(
            label(&args(&["api", "--include", "repos/o/r/issues/9"])),
            "GET repos/:o/:r/issues/:n"
        );
        assert_eq!(
            label(&args(&[
                "api",
                "--method",
                "GET",
                "--hostname",
                "github.com",
                "--",
                "repos/o/r/pulls/9"
            ])),
            "GET repos/:o/:r/pulls/:n"
        );
        assert_eq!(
            label(&args(&[
                "api",
                "-X",
                "PUT",
                "repos/o/r/pulls/9/merge",
                "-f",
                "sha=abc"
            ])),
            "PUT repos/:o/:r/pulls/:n/merge"
        );
        assert_eq!(
            label(&args(&[
                "api",
                "graphql",
                "--include",
                "-f",
                "query=query Backlog($a:String){x}",
                "-f",
                "a=private"
            ])),
            "graphql Backlog"
        );
        assert_eq!(label(&args(&["run", "view", "123456"])), "cli run view");
        assert_eq!(
            label(&args(&["auth", "status", "--hostname"])),
            "cli auth status"
        );
    }

    #[test]
    fn reports_hold_only_what_is_new() {
        let a = args(&["api", "repos/zz/zz/rulesets"]);
        record(&a, Outcome::Ok);
        record(&a, Outcome::NotModified);
        let first: Vec<_> = take_report()
            .into_iter()
            .filter(|l| l.call == "GET repos/:o/:r/rulesets")
            .collect();
        assert_eq!(first.iter().map(|l| l.count).sum::<u64>(), 2);
        record(&a, Outcome::NotModified);
        let second: Vec<_> = take_report()
            .into_iter()
            .filter(|l| l.call == "GET repos/:o/:r/rulesets")
            .collect();
        assert_eq!(second.len(), 1);
        assert_eq!((second[0].outcome, second[0].count), ("not_modified", 1));
    }

    #[tokio::test(start_paused = true)]
    async fn spans_sum_by_part_and_repository_and_keep_a_cancelled_one() {
        use tokio::time::advance;
        let spans = Spans::new("routing", Duration::from_secs(1));
        for (part, repo, secs) in [
            ("plan", "alpha", 2),
            ("plan", "beta", 1),
            ("plan", "alpha", 3),
            ("quick", "alpha", 0),
        ] {
            spans
                .time(part, repo, Box::pin(advance(Duration::from_secs(secs))))
                .await;
        }
        tokio::select! {
            biased;
            () = spans.time("trees", "-", Box::pin(std::future::pending())) => unreachable!(),
            () = advance(Duration::from_secs(9)) => {}
        }
        assert_eq!(
            spans.lines(),
            [
                ("trees", "-".to_owned(), 1, Duration::from_secs(9)),
                ("plan", "alpha".to_owned(), 2, Duration::from_secs(5)),
                ("plan", "beta".to_owned(), 1, Duration::from_secs(1)),
            ]
        );
    }
}
