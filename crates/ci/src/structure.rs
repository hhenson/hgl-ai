use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use anyhow::{Context, Result, bail};
use regex::Match;

use crate::{
    common::{
        V3_DIRS, at, git, git_output, key_union, line_of, nul_fields, optional, parent, positive,
        read, report, rust_files, tracked,
    },
    rust_source::{Source, crate_of, production_files, skip_space, strip_comments},
    scripts,
};

const BASELINE: &str = "ci/structure-baseline.tsv";
const TIER3: &str = "crates/config/src/tier3-baseline.txt";
const GROUPS: &[&str] = &["forge", "gate", "coord", "train", "release"];
const COUNTS: &[&str] = &[
    "http-client",
    "link-header",
    "provider-branch",
    "gh-bound",
    "gh-fake",
    "edge",
    "seat-vendor",
    "role-name",
    "role-git",
    "role-forge",
];
const FILE_COUNTS: &[&str] = &["http-client", "link-header"];
const BRIDGE_BASELINE: &str = "# Bridge, roles and seats ratchet (hgl-ai#1022).";
const FAKE_BASELINE: &str = "# GitHub test runner ratchet (hgl-ai#1773).";
const BRIDGE_CRATES: &[&str] = &["crates/bridge/", "crates/roles/", "crates/seats/"];
const PROVIDER_PATHS: &[&str] = &[
    "crates/config/",
    "crates/forge/src/forge/github.rs",
    "crates/forge/src/forge/github/",
    "crates/forge/src/forge/forgejo.rs",
    "crates/forge/src/forge/forgejo/",
    "crates/gh/src/forge/github.rs",
    "crates/gh/src/forge/github/",
    "crates/gh/src/forge/forgejo.rs",
    "crates/gh/src/forge/forgejo/",
];

type Values = BTreeMap<String, usize>;

#[derive(Default)]
struct Baseline {
    groups: BTreeMap<String, String>,
    counts: BTreeMap<&'static str, Values>,
    reasons: BTreeMap<(&'static str, String), String>,
}

#[derive(Default)]
struct Scan {
    counts: BTreeMap<&'static str, Values>,
    lines: BTreeMap<(&'static str, String), usize>,
    edges: BTreeMap<String, BTreeSet<(String, String)>>,
    ungrouped: Vec<String>,
}

fn parse_baseline(text: &str, source: &str) -> Result<Baseline> {
    let mut baseline = Baseline::default();
    for (i, line) in text.lines().enumerate() {
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        let loc = format!("{source}:{}", i + 1);
        let fields: Vec<_> = line.split('\t').collect();
        let [kind, key, value, reason] = fields[..] else {
            bail!("{loc}: expected kind, key, value and reason");
        };
        let Some(kind) = ["group"]
            .into_iter()
            .chain(COUNTS.iter().copied())
            .find(|&k| k == kind)
        else {
            bail!("{loc}: unknown kind or empty key or reason");
        };
        if key.is_empty() || reason.trim().is_empty() {
            bail!("{loc}: unknown kind or empty key or reason");
        }
        if baseline
            .reasons
            .insert((kind, key.to_owned()), reason.to_owned())
            .is_some()
        {
            bail!("{loc}: duplicate {kind} entry {key}");
        }
        if kind == "group" {
            if !GROUPS.contains(&value) {
                bail!("{loc}: group must be one of {}", GROUPS.join(", "));
            }
            baseline.groups.insert(key.to_owned(), value.to_owned());
            continue;
        }
        let count = positive(value).with_context(|| format!("{loc}: count must be positive"))?;
        if FILE_COUNTS.contains(&kind) && value != "1" {
            bail!("{loc}: {kind} counts files; its count is 1");
        }
        if kind == "edge"
            && !key
                .split_once('>')
                .is_some_and(|(a, b)| a != b && GROUPS.contains(&a) && GROUPS.contains(&b))
        {
            bail!("{loc}: an edge key is <group>><other group>");
        }
        baseline
            .counts
            .entry(kind)
            .or_default()
            .insert(key.to_owned(), count);
    }
    Ok(baseline)
}

fn starts_with_any(path: &str, prefixes: &[&str]) -> bool {
    prefixes.iter().any(|prefix| path.starts_with(prefix))
}

fn module_of<'a>(path: &'a str, krate: &str) -> Vec<&'a str> {
    let rest = &path[krate.len() + 1..];
    let mut parts = rest
        .strip_suffix(".rs")
        .unwrap_or(rest)
        .split('/')
        .collect::<Vec<_>>();
    if parts == ["lib"] || parts == ["main"] || parts.starts_with(&["bin"]) {
        return Vec::new();
    }
    if parts.last() == Some(&"mod") {
        parts.pop();
    }
    parts
}

fn use_tree(code: &str, start: usize) -> (Vec<Vec<&str>>, usize) {
    let mut i = skip_space(code, start);
    if code.as_bytes().get(i) == Some(&b'{') {
        let mut paths = Vec::new();
        i += 1;
        while i < code.len() {
            i += code[i..].len()
                - code[i..]
                    .trim_start_matches([' ', '\t', '\r', '\n', ','])
                    .len();
            if i == code.len() || code.as_bytes()[i] == b'}' {
                return (paths, (i + 1).min(code.len()));
            }
            let (inner, after) = use_tree(code, i);
            paths.extend(inner);
            let next_char = code[i..].chars().next().unwrap().len_utf8();
            i = after.max(i + next_char);
        }
        return (paths, i);
    }
    if code.as_bytes().get(i) == Some(&b'*') {
        return (vec![Vec::new()], i + 1);
    }
    let Some(ident) = re!(r"^[A-Za-z_]\w*").find(&code[i..]) else {
        return (vec![Vec::new()], i);
    };
    let head = ident.as_str();
    i += ident.end();
    if let Some(sep) = re!(r"^\s*::\s*").find(&code[i..]) {
        let tail = i + sep.end();
        let rest = &code[tail..];
        if rest.starts_with(['{', '*']) || re!(r"^[A-Za-z_]\w*").is_match(rest) {
            let (mut paths, end) = use_tree(code, tail);
            for parts in &mut paths {
                parts.insert(0, head);
            }
            return (paths, end);
        }
    }
    let alias = re!(r"^\s+as\s+[A-Za-z_]\w*").find(&code[i..]);
    (vec![vec![head]], i + alias.map_or(0, |m| m.end()))
}

fn resolve<'a>(
    groups: &'a BTreeMap<String, String>,
    krate: &str,
    segments: &[&str],
) -> Option<(&'a str, &'a str)> {
    (1..=segments.len()).rev().find_map(|size| {
        groups
            .get_key_value(&format!("{krate}/{}", segments[..size].join("/")))
            .map(|(key, value)| (key.as_str(), value.as_str()))
    })
}

fn bridge_matches<'a>(
    path: &str,
    module: &[&str],
    source: &'a Source,
) -> Vec<(&'static str, Vec<Match<'a>>)> {
    if !starts_with_any(path, BRIDGE_CRATES) {
        return Vec::new();
    }
    let owner = path.split('/').nth(1).unwrap_or("");
    let owner = if owner == "bridge" {
        module.first().copied().unwrap_or(owner)
    } else {
        owner
    };
    let mut kinds = Vec::new();
    let Source { no_comments, code } = source;
    if owner != "seats" {
        let matches = re!(r"(?i)agy|antigravity|anthropic|claude|codex|gemini|gpt|kimi|openai")
            .find_iter(no_comments)
            .filter(|m| {
                !no_comments.as_bytes()[..m.start()]
                    .last()
                    .is_some_and(u8::is_ascii_alphanumeric)
                    && !no_comments
                        .as_bytes()
                        .get(m.end())
                        .is_some_and(u8::is_ascii_alphanumeric)
            })
            .collect();
        kinds.push(("seat-vendor", matches));
    }
    if owner != "roles" {
        let mut role = re!(r"\b(?:Architect|Controller|Implementor|Reviewer|Triage)\b")
            .find_iter(code)
            .chain(
                re!(r#""(?:architect|controller|implementor|reviewer|triage)""#)
                    .find_iter(no_comments),
            )
            .collect::<Vec<_>>();
        role.sort_by_key(|m| m.start());
        kinds.push(("role-name", role));
        kinds.push(("role-git", re!(r#"\bCommand\s*::\s*new\s*\(\s*"git"|\bGit\s*::\s*\w+\s*\(|\.\s*git\s*\(|\bgit\s*(?:\.\s*run\s*)?\("#).find_iter(no_comments).collect()));
        kinds.push(("role-forge", re!(r#"\bCommand\s*::\s*new\s*\(\s*"(?:forge|gh)"|\bhgl_ai_(?:forge|gh)\b|\.\s*(?:branch_merged|issue_title|open_branch_head|task_branch_head|task_pr)\s*\(|\b(?:closed\s*\.\s*is_closed|forge\s*\.\s*\w+|gh\s*\.\s*(?:api|run))\s*\("#).find_iter(no_comments).collect()));
    }
    kinds
}

fn seed_bridge_counts(root: &Path, commit: &str, base: &mut Baseline) -> Result<()> {
    let mut args = vec!["ls-tree", "-r", "--name-only", "-z", commit, "--"];
    args.extend_from_slice(BRIDGE_CRATES);
    let files = nul_fields(&git(root, &args)?).map(str::to_owned).collect();
    for (path, source) in production_files(root, &files, Some(commit))? {
        let module = module_of(&path, crate_of(&path).unwrap());
        for (kind, matches) in bridge_matches(&path, &module, &source) {
            if !matches.is_empty() {
                base.counts
                    .entry(kind)
                    .or_default()
                    .insert(path.clone(), matches.len());
            }
        }
    }
    Ok(())
}

// Include inline tests, test-only modules and integration harnesses. On the introducing
// change the merge base has no rows yet, so measure its actual source with the same rule.
fn fake_counts(root: &Path, revision: Option<&str>) -> Result<Scan> {
    let mut result = Scan::default();
    let mut args = vec!["grep", "-lzF", "FakeGh"];
    args.extend(revision);
    args.extend(["--", "*.rs"]);
    let output = git_output(root, &args)?;
    if output.status.code() == Some(1) {
        return Ok(result);
    }
    if !output.status.success() {
        bail!(
            "scanning for the GitHub test runner: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    for name in nul_fields(&String::from_utf8(output.stdout)?) {
        let path = if revision.is_some() {
            name.split_once(':').context("missing revision")?.1
        } else {
            name
        };
        if path == "crates/forge/src/exec.rs"
            || starts_with_any(path, &["crates/release/", "crates/forge/src/exec/"])
            || starts_with_any(path, V3_DIRS)
        {
            continue;
        }
        let text = match revision {
            Some(commit) => at(root, commit, path)?.context("missing merge-base source")?,
            None => read(root, path)?,
        };
        let (_, code) = strip_comments(&text);
        let mut uses = re!(r"\bFakeGh\b").find_iter(&code);
        if let Some(first) = uses.next() {
            result
                .counts
                .entry("gh-fake")
                .or_default()
                .insert(path.into(), 1 + uses.count());
            result
                .lines
                .insert(("gh-fake", path.into()), line_of(&code, first.start()));
        }
    }
    Ok(result)
}

fn scan(root: &Path, groups: &BTreeMap<String, String>) -> Result<Scan> {
    let mut result = fake_counts(root, None)?;
    let grouped_crates: BTreeSet<_> = groups.keys().filter_map(|key| crate_of(key)).collect();
    for (path, src) in production_files(root, &rust_files(root)?, None)? {
        let Source { no_comments, code } = &src;
        let mut count = |kind, matches: Vec<Match<'_>>, text: &str| {
            if let Some(first) = matches.first() {
                let n = if FILE_COUNTS.contains(&kind) {
                    1
                } else {
                    matches.len()
                };
                result
                    .counts
                    .entry(kind)
                    .or_default()
                    .insert(path.clone(), n);
                result
                    .lines
                    .insert((kind, path.clone()), line_of(text, first.start()));
            }
        };
        if re!(r"\b(?:reqwest|hyper|ureq|isahc|surf|attohttpc)\b").is_match(code) {
            count("http-client", re!(r"\b(?:Client(?:Builder)?\s*::\s*(?:new|builder|default)\s*\(|reqwest\s*::\s*(?:blocking\s*::\s*)?get\s*\(|ureq\s*::\s*(?:agent|get|post|put|delete|request)\s*\()").find_iter(code).collect(), code);
        }
        count("link-header", re!(r#"(?i)(?:\bheader\s*::\s*LINK\b|\b(?:header\w*|get_all|eq_ignore_ascii_case)\s*\([^()]*"link"|"link\s*:|\brel\s*=\s*\\?"?next\b|\bfn\s+\w*next_links?\b)"#).find_iter(no_comments).collect(), no_comments);
        if !starts_with_any(&path, PROVIDER_PATHS) {
            count(
                "provider-branch",
                re!(r"\bForgeProvider\s*::").find_iter(code).collect(),
                code,
            );
        }
        let krate = crate_of(&path).unwrap();
        let own = module_of(&path, krate);
        let source = resolve(groups, krate, &own);
        if !path.starts_with("crates/forge/") && source.is_none_or(|(_, group)| group != "forge") {
            let matches = re!(r"(?:\b[A-Za-z_]\w*\s*:\s*(?:\?Sized\s*\+\s*)?|\bimpl\s+|\bdyn\s+|\+\s*)(?:(?:crate|hgl_ai_gh|hgl_ai_forge)\s*::\s*)?(?:exec\s*::\s*)?Gh\b")
                .find_iter(code).filter(|m| !code[m.end()..].trim_start().starts_with("::")).collect();
            count("gh-bound", matches, code);
        }
        for (kind, matches) in bridge_matches(&path, &own, &src) {
            count(kind, matches, no_comments);
        }
        if !grouped_crates.contains(krate) || own.is_empty() {
            continue;
        }
        let Some((source, source_group)) = source else {
            result.ungrouped.push(path);
            continue;
        };
        for m in re!(r"\b(crate|super|self)\b((?:\s*::\s*super\b)*)\s*::\s*").captures_iter(code) {
            let word = &m[1];
            let depth = m[2].matches("super").count() + usize::from(word == "super");
            let prefix = if word == "crate" {
                &[]
            } else {
                &own[..own.len().saturating_sub(depth)]
            };
            for segments in use_tree(code, m.get(0).unwrap().end()).0 {
                let target = resolve(groups, krate, &[prefix, &segments].concat());
                if let Some((target, target_group)) =
                    target.filter(|&(_, group)| group != source_group)
                {
                    result
                        .edges
                        .entry(format!("{source_group}>{target_group}"))
                        .or_default()
                        .insert((source.to_owned(), target.to_owned()));
                }
            }
        }
    }
    for (pair, edges) in &result.edges {
        result
            .counts
            .entry("edge")
            .or_default()
            .insert(pair.clone(), edges.len());
    }
    Ok(result)
}

pub(crate) fn merge_base(root: &Path, reference: Option<&str>) -> Result<(String, String)> {
    let refs = reference.map_or_else(|| vec!["origin/main", "main"], |r| vec![r]);
    for candidate in refs {
        let found = git_output(root, &["merge-base", "HEAD", candidate])?;
        if found.status.success() {
            let commit = String::from_utf8_lossy(&found.stdout).trim().to_owned();
            if !commit.is_empty() {
                return Ok((commit, candidate.to_owned()));
            }
        }
    }
    bail!(
        "no merge base with {}; the check needs one",
        reference.unwrap_or("origin/main or main")
    )
}

#[derive(Default)]
pub(crate) struct Diff {
    pub(crate) moved: BTreeMap<String, String>,
    added: BTreeSet<String>,
    removed: BTreeSet<String>,
    modified: BTreeSet<String>,
}

pub(crate) fn renames(root: &Path, commit: &str) -> Result<Diff> {
    let output = git(
        root,
        &[
            "diff",
            "--find-renames",
            "--name-status",
            "-z",
            commit,
            "--",
        ],
    )?;
    let mut fields = nul_fields(&output);
    let mut diff = Diff::default();
    while let Some(status) = fields.next() {
        let old = fields
            .next()
            .context("missing path in git diff")?
            .to_owned();
        match status.as_bytes().first() {
            Some(b'R') => {
                let new = fields.next().context("missing renamed path in git diff")?;
                diff.moved.insert(new.to_owned(), old.clone());
                diff.removed.insert(old);
            }
            Some(b'A') => {
                diff.added.insert(old);
            }
            Some(b'D') => {
                diff.removed.insert(old);
            }
            Some(b'M') => {
                diff.modified.insert(old);
            }
            _ => {}
        }
    }
    Ok(diff)
}

fn tier3_errors(root: &Path, commit: &str, diff: &Diff) -> Result<Vec<String>> {
    let Some(before) = at(root, commit, TIER3)? else {
        return Ok(Vec::new());
    };
    if !root.join(TIER3).exists() {
        return Ok(Vec::new());
    }
    let after = optional(root, TIER3)?;
    let old: BTreeSet<_> = before.lines().filter(|line| !line.is_empty()).collect();
    let new: BTreeSet<_> = after.lines().filter(|line| !line.is_empty()).collect();
    let mut errors = Vec::new();
    for &path in new.difference(&old) {
        let mut origin = diff.moved.get(path).cloned();
        if origin.is_none() && diff.added.contains(path) {
            let mut directory = parent(path);
            while !directory.is_empty() {
                let candidate = format!("{directory}.rs");
                if old.contains(candidate.as_str())
                    && (diff.modified.contains(&candidate) || diff.removed.contains(&candidate))
                {
                    origin = Some(candidate);
                    break;
                }
                directory = parent(directory);
            }
        }
        if !origin.as_deref().is_some_and(|origin| old.contains(origin)) {
            errors.push(format!("{TIER3}: new entry {path} has no moved or split origin with an entry (origin: {}); a path whose origin had none gets none (CRATE-6)", origin.as_deref().unwrap_or("none")));
        }
    }
    for path in new {
        if diff.removed.contains(path) {
            errors.push(format!(
                "{TIER3}: entry {path} is left for a path this change removed (CRATE-6)"
            ));
        }
    }
    Ok(errors)
}

fn compare(current: &Baseline, found: &Scan) -> Vec<String> {
    let mut errors = Vec::new();
    for path in &found.ungrouped {
        errors.push(format!(
            "{path}: module has no group in {BASELINE}; add a group row"
        ));
    }
    let empty = Values::new();
    for &kind in COUNTS {
        let expected = current.counts.get(kind).unwrap_or(&empty);
        let actual = found.counts.get(kind).unwrap_or(&empty);
        for key in key_union(expected, actual) {
            let want = expected.get(key).copied().unwrap_or(0);
            let have = actual.get(key).copied().unwrap_or(0);
            let location = found
                .lines
                .get(&(kind, key.clone()))
                .map_or_else(|| key.to_owned(), |line| format!("{key}:{line}"));
            match (want, have) {
                (0, _) => {
                    let mut detail = String::new();
                    if kind == "edge" {
                        let edges = found.edges[key]
                            .iter()
                            .map(|(a, b)| format!("{a}->{b}"))
                            .collect::<Vec<_>>();
                        detail = format!(" ({})", edges.join(", "));
                    }
                    errors.push(format!(
                        "{location}: {kind} counted {have} with no baseline entry{detail}"
                    ));
                }
                (_, 0) => errors.push(format!(
                    "{key}: baseline {kind} entry is stale (counted 0); delete it"
                )),
                _ if have != want => {
                    let action = if have < want {
                        "lower the entry"
                    } else {
                        "a rise is rejected"
                    };
                    errors.push(format!(
                        "{location}: baseline {kind} {want}, counted {have}; {action}"
                    ));
                }
                _ => {}
            }
        }
    }
    errors
}

fn total(counts: &BTreeMap<&str, Values>, kind: &str) -> usize {
    counts
        .get(kind)
        .into_iter()
        .flat_map(|counts| counts.values())
        .sum()
}

fn judge(
    current: &Baseline,
    base: &Baseline,
    found: &Scan,
    diff: &Diff,
    errors: &mut Vec<String>,
) -> Vec<String> {
    let mut changes = Vec::new();
    let empty = Values::new();
    for &kind in COUNTS {
        let have = total(&found.counts, kind);
        let limit = total(&base.counts, kind);
        if have > limit {
            errors.push(format!("{kind}: total {have} rises above {limit} at the merge base; a count may fall and never rise"));
        }
        let old = base.counts.get(kind).unwrap_or(&empty);
        let new = current.counts.get(kind).unwrap_or(&empty);
        if kind == "edge" {
            for (pair, &count) in found.counts.get(kind).into_iter().flatten() {
                let previous = old.get(pair).copied().unwrap_or_default();
                if count > previous {
                    errors.push(format!("edge {pair}: {count} rises above {previous} at the merge base; each direction is capped separately"));
                }
            }
        }
        let fallen = old
            .iter()
            .filter(|&(key, was)| new.get(key).unwrap_or(&0) < was)
            .map(|(key, _)| key.as_str())
            .collect::<Vec<_>>();
        for key in key_union(old, new) {
            match (old.get(key), new.get(key)) {
                (None, Some(now)) => {
                    changes.push(format!("added: {kind} {key} {now}"));
                    let reason = &current.reasons[&(kind, key.clone())];
                    if !fallen.iter().any(|old| reason.contains(old)) {
                        let names = if fallen.is_empty() {
                            "none fell".to_owned()
                        } else {
                            fallen.join(", ")
                        };
                        errors.push(format!("{BASELINE}: new {kind} entry {key} names none of the entries it replaces ({names})"));
                    }
                }
                (Some(was), None) => changes.push(format!("removed: {kind} {key} {was}")),
                (Some(was), Some(now)) if was != now => {
                    changes.push(format!("changed: {kind} {key} {was} -> {now}"))
                }
                _ => {}
            }
        }
    }
    for key in key_union(&base.groups, &current.groups) {
        let was = base.groups.get(key).map_or("-", String::as_str);
        let now = current.groups.get(key).map_or("-", String::as_str);
        if was != now {
            changes.push(format!("group: {key} {was} -> {now}"));
        }
    }
    for &kind in COUNTS {
        let old = base.counts.get(kind).unwrap_or(&empty);
        let new = current.counts.get(kind).unwrap_or(&empty);
        for (to, from) in &diff.moved {
            if old.contains_key(from) && new.contains_key(to) && !new.contains_key(from) {
                changes.push(format!("moved: {kind} {from} -> {to}"));
            }
        }
    }
    changes
}

fn render(current: &Baseline, found: &Scan) {
    let reason = |kind, key: &str| {
        current
            .reasons
            .get(&(kind, key.to_owned()))
            .map_or("TODO", String::as_str)
    };
    for (key, group) in &current.groups {
        println!("group\t{key}\t{group}\t{}", reason("group", key));
    }
    for &kind in COUNTS {
        for (key, count) in found.counts.get(kind).into_iter().flatten() {
            println!("{kind}\t{key}\t{count}\t{}", reason(kind, key));
        }
    }
    if current.groups.is_empty() && found.counts.is_empty() {
        println!();
    }
}

pub(crate) fn run(root: &Path, reference: Option<&str>, print: bool) -> Result<u8> {
    let current_text = optional(root, BASELINE)?;
    let current = parse_baseline(&current_text, BASELINE)?;
    if print {
        render(&current, &scan(root, &current.groups)?);
        return Ok(0);
    }
    let (commit, reference) = merge_base(root, reference.filter(|r| !r.is_empty()))?;
    let before = at(root, &commit, BASELINE)?;
    let base = before
        .as_deref()
        .map(|text| parse_baseline(text, &format!("{}:{BASELINE}", &commit[..12])))
        .transpose()?;
    let found = scan(root, &current.groups)?;
    let mut errors = compare(&current, &found);
    let diff = renames(root, &commit)?;
    let target_text = at(root, &reference, BASELINE)?;
    if !current_text.lines().any(|line| line == BRIDGE_BASELINE) {
        errors.push(format!("{BASELINE}: missing bridge ratchet header"));
    }
    let changes = if let Some(mut base) = base {
        if before
            .as_ref()
            .is_some_and(|text| !text.lines().any(|line| line == FAKE_BASELINE))
        {
            if target_text
                .as_ref()
                .is_some_and(|text| text.lines().any(|line| line == FAKE_BASELINE))
            {
                errors.push(format!("{BASELINE}: the merge base predates the gh-fake ratchet but {reference} has it; update the branch onto {reference}"));
            }
            base.counts.extend(fake_counts(root, Some(&commit))?.counts);
        }
        if before.is_some_and(|text| !text.lines().any(|line| line == BRIDGE_BASELINE)) {
            if target_text.is_some_and(|text| text.lines().any(|line| line == BRIDGE_BASELINE)) {
                errors.push(format!("{BASELINE}: the merge base {} predates the bridge ratchet but {reference} has it; update the branch onto {reference}", &commit[..12]));
            }
            seed_bridge_counts(root, &commit, &mut base)?;
        }
        judge(&current, &base, &found, &diff, &mut errors)
    } else {
        if target_text.is_some() {
            errors.push(format!("{BASELINE}: the merge base {} predates the ratchet but {reference} has it; update the branch onto {reference}", &commit[..12]));
        }
        vec![format!(
            "no {BASELINE} at the merge base: judged against the one carried"
        )]
    };
    errors.extend(tier3_errors(root, &commit, &diff)?);
    errors.extend(scripts::check(root, &tracked(root, &[])?)?);
    for change in changes {
        println!("structure: {change}");
    }
    let totals = COUNTS
        .iter()
        .map(|kind| format!("{kind} {}", total(&found.counts, kind)))
        .collect::<Vec<_>>();
    println!(
        "structure: {}; {} grouped modules",
        totals.join(", "),
        current.groups.len()
    );
    for error in &errors {
        eprintln!("{error}");
    }
    Ok(report("structure", &errors))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fewer_forward_edges_cannot_pay_for_a_reverse_edge() {
        for reverse in [0, 1] {
            let mut base = Baseline::default();
            let mut current = Baseline::default();
            let mut old = Values::from([("train>gate".into(), 2)]);
            if reverse > 0 {
                old.insert("gate>train".into(), reverse);
            }
            base.counts.insert("edge", old);
            current.counts.insert(
                "edge",
                Values::from([("train>gate".into(), 1), ("gate>train".into(), reverse + 1)]),
            );
            current
                .reasons
                .insert(("edge", "gate>train".into()), "replaces train>gate".into());
            let found = Scan {
                counts: current.counts.clone(),
                ..Default::default()
            };
            let mut errors = Vec::new();
            judge(&current, &base, &found, &Diff::default(), &mut errors);
            assert_eq!(errors.len(), 1, "{errors:?}");
            assert!(errors[0].starts_with("edge gate>train:"), "{errors:?}");
        }
    }
}
