//! The deployment-literals rule: no host name, home path or owner login in the three v3
//! directories, with no baseline, and in the rest of the repository but what
//! `ci/v3-literals.tsv` lists there with a reason. v2's `crates/ci/src/deployment.rs`, moved (`Rule`,
//! `Finder`, `findings`, `synthetic`, `selected`, `AUDITED_VALUES`). What changed, as the
//! "Source in v2" table of hgl-ai#2389 states it:
//!
//! - `selected` narrows to `contracts/`, `kit/` and `units/` (v2 left those out), and to the
//!   paths of the unit `repository` ([`REPOSITORY`]), which were v2's until it was retired;
//! - a contract's examples (`<id>.examples`) are left out as v2 left out `examples`;
//! - `parse_baseline` and the count comparison in `scan` go: a literal is a finding;
//! - what a protocol needs is `protocol.tsv`, the list of its own, seeded from the rows
//!   of v2's `ci/deployment-literals.tsv` with the disposition `protocol` and from the
//!   audited values that name another tool's own files; a literal on it is no finding.
//!
//! Dropped with the paths that only v2 has: the generated web assets and their
//! provenance rows, the `HglAiConfig` and `GuidanceGithub` rules. This file
//! is the rule's own text and is not scanned, as v2's was.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, bail};
use hgl_ai_kit::command::{Ctx, Done};
use regex::Regex;

use crate::{
    finding::{Finding, Report},
    options::Options,
    rust_source::{Span, mask_rust_tests, re, string_spans, unescape},
    source::Input,
};

const RULE: &str = "deployment-literal";
const V3_DIRS: &[&str] = &["contracts/", "kit/", "libs/", "units/"];
/// The directories outside those three that v3 keeps. A file at the root is read as well.
const REPOSITORY: &[&str] = &[
    ".github/",
    "ci/",
    "design/",
    "docs/",
    "golive/",
    "integration/",
    "packaging/",
    "tooling/",
];
/// Its logins are written `@login`, which is an owner in no other file.
const CODEOWNERS: &str = ".github/CODEOWNERS";
/// The literals that the files of [`REPOSITORY`] keep, each with its reason. The list lands
/// with the change that needs it: it is in the same area. The three v3 directories have none.
const LISTED: &str = "ci/v3-literals.tsv";
/// The rule's own text: it names what it looks for.
const OWN: &str = "units/checks/src/literals.rs";
/// What a protocol needs (the format is in the file's header).
const PROTOCOL: &str = include_str!("../protocol.tsv");
/// The release list (file.release.release.v1): it names the repositories that are released
/// and synced, so in this file alone a repository's name is no finding (hgl-ai#4348).
const RELEASE_LIST: &str = "units/release/release.toml";
/// The names of [`AUDITED_VALUES`] that are repositories, and `hgl-ai`.
const REPOSITORIES: &[&str] = &[
    "hgl-ai",
    "hgl-compiler",
    "hgl_core",
    "hgl_spec",
    "homebrew-hgraph",
    "hgl-project",
    "hgl_std",
    "hgl-runtime",
    "hgraph",
];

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
    // The path of the JSON Schema dialect identifier that every `$schema` names.
    "draft",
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
const AUDITED_ACCOUNTS: &[&str] = &[
    "bridge@hgl-ai.invalid",
    "builder@hgl-ai.invalid",
    "chatgpt-codex-connector",
    "hgl-lander",
    "_hgl-bot",
    "_hgl-build",
    "_hgl-ai",
];

const AUDITED_VALUES: &[&str] = &[
    "@codex review",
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

struct Hit {
    line: usize,
    category: &'static str,
    literal: String,
}

fn normalize_dots(text: &str) -> String {
    text.replace(r"\.", ".").replace("[.]", ".")
}

fn normalize(text: &str) -> String {
    normalize_dots(&text.replace(r"\\", "\\").replace(r"\/", "/"))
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

/// Whether the path at `start` follows a one-letter option (`-L/…`) or a string escape
/// (`\n/…`): the letter before it is then no part of a relative path.
fn after_option_or_escape(text: &[u8], start: usize, spelled_escapes: bool) -> bool {
    let before = &text[..start];
    if !text[start..].starts_with(b"/") {
        return false;
    }
    match before {
        [head @ .., b'-', letter] if letter.is_ascii_alphabetic() => {
            let last = head.last().copied();
            last != Some(b'/') && boundary(last, "a-z0-9_.-")
        }
        // `normalize` has halved each pair of backslashes, so they are not counted.
        [.., b'\\', b'n' | b't' | b'r'] => spelled_escapes,
        _ => false,
    }
}

struct Finder<'a> {
    protocol: &'a BTreeSet<String>,
    text: &'a str,
    lines: &'a [(usize, usize)],
    strings: &'a [(usize, usize)],
    spelled_escapes: bool,
    seen: BTreeSet<(String, usize, usize)>,
    findings: Vec<Hit>,
}

impl Finder<'_> {
    fn string_at(&self, offset: usize) -> Option<(usize, usize)> {
        let index = self.strings.partition_point(|&(open, _)| open <= offset);
        let &(open, close) = self.strings.get(index.checked_sub(1)?)?;
        (offset <= close).then_some((open, close))
    }

    fn paired_quotes(&self, left: usize, right: usize) -> bool {
        match (self.string_at(left), self.string_at(right)) {
            (None, None) => true,
            (Some((open, close)), Some(other)) if (open, close) == other => {
                // A quoted field in embedded text can have two interior delimiters.
                // A Rust string delimiter can only pair with its own other end.
                (left == open) == (right == close)
            }
            _ => false,
        }
    }

    fn apply(&mut self, rule: Rule) {
        let (regex, category, left, right, quoted) = rule.pattern();
        let mut pos = 0;
        while let Some(caps) = regex.captures_at(self.text, pos) {
            let matched = caps.get(0).unwrap();
            let bytes = self.text.as_bytes();
            let value = caps.get(if quoted { 2 } else { 1 }).unwrap();
            if !(boundary(matched.start().checked_sub(1).map(|i| bytes[i]), left)
                || matches!(rule, Rule::Home)
                    && after_option_or_escape(bytes, matched.start(), self.spelled_escapes))
                || !boundary(bytes.get(matched.end()).copied(), right)
                || (quoted && bytes[matched.start()] != bytes[matched.end() - 1])
                || ((quoted || rule.is_quoted_field())
                    && !self.paired_quotes(value.start() - 1, value.end()))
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
            let literal = value.as_str();
            let host;
            let literal = if matches!(
                rule,
                Rule::Url | Rule::Domain | Rule::DomainSuffix | Rule::SshAuthority
            ) && literal.contains(['[', '\\'])
            {
                host = normalize_dots(literal);
                host.as_str()
            } else {
                literal
            };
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
                .chain(AUDITED_ACCOUNTS)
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
            // What a protocol needs is in the list of its own, and is no finding.
            if self.protocol.contains(&canonical.to_ascii_lowercase()) {
                continue;
            }
            if self
                .seen
                .insert((canonical.clone(), value.start(), value.end()))
            {
                self.findings.push(Hit {
                    line: self.lines[self
                        .lines
                        .partition_point(|&(offset, _)| offset <= matched.start())
                        - 1]
                    .1,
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
}

impl Rule {
    fn is_quoted_field(self) -> bool {
        matches!(
            self,
            Self::OwnerField
                | Self::SeatField
                | Self::ModelField
                | Self::BranchField
                | Self::RepoField
        )
    }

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
                re!(r###"(?i)\b(?:https?|wss?|ssh|git|nats)://((?:[^\s/<>\"'`\\]|\\\.)+)"###),
                "authority",
                "",
                "",
                false,
            ),
            Domain => (
                re!(
                    r###"(?i)((?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?(?:\.|\\\.|\[\.\]))+(?:[a-z]{2,63})(?::[1-9][0-9]{0,4})?)"###
                ),
                "host",
                "a-z0-9_.-",
                "a-z0-9_-",
                false,
            ),
            DomainSuffix => (
                re!(r###"(?i)((?:(?:\.|\\\.|\[\.\])[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?){2,})"###),
                "host",
                "a-z0-9_-\\",
                "a-z0-9_-",
                false,
            ),
            UrlOwner => (
                re!(
                    r###"(?i)\b(?:https?|ssh|git)://(?:[^\s/<>\"'`\\]|\\\.)+/([a-z0-9][a-z0-9_-]{0,100})/[^\s<>\"'`]+"###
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
                re!(
                    r###"(?i)\b(?:git|ssh)@([a-z0-9](?:[a-z0-9.-]|\\\.|\[\.\])*(?::[1-9][0-9]{0,4})?)"###
                ),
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
            // `port` is a word of its own in the name: `report` and `support` hold none.
            NamedPort => (
                re!(
                    r###"(?i)\b(?:(?:[a-z_]*_)?port(?:_[a-z_]*)?|[a-z_]*(?:listen|endpoint)[a-z_]*)\s*(?::\s*[a-z0-9_<>, &'-]+)?(?:=|:)\s*[\"']?([1-9][0-9]{1,4})"###
                ),
                "port",
                "",
                "0-9.",
                false,
            ),
            Audited => (audited_pattern(), "audited", "a-z0-9_-", "a-z0-9_-", false),
        }
    }
}

fn audited_pattern() -> &'static Regex {
    static PATTERN: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        let mut values = [AUDITED_VALUES, AUDITED_ACCOUNTS].concat();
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

/// The literals that a protocol needs, lower case, from the rows of `protocol.tsv`: a
/// literal and its reason, with a tab between them. A row without a reason is refused.
pub fn protocol_list(text: &str) -> Result<BTreeSet<String>> {
    let mut list = BTreeSet::new();
    for (i, row) in text.lines().enumerate() {
        if row.trim().is_empty() || row.starts_with('#') {
            continue;
        }
        let source = format!("protocol.tsv:{}", i + 1);
        let fields: Vec<_> = row.split('\t').collect();
        let [literal, reason] = fields[..] else {
            bail!("{source}: expected a literal and a reason");
        };
        if literal.is_empty() || reason.trim().is_empty() {
            bail!("{source}: empty literal or reason");
        }
        if !list.insert(literal.to_ascii_lowercase()) {
            bail!("{source}: {literal} is listed twice");
        }
    }
    Ok(list)
}

fn findings(
    path: &str,
    text: &str,
    protocol: &BTreeSet<String>,
    lines: &[(usize, usize)],
    strings: &[(usize, usize)],
    spelled_escapes: bool,
) -> Vec<Hit> {
    use Rule::*;
    let mut scan = Finder {
        protocol,
        text,
        lines,
        strings,
        spelled_escapes,
        seen: BTreeSet::new(),
        findings: Vec::new(),
    };
    scan.apply(Url);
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
        Ip,
        Home,
        KnownOwner,
        Seat,
        QuotedRole,
        KnownPort,
        NamedPort,
        Audited,
    ] {
        scan.apply(rule);
    }
    if path == CODEOWNERS {
        scan.apply(Codeowner);
    }
    scan.findings
}

/// Whether a path is outside the three v3 directories and v3 keeps it.
fn in_repository(path: &str) -> bool {
    !path.contains('/') || REPOSITORY.iter().any(|dir| path.starts_with(dir))
}

/// Whether the rule reads a file: one of the three v3 directories or of the rest that v3
/// keeps, as text, outside test and example trees (v2's `selected`, narrowed).
pub fn selected(path: &str) -> bool {
    if !(in_repository(path) || V3_DIRS.iter().any(|dir| path.starts_with(dir))) || path == OWN {
        return false;
    }
    // A contract's examples are `<id>.examples`: v2 left out a directory named `examples`.
    if path.split('/').any(|part| {
        matches!(
            part,
            "tests" | "test" | "fixtures" | "fixture" | "examples" | "example"
        ) || part.ends_with(".examples")
    }) {
        return false;
    }
    // A unit's or library's integration programs are tests of the second tier (#5807).
    let mut parts = path.split('/').skip(2);
    if (path.starts_with("units/") || path.starts_with("libs/"))
        && parts.next() == Some("integration")
        && parts.next().is_some()
    {
        return false;
    }
    let name = path.rsplit('/').next().unwrap_or("");
    if matches!(name, "tests.rs" | "test.rs" | "live_tests.rs")
        || name.contains(".test.")
        || name.ends_with("_test.rs")
        // In `ci/` such a name is a program of the repository's own, as v2 had it.
        || (name.starts_with("test_") || name.starts_with("test-")) && !path.starts_with("ci/")
    {
        return false;
    }
    std::path::Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| TEXT_SUFFIXES.contains(&ext))
        || name.starts_with("Containerfile")
        // Programs without a suffix, as v2 read them.
        || path.starts_with("packaging/")
        || path == CODEOWNERS
}

/// The rows of [`LISTED`], a path, a literal and its reason with a tab between them: each
/// `(path, literal in lower case)` with its line. A row that cannot be read is a finding.
fn listed(text: &str, report: &mut Report) -> BTreeMap<(String, String), usize> {
    let mut rows = BTreeMap::new();
    for (i, row) in text.lines().enumerate() {
        if row.trim().is_empty() || row.starts_with('#') {
            continue;
        }
        let refuse = |why: &str| Finding::new(RULE, LISTED, why).at(i + 1);
        let fields: Vec<_> = row.split('\t').collect();
        match fields[..] {
            [path, literal, reason]
                if !path.is_empty() && !literal.is_empty() && !reason.trim().is_empty() =>
            {
                if !in_repository(path) || !selected(path) {
                    let why = "only a file that is read outside the v3 directories has a row";
                    report.push(refuse(why));
                } else if rows
                    .insert((path.to_owned(), literal.to_ascii_lowercase()), i + 1)
                    .is_some()
                {
                    report.push(refuse("the row is there twice"));
                }
            }
            _ => report.push(refuse("expected a path, a literal and a reason")),
        }
    }
    rows
}

/// Append text whose physical line breaks still correspond to source line breaks.
fn append_lines(text: &mut String, lines: &mut Vec<(usize, usize)>, line: &mut usize, chunk: &str) {
    for (offset, _) in chunk.match_indices('\n') {
        *line += 1;
        lines.push((text.len() + offset + 1, *line));
    }
    text.push_str(chunk);
}

fn rust_text(source: &str) -> (String, Vec<(usize, usize)>, Vec<Span>) {
    let source = mask_rust_tests(source);
    let mut text = String::new();
    let mut lines = vec![(0, 1)];
    let mut line = 1;
    let mut cursor = 0;
    let mut strings = Vec::new();
    for ((start, end), body, raw) in string_spans(&source) {
        append_lines(
            &mut text,
            &mut lines,
            &mut line,
            &normalize(&source[cursor..start]),
        );
        // Keep the quotes so field and quoted-value rules still see the assignment.
        let open = text.len();
        text.push('"');
        if raw {
            append_lines(&mut text, &mut lines, &mut line, body);
        } else {
            let start = text.len();
            let decoded = unescape(body, |offset, count| {
                line += count;
                lines.push((start + offset, line));
            });
            text.push_str(&decoded);
        }
        strings.push((open, text.len()));
        text.push('"');
        cursor = end;
    }
    append_lines(
        &mut text,
        &mut lines,
        &mut line,
        &normalize(&source[cursor..]),
    );
    (text, lines, strings)
}

/// Whether `path` is `units/<unit>/integration.toml` or `libs/<lib>/integration.toml`.
fn is_integration_manifest(path: &str) -> bool {
    path.strip_prefix("units/")
        .or_else(|| path.strip_prefix("libs/"))
        .and_then(|rest| rest.strip_suffix("/integration.toml"))
        .is_some_and(|name| !name.is_empty() && !name.contains('/'))
}

/// The line of the top-level `repo = "hgl-ai"` of a TOML document. In any other spelling the
/// assignment is no hit itself, and the first hit on its line would be one in a comment.
fn top_level_repo_line(text: &str) -> Option<usize> {
    #[derive(serde::Deserialize)]
    struct Manifest {
        repo: toml::Spanned<String>,
    }
    let start = toml::from_str::<Manifest>(text).ok()?.repo.span().start;
    let line = text[..start].matches('\n').count();
    re!(r#"^\s*repo\s*=\s*["'](?i:hgl-ai)["']"#)
        .is_match(text.lines().nth(line)?)
        .then_some(line + 1)
}

/// The findings of one file's text; a Rust file's test code is masked first.
fn file_findings(path: &str, text: &str, protocol: &BTreeSet<String>) -> Vec<Hit> {
    if text.contains('\0') {
        return Vec::new();
    }
    let rust = path.ends_with(".rs");
    let manifest_repo = is_integration_manifest(path)
        .then(|| top_level_repo_line(text))
        .flatten();
    let (text, lines, strings) = if rust {
        rust_text(text)
    } else {
        let text = normalize(text);
        let lines = std::iter::once(0)
            .chain(text.match_indices('\n').map(|(offset, _)| offset + 1))
            .enumerate()
            .map(|(index, start)| (start, index + 1))
            .collect();
        (text, lines, Vec::new())
    };
    let mut hits = findings(path, &text, protocol, &lines, &strings, !rust);
    // The `repo` of a recipe.toml and a tests.toml is this repository's name
    // (file.builder.recipe.v1 requires it). So is the top-level `repo` of a unit's own
    // integration.toml, and no other field there. It is the first hit on its line.
    if let Some(line) = manifest_repo
        && let Some(at) = hits.iter().position(|hit| {
            hit.line == line
                && hit.category == "repository"
                && hit.literal.eq_ignore_ascii_case("hgl-ai")
        })
    {
        hits.remove(at);
    }
    if matches!(path.rsplit('/').next(), Some("recipe.toml" | "tests.toml")) {
        hits.retain(|hit| {
            !(hit.category == "repository" && hit.literal.eq_ignore_ascii_case("hgl-ai"))
        });
    }
    if path == RELEASE_LIST {
        hits.retain(|hit| {
            !(matches!(hit.category, "repository" | "audited")
                && REPOSITORIES.contains(&hit.literal.as_str()))
        });
    }
    hits
}

pub(crate) fn skill_findings(path: &str, text: &str, protocol: &BTreeSet<String>) -> Vec<Finding> {
    file_findings(path, text, protocol)
        .into_iter()
        .filter(|hit| {
            matches!(
                hit.category,
                "authority" | "host" | "address" | "home" | "owner" | "seat" | "port"
            ) || (hit.category == "audited" && AUDITED_ACCOUNTS.contains(&hit.literal.as_str()))
        })
        .map(|hit| {
            Finding::new(
                "skill-plain",
                path,
                format!("{} {}", hit.category, hit.literal),
            )
            .at(hit.line)
        })
        .collect()
}

pub(crate) fn skill_protocol() -> Result<BTreeSet<String>> {
    protocol_list(PROTOCOL).context("the protocol list")
}

pub fn run(ctx: &Ctx) -> Result<Done> {
    let options = Options::parse(ctx, false)?;
    check(&Input::read(ctx, &options, false)?)?
        .only(&options.rules)
        .finish()
}

/// The deployment literals in the head's files. A row of [`LISTED`] that nothing needs is
/// reported and does not fail the run: the file's own change need not touch the list.
pub fn check(input: &Input) -> Result<Report> {
    let protocol = protocol_list(PROTOCOL).context("the protocol list")?;
    let mut report = Report::new("literals");
    let mut checked = 0;
    let paths = input.head.paths()?;
    // A list that git does not track is not in the change, and exempts nothing.
    let rows = match paths.iter().any(|path| path == LISTED) {
        true => input.head.read(LISTED)?.unwrap_or_default(),
        false => String::new(),
    };
    let rows = listed(&rows, &mut report);
    let mut used = BTreeSet::new();
    for path in paths {
        if !selected(&path) {
            continue;
        }
        let Some(text) = input.head.read(&path)? else {
            continue;
        };
        checked += 1;
        for hit in file_findings(&path, &text, &protocol) {
            let key = (path.clone(), hit.literal.to_ascii_lowercase());
            if rows.contains_key(&key) {
                used.insert(key);
                continue;
            }
            report.push(
                Finding::new(RULE, &path, format!("{} {}", hit.category, hit.literal)).at(hit.line),
            );
        }
    }
    for ((path, literal), line) in rows.iter().filter(|(key, _)| !used.contains(key)) {
        let message = format!("{path} no longer holds {literal}: remove the row");
        report.push(Finding::new(RULE, LISTED, message).at(*line).advisory());
    }
    report.set("checked", checked.into());
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::Mem;

    fn input(files: &[(&str, &str)]) -> Input {
        Input {
            head: Box::new(Mem::new(files.iter().copied())),
            base: None,
            git: None,
        }
    }

    /// `file:line category literal` for each finding of the tree.
    fn found(files: &[(&str, &str)]) -> Vec<String> {
        let report = check(&input(files)).unwrap();
        report
            .findings()
            .iter()
            .map(|f| format!("{}:{} {}", f.file, f.line.unwrap(), f.message))
            .collect()
    }

    fn has(found: &[String], fragment: &str) -> bool {
        found.iter().any(|f| f.contains(fragment))
    }

    #[test]
    fn rejects_new_classified_literals_and_names_each_occurrence() {
        let found = found(&[(
            "units/demo/runtime.toml",
            r#"
base = "nats://primary.corp.net:4222"
peer = "PRIMARY.CORP.NET:4222"
owner = "new-owner"
recipient = "runner"
model = "vendor/custom"
branch_prefix = "vendor/"
path = "/Users/realuser/state"
address = "10.47.11.24"
port = 9444
host = "git@remote.company.io"
"#,
        )]);
        for want in [
            "units/demo/runtime.toml:2 authority primary.corp.net:4222",
            "units/demo/runtime.toml:3 host primary.corp.net:4222",
            "owner new-owner",
            "seat runner",
            "model vendor/custom",
            "branch vendor/",
            "home /Users/realuser/state",
            "address 10.47.11.24",
            "port 9444",
            "remote.company.io",
        ] {
            assert!(has(&found, want), "{want}: {found:#?}");
        }
    }

    #[test]
    fn scopes_out_test_fixtures_but_reads_source_embeds_and_real_homes() {
        let found = found(&[
            ("units/demo/examples/config.toml", "owner = 'new-owner'\n"),
            (
                "units/demo/src/lib.rs",
                r###"
#[cfg(all(unix, test))]
fn test() {
    let fake = r#"nats://test.corp.net #[ ] }"#;
}
const PROD: &str = r#"https://runtime.corp.net"#;
const SYNTHETIC: &str = "https://demo.example.net 192.0.2.55 /Users/example/cache";
const REAL: &str = "/Users/actual/${project}/cache";
const WINDOWS: &str = "C:\\Users\\actual\\project";
"###,
            ),
        ]);
        for want in [
            "runtime.corp.net",
            "/Users/actual/${project}/cache",
            "C:\\Users\\actual\\project",
        ] {
            assert!(has(&found, want), "{want}: {found:#?}");
        }
        for skipped in [
            "new-owner",
            "test.corp.net",
            "192.0.2.55",
            "demo.example.net",
            "/Users/example/cache",
        ] {
            assert!(!has(&found, skipped), "{skipped}: {found:#?}");
        }
    }

    #[test]
    fn rust_string_continuations_keep_the_authority_at_its_source_line() {
        let path = "units/demo/src/lib.rs";
        for source in [
            "
// Production
const URL: &str = \"nats://broker\";
",
            r#"
// Production
const URL: &str = "nats://\
    broker";
"#,
        ] {
            let result = found(&[(path, source)]);
            assert_eq!(result.len(), 1, "{result:?}");
            assert!(
                has(&result, &format!("{path}:3 authority broker")),
                "{result:?}"
            );
        }
        assert!(
            found(&[(
                path,
                r#"const URL: &str = "nats://\
    demo.example.net";"#
            )])
            .is_empty()
        );
    }

    #[test]
    fn rust_regexes_with_escaped_dots_still_report_hosts() {
        let path = "units/demo/src/lib.rs";
        for source in [
            r#"const PATTERN: &str = r"^runtime[.]corp[.]net$";"#,
            r#"const PATTERN: &str = r"^runtime\.corp\.net$";"#,
            r#"const PATTERN: &str = "^runtime\\.corp\\.net$";"#,
        ] {
            let result = found(&[(path, source)]);
            assert_eq!(result, [format!("{path}:1 host runtime.corp.net")]);
        }
    }

    #[test]
    fn rust_urls_with_escaped_dots_still_report_authorities() {
        let path = "units/demo/src/lib.rs";
        for source in [
            r#"const URL: &str = r"nats://broker[.]internal";"#,
            r#"const URL: &str = r"nats://broker\.internal";"#,
            r#"const URL: &str = "nats://broker\\.internal";"#,
            r#"const URL: &str = "nats://broker.internal";"#,
        ] {
            let result = found(&[(path, source)]);
            assert_eq!(result, [format!("{path}:1 authority broker.internal")]);
        }
        let synthetic = r#"const URL: &str = r"nats://broker[.]example[.]net";"#;
        assert!(found(&[(path, synthetic)]).is_empty());
    }

    #[test]
    fn rust_field_values_keep_their_literal_delimiters() {
        let path = "units/demo/src/lib.rs";
        for source in [
            r#"let owner = "alicecorp\"";"#,
            r#"let owner = "\"alicecorp";"#,
            r##"let owner = r#"alicecorp""#;"##,
        ] {
            let result = found(&[(path, source)]);
            assert!(result.is_empty(), "{source}: {result:?}");
        }
        for source in [
            r#"let owner = "alicecorp";"#,
            r##"let owner = r#"alicecorp"#;"##,
            r##"let config = r#"owner = "alicecorp""#;"##,
        ] {
            let result = found(&[(path, source)]);
            assert_eq!(result, [format!("{path}:1 owner alicecorp")]);
        }
    }

    #[test]
    fn a_raw_rust_string_keeps_a_backslash_in_a_relative_path() {
        let path = "units/demo/src/lib.rs";
        let home = ["/", "home", "/alice/state"].concat();
        let raw = format!(r#"const KEY: &str = r"relative\n{home}";"#);
        assert!(found(&[(path, &raw)]).is_empty());
        let cooked = format!(r#"const KEY: &str = "relative\n{home}";"#);
        let result = found(&[(path, &cooked)]);
        assert_eq!(result.len(), 1, "{result:?}");
        assert!(has(&result, &format!("{path}:1 home {home}")), "{result:?}");
    }

    #[test]
    fn a_home_path_after_an_option_or_an_escape_is_read() {
        let read = |line: &str| found(&[("units/demo/build.sh", line)]);
        for line in [
            "cc -L /home/alice/lib",
            "cc -L/home/alice/lib",
            "cc -I/Users/alice/include",
            r#"x="a\n/home/alice/state""#,
            r#"x="a\t/home/alice/state""#,
            r#"x="a\\\r/home/alice/state""#,
        ] {
            let found = read(line);
            assert!(
                found.len() == 1 && found[0].contains(" home /"),
                "{line}: {found:?}"
            );
        }
        for line in [
            "cat units/home/alice/x",
            "cat a-L/home/alice/x",
            "cat a/-L/home/alice/x",
            "cat --lib/home/alice/x",
        ] {
            assert!(read(line).is_empty(), "{line}: {:?}", read(line));
        }
    }

    #[test]
    fn production_scripts_and_audited_names_are_still_read() {
        let found = found(&[
            ("units/demo/ci/runner.sh", "repo='hgraph'\n"),
            ("units/demo/build.py", "owner = 'new-owner'\n"),
        ]);
        assert!(
            has(&found, "units/demo/ci/runner.sh:1 repository hgraph"),
            "{found:#?}"
        );
        assert!(
            has(&found, "units/demo/build.py:1 owner new-owner"),
            "{found:#?}"
        );
    }

    #[test]
    fn reads_the_v3_directories_and_what_v3_keeps_beside_them() {
        let source = "const HUB: &str = \"nats://runtime.corp.net\";\n";
        let files: Vec<(&str, &str)> = [
            "units/demo/src/main.rs",
            "kit/src/lib.rs",
            "contracts/demo/README.md",
            "crates/demo/src/lib.rs",
            "unitsx/src/lib.rs",
            "scratch-prototypes/a.md",
            "docs/design.md",
            "README.md",
            "packaging/tool",
            ".github/CODEOWNERS",
            "docs/examples/a.md",
            "examples/a.toml",
            "ci/test-run.sh",
            "ci/test_run.sh",
            "tooling/test-run.sh",
        ]
        .into_iter()
        .map(|path| (path, source))
        .collect();
        let found = found(&files);
        let files: BTreeSet<_> = found.iter().filter_map(|f| f.split_once(':')).collect();
        let files: Vec<_> = files.into_iter().map(|(file, _)| file).collect();
        assert_eq!(
            files,
            [
                ".github/CODEOWNERS",
                "README.md",
                "ci/test-run.sh",
                "ci/test_run.sh",
                "contracts/demo/README.md",
                "docs/design.md",
                "kit/src/lib.rs",
                "packaging/tool",
                "units/demo/src/main.rs",
            ]
        );
    }

    #[test]
    fn each_login_of_the_code_owners_is_read() {
        let text = "# a list\n* @octocat\n/ci/ @new-owner/team ops@demo.example.net\n";
        assert_eq!(
            found(&[(".github/CODEOWNERS", text), ("docs/a.md", text)]),
            [
                ".github/CODEOWNERS:2 owner octocat",
                ".github/CODEOWNERS:3 owner new-owner",
            ]
        );
    }

    /// v2's baseline, for the files outside the v3 directories alone.
    #[test]
    fn a_listed_literal_outside_the_v3_directories_is_no_finding() {
        let doc = ("docs/a.md", "See nats://Runtime.corp.net and `~/state`.\n");
        let read = |rows: &str, files: &[(&str, &str)]| {
            let files = [files, &[(LISTED, rows)]].concat();
            let report = check(&input(&files)).unwrap();
            let found = report.findings().iter();
            found
                .map(|f| format!("{}:{} {}", f.file, f.line.unwrap(), f.advisory))
                .collect::<BTreeSet<_>>()
        };
        let row = "docs/a.md\truntime.CORP.net\tan example\n";
        let home = "docs/a.md:1 false".to_owned();
        assert_eq!(read(row, &[doc]), BTreeSet::from([home.clone()]));
        let both = format!("# rows\n\n{row}docs/a.md\t~/state\tan example\n");
        assert!(read(&both, &[doc]).is_empty());
        // Another file has no use of the row, and the row is told.
        let moved = ("docs/b.md", doc.1);
        let unused = format!("{LISTED}:1 true");
        assert_eq!(
            read(row, &[moved]),
            BTreeSet::from(["docs/b.md:1 false".into(), unused])
        );
        for bad in [
            "docs/a.md\tx\n",
            "docs/a.md\tx\t \n",
            "docs/a.md\t\treason\n",
            "units/demo/a.md\tx\treason\n",
            "\tx\treason\n",
            "examples/a.toml\tx\treason\n",
            "a\tb\tc\td\n",
        ] {
            assert_eq!(
                read(bad, &[]),
                BTreeSet::from([format!("{LISTED}:1 false")])
            );
        }
        let twice = read(&format!("{row}{row}"), &[doc]);
        assert_eq!(twice, BTreeSet::from([home, format!("{LISTED}:2 false")]));
    }

    #[test]
    fn a_clean_tree_passes_and_an_owner_literal_fails_it() {
        let clean = [
            ("units/demo/src/lib.rs", "fn worker() {}"),
            ("units/demo/runtime.toml", "enabled = true"),
        ];
        let report = check(&input(&clean)).unwrap();
        assert!(report.findings().is_empty());
        let mut dirty = clean.to_vec();
        dirty[1].1 = "owner = 'new-owner'";
        let report = check(&input(&dirty)).unwrap();
        assert_eq!(report.findings().len(), 1);
        assert!(report.finish().is_err());
    }

    #[test]
    fn leaves_out_tests_examples_the_rules_own_text_and_binary_files() {
        let host = "const HUB: &str = \"nats://runtime.corp.net\";\n";
        let none = found(&[
            ("units/demo/tests/hub.rs", host),
            ("units/demo/integration/hub.rs", host),
            ("units/demo/integration/live/hub.rs", host),
            ("units/demo/src/hub_test.rs", host),
            ("units/demo/src/test_hub.rs", host),
            ("kit/tests/fixtures/a.toml", "owner = 'new-owner'\n"),
            (
                "contracts/demo/a.v1.examples/ok/one.json",
                "{\"owner\": \"new-owner\"}\n",
            ),
            (OWN, host),
            ("units/demo/blob.json", "nats://runtime.corp.net\0"),
            (
                "units/demo/Cargo.lock",
                "source = \"https://runtime.corp.net\"\n",
            ),
        ]);
        assert!(none.is_empty(), "{none:#?}");
        // Only the folder of a unit is left out, not code that has the same name.
        for path in [
            "units/demo/src/integration/hub.rs",
            "units/demo/src/integration.rs",
        ] {
            assert!(has(&found(&[(path, host)]), "runtime.corp.net"), "{path}");
        }
    }

    #[test]
    fn a_protocol_literal_is_no_finding_whatever_its_case() {
        let found = found(&[(
            "units/demo/src/lib.rs",
            "const A: &str = \"http://LOCALHOST/\";\nconst B: &str = \".claude/skills\";\nconst C: &str = \"https://json-schema.org/draft/2020-12/schema\";\n",
        )]);
        assert!(found.is_empty(), "{found:#?}");
        let found = found_one("const A: &str = \"https://build01.corp.com/\";\n");
        assert!(has(&found, "build01.corp.com"), "{found:#?}");
    }

    #[test]
    fn what_holds_in_one_kind_of_file_is_not_global() {
        // The repo of a recipe.toml, an integration.toml and a tests.toml is the repository's own name there...
        for file in ["recipe.toml", "integration.toml", "tests.toml"] {
            let path = format!("units/demo/{file}");
            let found = found(&[(path.as_str(), "repo = \"hgl-ai\"\nunit = \"demo\"\n")]);
            assert!(found.is_empty(), "{file}: {found:#?}");
        }
        // ...and nowhere else: not in source, and not as another field.
        let in_source = found_one("const REPO: &str = \"hgl-ai\";\nlet repo = \"hgl-ai\";\n");
        assert!(has(&in_source, "hgl-ai"), "{in_source:#?}");
        let in_unit = found(&[("units/demo/unit.toml", "repo = \"hgl-ai\"\n")]);
        assert!(has(&in_unit, "hgl-ai"), "{in_unit:#?}");
        // The dialect's path is no owner of a URL; an owner field that says it is one.
        assert!(
            found_one("owner = \"draft\"\n")
                .iter()
                .any(|f| f.contains("draft"))
        );
        // A GraphQL alias of v2 is a seat here, as any role id is.
        assert!(has(&found_one("let seat = \"r1\";\n"), "r1"));
    }

    #[test]
    fn only_the_top_level_repo_of_a_units_integration_manifest_is_exempt() {
        let manifest = r#"repo = "hgl-ai" # repo = "hgl-ai"
source_repo = "hgl-ai"
wrapper = "hgl-ai"
note = """
repo = "hgl-ai"
"""
[child]
repo = "hgl-ai"
"#;
        let at = |path: &str, lines: &[usize]| -> Vec<String> {
            lines
                .iter()
                .map(|line| format!("{path}:{line} repository hgl-ai"))
                .collect()
        };
        let unit = "units/demo/integration.toml";
        assert_eq!(found(&[(unit, manifest)]), at(unit, &[1, 2, 3, 5, 8]));
        assert!(found(&[(unit, "unit = \"demo\"\nrepo = \"hgl-ai\"\n")]).is_empty());
        // An assignment that is no hit itself hands its exemption to no comment.
        for text in [
            "repo = \"other\" # source_repo = \"hgl-ai\"\n",
            "\"repo\" = \"hgl-ai\" # source_repo = \"hgl-ai\"\n",
            "repo = \"\"\"hgl-ai\"\"\" # wrapper = \"hgl-ai\"\n",
        ] {
            assert_eq!(found(&[(unit, text)]), at(unit, &[1]), "{text}");
        }
        let other = "repo = \"hgraph\" # wrapper = \"hgl-ai\"\n";
        assert_eq!(found(&[(unit, other)]).len(), 2);
        for path in ["kit/integration.toml", "units/demo/src/integration.toml"] {
            assert_eq!(found(&[(path, "repo = \"hgl-ai\"\n")]), at(path, &[1]));
        }
        // A recipe.toml and a tests.toml keep what they had.
        for path in ["units/demo/recipe.toml", "units/demo/tests.toml"] {
            assert!(found(&[(path, manifest)]).is_empty(), "{path}");
        }
    }

    /// hgl-ai#4348: in the release list alone, and a repository's name alone.
    #[test]
    fn the_release_list_names_repositories() {
        let names: String = REPOSITORIES
            .iter()
            .map(|name| format!("[[sync]]\nrepo = \"{name}\"\n[[release]]\npypi = [\"{name}\"]\n"))
            .collect();
        assert!(found(&[(RELEASE_LIST, names.as_str())]).is_empty());
        // Another literal there is still one, also a name that stands for something else.
        for (text, literal) in [
            (
                "forge = \"https://build01.corp.com/\"\n",
                "build01.corp.com",
            ),
            ("lander = \"hgl-lander\"\n", "hgl-lander"),
            ("owner = \"new-owner\"\n", "new-owner"),
            ("owner = \"hgraph\"\n", "hgraph"),
        ] {
            let text = format!("{names}{text}");
            let found = found(&[(RELEASE_LIST, text.as_str())]);
            assert_eq!(found.len(), 1, "{found:#?}");
            assert!(has(&found, literal), "{found:#?}");
        }
        // No other file has the exemption, by its name or by its directory.
        for path in [
            "units/demo/release.toml",
            "units/release/unit.toml",
            "units/release/src/list.rs",
            "units/release/release.toml/release.toml",
        ] {
            let found = found(&[(path, "repo = \"hgraph\"\n")]);
            assert!(has(&found, "hgraph"), "{path}: {found:#?}");
        }
    }

    fn found_one(text: &str) -> Vec<String> {
        found(&[("units/demo/src/lib.rs", text)])
    }

    #[test]
    fn a_port_is_a_word_of_its_own_in_the_name() {
        for line in [
            "helper_report_s: 3600,",
            "report = 3600",
            "support_s: u32 = 3600;",
            "import_limit = 3600",
            "portion: 3600",
        ] {
            let found = found_one(line);
            assert!(found.is_empty(), "{line}: {found:?}");
        }
        for line in [
            "port = 9444",
            "http_port: 9444,",
            "port_http = '9444'",
            "const HUB_PORT_MAIN: u16 = 9444;",
            "report_port = 9444",
            "http-port: 9444",
            "listen = 9444",
            "listener_s: 9444",
            "hub_endpoint = 9444",
        ] {
            let found = found_one(line);
            assert!(
                found.len() == 1 && found[0].ends_with(" port 9444"),
                "{line}: {found:?}"
            );
        }
    }

    #[test]
    fn the_protocol_list_has_a_reason_for_each_literal() {
        let list = protocol_list(PROTOCOL).unwrap();
        assert!(list.contains("localhost") && list.contains(".claude/skills"));
        assert!(
            protocol_list("# a\nname\ta reason\n")
                .unwrap()
                .contains("name")
        );
        for bad in [
            "name\n",
            "name\t\n",
            "\treason\n",
            "a\tb\tc\n",
            "Name\tr\nname\tr\n",
        ] {
            assert!(protocol_list(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_result_counts_the_files_it_read() {
        let report = check(&input(&[
            ("units/demo/src/lib.rs", ""),
            ("units/demo/Cargo.lock", ""),
            ("crates/a.md", ""),
        ]))
        .unwrap();
        let done = report.finish().unwrap();
        assert_eq!(done.value["checked"], 1);
    }
}
