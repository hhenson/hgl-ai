//! The `test-time` rule of `change` (hgl-ai#5409, hgl-ai#2389, hgl-ai#1941): the unit-tier
//! test code of a unit and of the kit gains no wall-clock read, child process spawn or real
//! hub start (`AGENTS.md`, hgl-ai#305). Adapted from v2's `crates/ci/src/test_time.rs` to
//! v3's `--base` comparison per target (`units/<unit>` or `kit`) with no baseline file.
//!
//! Integration-tier test code (under `#[cfg(feature = "integration")]` /
//! `#[cfg(feature = "integration-tests")]` or `Cargo.toml` `[[test]]` entries with
//! `required-features`) is excluded. An approved exception is marked
//! `// test-time: exception: <why>` on its line or above it.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use regex::{Captures, Regex};

use crate::{
    diff::Diff,
    finding::Finding,
    rust_source::{re, strip_comments},
    source::Source,
    test_code::{rust_target, unit_test_code},
};

const RULE: &str = "test-time";
const KINDS: [&str; 3] = ["clock", "process", "hub"];

fn prefix(text: &str, end: usize, limit: usize) -> &str {
    let mut start = end.saturating_sub(limit);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..end]
}

fn line_of(text: &str, offset: usize) -> usize {
    1 + text.as_bytes()[..offset]
        .iter()
        .filter(|&&c| c == b'\n')
        .count()
}

/// `code` with paths through renamed imports spelt by their original type name.
fn unaliased(full_code: &str, mut code: String) -> Result<String> {
    for import in re!(r"\buse\b[^;]*;").find_iter(full_code) {
        let statement = import.as_str();
        for renamed in
            re!(r"\b(SystemTime|Command|TestHub|HubOptions|LaidOut)\s+as\s+([A-Za-z_]\w*)")
                .captures_iter(statement)
        {
            if &renamed[2] == "_" {
                continue;
            }
            let path = Regex::new(&format!(r"(^|[^.\w]){}(\s*::)", &renamed[2]))?;
            code = path
                .replace_all(&code, |m: &Captures<'_>| {
                    format!("{}{}{}", &m[1], &renamed[1], &m[2])
                })
                .into_owned();
        }
        if re!(r"\bstd\s*::\s*(?:time\b|\{[^;]*\btime\b)").is_match(statement) {
            for renamed in re!(r"\bInstant\s+as\s+([A-Za-z_]\w*)").captures_iter(statement) {
                if &renamed[1] == "_" {
                    continue;
                }
                let path = Regex::new(&format!(r"(^|[^.\w]){}(\s*::)", &renamed[1]))?;
                code = path
                    .replace_all(&code, |m: &Captures<'_>| {
                        format!("{}std::time::Instant{}", &m[1], &m[2])
                    })
                    .into_owned();
            }
        }
    }
    Ok(code)
}

fn uses_tokio_instant(code: &str) -> bool {
    re!(r"\buse\s+(?:tokio\s*::\s*time|time)\s*::\s*(?:Instant\s*;|\{[^}]*\bInstant\b[^}]*\})")
        .is_match(code)
}

fn uses_std_instant(code: &str) -> bool {
    let pat = re!(r"\buse\s+std\s*::\s*time\s*::\s*(?:Instant\s*;|\{[^}]*\bInstant\b[^}]*\})");
    pat.is_match(code)
}

fn instant_is_wall(offset: usize, full_code: &str, counted: &str) -> bool {
    let window = prefix(counted, offset, 60);
    if re!(r"(?:^|[^:\w])(?:::\s*)?std\s*::\s*time\s*::\s*$").is_match(window) {
        return true;
    }
    if re!(r"(?:^|[^:\w])(?:::\s*)?tokio\s*::\s*time\s*::\s*$").is_match(window) {
        return false;
    }
    if re!(r"(?:^|[^:\w])time\s*::\s*$").is_match(window) {
        let std_mod = re!(r"\buse\s+std\s*::\s*(?:time\s*;|\{[^}]*\btime\b[^}]*\})");
        let tokio_mod = re!(r"\buse\s+tokio\s*::\s*(?:time\s*;|\{[^}]*\btime\b[^}]*\})");
        return std_mod.is_match(full_code) && !tokio_mod.is_match(full_code);
    }
    if uses_tokio_instant(counted) && !uses_std_instant(counted) {
        return false;
    }
    !uses_tokio_instant(full_code) || uses_std_instant(full_code)
}

/// The lines that an exception comment leaves out: its own, where code stands beside it,
/// else the next line that holds code.
fn excepted(raw: &str) -> BTreeSet<usize> {
    let (text, code) = strip_comments(raw);
    let code: Vec<&str> = code.lines().collect();
    re!(r"//[ \t]*test-time:[ \t]*exception:[ \t]*\S")
        .find_iter(raw)
        // In a comment, not in a literal.
        .filter(|mark| text.as_bytes()[mark.start()] == b' ')
        .filter_map(|mark| {
            (line_of(raw, mark.start()) - 1..code.len()).find(|&at| !code[at].trim().is_empty())
        })
        .map(|at| at + 1)
        .collect()
}

/// The lines of each file's sites, by kind, in the order of `KINDS`.
type Sites = BTreeMap<String, [Vec<usize>; KINDS.len()]>;
type Tree = BTreeMap<String, String>;

fn sites(files: &Tree, manifests: &Tree) -> Result<Sites> {
    let mut found = Sites::new();
    for (path, test) in unit_test_code(files, manifests) {
        let raw = &files[&path];
        let (_, full_code) = strip_comments(raw);
        let (_, code) = strip_comments(&test);
        let code = unaliased(&full_code, code)?;
        let lines = |offsets: Vec<usize>| -> Vec<usize> {
            offsets.into_iter().map(|at| line_of(&code, at)).collect()
        };
        let clock = lines(
            re!(r"\b(?:Instant|SystemTime)\s*::\s*now\b")
                .find_iter(&code)
                .filter(|m| {
                    m.as_str().starts_with("SystemTime")
                        || instant_is_wall(m.start(), &full_code, &code)
                })
                .map(|m| m.start())
                .collect(),
        );
        let process = lines(
            re!(r"\bCommand\s*::\s*new\s*\(")
                .find_iter(&code)
                .map(|m| m.start())
                .collect(),
        );
        let mut hub_offsets: Vec<usize> =
            re!(r"\b(?:TestHub|HubOptions|LaidOut)\s*::\s*(?:start|try_start)\s*\(")
                .find_iter(&code)
                .map(|m| m.start())
                .collect();
        for m in re!(r"\.\s*(?:start|try_start)\s*\(").find_iter(&code) {
            if re!(r"\bHubOptions\s*(?:::|\{)").is_match(prefix(&code, m.start(), 600)) {
                hub_offsets.push(m.start());
            }
        }
        let hub = lines(hub_offsets);
        let mut at = [clock, process, hub];
        let excepted = excepted(raw);
        for lines in &mut at {
            lines.retain(|line| !excepted.contains(line));
            lines.sort_unstable();
        }
        if at.iter().any(|lines| !lines.is_empty()) {
            found.insert(path, at);
        }
    }
    Ok(found)
}

/// The unit or the kit whose Cargo manifest `path` is.
fn manifest_target(path: &str) -> Option<&str> {
    let rest = path.strip_suffix("/Cargo.toml")?;
    if rest == "kit" {
        return Some("kit");
    }
    let unit = rest.strip_prefix("units/")?;
    (!unit.is_empty() && !unit.contains('/')).then_some(rest)
}

fn target(path: &str) -> Option<&str> {
    rust_target(path).or_else(|| manifest_target(path))
}

/// Judge the targets whose Rust or manifest the change touches: no kind's count of a target
/// rises above the base's. The finding names each file whose own count rose.
pub fn check(head: &dyn Source, base: &dyn Source, diff: &Diff) -> Result<Vec<Finding>> {
    let touched = diff.touched();
    let targets: BTreeSet<&str> = touched.iter().filter_map(|path| target(path)).collect();
    let mut findings = Vec::new();
    if targets.is_empty() {
        return Ok(findings);
    }
    let relevant = |source: &dyn Source| -> Result<Vec<String>> {
        let mut paths = source.paths()?;
        paths.retain(|path| target(path).is_some_and(|t| targets.contains(t)));
        Ok(paths)
    };
    let mut now_files = BTreeMap::new();
    let mut now_manifests = BTreeMap::new();
    for path in relevant(head)? {
        if let Some(text) = head.read(&path)? {
            if let Some(t) = manifest_target(&path) {
                now_manifests.insert(t.to_owned(), text);
            } else {
                now_files.insert(path, text);
            }
        }
    }
    let mut before_files = BTreeMap::new();
    let mut before_manifests = BTreeMap::new();
    for path in relevant(base)? {
        // A file that the change leaves alone is the same at the base: not read again.
        let same = !touched.contains(path.as_str());
        if let Some(t) = manifest_target(&path) {
            let text = if same {
                now_manifests.get(t).cloned()
            } else {
                base.read(&path)?
            };
            if let Some(text) = text {
                before_manifests.insert(t.to_owned(), text);
            }
        } else {
            let text = if same {
                now_files.get(&path).cloned()
            } else {
                base.read(&path)?
            };
            if let Some(text) = text {
                before_files.insert(path, text);
            }
        }
    }
    let (now, before) = (
        sites(&now_files, &now_manifests)?,
        sites(&before_files, &before_manifests)?,
    );
    let total = |sites: &Sites, of: &str, kind: usize| -> usize {
        sites
            .iter()
            .filter(|(path, _)| rust_target(path) == Some(of))
            .map(|(_, lines)| lines[kind].len())
            .sum()
    };
    for &of in &targets {
        for (kind, name) in KINDS.iter().enumerate() {
            let (have, had) = (total(&now, of, kind), total(&before, of, kind));
            if have <= had {
                continue;
            }
            for (path, lines) in now.iter().filter(|(p, _)| rust_target(p) == Some(of)) {
                let old = diff.moved.get(path).unwrap_or(path);
                let was = before.get(old).map_or(0, |lines| lines[kind].len());
                if lines[kind].len() <= was {
                    continue;
                }
                findings.push(
                    Finding::new(
                        RULE,
                        path,
                        format!(
                            "{name}: {} in this file, {was} at the base; {have} in {of}, {had} \
                             at the base. Unit tests gain no wall clock, child process or real \
                             hub: use paused Tokio time, an injected clock, or the integration \
                             tier. An approved exception is marked `// {RULE}: exception: <why>`",
                            lines[kind].len()
                        ),
                    )
                    .at(lines[kind][0]),
                );
            }
        }
    }
    Ok(findings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{change, source::Input, source::Mem};

    fn tree(files: &[(&str, &str)]) -> (BTreeMap<String, String>, BTreeMap<String, String>) {
        let mut rs = BTreeMap::new();
        let mut manifests = BTreeMap::new();
        for (path, text) in files {
            if let Some(t) = manifest_target(path) {
                manifests.insert(t.to_owned(), (*text).to_owned());
            } else {
                rs.insert((*path).to_owned(), (*text).to_owned());
            }
        }
        (rs, manifests)
    }

    /// Each row as kind, file and count.
    fn counted(files: &[(&str, &str)]) -> Vec<String> {
        let (rs, manifests) = tree(files);
        sites(&rs, &manifests)
            .unwrap()
            .iter()
            .flat_map(|(path, lines)| {
                KINDS
                    .iter()
                    .zip(lines)
                    .filter(|(_, lines)| !lines.is_empty())
                    .map(move |(kind, lines)| format!("{kind} {path} {}", lines.len()))
            })
            .collect()
    }

    /// The `test-time` findings of `change` from `base` to `head`, as file, line, message.
    fn judged(base: &[(&str, &str)], head: &[(&str, &str)]) -> Vec<(String, usize, String)> {
        let input = Input {
            head: Box::new(Mem::new(head.iter().copied())),
            base: Some(Box::new(Mem::new(base.iter().copied()))),
            git: None,
        };
        change::check(&input)
            .unwrap()
            .findings()
            .iter()
            .filter(|f| f.rule == RULE)
            .map(|f| (f.file.clone(), f.line.unwrap(), f.message.clone()))
            .collect()
    }

    #[test]
    fn wall_clock_reads_are_distinguished_from_tokio_instant() {
        let wall = r#"
use std::time::{Instant as Wall, SystemTime as Sys};
fn prod() { std::time::Instant::now(); SystemTime::now(); }
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unit() {
        let _ = std::time::Instant::now();
        let _ = SystemTime::now();
        let _ = Wall::now();
        let _ = Sys::now();
        let _ = tokio::time::Instant::now();
    }
    #[tokio::test(start_paused = true)]
    async fn paused() {
        let _ = tokio::time::Instant::now();
        let _ = std::time::Instant::now();
    }
}
"#;
        let tokio_only = r#"
use std::time::Instant;
fn prod() { let _ = Instant::now(); }
#[cfg(test)]
mod tests {
    use tokio::time::Instant;
    #[tokio::test(start_paused = true)]
    async fn unit() {
        let _ = Instant::now();
        let _ = tokio::time::Instant::now();
    }
}
"#;
        let std_mod = r#"
use std::time;
#[test]
fn unit() {
    let _ = time::Instant::now();
}
"#;
        let bare_tokio = r#"
use tokio::time::Instant;
#[test]
fn unit() {
    let _ = Instant::now();
    let _ = time::Instant::now();
}
"#;
        assert_eq!(
            counted(&[
                ("units/demo/src/lib.rs", wall),
                ("units/other/src/lib.rs", tokio_only),
                ("units/stdmod/src/lib.rs", std_mod),
                ("units/tok/src/lib.rs", bare_tokio),
            ]),
            [
                "clock units/demo/src/lib.rs 5",
                "clock units/stdmod/src/lib.rs 1",
            ]
        );
    }

    #[test]
    fn child_processes_and_real_hubs_count_in_unit_tests_only() {
        let lib = r#"
use hgl_ai_kit::testing::hub_process::HubOptions;
fn prod() {
    std::process::Command::new("echo");
    TestHub::start();
    HubOptions::flags().start();
    LaidOut::start(&layout, &["a"]);
}
#[cfg(test)]
mod tests {
    use std::process::Command as Cmd;
    use hgl_ai_kit::testing::layout::LaidOut as Live;
    #[test]
    fn processes() {
        Command::new("echo");
        std::process::Command::new("true");
        tokio::process::Command::new("sh");
        Cmd::new("git");
        // Command::new("comment")
        let _ = "Command::new(\"literal\")";
    }
    #[tokio::test]
    async fn hubs() {
        let _ = TestHub::start();
        let _ = TestHub::try_start(false);
        let _ = HubOptions::default().start();
        let _ = HubOptions::conf(conf)
            .dir(dir.path())
            .try_start();
        let _ = LaidOut::start(&layout, &["state"]).await;
        let _ = Live::start(&layout, &["state"]).await;
    }
}
"#;
        // Importing HubOptions without constructing one does not flag unrelated `.start()`.
        let unrelated = r#"
use hgl_ai_kit::testing::hub_process::HubOptions;
#[test]
fn service_start() {
    let svc = Service::new();
    svc.start();
}
"#;
        assert_eq!(
            counted(&[
                ("units/demo/src/lib.rs", lib),
                ("units/clean/tests/all.rs", unrelated),
            ]),
            [
                "process units/demo/src/lib.rs 4",
                "hub units/demo/src/lib.rs 6",
            ]
        );
    }

    #[test]
    fn integration_tier_cfg_gates_and_submodules_are_excluded() {
        let lib = r#"
#[cfg(test)]
mod unit_cases;
#[cfg(all(test, feature = "integration"))]
#[path = "tests/integration.rs"]
mod integration;
#[cfg(feature = "integration")]
#[cfg(test)]
mod stacked_above {
    fn live() { Command::new("live"); }
}
#[cfg(test)]
#[cfg(feature = "integration")]
mod stacked_below {
    fn live() { TestHub::start(); }
}
#[cfg(test)]
mod mixed {
    #[cfg(feature = "integration")]
    #[tokio::test]
    async fn live() { LaidOut::start(&layout, &["a"]).await; }
    #[cfg(all(unix, feature = "integration-tests"))]
    #[test]
    fn v2_live() { Command::new("v2"); }
    #[test]
    fn unit() { Command::new("unit"); }
}
"#;
        let integration_sub = r#"
#[test]
fn live_in_submodule() {
    Command::new("git");
    TestHub::start();
}
"#;
        let unit_cases = r#"
#[cfg(feature = "integration")]
fn live() { SystemTime::now(); }
fn unit() { SystemTime::now(); }
"#;
        let whole_integration = r#"
#![cfg(all(feature = "integration", target_os = "linux"))]
#[test]
fn live() {
    Command::new("sh");
    Instant::now();
}
"#;
        assert_eq!(
            counted(&[
                ("units/demo/src/lib.rs", lib),
                ("units/demo/src/tests/integration.rs", integration_sub),
                ("units/demo/src/unit_cases.rs", unit_cases),
                ("units/demo/tests/live.rs", whole_integration),
            ]),
            [
                "process units/demo/src/lib.rs 1",
                "clock units/demo/src/unit_cases.rs 1",
            ]
        );
    }

    #[test]
    fn cargo_required_features_gate_integration_binaries_and_private_modules() {
        let manifest = r#"
[package]
name = "demo"
version = "0.1.0"
[features]
integration = []
[[test]]
name = "live"
required-features = ["integration"]
[[test]]
name = "unit"
path = "tests/custom/root.rs"
"#;
        let live = "mod private;\nmod shared;\n#[test]\nfn live() { Command::new(\"live\"); }\n";
        let unit = "#[path = \"../shared/mod.rs\"]\nmod shared;\n";
        let helper = "pub fn run() { Command::new(\"helper\"); }\n";
        assert_eq!(
            counted(&[
                ("units/demo/Cargo.toml", manifest),
                ("units/demo/src/lib.rs", ""),
                ("units/demo/tests/live.rs", live),
                ("units/demo/tests/custom/root.rs", unit),
                ("units/demo/tests/private/mod.rs", helper),
                ("units/demo/tests/shared/mod.rs", helper),
            ]),
            ["process units/demo/tests/shared/mod.rs 1"]
        );

        // Default features enabling `integration` pull gated tests into the unit tier.
        let default_manifest = r#"
[package]
name = "demo"
version = "0.1.0"
[features]
default = ["fixtures"]
fixtures = ["integration"]
integration = []
[[test]]
name = "live"
required-features = ["integration"]
"#;
        let gated_live =
            "#![cfg(feature = \"integration\")]\n#[test]\nfn live() { TestHub::start(); }\n";
        assert_eq!(
            counted(&[
                ("units/demo/Cargo.toml", default_manifest),
                ("units/demo/src/lib.rs", ""),
                ("units/demo/tests/live.rs", gated_live),
            ]),
            ["hub units/demo/tests/live.rs 1"]
        );
    }

    #[test]
    fn kit_testing_library_body_is_production_and_its_unit_tests_are_checked() {
        let lib = "pub mod testing;\n";
        let testing = "pub mod hub_process;\n";
        let hub_process = r#"
pub fn start() {
    let _ = Command::new("nats-server");
    let _ = HubOptions::flags().start();
}
#[cfg(test)]
mod tests {
    #[cfg(feature = "integration")]
    #[test]
    fn live() {
        let _ = TestHub::start();
        let _ = Command::new("true");
    }
    #[test]
    fn unit() {
        let _ = SystemTime::now();
    }
}
"#;
        assert_eq!(
            counted(&[
                ("kit/src/lib.rs", lib),
                ("kit/src/testing.rs", testing),
                ("kit/src/testing/hub_process.rs", hub_process),
                (
                    "units/demo/build.rs",
                    "fn main() { Command::new(\"x\"); }\n"
                ),
            ]),
            ["clock kit/src/testing/hub_process.rs 1"]
        );
    }

    #[test]
    fn an_exception_comment_leaves_out_the_line_it_marks() {
        let text = r#"
#[test]
fn f() {
    // test-time: exception: verifies child exit
    Command::new("a");
    Command::new("b"); // test-time: exception: verifies child exit
    Command::new("c");
    // test-time: exception: multi-line
    // explanation

    Command::new("d");
    // test-time: exception:
    Command::new("e");
    let _ = "// test-time: exception: in a literal";
    Command::new("f");
    // test-sleeps: exception: wrong rule
    Command::new("g");
}
"#;
        let (rs, manifests) = tree(&[("units/demo/tests/all.rs", text)]);
        let found = sites(&rs, &manifests).unwrap();
        assert_eq!(found["units/demo/tests/all.rs"][1], [7, 13, 15, 17]);
    }

    #[test]
    fn a_targets_count_never_rises_above_the_bases() {
        let at = "units/demo/tests/all.rs";
        let one = "#[test]\nfn f() {\n    Command::new(\"a\");\n}\n";
        let two = "#[test]\nfn f() {\n    Command::new(\"a\");\n    Command::new(\"b\");\n}\n";
        assert_eq!(judged(&[(at, two)], &[(at, two)]), []);
        assert_eq!(judged(&[(at, two)], &[(at, one)]), []);
        let found = judged(&[(at, one)], &[(at, two)]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!((found[0].0.as_str(), found[0].1), (at, 3));
        assert!(
            found[0]
                .2
                .starts_with("process: 2 in this file, 1 at the base; 2 in units/demo, 1"),
            "{}",
            found[0].2
        );
        // A new file and a new target start at none.
        assert_eq!(judged(&[], &[(at, one)]).len(), 1);
        assert_eq!(judged(&[], &[("kit/tests/a.rs", one)]).len(), 1);
        // Moving between files of the same target adds none.
        let other = "units/demo/tests/other.rs";
        assert_eq!(judged(&[(at, two)], &[(other, two)]), []);
        assert_eq!(judged(&[(at, two)], &[(at, one), (other, one)]), []);
        // Another target's fall pays for no rise.
        let far = "units/cap/tests/all.rs";
        let found = judged(&[(at, two), (far, one)], &[(at, one), (far, two)]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].0, far);
        // An exception comment prevents the rise.
        let marked = r#"#[test]
fn f() {
    Command::new("a");
    // test-time: exception: fixture
    Command::new("b");
}
"#;
        assert_eq!(judged(&[(at, one)], &[(at, marked)]), []);
    }

    #[test]
    fn ungating_a_test_target_in_cargo_toml_is_caught() {
        let gated = r#"
[package]
name = "demo"
version = "0.1.0"
[features]
integration = []
[[test]]
name = "live"
required-features = ["integration"]
"#;
        let ungated = r#"
[package]
name = "demo"
version = "0.1.0"
[features]
integration = []
[[test]]
name = "live"
"#;
        let live = (
            "units/demo/tests/live.rs",
            "#[test]\nfn t() { TestHub::start(); }\n",
        );
        let found = judged(
            &[("units/demo/Cargo.toml", gated), live],
            &[("units/demo/Cargo.toml", ungated), live],
        );
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].0, live.0);
        assert!(found[0].2.starts_with("hub: 1 in this file, 0 at the base"));
    }
}
