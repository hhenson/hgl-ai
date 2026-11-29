//! Evidence checks for the mechanical pre-check.

use crate::bot::{self, Comment, NoteState};
use crate::exec::Gh;
use crate::{Result, Settings, exec, gate, invalid};
use hgl_ai_bus::Bus;
use hgl_ai_proto::precheck::{Kind, Rule, RuleList, Status, StoredRules};
use regex::Regex;
use serde::Serialize;
use std::sync::LazyLock;

#[derive(Debug, Serialize)]
pub struct Finding {
    pub rule: &'static str,
    pub file: &'static str,
    pub line: Option<u64>,
    pub quote: &'static str,
    pub why: &'static str,
}

#[derive(Debug, Serialize)]
pub struct Assessment {
    pub repo: String,
    pub pr: u64,
    pub head: String,
    #[serde(skip)]
    pub main: String,
    pub rules_version: u64,
    pub model: &'static str,
    pub verdict: &'static str,
    pub findings: Vec<Finding>,
}

fn finding(rule: &'static str, why: &'static str) -> Finding {
    Finding {
        rule,
        file: "",
        line: None,
        quote: "",
        why,
    }
}

/// Read the rule snapshot and GitHub evidence without making any writes.
pub async fn evaluate<G: Gh>(
    gh: &G,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    pr: u64,
    head: &str,
) -> Result<Assessment> {
    if !s.repos.iter().any(|r| r == repo)
        || pr == 0
        || head.len() != 40
        || !head.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(invalid(
            "invalid repository, pull request number or full head",
        ));
    }
    let rules = Rules::read(bus).await?;
    evaluate_rules(gh, s, bus, repo, pr, head, &rules).await
}

pub(crate) async fn evaluate_rules<G: Gh>(
    gh: &G,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    pr: u64,
    head: &str,
    rules: &Rules,
) -> Result<Assessment> {
    let full = s.full(repo);
    let enabled = |id| rules.enabled(id, repo, &full);
    for rule in &rules.rules {
        if enabled(&rule.id)
            && ![
                "PC-1", "PC-2", "PC-3", "PC-4", "PC-5", "PC-6", "PC-7", "PC-8",
            ]
            .contains(&rule.id.as_str())
        {
            return Err(invalid(format!(
                "enabled mechanical rule {} has no implementation",
                rule.id
            )));
        }
    }
    let pull = gate::fetch_pr(gh, s, repo, pr)
        .await
        .map_err(crate::redacted_gh_error("could not read pull request"))?;
    let main = gate::main_head(gh, s, repo)
        .await
        .map_err(crate::redacted_gh_error("could not read main"))?;
    hgl_ai_proto::check_head(&main).map_err(|_| invalid("invalid main head"))?;
    if !pull.head.eq_ignore_ascii_case(head) {
        return Err(invalid("pull request head changed"));
    }
    let mut findings = Vec::new();
    let comments = if ["PC-1", "PC-3", "PC-4", "PC-5", "PC-7"]
        .iter()
        .any(|id| enabled(id))
    {
        let values = exec::get_list(
            gh,
            &format!("repos/{full}/issues/{pr}/comments?per_page=100"),
        )
        .await
        .map_err(crate::redacted_gh_error(
            "could not read pull request comments",
        ))?;
        if values.iter().any(|v| {
            v.pointer("/user/login").and_then(|x| x.as_str()).is_none()
                || v.get("body").and_then(|x| x.as_str()).is_none()
                || v.get("created_at").and_then(|x| x.as_str()).is_none()
        }) {
            return Err(invalid("incomplete pull request comments"));
        }
        values.iter().map(Comment::from_rest).collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let ready = standing_ready(&comments, &s.note_authors, &pull.head);
    let latest_ready = comments
        .iter()
        .filter(|c| {
            bot::is_note_author(&c.author, &s.note_authors)
                && bot::note_state(std::slice::from_ref(*c)) == Some(NoteState::Ready)
        })
        .max_by_key(|c| &c.created_at);
    if enabled("PC-1") && exact_ready(&comments, &s.note_authors, &pull.head).is_none() {
        findings.push(finding(
            "PC-1",
            "No standing Ready from an allowed author names the full current head.",
        ));
    }
    if enabled("PC-5") && !ready.is_some_and(|c| ready_fields(&c.body)) {
        findings.push(finding(
            "PC-5",
            "Ready must name family, model and validation scope.",
        ));
    }
    if enabled("PC-7") && bot_misuse(&comments, &s.note_authors, &s.owner) {
        findings.push(finding(
            "PC-7",
            "A note author requested bot review or blocked on a pending bot round.",
        ));
    }
    if enabled("PC-2") {
        if pull.state != "open"
            || pull.merged
            || pull.base != "main"
            || pull.mergeable == Some(false)
        {
            findings.push(finding(
                "PC-2",
                "The pull request is not known to merge cleanly into main.",
            ));
        } else if pull.mergeable.is_none() {
            return Err(invalid("GitHub is still computing mergeability; retry"));
        } else {
            let comparison = exec::get(gh, &format!("repos/{full}/compare/{}...{main}", pull.head))
                .await
                .map_err(crate::redacted_gh_error("could not compare head and main"))?;
            let behind = comparison
                .get("ahead_by")
                .and_then(|v| v.as_u64())
                .ok_or_else(|| invalid("incomplete head and main comparison"))?;
            if behind > 0 {
                let feature =
                    exec::get(gh, &format!("repos/{full}/compare/{main}...{}", pull.head))
                        .await
                        .map_err(crate::redacted_gh_error("could not compare main and head"))?;
                if overlapping_crates(&comparison, &feature, &s.gate_rules(repo).global_paths)? {
                    let names = s.gate_rules(repo).verdicts;
                    let mut passed = !names.is_empty();
                    for name in names {
                        let state = crate::builds::verdict_state(
                            Some(bus),
                            None,
                            repo,
                            pr,
                            &name,
                            &pull.head,
                            &main,
                        )
                        .await?;
                        passed &= matches!(state, crate::builds::VerdictState::Pass(_));
                    }
                    if !passed {
                        findings.push(finding("PC-2", "Main changed a touched crate; a passing build of this head on current main is required."));
                    }
                }
            }
        }
    }
    if enabled("PC-6") {
        let query = format!(
            "query($owner: String!, $name: String!, $endCursor: String) {{ repository(owner: $owner, name: $name) {{ pullRequest(number: {pr}) {{ reviewThreads(first: 100, after: $endCursor) {{ pageInfo {{ hasNextPage endCursor }} nodes {{ isResolved comments(first: 100) {{ totalCount nodes {{ author {{ login }} originalCommit {{ oid }} commit {{ oid }} }} }} }} }} }} }} }}"
        );
        let pages = exec::graphql(
            gh,
            &query,
            &[("owner", s.owner.clone()), ("name", repo.into())],
            true,
        )
        .await
        .map_err(crate::redacted_gh_error("could not read review threads"))?;
        if bot_threads_open(&pages, &s.review_bot, &s.note_authors, &pull.head)? {
            findings.push(finding(
                "PC-6",
                "A bot review thread is unresolved or has no reply.",
            ));
        }
    }
    if enabled("PC-4") || enabled("PC-8") {
        let diff = exec::get_raw(
            gh,
            &format!("repos/{full}/pulls/{pr}"),
            "application/vnd.github.v3.diff",
        )
        .await
        .map_err(crate::redacted_gh_error("could not read pull request diff"))?;
        if diff.len() > 16 * 1024 * 1024 {
            return Err(invalid("pull request diff exceeds pre-check limit"));
        }
        if enabled("PC-4") {
            let raw = exec::get(gh, &format!("repos/{full}/pulls/{pr}"))
                .await
                .map_err(crate::redacted_gh_error("could not read pull request text"))?;
            if raw
                .pointer("/head/sha")
                .and_then(|v| v.as_str())
                .is_none_or(|sha| !sha.eq_ignore_ascii_case(&pull.head))
            {
                return Err(invalid("pull request head changed"));
            }
            let text = [
                raw.get("title").and_then(|v| v.as_str()).unwrap_or(""),
                raw.get("body").and_then(|v| v.as_str()).unwrap_or(""),
                raw.pointer("/head/ref")
                    .and_then(|v| v.as_str())
                    .unwrap_or(""),
                latest_ready.map_or("", |c| c.body.as_str()),
            ];
            if text.iter().any(|t| sensitive(t))
                || added_lines(&diff).any(|(_, line)| sensitive(line))
            {
                findings.push(finding("PC-4", "Potential secret, host detail or local path in pull request text or added lines."));
            }
        }
        if enabled("PC-8") && unsafe_test_diff(&diff) {
            findings.push(finding(
                "PC-8",
                "A test may write outside scratch or bind a fixed port.",
            ));
        }
    }
    if enabled("PC-3") {
        let remote = s.clone_url_for(repo);
        if !merge_shape(
            &remote,
            &pull.head,
            &main,
            ready.map_or("", |c| c.body.as_str()),
        )
        .await?
        {
            findings.push(finding(
                "PC-3",
                "A merge of main contains changes outside its listed conflicts.",
            ));
        }
    }
    let latest = gate::fetch_pr(gh, s, repo, pr)
        .await
        .map_err(crate::redacted_gh_error("could not recheck pull request"))?;
    let latest_main = gate::main_head(gh, s, repo)
        .await
        .map_err(crate::redacted_gh_error("could not recheck main"))?;
    if !latest.head.eq_ignore_ascii_case(&pull.head) || !latest_main.eq_ignore_ascii_case(&main) {
        return Err(invalid("head or main changed during pre-check"));
    }
    Ok(Assessment {
        repo: repo.into(),
        pr,
        head: pull.head,
        main,
        rules_version: rules.revision,
        model: "",
        verdict: if findings.is_empty() {
            "pass"
        } else {
            "findings"
        },
        findings,
    })
}

fn overlapping_crates(
    main: &serde_json::Value,
    feature: &serde_json::Value,
    global_paths: &[String],
) -> Result<bool> {
    fn paths(value: &serde_json::Value) -> Result<Vec<&str>> {
        let files = value
            .get("files")
            .and_then(|v| v.as_array())
            .ok_or_else(|| invalid("incomplete comparison files"))?;
        // GitHub's compare API limits the file list to 300; equality might be truncated.
        if files.len() >= 300 {
            return Err(invalid("comparison file limit reached"));
        }
        let mut paths = Vec::new();
        for file in files {
            paths.push(
                file.get("filename")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| invalid("incomplete comparison files"))?,
            );
            if let Some(old) = file.get("previous_filename").and_then(|v| v.as_str()) {
                paths.push(old);
            }
        }
        Ok(paths)
    }
    fn project(path: &str) -> &str {
        if let Some(rest) = path.strip_prefix("crates/") {
            return rest.split('/').next().unwrap_or(rest);
        }
        path.split('/').next().unwrap_or(path)
    }
    let a = paths(main)?;
    let b = paths(feature)?;
    // Workspace-wide files may affect every crate.
    let global = |path: &str| {
        matches!(path, "Cargo.toml" | "Cargo.lock")
            || global_paths.iter().any(|prefix| {
                path == prefix
                    || path.starts_with(prefix)
                        && (prefix.ends_with('/')
                            || path.as_bytes().get(prefix.len()) == Some(&b'/'))
            })
    };
    Ok(a.iter().any(|p| global(p)) && !b.is_empty()
        || b.iter().any(|p| global(p)) && !a.is_empty()
        || a.iter().any(|p| b.iter().any(|q| project(p) == project(q))))
}

/// Replay merges against their recorded parents in an isolated bare repository. Git's
/// automatic result is compared with the committed tree; conflict paths must be named in
/// Ready, and no other paths may differ.
async fn merge_shape(remote: &str, head: &str, main: &str, ready: &str) -> Result<bool> {
    if [head, main]
        .iter()
        .any(|sha| sha.len() != 40 || !sha.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err(invalid("invalid merge-check commit"));
    }
    let dir = tempfile::tempdir().map_err(|_| invalid("could not create merge-check scratch"))?;
    git(
        dir.path(),
        &["init", "--bare", "--quiet", "--template="],
        None,
    )
    .await?;
    git(
        dir.path(),
        &[
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            "--",
            remote,
            head,
            main,
        ],
        None,
    )
    .await?;
    let list = git(
        dir.path(),
        &["rev-list", "--merges", head, &format!("^{main}")],
        None,
    )
    .await?;
    let commits =
        std::str::from_utf8(&list.stdout).map_err(|_| invalid("invalid merge history"))?;
    if commits.lines().count() > 1000 {
        return Err(invalid("merge history exceeds pre-check limit"));
    }
    for sha in commits.lines() {
        let info = git(dir.path(), &["show", "-s", "--format=%P", sha, "--"], None).await?;
        let info =
            std::str::from_utf8(&info.stdout).map_err(|_| invalid("invalid merge history"))?;
        let parents: Vec<_> = info.split_whitespace().collect();
        if parents.len() != 2 {
            return Ok(false);
        }
        let first_on_main = git(
            dir.path(),
            &["merge-base", "--is-ancestor", parents[0], main],
            None,
        )
        .await?;
        match first_on_main.status.code() {
            Some(0) => return Ok(false),
            Some(1) => {}
            _ => return Err(invalid("could not inspect merge ancestry")),
        }
        let ancestor = git(
            dir.path(),
            &["merge-base", "--is-ancestor", parents[1], main],
            None,
        )
        .await?;
        if ancestor.status.code() == Some(1) {
            continue;
        }
        if !ancestor.status.success() {
            return Err(invalid("could not inspect merge ancestry"));
        }
        let merge = git(
            dir.path(),
            &[
                "merge-tree",
                "--write-tree",
                "--name-only",
                "-z",
                parents[0],
                parents[1],
            ],
            Some(parents[0]),
        )
        .await?;
        if !matches!(merge.status.code(), Some(0 | 1)) {
            return Err(invalid("could not replay merge"));
        }
        let mut fields = merge.stdout.split(|b| *b == 0);
        let tree = std::str::from_utf8(fields.next().unwrap_or_default())
            .map_err(|_| invalid("invalid merge tree"))?;
        if tree.len() != 40 || !tree.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(invalid("invalid merge tree"));
        }
        let conflicts: Vec<&[u8]> = fields.take_while(|p| !p.is_empty()).collect();
        if merge.status.code() == Some(1) && conflicts.is_empty() {
            return Err(invalid("incomplete merge conflict list"));
        }
        let diff = git(
            dir.path(),
            &["diff", "--name-only", "-z", tree, sha, "--"],
            None,
        )
        .await?;
        if !diff.status.success() {
            return Err(invalid("could not compare merge tree"));
        }
        for path in diff.stdout.split(|b| *b == 0).filter(|p| !p.is_empty()) {
            if !conflicts.contains(&path) {
                return Ok(false);
            }
        }
        for path in conflicts {
            let path = std::str::from_utf8(path).map_err(|_| invalid("invalid conflict path"))?;
            if !mentions_path(ready, path) {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

fn mentions_path(text: &str, path: &str) -> bool {
    fn path_char(c: char) -> bool {
        c.is_alphanumeric() || matches!(c, '/' | '.' | '_' | '-')
    }
    text.match_indices(path).any(|(i, _)| {
        let mut after = text[i + path.len()..].chars();
        let next = after.next();
        let continues = match next {
            Some('.') => after.next().is_some_and(path_char),
            Some(c) => path_char(c),
            None => false,
        };
        !text[..i].chars().next_back().is_some_and(path_char) && !continues
    })
}

async fn git(
    dir: &std::path::Path,
    args: &[&str],
    attr: Option<&str>,
) -> Result<std::process::Output> {
    let mut cmd = tokio::process::Command::new("git");
    cmd.current_dir(dir)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_GRAFT_FILE")
        .env_remove("GIT_SHALLOW_FILE")
        .env_remove("GIT_ATTR_SOURCE")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_CONFIG_COUNT")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    if args.first() != Some(&"fetch") {
        cmd.env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", dir.join("no-git-config"))
            .env("GIT_ATTR_NOSYSTEM", "1")
            .args(["-c", "core.attributesFile=/dev/null"]);
    }
    if let Some(attr) = attr {
        cmd.arg(format!("--attr-source={attr}"));
    }
    let out = tokio::time::timeout(std::time::Duration::from_secs(60), cmd.args(args).output())
        .await
        .map_err(|_| invalid("merge check timed out"))?
        .map_err(|_| invalid("could not run merge check"))?;
    if !out.status.success() && !matches!(args.first(), Some(&"merge-tree" | &"merge-base")) {
        return Err(invalid("merge check failed"));
    }
    Ok(out)
}

fn added_lines(diff: &str) -> impl Iterator<Item = (&str, &str)> {
    let mut path = "";
    let mut in_hunk = false;
    diff.lines().filter_map(move |line| {
        if line.starts_with("diff --git ") {
            in_hunk = false;
            path = "";
            return None;
        }
        if line.starts_with("@@ ") {
            in_hunk = true;
            return None;
        }
        if !in_hunk && let Some(p) = line.strip_prefix("+++ b/") {
            path = p;
            return None;
        }
        if !in_hunk && (line.starts_with("--- ") || line.starts_with("+++ ")) {
            return None;
        }
        line.strip_prefix('+').map(|text| (path, text))
    })
}

// The model sees only bounded JSON. Drop private-key blocks across diff lines and mask
// known credential shapes and local home paths in both the inputs and the report.
static SENSITIVE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?is)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?(?:-----END [A-Z0-9 ]*PRIVATE KEY-----|\z)",
        r"|(?i:\b(?:github_pat_|gh[pousr]_|sk-(?:proj-|ant-)?|AIza)[A-Za-z0-9_-]{12,})",
        r"|\b(?:AKIA|ASIA)[A-Z0-9]{16}\b|\bS[UAON][A-Z2-7]{54,56}\b",
        r#"|(?i:\b(?:password|passwd|api[_-]?key|(?:access[_-]?)?token|secret|seed)["']?[ \t]*[:=][ \t]*)"#,
        r#"(?:"[^"\r\n]*"|'[^'\r\n]*'|[^\s,'";]+)"#,
        r"|(?i:\bBearer[ \t]+[A-Za-z0-9._~+/=-]{12,})",
        r#"|(?i:(?:/(?:home|Users)/|[A-Z]:\\Users\\)[^\s"'<>]+)"#,
        r"|(?i:\b(?:https?|nats|tls)://[^\s/:@]+:[^\s/@]+@)"
    ))
    .expect("credential patterns")
});

pub fn redact(s: &str) -> String {
    SENSITIVE.replace_all(s, "[redacted]").into_owned()
}

pub fn redact_patch(patch: &str) -> String {
    SENSITIVE
        .replace_all(patch, |capture: &regex::Captures<'_>| {
            let mut replacement = String::from("[redacted]");
            // Preserve the diff row markers and line count when a secret spans rows.
            for row in capture[0].split('\n').skip(1) {
                replacement.push('\n');
                if let Some(marker @ (' ' | '+' | '-')) = row.chars().next() {
                    replacement.push(marker);
                }
                replacement.push_str("[redacted]");
            }
            replacement
        })
        .into_owned()
}

pub(crate) fn sensitive(text: &str) -> bool {
    static PATTERNS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?:/Users/[a-zA-Z0-9_.-]+\b|(?i:/home/[a-z0-9_.-]+\b|/t{1}mp/[a-z0-9_.-]+|[a-z]:\\users\\[a-z0-9_.-]+|\bgh[pousr]_[a-z0-9]{20,}\b|\bgithub_pat_[a-z0-9_]{20,}\b|\bsk-(?:proj-)?[a-z0-9_-]{20,}\b|\bAKIA[A-Z0-9]{16}\b|-----BEGIN (?:RSA |EC |OPENSSH )?PRIVATE KEY-----))").unwrap()
    });
    PATTERNS.is_match(text)
}

fn test_path(path: &str) -> bool {
    path.split('/')
        .any(|part| part == "tests" || part == "test")
        || path.ends_with("_test.rs")
        || path.ends_with("_tests.rs")
        || path.ends_with("tests.rs")
}

fn unsafe_test_line(line: &str) -> bool {
    static PATTERNS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"(?i)(?:/t{1}mp/|/var/(?:run|lib)/|/run/user/|\bvar(?:_os)?\s*\(\s*\"XDG_RUNTIME_DIR\"|\b(?:write|create_dir|create_dir_all|File::create)\s*\(\s*\"(?:\./|src/|tests/))"#).unwrap()
    });
    static PORT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r#"(?i)(?:127\.0\.0\.1|localhost|0\.0\.0\.0)(?::|\"\s*,\s*)[1-9][0-9]{1,4}\b"#,
        )
        .unwrap()
    });
    static BIND: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)\b(?:bind|listen)\s*\(").unwrap());
    PATTERNS.is_match(line) || (BIND.is_match(line) && PORT.is_match(line))
}

fn unsafe_test_diff(diff: &str) -> bool {
    let mut in_test = false;
    for line in diff.lines() {
        if line.starts_with("diff --git ") {
            in_test = false;
        }
        if let Some(path) = line.strip_prefix("+++ b/") {
            in_test = test_path(path);
            continue;
        }
        if line.starts_with("@@ ")
            && line
                .split_once("@@ ")
                .and_then(|(_, tail)| tail.split_once(" @@"))
                .is_some_and(|(_, context)| {
                    context.contains("mod tests") || context.contains("fn test_")
                })
        {
            in_test = true;
        }
        let content = line
            .strip_prefix('+')
            .or_else(|| line.strip_prefix(' '))
            .unwrap_or("")
            .trim_start();
        if content.starts_with("#[cfg(test)]")
            || content.starts_with("#[test]")
            || content.starts_with("#[tokio::test]")
        {
            in_test = true;
        }
        if in_test && line.starts_with('+') && !line.starts_with("+++") && unsafe_test_line(line) {
            return true;
        }
    }
    false
}

fn bot_threads_open(
    pages: &[serde_json::Value],
    bot_login: &str,
    authors: &[String],
    head: &str,
) -> Result<bool> {
    let mut open = false;
    if pages.is_empty() {
        return Err(invalid("incomplete review threads"));
    }
    for (i, page) in pages.iter().enumerate() {
        let threads = page
            .pointer("/data/repository/pullRequest/reviewThreads")
            .ok_or_else(|| invalid("incomplete review threads"))?;
        let nodes = threads
            .get("nodes")
            .and_then(|v| v.as_array())
            .ok_or_else(|| invalid("incomplete review threads"))?;
        let has_next = threads
            .pointer("/pageInfo/hasNextPage")
            .and_then(|v| v.as_bool())
            .ok_or_else(|| invalid("incomplete review threads"))?;
        if has_next != (i + 1 < pages.len()) {
            return Err(invalid("incomplete review threads"));
        }
        for thread in nodes {
            let resolved = thread
                .get("isResolved")
                .and_then(|v| v.as_bool())
                .ok_or_else(|| invalid("incomplete review threads"))?;
            let count = thread
                .pointer("/comments/totalCount")
                .and_then(|v| v.as_u64())
                .ok_or_else(|| invalid("incomplete review threads"))?;
            let comments = thread
                .pointer("/comments/nodes")
                .and_then(|v| v.as_array())
                .ok_or_else(|| invalid("incomplete review threads"))?;
            if count != comments.len() as u64 || comments.is_empty() {
                return Err(invalid("incomplete review thread comments"));
            }
            let first = &comments[0];
            let Some(author) = first.pointer("/author/login").and_then(|v| v.as_str()) else {
                continue;
            };
            if !bot::is_bot(author, bot_login) {
                continue;
            }
            let commit = first
                .pointer("/originalCommit/oid")
                .or_else(|| first.pointer("/commit/oid"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| invalid("bot thread has no commit"))?;
            hgl_ai_proto::check_head(commit).map_err(|_| invalid("invalid bot thread commit"))?;
            if commit.eq_ignore_ascii_case(head) {
                continue;
            }
            let replied = comments
                .iter()
                .skip(1)
                .filter_map(|c| c.pointer("/author/login").and_then(|v| v.as_str()))
                .any(|login| !bot::is_bot(login, bot_login) && bot::is_note_author(login, authors));
            if !resolved || !replied {
                open = true;
            }
        }
    }
    Ok(open)
}

fn ready_fields(body: &str) -> bool {
    let family = regex::Regex::new(r"(?i)(?:\[(?:codex|claude|gemini|gpt|openai|anthropic|google)\]|\bfamily\s*[:=]\s*[a-z0-9_-]+|\b(?:claude|gemini|gpt|openai|anthropic|google|codex)(?:\s|[,)]|$))").unwrap().is_match(body);
    let model = regex::Regex::new(r"(?i)\b(?:gpt-[a-z0-9][a-z0-9.-]*|claude-[a-z0-9][a-z0-9.-]*|gemini-[a-z0-9][a-z0-9.-]*|(?:claude|gemini|gpt)\s+[a-z0-9. -]*[0-9][a-z0-9. -]*|model\s*[:=]\s*[a-z0-9][a-z0-9._-]*)\b").unwrap().is_match(body);
    let scope =
        regex::Regex::new(r"(?i)\b(?:unit|integration|jetstream|nats|end.to.end|e2e|live|recipe|fmt|clippy|docs.only|web)\b")
            .unwrap()
            .is_match(body);
    family && model && scope
}

fn bot_misuse(comments: &[Comment], authors: &[String], owner: &str) -> bool {
    let mut notes: Vec<_> = comments
        .iter()
        .filter(|c| bot::is_note_author(&c.author, authors))
        .collect();
    notes.sort_by(|a, b| a.created_at.cmp(&b.created_at));
    let mut request_misuse = false;
    let mut blocked_misuse = false;
    let signature = regex::Regex::new(r"(?i)^\[[a-z0-9_.-]+\](?:\s*\([^)]*\))?\s*").unwrap();
    for c in notes {
        let state = bot::note_state(std::slice::from_ref(c));
        if matches!(
            state,
            Some(NoteState::Ready | NoteState::Sendback | NoteState::Approved | NoteState::Landed)
        ) {
            blocked_misuse = false;
        }
        if matches!(
            state,
            Some(NoteState::Sendback | NoteState::Approved | NoteState::Landed)
        ) {
            request_misuse = false;
        }
        if c.author.eq_ignore_ascii_case(owner)
            || matches!(
                state,
                Some(NoteState::Sendback | NoteState::Approved | NoteState::Landed)
            )
        {
            continue;
        }
        let lower = c.body.to_ascii_lowercase();
        let mut fenced = false;
        let mut request = false;
        for line in lower.lines() {
            let line = line.trim();
            if line.starts_with("```") || line.starts_with("~~~") {
                fenced = !fenced;
                continue;
            }
            let command = signature.replace(line, "");
            if !fenced && command.trim() == bot::REQUEST {
                request = true;
            }
        }
        request_misuse |= request;
        blocked_misuse |= state == Some(NoteState::Blocked)
            && lower.contains("bot")
            && (lower.contains("pending") || lower.contains("running"));
    }
    request_misuse || blocked_misuse
}

/// A validated snapshot of the hub's rule list and its KV revision.
pub struct Rules {
    pub revision: u64,
    pub rules: Vec<Rule>,
}

impl Rules {
    /// Read one version of the rule list; absence is not an empty rule list.
    pub async fn read(bus: &Bus) -> Result<Self> {
        Self::optional(bus)
            .await?
            .ok_or_else(|| invalid("pre-check rules are absent from the hub"))
    }

    pub(crate) async fn optional(bus: &Bus) -> Result<Option<Self>> {
        let Some((value, revision)) = bus.precheck_rules_get().await? else {
            return Ok(None);
        };
        let stored: StoredRules =
            serde_json::from_str(&value).map_err(|_| invalid("invalid stored pre-check rules"))?;
        RuleList {
            rules: stored.rules.clone(),
        }
        .validate()
        .map_err(|_| invalid("invalid stored pre-check rules"))?;
        Ok(Some(Self {
            revision,
            rules: stored.rules,
        }))
    }

    /// Whether a code-backed rule is enabled for this repository.
    pub fn enabled(&self, id: &str, repo: &str, full_repo: &str) -> bool {
        self.rules.iter().any(|r| {
            r.id == id
                && matches!(r.kind, Kind::Mechanical)
                && !matches!(r.status, Status::Retired)
                && r.repos.as_ref().is_none_or(|repos| {
                    repos
                        .iter()
                        .any(|r| r.eq_ignore_ascii_case(repo) || r.eq_ignore_ascii_case(full_repo))
                })
        })
    }
}

/// Find the standing Ready from an allowed note author only when it names the exact full
/// head. A later clearing note invalidates the earlier Ready.
fn standing_ready<'a>(
    comments: &'a [Comment],
    authors: &[String],
    head: &str,
) -> Option<&'a Comment> {
    let allowed = bot::by_note_authors(comments, authors);
    let at = bot::ready_mark(&allowed, head).at?;
    comments.iter().rfind(|c| {
        c.created_at == at
            && bot::is_note_author(&c.author, authors)
            && bot::note_state(std::slice::from_ref(*c)) == Some(NoteState::Ready)
    })
}

pub fn exact_ready<'a>(
    comments: &'a [Comment],
    authors: &[String],
    head: &str,
) -> Option<&'a Comment> {
    if head.len() != 40 || !head.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let ready = standing_ready(comments, authors, head)?;
    let first = ready.body.lines().next()?;
    let re = regex::Regex::new(r"(?i)\bat\s+([0-9a-f]{7,40})\b").unwrap();
    let captures = re.captures(first)?;
    let sha = captures.get(1)?;
    if first[sha.end()..]
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return None;
    }
    sha.as_str().eq_ignore_ascii_case(head).then_some(ready)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn comment(author: &str, body: &str, at: &str) -> Comment {
        Comment {
            author: author.into(),
            body: body.into(),
            created_at: at.into(),
            updated_at: at.into(),
        }
    }

    #[test]
    fn ready_requires_a_full_current_head_from_an_allowed_author() {
        let head = "1234567890abcdef1234567890abcdef12345678";
        let authors = vec!["fleet".into()];
        let full = format!("[codex] Ready: repo#1 at {head}");
        assert!(exact_ready(&[comment("fleet", &full, "1")], &authors, head).is_some());
        assert!(exact_ready(&[comment("stranger", &full, "1")], &authors, head).is_none());
        assert!(
            standing_ready(
                &[comment("fleet", "[codex] Ready: repo#1 at 12345678", "1")],
                &authors,
                head
            )
            .is_some()
        );
        assert!(
            exact_ready(
                &[comment("fleet", &format!("{full}g"), "1")],
                &authors,
                head
            )
            .is_none()
        );
        assert!(
            exact_ready(
                &[comment("fleet", "[codex] Ready: repo#1 at 12345678", "1")],
                &authors,
                head
            )
            .is_none()
        );
        let moved = "2234567890abcdef1234567890abcdef12345678";
        assert!(exact_ready(&[comment("fleet", &full, "1")], &authors, moved).is_none());
        assert!(
            exact_ready(
                &[
                    comment("fleet", &full, "1"),
                    comment("fleet", "[codex] Sent back: findings", "2")
                ],
                &authors,
                head
            )
            .is_none()
        );
    }

    #[test]
    fn ready_fields_require_model_family_and_validation_scope() {
        assert!(ready_fields(
            "[codex] (w3, gpt-6.1-terra) Ready\nunit tests passed"
        ));
        assert!(!ready_fields("[codex] Ready; unit tests passed"));
        assert!(!ready_fields("[codex] gpt-6.1-terra Ready; tests passed"));
        assert!(!ready_fields("gpt-6.1-terra; unit tests passed"));
        assert!(ready_fields("Claude Opus 5.5; docs-only validation"));
        assert!(ready_fields("Gemini 4 Carbon; fmt and recipe pass"));
        assert!(ready_fields(
            "[agy] Ready (gemini, gemini-4-carbon); unit tests"
        ));
        assert!(ready_fields("[agy] Ready (gpt, GPT 6.2 Astra); unit tests"));
    }

    #[test]
    fn bot_misuse_only_reads_allowed_fleet_authors() {
        let authors = vec!["fleet".into(), "owner".into()];
        let text = "@codex review";
        assert!(!bot_misuse(
            &[comment("stranger", text, "1")],
            &authors,
            "owner"
        ));
        assert!(!bot_misuse(
            &[comment("owner", text, "1")],
            &authors,
            "owner"
        ));
        assert!(bot_misuse(
            &[comment("fleet", text, "1")],
            &authors,
            "owner"
        ));
        assert!(bot_misuse(
            &[
                comment("fleet", "[codex] (worker 5) @codex review", "1"),
                comment("fleet", "[codex] Ready: done", "2")
            ],
            &authors,
            "owner"
        ));
        assert!(!bot_misuse(
            &[
                comment("fleet", "@codex review", "1"),
                comment("fleet", "[codex] Sent back: fix", "2"),
                comment("fleet", "[codex] Ready: done", "3")
            ],
            &authors,
            "owner"
        ));
        assert!(!bot_misuse(
            &[
                comment("fleet", "[codex] Blocked: bot pending", "1"),
                comment("fleet", "[codex] Ready: done", "2")
            ],
            &authors,
            "owner"
        ));
        assert!(!bot_misuse(
            &[comment(
                "fleet",
                "[codex] Ready: No fleet @codex review requested; `@codex review` is skipped",
                "1"
            )],
            &authors,
            "owner"
        ));
        assert!(!bot_misuse(
            &[comment(
                "fleet",
                "[codex] Ready:\n```\n@codex review\n```",
                "1"
            )],
            &authors,
            "owner"
        ));
        assert!(!bot_misuse(
            &[
                comment("fleet", "[codex] Blocked: bot pending", "1"),
                comment("fleet", "[codex] Sent back: @codex review", "2"),
                comment("fleet", "[codex] Ready: fixed", "3")
            ],
            &authors,
            "owner"
        ));
        assert!(bot_misuse(
            &[comment("fleet", "[codex] Blocked: bot round pending", "1")],
            &authors,
            "owner"
        ));
    }

    #[test]
    fn detects_sensitive_added_text_and_unsafe_tests_without_echoing_it() {
        let diff = format!(
            "+++ b/crates/x/tests/live.rs\n+let p = \"/{}/test-dir\";\n+let listener = \"127.0.0.1:{}\";\n",
            "tmp", 4239
        );
        assert!(added_lines(&diff).any(|(p, l)| test_path(p) && unsafe_test_line(l)));
        assert!(unsafe_test_diff(&diff));
        assert!(unsafe_test_diff(&format!(
            "diff --git a/src/lib.rs b/src/lib.rs\n+++ b/src/lib.rs\n #[cfg(test)]\n+let _ = TcpListener::bind((\"127.0.0.1\", {}));\n",
            4222
        )));
        assert!(!unsafe_test_line("let listener = \"127.0.0.1:0\";"));
        assert!(sensitive(&format!("/{}/{}/private/file", "home", "alice")));
        assert!(!sensitive("/home/[a-z]"));
        assert!(!sensitive("run on example-host today"));
        assert!(!sensitive("crates/install/src/users/mod.rs"));
        assert!(!sensitive("/users/list"));
        for code in [
            "pub host: String",
            "let host = cfg.host.clone()",
            "host: string;",
            "expected host:port",
        ] {
            assert!(!sensitive(code));
        }
        assert!(!unsafe_test_line(
            r#"command.env("XDG_RUNTIME_DIR", &dir.0)"#
        ));
        assert!(!unsafe_test_line(
            r#"command.env_remove("XDG_RUNTIME_DIR")"#
        ));
        assert!(unsafe_test_line(r#"std::env::var("XDG_RUNTIME_DIR")"#));
        assert!(unsafe_test_line(r#"std::env::var_os("XDG_RUNTIME_DIR")"#));
        assert!(!unsafe_test_line(
            "assert_eq!(url, \"nats://127.0.0.1:4222\");"
        ));
        assert!(unsafe_test_diff(&format!(
            "diff --git a/src/a.rs b/src/a.rs\n+++ b/src/a.rs\n@@ -10,2 +10,3 @@ mod tests {{\n+let x = \"/{}/bad\";\n",
            "tmp"
        )));
        assert!(!unsafe_test_diff(&format!(
            "diff --git a/src/a.rs b/src/a.rs\n+++ b/src/a.rs\n+let s = \"#[cfg(test)]\";\n+let x = \"/{}/bad\";\n",
            "tmp"
        )));
        assert_eq!(
            added_lines("+++ b/a\n@@ -1 +1 @@\n+++ more\n")
                .next()
                .unwrap()
                .1,
            "++ more"
        );
        assert!(!mentions_path("docs/README.md", "README.md"));
        assert!(mentions_path("resolved `README.md`", "README.md"));
        assert!(mentions_path(
            "Conflicts resolved in conflict.txt.",
            "conflict.txt"
        ));
        assert!(!mentions_path("conflict.txt.extra", "conflict.txt"));
    }

    #[test]
    fn bot_threads_require_reply_resolution_and_complete_pages() {
        let old = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let head = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let page = |resolved, author: Option<&str>, commit, reply: Option<&str>, next| {
            let mut comments = vec![
                serde_json::json!({"author":author.map(|v| serde_json::json!({"login":v})),"originalCommit":{"oid":commit}}),
            ];
            if let Some(reply) = reply {
                comments.push(serde_json::json!({"author":{"login":reply}}));
            }
            serde_json::json!({"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":next},"nodes":[{"isResolved":resolved,"comments":{"totalCount":comments.len(),"nodes":comments}}]}}}}})
        };
        let authors = vec!["fleet".into()];
        let check = |p| bot_threads_open(&[p], "reviewer-bot", &authors, head);
        assert!(check(page(false, Some("reviewer-bot"), old, Some("fleet"), false)).unwrap());
        assert!(
            check(page(
                true,
                Some("reviewer-bot"),
                old,
                Some("stranger"),
                false
            ))
            .unwrap()
        );
        assert!(
            check(page(
                true,
                Some("reviewer-bot"),
                old,
                Some("reviewer-bot"),
                false
            ))
            .unwrap()
        );
        assert!(!check(page(true, Some("reviewer-bot"), old, Some("fleet"), false)).unwrap());
        assert!(!check(page(false, Some("reviewer-bot"), head, None, false)).unwrap());
        assert!(!check(page(false, None, old, None, false)).unwrap());
        assert!(check(page(true, Some("reviewer-bot"), old, Some("fleet"), true)).is_err());
    }

    #[test]
    fn main_changes_require_build_for_the_same_crate_or_workspace() {
        let files = |names: &[&str]| serde_json::json!({"files": names.iter().map(|n| serde_json::json!({"filename": n})).collect::<Vec<_>>()});
        assert!(
            overlapping_crates(
                &files(&["crates/a/src/lib.rs"]),
                &files(&["crates/a/tests/x.rs"]),
                &[]
            )
            .unwrap()
        );
        assert!(
            !overlapping_crates(
                &files(&["crates/a/src/lib.rs"]),
                &files(&["crates/b/src/lib.rs"]),
                &[]
            )
            .unwrap()
        );
        assert!(
            overlapping_crates(
                &files(&["Cargo.lock"]),
                &files(&["crates/a/src/lib.rs"]),
                &[]
            )
            .unwrap()
        );
        assert!(
            overlapping_crates(
                &files(&["runtime/cpp/arena.cpp"]),
                &files(&["runtime/cpp/arena.cpp"]),
                &[]
            )
            .unwrap()
        );
        assert!(
            overlapping_crates(
                &files(&["spec/hgl_spec/a"]),
                &files(&["crates/a/a"]),
                &["spec/hgl_spec".into()]
            )
            .unwrap()
        );
        assert!(overlapping_crates(&serde_json::json!({}), &files(&[]), &[]).is_err());
    }

    #[tokio::test]
    async fn merge_shape_rejects_extra_changes_in_a_merge() {
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| -> String {
            let output = std::process::Command::new("git")
                .current_dir(dir.path())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", dir.path().join("missing-config"))
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.org"])
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "git command failed: {:?}", args);
            String::from_utf8(output.stdout).unwrap().trim().to_string()
        };
        run(&["init", "-q", "-b", "main"]);
        std::fs::write(dir.path().join("base"), "base").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "base"]);
        run(&["checkout", "-qb", "feature"]);
        std::fs::write(dir.path().join("feature"), "feature").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "feature"]);
        run(&["checkout", "-q", "main"]);
        std::fs::write(dir.path().join("main"), "main").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "main"]);
        let main = run(&["rev-parse", "HEAD"]);
        run(&["checkout", "-q", "feature"]);
        run(&["merge", "-q", "--no-ff", "main", "-m", "merge"]);
        let head = run(&["rev-parse", "HEAD"]);
        assert!(
            merge_shape(dir.path().to_str().unwrap(), &head, &main, "")
                .await
                .unwrap()
        );
        std::fs::write(dir.path().join("extra"), "mixed fix").unwrap();
        run(&["add", "."]);
        run(&["commit", "--amend", "-qm", "merge"]);
        let head = run(&["rev-parse", "HEAD"]);
        assert!(
            !merge_shape(dir.path().to_str().unwrap(), &head, &main, "")
                .await
                .unwrap()
        );
        run(&["checkout", "-q", "main"]);
        run(&["merge", "-q", "--no-ff", "feature", "-m", "foxtrot"]);
        let foxtrot = run(&["rev-parse", "HEAD"]);
        assert!(
            !merge_shape(dir.path().to_str().unwrap(), &foxtrot, &main, "")
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn merge_shape_requires_conflicts_to_be_listed() {
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str], success: bool| -> String {
            let output = std::process::Command::new("git")
                .current_dir(dir.path())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", dir.path().join("missing-config"))
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.org"])
                .args(args)
                .output()
                .unwrap();
            assert_eq!(
                output.status.success(),
                success,
                "git command failed: {:?}",
                args
            );
            String::from_utf8(output.stdout).unwrap().trim().to_string()
        };
        run(&["init", "-q", "-b", "main"], true);
        std::fs::write(dir.path().join("conflict.txt"), "base\n").unwrap();
        run(&["add", "."], true);
        run(&["commit", "-qm", "base"], true);
        run(&["checkout", "-qb", "feature"], true);
        std::fs::write(dir.path().join("conflict.txt"), "feature\n").unwrap();
        run(&["commit", "-qam", "feature"], true);
        run(&["checkout", "-q", "main"], true);
        std::fs::write(dir.path().join("conflict.txt"), "main\n").unwrap();
        run(&["commit", "-qam", "main"], true);
        let main = run(&["rev-parse", "HEAD"], true);
        run(&["checkout", "-q", "feature"], true);
        run(&["merge", "--no-ff", "main"], false);
        std::fs::write(dir.path().join("conflict.txt"), "resolved\n").unwrap();
        run(&["add", "."], true);
        run(&["commit", "-qm", "resolve"], true);
        let head = run(&["rev-parse", "HEAD"], true);
        assert!(
            !merge_shape(dir.path().to_str().unwrap(), &head, &main, "")
                .await
                .unwrap()
        );
        assert!(
            merge_shape(
                dir.path().to_str().unwrap(),
                &head,
                &main,
                "conflict.txt resolved"
            )
            .await
            .unwrap()
        );
    }
}
