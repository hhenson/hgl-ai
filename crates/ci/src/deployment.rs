use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

use anyhow::{Context, Result, bail};
use regex::Regex;

use crate::{
    common::{key_union, optional, positive, tracked},
    rust_source::mask_rust_tests,
};

const AUDIT: &str = "00e74582edb1f00c4e75eef6c2b420184e09b6f3";
const BASELINE: &str = "ci/deployment-literals.tsv";
const GENERATED: &str = "crates/console/web/dist/";
const WEB_SOURCE: &str = "crates/console/web/src/";

const TEXT_SUFFIXES: &[&str] = &[
    "css",
    "container",
    "html",
    "js",
    "json",
    "jsonl",
    "md",
    "py",
    "rb",
    "rs",
    "sb",
    "sh",
    "toml",
    "tmpl",
    "ts",
    "tsx",
    "txt",
    "yaml",
    "yml",
];
const SOURCE_EXTENSIONS: &[&str] = &[
    "rs", "ts", "tsx", "js", "py", "css", "html", "json", "toml", "md", "sh",
];
const SYNTHETIC_TLDS: &[&str] = &["example", "invalid", "test"];
const DOMAIN_TLDS: &[&str] = &[
    "ai", "biz", "cloud", "cn", "co", "com", "de", "fr", "io", "jp", "me", "net", "org", "rs",
    "systems", "uk", "us", "xyz", "example", "invalid", "test",
];
const NON_OWNERS: &[&str] = &[
    "api",
    "assets",
    "archive",
    "archives",
    "auth",
    "blobs",
    "code",
    "coding",
    "css2",
    "docs",
    "download",
    "downloads",
    "en",
    "guide",
    "latest",
    "login",
    "o",
    "oauth",
    "oauth2",
    "organizations",
    "orgs",
    "questions",
    "reference",
    "releases",
    "repos",
    "repositories",
    "strings",
    "ubuntu",
    "uploads",
    "users",
    "v1",
    "v2",
    "www",
];
const AUDITED_VALUES: &[&str] = &[
    "@codex review",
    "bridge@hgl-ai.invalid",
    "builder@hgl-ai.invalid",
    "chatgpt-codex-connector",
    "hgl-lander",
    "_hgl-bot",
    "_hgl-build",
    "_hgl-ai",
    "io.github.hhenson.hgl-ai",
    "hgl-compiler",
    "hgl_core",
    "hgl_spec",
    "homebrew-hgraph",
    "hgl-project",
    "hgl_std",
    "hgl-runtime",
    "hgraph",
    ".claude/skills",
    ".codex/skills",
    ".gemini/config/skills",
    ".kimi-code/skills",
    ".config/hgl-ai",
    ".local/share/hgl-ai",
    ".cache/hgl-ai",
    ".config/gh",
    ".claude",
    ".codex",
    ".gemini",
    ".kimi-code",
    ".gitconfig",
    "claude-opus-5-5",
    "claude-sonnet-5-5",
    "claude-haiku-5-5",
    "gpt-6.2-astra",
    "gpt-6.2-sol",
    "gpt-6-luna",
    "gpt-6.1-terra",
    "gemini-4-neon",
    "gemini-4-hydrogen",
    "gemini-3.8-flash",
    "kimi-code/k3.1-pro",
    "kimi-code/k3",
    "kimi-code/kimi-for-coding",
];

struct Entry<'a> {
    path: &'a str,
    literal: &'a str,
    count: usize,
    disposition: &'a str,
    row: &'a str,
}

struct Finding {
    line: usize,
    category: &'static str,
    literal: String,
}

fn normalize(text: &str) -> String {
    text.replace(r"\\", "\\")
        .replace(r"\.", ".")
        .replace(r"\/", "/")
        .replace("[.]", ".")
}

fn placeholder_segment(value: &str) -> bool {
    matches!(
        value,
        "example" | "examples" | "fixture" | "fixtures" | "name" | "user" | "username" | "service"
    ) || value.starts_with(['$', '{', '<', '['])
}

fn synthetic(literal: &str) -> bool {
    let lower = literal.to_lowercase();
    let value = lower.trim_end_matches(['.', ',', ';', ':']);
    if matches!(value, "~" | "~/") {
        return true;
    }
    let path = value.replace('\\', "/");
    if path.starts_with(['/', '~']) || re!(r"^[a-z]:/users/").is_match(&path) {
        let parts: Vec<_> = path.split('/').filter(|part| !part.is_empty()).collect();
        return parts
            .iter()
            .any(|part| matches!(*part, "example" | "examples" | "fixture" | "fixtures"))
            || match parts[..] {
                ["home" | "users" | "library" | "~", name, ..] | ["var", "lib", name, ..] => {
                    placeholder_segment(name)
                }
                [drive, "users", name, ..] if drive.ends_with(':') => placeholder_segment(name),
                _ => false,
            };
    }
    if value.contains(['$', '{', '}', '<', '>', '[', ']']) {
        return true;
    }
    let host = value
        .rsplit('@')
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("");
    matches!(host, "host" | "hostname" | "authority" | "server")
        || ["example.com", "example.net", "example.org"]
            .iter()
            .any(|suffix| {
                host == *suffix
                    || host
                        .strip_suffix(suffix)
                        .is_some_and(|prefix| prefix.ends_with('.'))
            })
        || host
            .rsplit('.')
            .next()
            .is_some_and(|tld| SYNTHETIC_TLDS.contains(&tld))
        || host
            .split('.')
            .any(|label| label == "example" || label.ends_with("-example"))
        || host.parse::<std::net::Ipv4Addr>().is_ok_and(|ip| {
            matches!(
                ip.octets(),
                [192, 0, 2, _] | [198, 51, 100, _] | [203, 0, 113, _]
            )
        })
}

fn boundary(b: Option<u8>, set: &str) -> bool {
    let Some(b) = b else {
        return true;
    };
    !(set
        .trim_start_matches("a-z")
        .trim_start_matches("0-9")
        .as_bytes()
        .contains(&b)
        || (set.contains("a-z") && b.is_ascii_alphabetic())
        || (set.contains("0-9") && b.is_ascii_digit()))
}

struct Finder<'a> {
    text: &'a str,
    lines: Vec<usize>,
    seen: BTreeSet<(String, usize, usize)>,
    findings: Vec<Finding>,
}

impl Finder<'_> {
    fn apply(&mut self, rule: Rule) {
        let (regex, category, left, right, quoted) = rule.pattern();
        let mut pos = 0;
        while let Some(caps) = regex.captures_at(self.text, pos) {
            let matched = caps.get(0).unwrap();
            let bytes = self.text.as_bytes();
            if !boundary(matched.start().checked_sub(1).map(|i| bytes[i]), left)
                || !boundary(bytes.get(matched.end()).copied(), right)
                || (quoted && bytes[matched.start()] != bytes[matched.end() - 1])
            {
                // A rejected match must not consume candidates that begin inside it.
                pos = matched.start()
                    + self.text[matched.start()..]
                        .chars()
                        .next()
                        .unwrap()
                        .len_utf8();
                continue;
            }
            pos = matched.end();
            let value = caps.get(if quoted { 2 } else { 1 }).unwrap();
            let literal = value.as_str();
            let lower = literal.to_ascii_lowercase();
            let tld = lower
                .split(':')
                .next()
                .unwrap_or("")
                .rsplit('.')
                .next()
                .unwrap_or("");
            if (matches!(rule, Rule::Domain)
                && (!DOMAIN_TLDS.contains(&tld) || SOURCE_EXTENSIONS.contains(&tld)))
                || (matches!(rule, Rule::DomainSuffix) && !DOMAIN_TLDS.contains(&tld))
                || (category == "owner"
                    && (lower == "owner"
                        || (matches!(rule, Rule::UrlOwner)
                            && NON_OWNERS.contains(&lower.as_str()))))
                || (category == "model" && matches!(lower.as_str(), "none" | "vendor-model"))
                || (category == "repository" && !matches!(lower.as_str(), "hgl-ai" | "hgraph"))
            {
                continue;
            }
            let literal = literal.trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']']);
            let audited = AUDITED_VALUES
                .iter()
                .copied()
                .find(|word| word.eq_ignore_ascii_case(literal));
            let canonical = if let Some(audited) = audited {
                audited.to_owned()
            } else {
                if literal.is_empty() || synthetic(literal) {
                    continue;
                }
                match category {
                    "authority" | "host" | "address" => literal.to_ascii_lowercase(),
                    _ => literal.to_owned(),
                }
            };
            if self
                .seen
                .insert((canonical.clone(), value.start(), value.end()))
            {
                self.findings.push(Finding {
                    line: self
                        .lines
                        .partition_point(|&offset| offset < matched.start())
                        + 1,
                    category,
                    literal: canonical,
                });
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Rule {
    Url,
    Domain,
    DomainSuffix,
    UrlOwner,
    OwnerField,
    SeatField,
    ModelField,
    BranchField,
    RepoField,
    SshAuthority,
    Localhost,
    Codeowner,
    Ip,
    Home,
    KnownOwner,
    Seat,
    QuotedRole,
    KnownPort,
    NamedPort,
    Audited,
    GuidanceGithub,
    HglAiConfig,
}

impl Rule {
    fn pattern(
        self,
    ) -> (
        &'static Regex,
        &'static str,
        &'static str,
        &'static str,
        bool,
    ) {
        use Rule::*;
        match self {
            Url => (
                re!(r###"(?i)\b(?:https?|wss?|ssh|git|nats)://([^\s/<>\"'`\\]+)"###),
                "authority",
                "",
                "",
                false,
            ),
            Domain => (
                re!(
                    r###"(?i)((?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)+(?:[a-z]{2,63})(?::[1-9][0-9]{0,4})?)"###
                ),
                "host",
                "a-z0-9_.-",
                "a-z0-9_-",
                false,
            ),
            DomainSuffix => (
                re!(r###"(?i)((?:\.[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?){2,})"###),
                "host",
                "a-z0-9_-",
                "a-z0-9_-",
                false,
            ),
            UrlOwner => (
                re!(
                    r###"(?i)\b(?:https?|ssh|git)://[^\s/<>\"'`\\]+/([a-z0-9][a-z0-9_-]{0,100})/[^\s<>\"'`]+"###
                ),
                "owner",
                "",
                "",
                false,
            ),
            OwnerField => (
                re!(
                    r###"(?i)\b(?:default_)?(?:github_)?(?:code_)?owner\b\s*(?::\s*[a-z0-9_<>, &'-]+)?(?:=|:)\s*[\"']([a-z][a-z0-9_-]{0,100})[\"']"###
                ),
                "owner",
                "",
                "",
                false,
            ),
            SeatField => (
                re!(
                    r###"(?i)\b(?:seat|recipient|sender|controller|coordinator)(?:_seat)?\b\s*(?::\s*[a-z0-9_<>, &'-]+)?(?:=|:)\s*[\"']([a-z][a-z0-9_-]{0,100})[\"']"###
                ),
                "seat",
                "",
                "",
                false,
            ),
            ModelField => (
                re!(
                    r###"(?i)\bmodel\b\s*(?::\s*[a-z0-9_<>, &'-]+)?(?:=|:)\s*[\"']([a-z][a-z0-9./_-]{0,100})[\"']"###
                ),
                "model",
                "",
                "",
                false,
            ),
            BranchField => (
                re!(
                    r###"(?i)\bbranch_prefix\b\s*(?::\s*[a-z0-9_<>, &'-]+)?(?:=|:)\s*[\"']([^\"']+)[\"']"###
                ),
                "branch",
                "",
                "",
                false,
            ),
            RepoField => (
                re!(
                    r###"(?i)\b(?:repo|repository|wrapper|source_repo|landing_repo|receipt_carry_repo)\b\s*(?::\s*[a-z0-9_<>, &'-]+)?(?:=|:)\s*[\"']([a-z0-9][a-z0-9_.-]*)[\"']"###
                ),
                "repository",
                "",
                "",
                false,
            ),
            SshAuthority => (
                re!(r###"(?i)\b(?:git|ssh)@([a-z0-9][a-z0-9.-]*(?::[1-9][0-9]{0,4})?)"###),
                "authority",
                "",
                "",
                false,
            ),
            Localhost => (
                re!(r###"(?i)(localhost(?::[1-9][0-9]{0,4})?)"###),
                "host",
                "a-z0-9_.-",
                "a-z0-9_-",
                false,
            ),
            Codeowner => (
                re!(r###"(?i)@([a-z0-9][a-z0-9-]{0,100})"###),
                "owner",
                "a-z0-9_-",
                "a-z0-9_-",
                false,
            ),
            Ip => (
                re!(r###"((?:[0-9]{1,3}\.){3}[0-9]{1,3}(?::[1-9][0-9]{0,4})?)"###),
                "address",
                "a-z0-9_.-",
                "a-z0-9_.-",
                false,
            ),
            Home => (
                re!(
                    r###"(?i)((?:~|/(?:home|Users)/[^\s/<>\"'`:\[]+|/root|/(?:var/lib|Library)/[^\s/<>\"'`:\[]+|[a-z]:\\Users\\[^\s\\<>\"'`\[]+)(?:[/\\][^\s<>\"'`:\[]*)?)"###
                ),
                "home",
                "a-z0-9_.-",
                "",
                false,
            ),
            KnownOwner => (
                re!(r###"(?i)(hhenson)"###),
                "owner",
                "a-z0-9_-",
                "a-z0-9_-",
                false,
            ),
            Seat => (
                re!(r###"(?i)([\"'`])((?:linux|mac|win)[0-9]+|[wr][0-9]+)["'`]"###),
                "seat",
                "",
                "",
                true,
            ),
            QuotedRole => (
                re!(r###"(?i)([\"'`])(controller|triage|architect|coord)["'`]"###),
                "seat",
                "",
                "",
                true,
            ),
            KnownPort => (
                re!(r###":(22|443|3128|4222|4223|8443)"###),
                "port",
                "0-9",
                "0-9",
                false,
            ),
            NamedPort => (
                re!(
                    r###"(?i)\b[a-z_]*(?:port|listen|endpoint)[a-z_]*\s*(?::\s*[a-z0-9_<>, &'-]+)?(?:=|:)\s*[\"']?([1-9][0-9]{1,4})"###
                ),
                "port",
                "",
                "0-9.",
                false,
            ),
            Audited => (audited_pattern(), "audited", "a-z0-9_-", "a-z0-9_-", false),
            GuidanceGithub => (
                re!(r###"(?i)(GitHub)"###),
                "provider",
                "a-z0-9_-",
                "a-z0-9_-",
                false,
            ),
            HglAiConfig => (
                re!(r###"(?i)([\"'`])(hgl-ai)["'`]"###),
                "repository",
                "",
                "",
                true,
            ),
        }
    }
}

fn audited_pattern() -> &'static Regex {
    static PATTERN: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        let mut values = AUDITED_VALUES.to_vec();
        values.sort_by_key(|value| std::cmp::Reverse(value.len()));
        let alternatives = values
            .into_iter()
            .map(regex::escape)
            .collect::<Vec<_>>()
            .join("|");
        Regex::new(&format!("(?i)({alternatives})")).expect("escaped literals form a regex")
    });
    &PATTERN
}

fn findings(path: &str, text: &str, generated: bool) -> Vec<Finding> {
    use Rule::*;
    let mut scan = Finder {
        text,
        lines: text.match_indices('\n').map(|(i, _)| i).collect(),
        seen: BTreeSet::new(),
        findings: Vec::new(),
    };
    scan.apply(Url);
    if !generated {
        for rule in [
            Domain,
            DomainSuffix,
            UrlOwner,
            OwnerField,
            SeatField,
            ModelField,
            BranchField,
            RepoField,
            SshAuthority,
            Localhost,
        ] {
            scan.apply(rule);
        }
        if path == ".github/CODEOWNERS" {
            scan.apply(Codeowner);
        }
    }
    for rule in [Ip, Home, KnownOwner] {
        scan.apply(rule);
    }
    if !generated {
        for rule in [Seat, QuotedRole, KnownPort, NamedPort, Audited] {
            scan.apply(rule);
        }
        if [
            "crates/roles/src/prompt.rs",
            "skill/SKILL.md",
            "skill/controller-runbook.md",
        ]
        .contains(&path)
        {
            scan.apply(GuidanceGithub);
        }
        if path == "crates/config/src/github.rs" {
            scan.apply(HglAiConfig);
        }
    }
    scan.findings
}

fn selected(path: &str) -> bool {
    if matches!(
        path,
        BASELINE
            | "crates/ci/src/deployment.rs"
            | "Cargo.lock"
            | "crates/console/web/package-lock.json"
    ) || path.starts_with(GENERATED)
    {
        return false;
    }
    // `contracts/<unit>/<name>.v1.examples/` holds a contract's example messages
    // (design/v3/5-build-and-change.md), so a `.examples` suffix scopes out too.
    if path.split('/').any(|part| {
        matches!(
            part,
            "tests" | "test" | "fixtures" | "fixture" | "examples" | "example"
        ) || part.ends_with(".examples")
    }) {
        return false;
    }
    let name = path.rsplit('/').next().unwrap_or("");
    if matches!(name, "tests.rs" | "test.rs" | "live_tests.rs")
        || name.contains(".test.")
        || name.ends_with("_test.rs")
        || (name.starts_with("test_") || name.starts_with("test-")) && !path.starts_with("ci/")
    {
        return false;
    }
    Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| TEXT_SUFFIXES.contains(&ext))
        || name.starts_with("Containerfile")
        || path.starts_with("packaging/")
        || path == ".github/CODEOWNERS"
}

fn parse_baseline(text: &str) -> Result<Vec<Entry<'_>>> {
    let mut entries = Vec::new();
    let mut keys = BTreeSet::new();
    let mut duplicates = Vec::new();
    for (i, row) in text.lines().enumerate() {
        if row.is_empty() || row.starts_with('#') {
            continue;
        }
        let source = format!("{BASELINE}:{}", i + 1);
        let fields: Vec<_> = row.split('\t').collect();
        let [path, literal, count, disposition, reason] = fields[..] else {
            bail!("{source}: expected path, literal, count, disposition and reason");
        };
        if path.is_empty()
            || literal.is_empty()
            || reason.is_empty()
            || !matches!(disposition, "deployment" | "protocol" | "provenance")
        {
            bail!("{source}: empty field or invalid disposition");
        }
        if path == GENERATED && disposition != "provenance" {
            bail!("{source}: generated entries require provenance disposition");
        }
        let count = positive(count).with_context(|| format!("{source}: count must be positive"))?;
        if !keys.insert((path, literal)) && !duplicates.contains(&(path, literal)) {
            duplicates.push((path, literal));
        }
        entries.push(Entry {
            path,
            literal,
            count,
            disposition,
            row,
        });
    }
    if !duplicates.is_empty() {
        let duplicates = duplicates
            .into_iter()
            .map(|(path, literal)| format!("({}, {})", repr(path), repr(literal)))
            .collect::<Vec<_>>();
        bail!("{BASELINE}: duplicate entries: [{}]", duplicates.join(", "));
    }
    Ok(entries)
}

fn repr(value: &str) -> String {
    let quote = if value.contains('\'') && !value.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut escaped = String::from(quote);
    for c in value.chars() {
        match c {
            c if c == quote || c == '\\' => {
                escaped.push('\\');
                escaped.push(c);
            }
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            c if c.is_control() => escaped.push_str(&format!("\\x{:02x}", u32::from(c))),
            c => escaped.push(c),
        }
    }
    escaped.push(quote);
    escaped
}

fn file_findings(root: &Path, path: &str, generated: bool) -> Result<Vec<Finding>> {
    let data = fs::read(root.join(path)).with_context(|| format!("read {path}"))?;
    if data.contains(&0) {
        return Ok(Vec::new());
    }
    let text = String::from_utf8_lossy(&data);
    let text = if path.ends_with(".rs") && !generated {
        normalize(&mask_rust_tests(&text))
    } else {
        normalize(&text)
    };
    let text = if path.ends_with(".json") {
        mask_meta_schema(&text)
    } else {
        text
    };
    Ok(findings(path, &text, generated))
}

/// A JSON Schema's `"$schema"` names the public meta-schema it is written
/// against, a standard identifier rather than a deployment value. Blank only
/// that value, keeping the line breaks the diagnostics count.
fn mask_meta_schema(text: &str) -> String {
    re!(r###""\$schema"\s*:\s*"https?://json-schema\.org/[^"\s]*""###)
        .replace_all(text, "\"$$schema\": \"\"")
        .into_owned()
}

fn scan(root: &Path, entries: &[Entry<'_>]) -> Result<Vec<String>> {
    let mut files = tracked(root, &[])?;
    let mut expected = BTreeMap::<&str, BTreeMap<&str, usize>>::new();
    for entry in entries {
        expected
            .entry(entry.path)
            .or_default()
            .insert(entry.literal, entry.count);
    }
    let mut errors = Vec::new();
    let mut generated = BTreeMap::new();
    let mut source_literals = BTreeSet::new();
    // Keep stale rows in the comparison without reading untracked files.
    let mut paths: BTreeSet<_> = files
        .iter()
        .filter(|path| selected(path))
        .map(String::as_str)
        .collect();
    paths.extend(expected.keys().copied().filter(|path| !path.ends_with('/')));
    let empty = BTreeMap::new();
    for path in paths {
        let mut actual = BTreeMap::new();
        if files.contains(path) && selected(path) {
            for item in file_findings(root, path, false)? {
                if path.starts_with(WEB_SOURCE) {
                    source_literals.insert(item.literal.clone());
                }
                let record = actual
                    .entry(item.literal)
                    .or_insert((0, item.line, item.category));
                record.0 += 1;
                record.2 = item.category;
            }
        }
        let wanted = expected.get(path).unwrap_or(&empty);
        let actual: BTreeMap<_, _> = actual
            .iter()
            .map(|(literal, row)| (literal.as_str(), *row))
            .collect();
        for &literal in key_union(wanted, &actual) {
            let (have, line, category) = actual.get(literal).copied().unwrap_or_default();
            let quoted = repr(literal);
            match wanted.get(literal) {
                None => errors.push(format!(
                    "{path}:{line}: new {category} literal {quoted} ({have} occurrence(s))"
                )),
                Some(&want) if want != have => {
                    let action = if have < want {
                        "delete or reconcile the resolved baseline entry"
                    } else {
                        "additional occurrences are rejected"
                    };
                    errors.push(format!(
                        "{path}: baseline {quoted}: expected {want}, found {have}; {action}"
                    ));
                }
                _ => {}
            }
        }
    }
    files.retain(|path| path.starts_with(GENERATED));
    for path in &files {
        for item in file_findings(root, path, true)?.into_iter().rev() {
            let record =
                generated
                    .entry(item.literal)
                    .or_insert((0, path, item.line, item.category));
            record.0 += 1;
            *record = (record.0, path, item.line, item.category);
        }
    }
    let wanted = expected.get(GENERATED).unwrap_or(&empty);
    let generated: BTreeMap<_, _> = generated
        .iter()
        .map(|(literal, row)| (literal.as_str(), *row))
        .collect();
    for &literal in key_union(wanted, &generated) {
        let count = generated.get(literal).map_or(0, |row| row.0);
        let quoted = repr(literal);
        match wanted.get(literal) {
            Some(&want) if want != count => errors.push(format!(
                "{GENERATED}: generated baseline {quoted}: expected {want}, found {count}"
            )),
            None if !source_literals.contains(literal) => {
                let (_, path, line, category) = generated[literal];
                errors.push(format!("{path}:{line}: generated {category} literal {quoted} has no first-party source or reviewed provenance"));
            }
            _ => {}
        }
    }
    Ok(errors)
}

pub(crate) fn run(root: &Path, inventory: bool) -> Result<u8> {
    let text = optional(root, BASELINE)?;
    let entries = parse_baseline(&text)?;
    let errors = scan(root, &entries)?;
    for error in &errors {
        eprintln!("{error}");
    }
    let count = |disposition| {
        entries
            .iter()
            .filter(|row| row.disposition == disposition)
            .count()
    };
    let deployment: usize = entries
        .iter()
        .filter(|row| row.disposition == "deployment")
        .map(|row| row.count)
        .sum();
    let generated = entries.iter().filter(|row| row.path == GENERATED).count();
    let (d, p, v) = (count("deployment"), count("protocol"), count("provenance"));
    println!(
        "deployment-literal baseline: {d} entries / {deployment} deployment occurrences; {p} protocol and {v} provenance exceptions ({generated} generated); audit {AUDIT}"
    );
    if inventory {
        for row in entries {
            println!("{}", row.row);
        }
    }
    if errors.is_empty() {
        println!(
            "deployment-literal guard: pass; #838 requires zero deployment entries before cutover"
        );
        Ok(0)
    } else {
        eprintln!("deployment-literal guard: {} error(s)", errors.len());
        Ok(1)
    }
}
