//! The `units` command: each `unit.toml` names contracts that exist; a version that is
//! consumed and that no unit provides is reported; a lock file takes its third-party
//! packages only at versions that the root `Cargo.lock` names, or from any registry where
//! git tracks no root lock; third-party versions that lag are reported; Python, Ruby and Perl
//! files stay in `scratch-prototypes/`, which nothing links to and the farm never names; each unit has a `recipe.toml` and a `tests.toml` of the right form,
//! its recipe builds every platform of its `unit.toml` and of `units/release/release.toml`
//! (with the release's target and build options) or records each in `left_out`,
//! `units/release/recipe.toml` builds each package of `units/release/release.toml` or
//! records it in `left_out`, and its recipe lints its integration tests on each platform
//! of the unit.
//!
//! Rules: `unit-toml`, `unknown-contract`, `unprovided`, `recipe`, `tests`, `release-list`,
//! `lock-source`, `lock-lag`, `script`, `service-setting`, `unit-read`, `untyped-read`, and against a base
//! `version-limit` and `reader-behind` (`crate::versions`). v2 has no code for the first three,
//! `release-list`, `lock-lag` and `unit-read`: they are new and small. `recipe` and `tests`
//! are `crate::recipe`, copied from v2's `Recipe`; `lock-source` is `crate::locks`, moved
//! from v2's `v3-locks`; `script` is `crate::scripts`, from v2's `structure`.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use anyhow::Result;
use hgl_ai_kit::{
    command::{Ctx, Done},
    testing::schema::Schemas,
};

use crate::{
    finding::{Finding, Report},
    locks,
    options::Options,
    recipe::{Arch, LeftWhat, Platform, Recipe, Step, StepTrigger},
    rust_source::{self, re},
    source::{Input, Source},
};

/// The release list (`file.release.release.v1`), when present in the tree.
const RELEASE_LIST: &str = "units/release/release.toml";
/// The schema of a `unit.toml`, by its path among the contracts built into this program.
const UNIT_SCHEMA: &str = "contracts/common/file.unit.v1.schema.json";
/// The declared cross-unit file reads (`unit-read` rule, hgl-ai#4751, hgl-ai#5470).
const UNIT_READS: &str = "units/checks/unit-reads.tsv";

pub fn run(ctx: &Ctx) -> Result<Done> {
    let options = Options::parse(ctx, true)?;
    // Most rules need no base, and a checkout may have none (a shallow one, or one without
    // `main`). A base that the caller names has to be there.
    let input = match Input::read(ctx, &options, options.base.is_none()) {
        Err(_) if options.base.is_none() => Input::read(ctx, &options, false)?,
        read => read?,
    };
    check(&input)?.only(&options.rules).finish()
}

/// `contracts/<dir>/<id>.schema.json`: the id and the directory.
fn contract_id(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix("contracts/")?;
    let (dir, file) = rest.split_once('/')?;
    Some((dir, file.strip_suffix(".schema.json")?))
}

fn name_ok(name: &str) -> bool {
    name.len() <= 32
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// A platform of a `unit.toml`, `linux-arm64`, as a recipe's step names its two parts.
pub(crate) fn platform(p: &str) -> Option<(Platform, Arch)> {
    let (os, arch) = p.split_once('-')?;
    let arch = match arch {
        "x86_64" => Arch::X86_64,
        "arm64" => Arch::Aarch64,
        _ => return None,
    };
    Some((os.parse().ok()?, arch))
}

/// What a `unit.toml` says that the other rules read.
#[derive(Default)]
struct UnitToml {
    platforms: Vec<String>,
    provides: Vec<String>,
    consumes: Vec<String>,
}

/// `unit.toml` held to the schema of `file.unit.v1` that this program was built with, and
/// to the name of its directory, which no schema knows.
fn unit_toml(schemas: &mut Schemas, dir: &str, text: &str) -> Result<UnitToml, String> {
    let doc: toml::Table = text
        .parse()
        .map_err(|e: toml::de::Error| format!("does not parse: {}", e.message()))?;
    let value = serde_json::to_value(&doc).map_err(|e| format!("is no JSON: {e}"))?;
    let problems = schemas.validate(Path::new(UNIT_SCHEMA), &value);
    if !problems.is_empty() {
        return Err(format!("not file.unit.v1: {}", problems.join("; ")));
    }
    let name = value["name"].as_str().unwrap_or_default();
    if name != dir {
        return Err(format!("name {name:?} is not its directory's, {dir:?}"));
    }
    let list = |key: &str| -> Vec<String> {
        let items = value[key].as_array().into_iter().flatten();
        items.filter_map(|v| v.as_str()).map(Into::into).collect()
    };
    Ok(UnitToml {
        platforms: list("platforms"),
        provides: list("provides"),
        consumes: list("consumes"),
    })
}

/// What `units/release/release.toml` says that the recipe checks read.
#[derive(Default)]
struct ReleaseList {
    platforms: Vec<ReleasePlatform>,
    packages: Vec<ReleasePackage>,
}

struct ReleasePlatform {
    name: String,
    os: Platform,
    arch: Arch,
    target: String,
    options: Vec<String>,
    units: Vec<String>,
}

struct ReleasePackage {
    name: String,
    made_on: String,
    os: Platform,
    arch: Arch,
}

fn release_list(text: &str) -> Result<ReleaseList, String> {
    let doc: toml::Table = text
        .parse()
        .map_err(|e: toml::de::Error| format!("does not parse: {}", e.message()))?;
    if let Some(sync) = doc.get("sync") {
        let Some(rows) = sync.as_array() else {
            return Err("`sync` is not a list".into());
        };
        for row in rows {
            let Some(row) = row.as_table() else {
                return Err("`sync` has an entry that is not a table".into());
            };
            if row
                .get("repo")
                .and_then(toml::Value::as_str)
                .is_none_or(str::is_empty)
            {
                return Err("`sync` entry lacks `repo`".into());
            }
        }
    }
    let Some(entries) = doc.get("release").and_then(toml::Value::as_array) else {
        return Err("`release` is missing or not a list".into());
    };
    let mut out = ReleaseList::default();
    for entry in entries {
        let Some(entry) = entry.as_table() else {
            return Err("`release` has an entry that is not a table".into());
        };
        let Some(version) = entry.get("version").and_then(toml::Value::as_table) else {
            return Err("`release` entry lacks `version`".into());
        };
        let scheme = version.get("scheme").and_then(toml::Value::as_str);
        if !matches!(scheme, Some("year.month.count" | "semver" | "script")) {
            return Err("`release.version` has missing or invalid `scheme`".into());
        }
        if version.get("tag").and_then(toml::Value::as_str).is_none() {
            return Err("`release.version` lacks `tag`".into());
        }
        let Some(trigger) = entry.get("trigger").and_then(toml::Value::as_table) else {
            return Err("`release` entry lacks `trigger`".into());
        };
        let kind = trigger.get("kind").and_then(toml::Value::as_str);
        if !matches!(kind, Some("tag" | "workflow-dispatch" | "none")) {
            return Err("`release.trigger` has missing or invalid `kind`".into());
        }
        if let Some(plats) = entry.get("platform") {
            let Some(rows) = plats.as_array() else {
                return Err("`release.platform` is not a list".into());
            };
            for row in rows {
                let Some(row) = row.as_table() else {
                    return Err("`release.platform` has an entry that is not a table".into());
                };
                let Some(name) = row.get("name").and_then(toml::Value::as_str) else {
                    return Err("`release.platform` entry lacks `name`".into());
                };
                let Some((os, arch)) = platform(name) else {
                    return Err(format!("`release.platform` has invalid `name`: {name:?}"));
                };
                let Some(target) = row
                    .get("target")
                    .and_then(toml::Value::as_str)
                    .filter(|t| !t.is_empty())
                else {
                    return Err(format!("`release.platform` {name:?} lacks `target`"));
                };
                let options = match row.get("options") {
                    None => Vec::new(),
                    Some(toml::Value::Array(items)) => items
                        .iter()
                        .map(|item| match item.as_str() {
                            Some(s) if !s.trim().is_empty() => Ok(s.to_owned()),
                            _ => Err(format!(
                                "`release.platform` {name:?} has invalid `options` entry: {item}"
                            )),
                        })
                        .collect::<Result<Vec<_>, _>>()?,
                    Some(_) => {
                        return Err(format!("`release.platform` {name:?}: `options` not a list"));
                    }
                };
                let units = match row.get("units") {
                    Some(toml::Value::Array(items)) => items
                        .iter()
                        .map(|item| match item.as_str() {
                            Some(s) if name_ok(s) => Ok(s.to_owned()),
                            _ => Err(format!(
                                "`release.platform` {name:?} has invalid `units` entry: {item}"
                            )),
                        })
                        .collect::<Result<Vec<_>, _>>()?,
                    _ => return Err(format!("`release.platform` {name:?} lacks `units`")),
                };
                out.platforms.push(ReleasePlatform {
                    name: name.to_owned(),
                    os,
                    arch,
                    target: target.to_owned(),
                    options,
                    units,
                });
            }
        }
        if let Some(pkgs) = entry.get("package") {
            let Some(rows) = pkgs.as_array() else {
                return Err("`release.package` is not a list".into());
            };
            for row in rows {
                let Some(row) = row.as_table() else {
                    return Err("`release.package` has an entry that is not a table".into());
                };
                let Some(pkg) = row
                    .get("name")
                    .and_then(toml::Value::as_str)
                    .filter(|n| !n.is_empty())
                else {
                    return Err("`release.package` entry lacks `name`".into());
                };
                let Some(made_on) = row.get("made_on").and_then(toml::Value::as_str) else {
                    return Err(format!("`release.package` {pkg:?} lacks `made_on`"));
                };
                let Some((os, arch)) = platform(made_on) else {
                    return Err(format!(
                        "`release.package` {pkg:?} has invalid `made_on`: {made_on:?}"
                    ));
                };
                if let Some(list) = row.get("platforms") {
                    let Some(items) = list.as_array() else {
                        return Err(format!("`release.package` {pkg:?}: `platforms` not a list"));
                    };
                    for item in items {
                        if item.as_str().and_then(platform).is_none() {
                            return Err(format!(
                                "`release.package` {pkg:?} has invalid `platforms` entry: {item}"
                            ));
                        }
                    }
                }
                out.packages.push(ReleasePackage {
                    name: pkg.to_owned(),
                    made_on: made_on.to_owned(),
                    os,
                    arch,
                });
            }
        }
    }
    Ok(out)
}

fn platform_left_out(recipe: &Recipe, os: Platform, arch: Arch) -> bool {
    recipe
        .left_out
        .iter()
        .any(|o| o.what == LeftWhat::Platform && o.platform == Some(os) && o.arch == Some(arch))
}

fn target_left_out(recipe: &Recipe, os: Platform, arch: Arch, target: &str) -> bool {
    platform_left_out(recipe, os, arch)
        || recipe.left_out.iter().any(|o| {
            o.what == LeftWhat::Target
                && o.platform == Some(os)
                && o.arch == Some(arch)
                && o.target.as_deref() == Some(target)
        })
}

fn package_left_out(recipe: &Recipe, os: Platform, arch: Arch, pkg: &str) -> bool {
    platform_left_out(recipe, os, arch)
        || recipe.left_out.iter().any(|o| {
            o.what == LeftWhat::Package
                && o.package.as_deref() == Some(pkg)
                && o.platform.is_none_or(|p| p == os)
                && o.arch.is_none_or(|a| a == arch)
        })
}

fn step_omitted(recipe: &Recipe, step: &Step, os: Platform, arch: Arch) -> bool {
    recipe.left_out.iter().any(|o| {
        let same_host = o.platform.is_none_or(|p| p == os) && o.arch.is_none_or(|a| a == arch);
        same_host
            && match o.what {
                LeftWhat::Platform => false,
                LeftWhat::Target => step.target.is_some() && step.target == o.target,
                LeftWhat::Package => step.package.is_some() && step.package == o.package,
            }
    })
}

const RELEASE_TRIGGERS: [StepTrigger; 3] = [
    StepTrigger::PullRequest,
    StepTrigger::Main,
    StepTrigger::Release,
];

fn runs_on_trigger(step: &Step, trigger: StepTrigger) -> bool {
    step.on.as_ref().is_none_or(|on| on.contains(&trigger))
}

fn has_pr_step(recipe: &Recipe, os: Platform, arch: Arch) -> bool {
    recipe
        .steps
        .iter()
        .any(|s| runs_on_trigger(s, StepTrigger::PullRequest) && s.run_on(os, arch).is_some())
}

fn is_plain_cargo(raw: &[&str]) -> bool {
    let Some(words): Option<Vec<&str>> = raw.iter().copied().map(unquote_word).collect() else {
        return false;
    };
    let start = words
        .iter()
        .position(|w| !is_env_assignment(w))
        .unwrap_or(words.len());
    for env in &words[..start] {
        if let Some((name, _)) = env.split_once('=')
            && alters_build_var(name)
        {
            return false;
        }
    }
    words.get(start).copied() == Some("cargo")
}

fn command_head<'a>(raw: &'a [&'a str]) -> Option<&'a str> {
    let head = raw.iter().copied().find(|w| !is_env_assignment(w))?;
    Some(unquote_word(head).unwrap_or(head))
}

fn is_always_false(raw: &[&str]) -> bool {
    command_head(raw) == Some("false")
}

fn is_always_true(raw: &[&str]) -> bool {
    raw.len() == 1 && matches!(unquote_word(raw[0]), Some("true" | ":"))
}

fn is_non_noop_command(raw: &[&str]) -> bool {
    let Some(words): Option<Vec<&str>> = raw.iter().copied().map(unquote_word).collect() else {
        return false;
    };
    let start = words
        .iter()
        .position(|w| !is_env_assignment(w))
        .unwrap_or(words.len());
    let Some(&prog) = words.get(start) else {
        return false;
    };
    !matches!(
        prog,
        "true" | ":" | "echo" | "printf" | "exit" | "return" | "set" | "exec" | "false"
    ) && !is_control_word(prog)
}

fn tracked_package_script(root: &str, script: &str, ext: &str, files: &BTreeSet<&str>) -> bool {
    let rel = script.strip_prefix("./").unwrap_or(script);
    if rel.is_empty()
        || rel.starts_with('/')
        || rel.starts_with('-')
        || !rel.ends_with(ext)
        || rel
            .split(['/', '\\'])
            .any(|p| p.is_empty() || p == "." || p == "..")
    {
        return false;
    }
    files.contains(format!("{root}/{rel}").as_str())
}

fn is_cargo_help_or_version(arg: &str) -> bool {
    if matches!(arg, "--help" | "--version") {
        return true;
    }
    let Some(short) = arg.strip_prefix('-') else {
        return false;
    };
    if short.is_empty() || short.starts_with('-') {
        return false;
    }
    for b in short.bytes() {
        match b {
            b'h' | b'V' => return true,
            b'v' | b'q' | b'r' => {}
            _ => break,
        }
    }
    false
}

/// Whether `raw` invokes `cargo build`/`cargo rustc` (not help/version) or runs a tracked
/// `.sh`/`.ps1` script under `<root>/` via an explicit interpreter without shell flags.
fn is_build_or_pack_command(raw: &[&str], root: &str, tracked: &BTreeSet<&str>) -> bool {
    let Some(words): Option<Vec<&str>> = raw.iter().copied().map(unquote_word).collect() else {
        return false;
    };
    let start = words
        .iter()
        .position(|w| !is_env_assignment(w))
        .unwrap_or(words.len());
    let cmd = &words[start..];
    let Some(&prog) = cmd.first() else {
        return false;
    };
    if prog == "cargo" {
        return matches!(cmd.get(1).copied(), Some("build" | "rustc"))
            && !cmd[2..].iter().copied().any(is_cargo_help_or_version);
    }
    if matches!(prog, "sh" | "bash") {
        let ok = |s: &str| tracked_package_script(root, s, ".sh", tracked);
        return cmd.get(1).copied().is_some_and(ok);
    }
    if prog == "pwsh" {
        let script = match cmd.get(1).copied() {
            Some("-File") => cmd.get(2).copied(),
            other => other,
        };
        let ok = |s: &str| tracked_package_script(root, s, ".ps1", tracked);
        return script.is_some_and(ok);
    }
    false
}

fn package_needs_build(root: &str, tracked: &BTreeSet<&str>) -> bool {
    let src = format!("{root}/src/");
    let pack = format!("{root}/pack.sh");
    tracked.contains(pack.as_str()) || tracked.iter().any(|p| p.starts_with(&src))
}

/// Whether the recipe has a non-omitted pull-request step that builds `(os, arch)`.
/// Packages with tracked sources or `pack.sh` require a build or tracked-script pack command.
fn builds_platform(
    recipe: &Recipe,
    root: &str,
    os: Platform,
    arch: Arch,
    tracked: &BTreeSet<&str>,
) -> bool {
    let needs_build = package_needs_build(root, tracked);
    let ok = |cmd: &[&str]| is_build_or_pack_command(cmd, root, tracked);
    recipe.steps.iter().any(|s| {
        runs_on_trigger(s, StepTrigger::PullRequest)
            && (!needs_build || s.cwd == ".")
            && !step_omitted(recipe, s, os, arch)
            && s.run_on(os, arch).is_some_and(|run| {
                if needs_build {
                    run_executes(run, ok, false)
                } else {
                    run_executes(run, is_non_noop_command, false)
                }
            })
    })
}

/// Whether `units/release/recipe.toml` builds `pkg` on `(os, arch)` for every trigger.
fn builds_package(
    recipe: &Recipe,
    os: Platform,
    arch: Arch,
    pkg: &str,
    tracked: &BTreeSet<&str>,
) -> bool {
    let ok = |cmd: &[&str]| is_build_or_pack_command(cmd, "units/release", tracked);
    RELEASE_TRIGGERS.iter().all(|&trigger| {
        recipe.steps.iter().any(|s| {
            runs_on_trigger(s, trigger)
                && s.cwd == "."
                && s.package.as_deref() == Some(pkg)
                && !step_omitted(recipe, s, os, arch)
                && s.run_on(os, arch)
                    .is_some_and(|run| run_executes(run, ok, false))
        })
    })
}

fn strip_comment(line: &str) -> &str {
    let mut quote = None;
    let bytes = line.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'\'' || b == b'"' => quote = Some(b),
            None if b == b'#' && (i == 0 || bytes[i - 1] == b' ' || bytes[i - 1] == b'\t') => {
                return &line[..i];
            }
            None => {}
        }
    }
    line
}

fn is_env_assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn alters_build_var(name: &str) -> bool {
    matches!(name, "RUSTFLAGS" | "CARGO_ENCODED_RUSTFLAGS" | "RUSTC")
        || matches!(name, "RUSTC_WRAPPER" | "RUSTC_WORKSPACE_WRAPPER")
        || name.starts_with("CARGO_BUILD_")
        || name.starts_with("CARGO_PROFILE_")
        || name.starts_with("CARGO_TARGET_")
}

fn env_alters_build(env: &BTreeMap<String, String>) -> bool {
    env.keys().any(|k| alters_build_var(k))
}

fn unquote_word(word: &str) -> Option<&str> {
    if word.contains([';', '|', '&', '`', '(', ')', '<', '>']) {
        return None;
    }
    if let Some(inner) = word.strip_prefix('\'').and_then(|w| w.strip_suffix('\'')) {
        return (!inner.contains('\'')).then_some(inner);
    }
    if let Some(inner) = word.strip_prefix('"').and_then(|w| w.strip_suffix('"')) {
        let plain = !inner.contains(['"', '\\', '$']);
        return Some(if plain { inner } else { word });
    }
    Some(word)
}

fn sets_errexit(words: &[&str]) -> bool {
    if words.first() != Some(&"set") {
        return false;
    }
    let mut errexit = false;
    let mut i = 1;
    while i < words.len() {
        let w = words[i];
        if w == "-o" {
            let Some(&opt) = words.get(i + 1) else {
                return false;
            };
            if opt == "errexit" {
                errexit = true;
            } else if !matches!(opt, "nounset" | "pipefail" | "xtrace") {
                return false;
            }
            i += 2;
            continue;
        }
        let Some(flags) = w.strip_prefix('-') else {
            return false;
        };
        if flags.is_empty() || flags.starts_with('-') {
            return false;
        }
        let (core, takes_opt) = match flags.strip_suffix('o') {
            Some(rest) => (rest, true),
            None => (flags, false),
        };
        if !core.bytes().all(|b| matches!(b, b'e' | b'u' | b'x')) {
            return false;
        }
        if core.contains('e') {
            errexit = true;
        }
        if takes_opt {
            let Some(&opt) = words.get(i + 1) else {
                return false;
            };
            if opt == "errexit" {
                errexit = true;
            } else if !matches!(opt, "nounset" | "pipefail" | "xtrace") {
                return false;
            }
            i += 2;
        } else {
            i += 1;
        }
    }
    errexit
}

fn is_control_word(word: &str) -> bool {
    matches!(
        word,
        "if" | "then" | "else" | "elif" | "fi" | "for" | "while" | "until"
    ) || matches!(word, "do" | "done" | "case" | "esac" | "{" | "}")
}

fn is_bad_head(word: &str) -> bool {
    is_control_word(word) || matches!(word, "exit" | "return" | "set")
}

/// If `raw` is `[VAR=VAL ...] exec CMD [ARGS...]`, returns the leading assignments and the
/// command after `exec`. Returns an empty command slice for bare `exec` or `exec -...`.
fn split_exec<'a>(raw: &'a [&'a str]) -> Option<(&'a [&'a str], &'a [&'a str])> {
    let start = raw
        .iter()
        .position(|w| !is_env_assignment(w))
        .unwrap_or(raw.len());
    let head = raw.get(start).copied()?;
    if unquote_word(head).unwrap_or(head) != "exec" {
        return None;
    }
    let rest = &raw[start + 1..];
    if rest.first().is_some_and(|w| w.starts_with('-')) {
        return Some((&raw[..start], &[]));
    }
    Some((&raw[..start], rest))
}

fn split_flag_eq(word: &str) -> Option<(&str, &str)> {
    word.starts_with("--").then_some(word)?.split_once('=')
}

/// Group `release.toml` `options` into canonical option sequences (`--k=v` -> `["--k", "v"]`),
/// attaching a following non-flag value entry to its preceding flag entry.
fn expected_options(options: &[String]) -> Vec<Vec<&str>> {
    const BLANK: [char; 2] = [' ', '\t'];
    let mut groups: Vec<Vec<&str>> = Vec::new();
    for opt in options {
        let words: Vec<&str> = opt.split(BLANK).filter(|w| !w.is_empty()).collect();
        if words.is_empty() {
            continue;
        }
        if words.len() == 1 {
            let single = words[0];
            if let Some((flag, val)) = split_flag_eq(single) {
                groups.push(vec![flag, val]);
            } else if !single.starts_with('-')
                && let Some(prev) = groups.last_mut()
                && prev.len() == 1
                && prev[0].starts_with('-')
            {
                prev.push(single);
            } else {
                groups.push(vec![single]);
            }
        } else {
            let mut group = Vec::new();
            for w in words {
                if let Some((flag, val)) = split_flag_eq(w) {
                    group.push(flag);
                    group.push(val);
                } else {
                    group.push(w);
                }
            }
            groups.push(group);
        }
    }
    groups
}

/// Whether `remaining` carries the exact build options listed in `options`, with no extra
/// build-altering flags and preserving the relative order of repeated override flags.
fn exact_options(remaining: &[&str], options: &[String]) -> bool {
    let mut actual: Vec<&str> = Vec::with_capacity(remaining.len());
    for &arg in remaining {
        if let Some((flag, val)) = split_flag_eq(arg) {
            actual.push(flag);
            actual.push(val);
        } else {
            actual.push(arg);
        }
    }
    let mut used = vec![false; actual.len()];
    let mut last_end: BTreeMap<&str, usize> = BTreeMap::new();
    for group in expected_options(options) {
        let len = group.len();
        let start = last_end.get(group[0]).copied().unwrap_or(0);
        if start + len > actual.len() {
            return false;
        }
        let mut pos = None;
        for i in start..=actual.len() - len {
            if !used[i..i + len].iter().any(|&u| u) && actual[i..i + len] == group[..] {
                pos = Some(i);
                break;
            }
        }
        let Some(pos) = pos else {
            return false;
        };
        used[pos..pos + len].fill(true);
        last_end.insert(group[0], pos + len);
    }
    used.into_iter().all(|u| u)
}

fn command_builds_target(raw: &[&str], target: &str, options: &[String]) -> bool {
    let Some(words): Option<Vec<&str>> = raw.iter().copied().map(unquote_word).collect() else {
        return false;
    };
    let start = words
        .iter()
        .position(|w| !is_env_assignment(w))
        .unwrap_or(words.len());
    for env in &words[..start] {
        if let Some((name, _)) = env.split_once('=')
            && alters_build_var(name)
        {
            return false;
        }
    }
    let cmd = &words[start..];
    if cmd.first().copied() != Some("cargo") {
        return false;
    }
    let args = &cmd[1..];
    if args.contains(&"--") {
        return false;
    }
    let rest = match args.first().copied() {
        Some("build" | "rustc") => &args[1..],
        _ => return false,
    };
    let mut saw_target = false;
    let mut remaining: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        let arg = rest[i];
        if arg == "--target" {
            let Some(&val) = rest.get(i + 1) else {
                return false;
            };
            if val != target {
                return false;
            }
            saw_target = true;
            i += 2;
            continue;
        }
        if let Some(val) = arg.strip_prefix("--target=") {
            if val != target {
                return false;
            }
            saw_target = true;
            i += 1;
            continue;
        }
        if matches!(arg, "-q" | "--quiet")
            || arg.starts_with("--message-format=")
            || arg.starts_with("--color=")
        {
            i += 1;
            continue;
        }
        if matches!(arg, "--message-format" | "--color") {
            if rest.get(i + 1).is_none() {
                return false;
            }
            i += 2;
            continue;
        }
        remaining.push(arg);
        i += 1;
    }
    saw_target && exact_options(&remaining, options)
}

/// Whether `run` reaches a command satisfying `pred` and fails where that command fails.
/// Rejects control flow, `||`, `;`, `|`, `&`, `exit`, `return`, and any later `set`
/// (including `set -e +e`). When `only_cargo_before` is true, every command before the
/// matching command must be a plain `cargo` command with no build-altering env prefix.
fn run_executes(run: &str, pred: impl Fn(&[&str]) -> bool, only_cargo_before: bool) -> bool {
    const BLANK: [char; 2] = [' ', '\t'];
    fn words(command: &str) -> Vec<&str> {
        command.split(BLANK).filter(|w| !w.is_empty()).collect()
    }
    let mut lines: Vec<&str> = run
        .split('\n')
        .map(|line| strip_comment(line).trim_matches(BLANK))
        .filter(|line| !line.is_empty())
        .collect();
    if lines.is_empty() {
        return false;
    }
    let stops = sets_errexit(&words(lines[0]));
    if stops {
        lines.remove(0);
    }
    let lists: Vec<Vec<Vec<&str>>> = lines
        .iter()
        .map(|line| line.split("&&").map(words).collect())
        .collect();
    if lists.iter().flatten().any(|cmd| {
        cmd.is_empty()
            || cmd.first().copied().is_some_and(is_bad_head)
            || command_head(cmd).is_some_and(is_bad_head)
            || cmd.iter().any(|w| w.contains([';', '|', '&']))
    }) {
        return false;
    }
    let exec_ok = |prefix: &[&str], rest: &[&str]| -> bool {
        if rest.is_empty() {
            return false;
        }
        let mut combined = Vec::with_capacity(prefix.len() + rest.len());
        combined.extend_from_slice(prefix);
        combined.extend_from_slice(rest);
        pred(&combined)
    };
    let mut prior_ok = true;
    for (at, list) in lists.iter().enumerate() {
        if at + 1 == lists.len() {
            let mut chain_ok = prior_ok;
            for cmd in list {
                if let Some((prefix, rest)) = split_exec(cmd) {
                    return chain_ok && exec_ok(prefix, rest);
                }
                if chain_ok && pred(cmd) {
                    return true;
                }
                if only_cargo_before {
                    chain_ok &= is_plain_cargo(cmd);
                } else {
                    chain_ok &= !is_always_false(cmd);
                }
            }
        } else if list.len() == 1 {
            if let Some((prefix, rest)) = split_exec(&list[0]) {
                return prior_ok && exec_ok(prefix, rest);
            }
            if stops && prior_ok && pred(&list[0]) {
                return true;
            }
            if only_cargo_before {
                prior_ok &= is_plain_cargo(&list[0]);
            }
        } else {
            let mut always_reaches = prior_ok;
            for cmd in list {
                if let Some((prefix, rest)) = split_exec(cmd) {
                    return always_reaches && exec_ok(prefix, rest);
                }
                always_reaches &= !only_cargo_before && is_always_true(cmd);
            }
            if only_cargo_before {
                prior_ok &= list.iter().all(|cmd| is_plain_cargo(cmd));
            }
        }
    }
    false
}

/// Whether `run` executes a `cargo` command that builds `target` with `options` and fails
/// where that command fails.
fn run_builds_target(run: &str, target: &str, options: &[String]) -> bool {
    let ok = |cmd: &[&str]| command_builds_target(cmd, target, options);
    run_executes(run, ok, true)
}

/// Whether the unit's recipe builds `target` with `options` on `(os, arch)` for every trigger.
fn builds_release_target(
    recipe: &Recipe,
    os: Platform,
    arch: Arch,
    target: &str,
    options: &[String],
) -> bool {
    if env_alters_build(&recipe.env) {
        return false;
    }
    RELEASE_TRIGGERS.iter().all(|&trigger| {
        recipe.steps.iter().any(|step| {
            runs_on_trigger(step, trigger)
                && step.cwd == "."
                && step.target.as_deref() == Some(target)
                && !step_omitted(recipe, step, os, arch)
                && !env_alters_build(&step.env)
                && step
                    .run_on(os, arch)
                    .is_some_and(|run| run_builds_target(run, target, options))
        })
    })
}

/// Whether a manifest has the feature `integration`, which its integration tests are
/// behind. A manifest that does not parse has none here: Cargo refuses it by itself.
fn has_integration(manifest: &str) -> bool {
    manifest.parse::<toml::Table>().is_ok_and(|doc| {
        doc.get("features")
            .and_then(|f| f.get("integration"))
            .is_some()
    })
}

/// The lint that a recipe must run, word for word.
const LINT: &str = crate::recipe::INTEGRATION_LINT;

/// Whether `run`, a script of `sh -c`, runs [`LINT`] and fails where it fails. It reads
/// only plain `cargo` commands joined by `&&` or on lines of their own, comment lines and
/// a first line `set -e`. Any other script is refused, since its status is not known.
/// Only what separates lines and words for the shell does so here.
fn fails_with_the_lint(run: &str) -> bool {
    const BLANK: [char; 2] = [' ', '\t'];
    fn words(command: &str) -> Vec<&str> {
        let words = command.split(BLANK);
        words.filter(|word| !word.is_empty()).collect()
    }
    let mut lines: Vec<&str> = run
        .split('\n')
        .map(|line| line.trim_matches(BLANK))
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect();
    let stops = lines.first() == Some(&"set -e");
    if stops {
        lines.remove(0);
    }
    let lists: Vec<Vec<Vec<&str>>> = lines
        .iter()
        .map(|line| line.split("&&").map(words).collect())
        .collect();
    let plain = |word: &&str| {
        *word == "'integration*'"
            || word
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_=./,:+@".contains(c))
    };
    if !lists
        .iter()
        .flatten()
        .all(|command| command.first() == Some(&"cargo") && command.iter().all(plain))
    {
        return false;
    }
    let lint = words(LINT);
    lists.iter().enumerate().any(|(at, list)| {
        if at + 1 == lists.len() {
            // The status of the last line is the script's.
            list.contains(&lint)
        } else {
            // `set -e` does not stop where a command before the last of an `&&` list fails:
            // the lint must be alone, neither skipped nor followed.
            stops && list.len() == 1 && list.contains(&lint)
        }
    })
}

/// Whether the separate recipe fails where the integration tests do not
/// pass the lint.
fn lints_every_feature(recipe: &Recipe, (os, arch): (Platform, Arch)) -> bool {
    // A variable can turn the lint off (`RUSTFLAGS`, `CARGO_ENCODED_RUSTFLAGS`, a wrapper,
    // `PATH`), so none may be set for it.
    if !recipe.env.is_empty() {
        return false;
    }
    recipe.steps.iter().any(|step| {
        step.on
            .as_ref()
            .is_none_or(|on| on.contains(&StepTrigger::PullRequest))
            // The unit's own package, in a step that no `left_out` can name.
            && step.cwd == "."
            && step.env.is_empty()
            && step.target.is_none()
            && step.package.is_none()
            && step.run_on(os, arch).is_some_and(fails_with_the_lint)
    })
}

/// A file that `unit-read` scans: `(unit, relative_path)` for `Cargo.toml`, `build.rs`,
/// `src/**/*.rs`, and `tests/**/*.rs` under `units/<unit>/`.
fn unit_scan_file(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix("units/")?;
    let (unit, rel) = rest.split_once('/')?;
    let scanned = rel == "Cargo.toml"
        || rel == "build.rs"
        || ((rel.starts_with("src/")
            || rel.starts_with("tests/")
            || rel.starts_with("integration/"))
            && rel.ends_with(".rs"));
    scanned.then_some((unit, rel))
}

fn line_of(text: &str, offset: usize) -> usize {
    let before = &text.as_bytes()[..offset];
    before.iter().filter(|&&b| b == b'\n').count() + 1
}

fn is_abs_path(rel: &str) -> bool {
    let bytes = rel.as_bytes();
    let drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    rel.starts_with('/') || rel.starts_with('\\') || drive
}

fn ends_with_sep(rel: &str, windows: bool) -> bool {
    rel.ends_with('/') || (windows && rel.ends_with('\\'))
}

fn truncate_to_sep(path: &mut String, windows: bool) {
    let cut = if windows {
        path.rfind(['/', '\\']).map_or(0, |i| i + 1)
    } else {
        path.rfind('/').map_or(0, |i| i + 1)
    };
    path.truncate(cut);
}

/// Resolve a relative path from `base` (segments from the repository root). Returns `None`
/// for absolute paths (Unix, Windows drive, or UNC), URLs, or paths escaping above the
/// repository root. Backslashes split segments only when the unit targets Windows.
pub(crate) fn resolve_repo_path(base: &[&str], rel: &str, windows: bool) -> Option<Vec<String>> {
    if rel.is_empty() || is_abs_path(rel) || rel.contains("://") {
        return None;
    }
    let mut parts: Vec<String> = base.iter().map(|&s| s.to_owned()).collect();
    let is_sep = |c: char| c == '/' || (windows && c == '\\');
    for seg in rel.split(is_sep) {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other.to_owned()),
        }
    }
    Some(parts)
}

/// The other unit that `parts` (a resolved repository path) reaches into, if any.
/// When `only_known` is true (runtime path calls that may operate on temporary directories),
/// only directories present in `units` match; for compile-time and manifest paths, any
/// directory under `units/<other>/` (or `units/<other>` when `dir_ok` is true) matches.
fn referenced_unit<'a>(
    parts: &'a [String],
    own_unit: &str,
    units: &BTreeSet<&str>,
    dir_ok: bool,
    only_known: bool,
) -> Option<&'a str> {
    if parts.first().map(String::as_str) != Some("units") {
        return None;
    }
    let other = parts.get(1)?.as_str();
    if other == own_unit {
        return None;
    }
    if only_known {
        return units.contains(other).then_some(other);
    }
    if units.contains(other) {
        return Some(other);
    }
    ((parts.len() >= 3 || dir_ok) && name_ok(other)).then_some(other)
}

/// Parse and validate `units/checks/unit-reads.tsv`: `reader\ttarget\treason`.
fn unit_reads(
    text: &str,
    units: &BTreeSet<&str>,
    out: &mut Report,
) -> BTreeMap<String, BTreeSet<String>> {
    let mut allowed: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut push = |line: usize, message: String| {
        out.push(Finding::new("unit-read", UNIT_READS, message).at(line));
    };
    for (i, row) in text.lines().enumerate() {
        let row = row.trim_end_matches('\r');
        if row.trim().is_empty() || row.starts_with('#') {
            continue;
        }
        let line = i + 1;
        let fields: Vec<&str> = row.split('\t').collect();
        let [reader, target, reason] = fields[..] else {
            push(line, "expected `<unit>\\t<target>\\t<reason>`".into());
            continue;
        };
        if reader.is_empty() || target.is_empty() || reason.trim().is_empty() {
            push(line, "empty unit, target or reason".into());
            continue;
        }
        let mut bad = false;
        if !units.contains(reader) {
            push(line, format!("unknown unit {reader:?}"));
            bad = true;
        }
        if reader == target {
            push(
                line,
                format!("{reader}: a unit does not declare a read of itself"),
            );
            bad = true;
        } else if !units.contains(target) {
            push(line, format!("{reader} reads unknown unit {target:?}"));
            bad = true;
        }
        if !bad {
            let targets = allowed.entry(reader.to_owned()).or_default();
            if !targets.insert(target.to_owned()) {
                push(line, format!("{reader} -> {target} is listed twice"));
            }
        }
    }
    allowed
}

/// Path values in a unit's `Cargo.toml` that point to files or crates on disk.
fn cargo_manifest_paths(text: &str) -> Vec<String> {
    let Ok(doc) = text.parse::<toml::Table>() else {
        return Vec::new();
    };
    let paths = crate::libs::manifest_paths(&doc);
    paths
        .deps
        .into_iter()
        .chain(paths.overrides)
        .chain(paths.other)
        .collect()
}

fn closing_delimiter(open: u8) -> u8 {
    match open {
        b'(' => b')',
        b'[' => b']',
        b'{' => b'}',
        other => other,
    }
}

/// Given `code.as_bytes()[open_pipe] == b'|'` starting a closure parameter list, return the
/// byte offset immediately past the closing `|` (handling `||` and nested `()`/`[]`/`{}`/`<>`).
fn skip_closure_pipes(code: &str, open_pipe: usize, end: usize) -> Option<usize> {
    let bytes = code.as_bytes();
    if bytes.get(open_pipe + 1) == Some(&b'|') {
        return Some(open_pipe + 2);
    }
    let mut p = open_pipe + 1;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    let mut angle = 0usize;
    while p < end {
        match bytes[p] {
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            b'{' => brace += 1,
            b'}' => brace = brace.saturating_sub(1),
            b'-' if bytes.get(p + 1) == Some(&b'>') => {
                p += 2;
                continue;
            }
            b'<' => angle += 1,
            b'>' => angle = angle.saturating_sub(1),
            b'|' if paren == 0 && bracket == 0 && brace == 0 && angle == 0 => {
                return Some(p + 1);
            }
            b';' if paren == 0 && bracket == 0 && brace == 0 => return None,
            _ => {}
        }
        p += 1;
    }
    None
}

/// Split expressions on commas outside delimiters, closure parameters and explicit
/// generic arguments (`::<...>`).
pub(crate) fn split_args(
    code: &str,
    no_comments: &str,
    start: usize,
    end: usize,
) -> Vec<(usize, usize)> {
    let bytes = code.as_bytes();
    let mut parts = Vec::new();
    let mut cur = start;
    let mut depth = 0usize;
    let mut angles = 0usize;
    let mut pos = start;
    while pos < end {
        match bytes[pos] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            // Only a turbofish begins type arguments in an expression. Nested
            // types can use plain angles, and a function type can contain ->.
            b'<' if depth == 0 && (angles != 0 || code[cur..pos].trim_end().ends_with("::")) => {
                angles += 1;
            }
            b'>' if depth == 0 && angles != 0 && bytes[pos - 1] != b'-' => angles -= 1,
            _ if angles != 0 => {}
            b'|' if depth == 0 && can_end_expr(no_comments, cur, pos) => {
                if bytes.get(pos + 1) == Some(&b'|') {
                    pos += 2;
                    continue;
                }
            }
            b'|' if depth == 0 => {
                if let Some(after) = skip_closure_pipes(code, pos, end) {
                    pos = after;
                    continue;
                }
            }
            b',' if depth == 0 => {
                parts.push((cur, pos));
                cur = pos + 1;
            }
            _ => {}
        }
        pos += 1;
    }
    if cur < end {
        parts.push((cur, end));
    }
    parts
}

/// If `no_comments[start..end]` holds a single string literal and nothing else, return its
/// unescaped text.
fn single_literal<'a>(
    code: &str,
    no_comments: &str,
    literals: &'a BTreeMap<usize, String>,
    start: usize,
    end: usize,
) -> Option<&'a str> {
    let pos = rust_source::skip_space(no_comments, start);
    if pos >= end {
        return None;
    }
    let lit = literals.get(&pos)?;
    // In `code`, the literal itself is blanked to spaces, so any remaining non-whitespace
    // means there are other tokens in this argument expression.
    code[pos..end].trim().is_empty().then_some(lit.as_str())
}

fn is_manifest_dir_env(
    code: &str,
    no_comments: &str,
    literals: &BTreeMap<usize, String>,
    start: usize,
    end: usize,
) -> bool {
    let pos = rust_source::skip_space(no_comments, start);
    if pos >= end {
        return false;
    }
    let env_re = re!(r"^(?:(?:std|core)\s*::\s*)?(?:option_)?env\s*!\s*[\(\[\{]");
    let Some(m) = env_re.find(&code[pos..end]) else {
        return false;
    };
    let open = pos + m.end() - 1;
    let open_byte = code.as_bytes()[open];
    let close_byte = closing_delimiter(open_byte);
    let Some(close) = rust_source::matching_delimiter(code, open, open_byte, close_byte) else {
        return false;
    };
    if close >= end || !code[close + 1..end].trim().is_empty() {
        return false;
    }
    let args = split_args(code, no_comments, open + 1, close);
    let Some(&(a_start, a_end)) = args.first() else {
        return false;
    };
    single_literal(code, no_comments, literals, a_start, a_end) == Some("CARGO_MANIFEST_DIR")
}

/// Evaluate a `concat!(...)` expression recursively (up to `depth` nesting levels).
/// Returns `(from_manifest_dir, joined_prefix, truncated)`.
fn eval_concat(
    code: &str,
    no_comments: &str,
    literals: &BTreeMap<usize, String>,
    start: usize,
    end: usize,
    depth: usize,
) -> Option<(bool, String, bool)> {
    if depth == 0 {
        return None;
    }
    let pos = rust_source::skip_space(no_comments, start);
    let concat_re = re!(r"^(?:(?:std|core)\s*::\s*)?concat\s*!\s*[\(\[\{]");
    let m = concat_re.find(&code[pos..end])?;
    let open = pos + m.end() - 1;
    let open_b = code.as_bytes()[open];
    let close_b = closing_delimiter(open_b);
    let close = rust_source::matching_delimiter(code, open, open_b, close_b)?;
    if close >= end || !code[close + 1..end].trim().is_empty() {
        return None;
    }
    let c_args = split_args(code, no_comments, open + 1, close);
    let mut from_manifest = false;
    let mut joined = String::new();
    let mut truncated = false;
    let mut at_start = true;
    for (s, e) in c_args {
        if no_comments[s..e].trim().is_empty() {
            continue;
        }
        if at_start && is_manifest_dir_env(code, no_comments, literals, s, e) {
            from_manifest = true;
            at_start = false;
            continue;
        }
        if let Some(lit) = single_literal(code, no_comments, literals, s, e) {
            joined.push_str(lit);
            at_start = false;
            continue;
        }
        if let Some((sub_manifest, sub_text, sub_trunc)) =
            eval_concat(code, no_comments, literals, s, e, depth - 1)
        {
            if sub_manifest {
                if !at_start {
                    truncated = true;
                    break;
                }
                from_manifest = true;
            }
            joined.push_str(&sub_text);
            at_start = false;
            if sub_trunc {
                truncated = true;
                break;
            }
            continue;
        }
        truncated = true;
        break;
    }
    Some((from_manifest, joined, truncated))
}

/// Extract `(from_manifest_dir, path)` from the argument list of `include_str!`,
/// `include_bytes!`, or `include!`. When evaluation stops at a dynamic argument, any
/// trailing incomplete path component is dropped so a partial name is not misreported.
fn include_path_arg(
    env: &ScanEnv<'_>,
    start: usize,
    end: usize,
    windows: bool,
) -> Option<(bool, String)> {
    let args = split_args(env.code, env.no_comments, start, end);
    let &(first_start, first_end) = args.first()?;
    let lit = single_literal(
        env.code,
        env.no_comments,
        env.literals,
        first_start,
        first_end,
    );
    if let Some(lit) = lit {
        return Some((false, lit.to_owned()));
    }
    let (from_manifest, mut joined, truncated) = eval_concat(
        env.code,
        env.no_comments,
        env.literals,
        first_start,
        first_end,
        16,
    )?;
    if truncated {
        truncate_to_sep(&mut joined, windows);
    }
    (!joined.is_empty()).then_some((from_manifest, joined))
}

/// For a non-crate-root, non-`mod.rs` submodule file (e.g. `src/outer.rs`), return its
/// file stem (`"outer"`) because inline `mod inner { ... }` blocks inside it resolve
/// `#[path]` from `src/outer/inner/`. Cargo directory-style crate roots
/// (`tests/<name>/main.rs` and `src/bin/<name>/main.rs`) return `None`.
fn submodule_stem(rel: &str) -> Option<&str> {
    if rel == "build.rs" || rel == "src/lib.rs" || rel == "src/main.rs" {
        return None;
    }
    for prefix in ["src/bin/", "tests/"] {
        if let Some(rest) = rel.strip_prefix(prefix) {
            let dir_root = rest
                .strip_suffix("/main.rs")
                .is_some_and(|dir| !dir.contains('/'));
            if !rest.contains('/') || dir_root {
                return None;
            }
        }
    }
    let file = rel.rsplit('/').next()?;
    if file == "mod.rs" {
        return None;
    }
    file.strip_suffix(".rs")
}

/// Decode a Rust string literal (plain or raw, e.g. `"linux"` or `r"linux"`) used as a
/// `cfg(key = value)` operand. Returns `None` for non-literals or malformed spellings.
fn decode_cfg_str(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if !(raw.starts_with('"') || raw.starts_with("r\"") || raw.starts_with("r#")) {
        return None;
    }
    let (_, masked) = rust_source::strip_comments(raw);
    if !masked.trim().is_empty() {
        return None;
    }
    let mut lits = rust_source::string_literals(raw);
    if lits.len() == 1 {
        Some(lits.remove(0).1)
    } else {
        None
    }
}

/// Whether a `cfg(...)` predicate excludes Windows (so backslashes are literal Unix chars).
fn cfg_excludes_windows(pred: &str) -> bool {
    let pred = pred.trim();
    if pred == "unix" {
        return true;
    }
    if let Some(call) = re!(r"^not\s*\(").captures(pred)
        && let Some(inner) = rust_source::predicate_args(pred, &call)
    {
        let inner = rust_source::cfg_predicate(inner).trim();
        if inner == "windows" {
            return true;
        }
        if let Some((key, val)) = inner.split_once('=')
            && let Some(v) = decode_cfg_str(val)
        {
            return matches!(key.trim(), "target_os" | "target_family") && v == "windows";
        }
        return false;
    }
    if let Some(call) = re!(r"^all\s*\(").captures(pred)
        && let Some(args) = rust_source::predicate_args(pred, &call)
    {
        return rust_source::split_predicates(args)
            .into_iter()
            .any(cfg_excludes_windows);
    }
    if let Some(call) = re!(r"^any\s*\(").captures(pred)
        && let Some(args) = rust_source::predicate_args(pred, &call)
    {
        let parts = rust_source::split_predicates(args);
        return !parts.is_empty() && parts.into_iter().all(cfg_excludes_windows);
    }
    if let Some((key, val)) = pred.split_once('=')
        && let Some(v) = decode_cfg_str(val)
    {
        let k = key.trim();
        let unix_os = matches!(
            v.as_str(),
            "linux" | "macos" | "freebsd" | "netbsd" | "openbsd"
        );
        return (k == "target_family" && v == "unix") || (k == "target_os" && unix_os);
    }
    false
}

/// Three-valued evaluation of a `cfg(...)` predicate on one `(Platform, Arch)`:
/// `Some(true)` if always enabled, `Some(false)` if always disabled, `None` if unknown
/// (e.g. `feature = "..."` or `test`).
fn cfg_holds_on(pred: &str, os: Platform, arch: Arch) -> Option<bool> {
    let pred = pred.trim();
    match pred {
        "unix" => return Some(matches!(os, Platform::Linux | Platform::Macos)),
        "windows" => return Some(os == Platform::Windows),
        _ => {}
    }
    if let Some(call) = re!(r"^not\s*\(").captures(pred)
        && let Some(inner) = rust_source::predicate_args(pred, &call)
    {
        return cfg_holds_on(rust_source::cfg_predicate(inner), os, arch).map(|b| !b);
    }
    if let Some(call) = re!(r"^all\s*\(").captures(pred)
        && let Some(args) = rust_source::predicate_args(pred, &call)
    {
        let mut all_true = true;
        for part in rust_source::split_predicates(args) {
            match cfg_holds_on(part, os, arch) {
                Some(false) => return Some(false),
                Some(true) => {}
                None => all_true = false,
            }
        }
        return all_true.then_some(true);
    }
    if let Some(call) = re!(r"^any\s*\(").captures(pred)
        && let Some(args) = rust_source::predicate_args(pred, &call)
    {
        let mut all_false = true;
        for part in rust_source::split_predicates(args) {
            match cfg_holds_on(part, os, arch) {
                Some(true) => return Some(true),
                Some(false) => {}
                None => all_false = false,
            }
        }
        return all_false.then_some(false);
    }
    if let Some((key, val)) = pred.split_once('=') {
        let k = key.trim();
        let v = decode_cfg_str(val)?;
        return match k {
            "target_family" => Some(match v.as_str() {
                "unix" => matches!(os, Platform::Linux | Platform::Macos),
                "windows" => os == Platform::Windows,
                _ => false,
            }),
            "target_os" => Some(match v.as_str() {
                "linux" => os == Platform::Linux,
                "macos" => os == Platform::Macos,
                "windows" => os == Platform::Windows,
                _ => false,
            }),
            "target_arch" => Some(match v.as_str() {
                "x86_64" => arch == Arch::X86_64,
                "aarch64" => arch == Arch::Aarch64,
                _ => false,
            }),
            _ => None,
        };
    }
    None
}

fn cfg_always_true(pred: &str, platforms: &[(Platform, Arch)]) -> bool {
    !platforms.is_empty()
        && platforms
            .iter()
            .all(|&(os, arch)| cfg_holds_on(pred, os, arch) == Some(true))
}

/// Spans gated by `#[cfg(...)]` or `#![cfg(...)]` predicates that exclude Windows.
/// An inner `#![cfg(...)]` inside an inline module scopes only to that module's block.
fn unix_only_spans(code: &str, no_comments: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    for attr in re!(r"#\s*!\s*\[\s*cfg\s*\(").find_iter(code) {
        let open = attr.end() - 1;
        if let Some(close) = rust_source::matching_delimiter(code, open, b'(', b')')
            && cfg_excludes_windows(rust_source::cfg_predicate(&no_comments[open + 1..close]))
        {
            let start = enclosing_block_start(code, attr.start());
            let end = enclosing_block_end(code, attr.start());
            spans.push((start, end));
        }
    }
    spans.extend(rust_source::cfg_spans_in(
        code,
        no_comments,
        cfg_excludes_windows,
    ));
    spans
}

/// Each `#[...]` attribute span in `code` with a `path = "..."` literal:
/// `(attr_start, attr_end, path_offset, path_value)`.
fn path_attributes(
    code: &str,
    no_comments: &str,
    literals: &BTreeMap<usize, String>,
) -> Vec<(usize, usize, usize, String)> {
    let attr_re = re!(r"#\s*\[");
    let path_re = re!(r"\bpath\s*=");
    let mut out = Vec::new();
    for m in attr_re.find_iter(code) {
        let bracket = m.end() - 1;
        let Some(close) = rust_source::matching_delimiter(code, bracket, b'[', b']') else {
            continue;
        };
        for pm in path_re.find_iter(&code[bracket + 1..close]) {
            let eq_end = bracket + 1 + pm.end();
            let pos = rust_source::skip_space(no_comments, eq_end);
            if pos < close
                && let Some(lit) = literals.get(&pos)
            {
                let path_off = bracket + 1 + pm.start();
                out.push((m.start(), close + 1, path_off, lit.clone()));
            }
        }
    }
    out
}

/// Whether `code[pos..end]` holds only whitespace, outer attributes, or visibility
/// qualifiers (`pub`, `pub(...)`) between an attribute and a `mod` keyword.
fn between_attr_and_mod(code: &str, mut pos: usize, end: usize) -> bool {
    let pub_re = re!(r"^pub\b");
    let attr_re = re!(r"^#\s*\[");
    while pos < end {
        pos = rust_source::skip_space(code, pos);
        if pos >= end {
            return true;
        }
        if let Some(m) = attr_re.find(&code[pos..end]) {
            let bracket = pos + m.end() - 1;
            let Some(close) = rust_source::matching_delimiter(code, bracket, b'[', b']') else {
                return false;
            };
            pos = close + 1;
            continue;
        }
        if let Some(m) = pub_re.find(&code[pos..end]) {
            pos = rust_source::skip_space(code, pos + m.end());
            if pos < end && code.as_bytes()[pos] == b'(' {
                let Some(close) = rust_source::matching_delimiter(code, pos, b'(', b')') else {
                    return false;
                };
                pos = close + 1;
            }
            continue;
        }
        return false;
    }
    true
}

/// Inline `mod name { ... }` spans in `code` as `(open_brace, close_brace, dir_segment)`.
/// A `#[path = "..."]` attribute on the inline module overrides its directory segment.
fn inline_mod_spans(
    code: &str,
    attrs: &[(usize, usize, usize, String)],
) -> Vec<(usize, usize, String)> {
    let mod_re = re!(r"\bmod\s+([A-Za-z_][A-Za-z0-9_]*)\s*\{");
    let mut spans = Vec::new();
    for cap in mod_re.captures_iter(code) {
        let (Some(whole), Some(name)) = (cap.get(0), cap.get(1)) else {
            continue;
        };
        let brace = whole.end() - 1;
        let Some(close) = rust_source::matching_delimiter(code, brace, b'{', b'}') else {
            continue;
        };
        let override_path = attrs
            .iter()
            .rev()
            .find(|&&(_, attr_end, _, _)| {
                attr_end <= whole.start() && between_attr_and_mod(code, attr_end, whole.start())
            })
            .map(|(_, _, _, lit)| lit.clone());
        let seg = override_path.unwrap_or_else(|| name.as_str().to_owned());
        spans.push((brace, close, seg));
    }
    spans
}

fn preceded_by_dot(code: &str, pos: usize) -> bool {
    code[..pos].trim_end().ends_with('.')
}

fn preceded_by_dot_or_colon(code: &str, pos: usize) -> bool {
    let trimmed = code[..pos].trim_end();
    trimmed.ends_with('.') || trimmed.ends_with("::")
}

struct ScanEnv<'a> {
    code: &'a str,
    no_comments: &'a str,
    literals: &'a BTreeMap<usize, String>,
    unit_dir: [&'a str; 2],
    platforms: &'a [(Platform, Arch)],
    windows: bool,
    unix_only: Vec<(usize, usize)>,
}

impl ScanEnv<'_> {
    fn windows_at(&self, offset: usize) -> bool {
        self.windows && !in_spans(&self.unix_only, offset)
    }
}

const MAX_PATH_CANDIDATES: usize = 32;

/// Either a relative path whose base working directory is chosen at use time (e.g.
/// `Path::new("cap/unit.toml")` used under `Command::current_dir("..")`), or a path
/// already anchored to the repository root (`current_dir()`, `CARGO_MANIFEST_DIR`).
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum PathVal {
    Relative(Vec<String>),
    Anchored(Vec<String>),
}

impl PathVal {
    fn from_relative(rel: &str, windows: bool) -> Option<Self> {
        if rel.is_empty() || is_abs_path(rel) || rel.contains("://") {
            return None;
        }
        let mut segs: Vec<String> = Vec::new();
        let is_sep = |c: char| c == '/' || (windows && c == '\\');
        for seg in rel.split(is_sep) {
            match seg {
                "" | "." => {}
                ".." => {
                    if segs.last().is_some_and(|s| s != "..") {
                        segs.pop();
                    } else {
                        segs.push("..".to_owned());
                    }
                }
                other => segs.push(other.to_owned()),
            }
        }
        Some(Self::Relative(segs))
    }

    fn join(&self, rel: &str, windows: bool) -> Option<Self> {
        if rel.is_empty() || is_abs_path(rel) || rel.contains("://") {
            return None;
        }
        match self {
            Self::Anchored(parts) => {
                let refs: Vec<&str> = parts.iter().map(String::as_str).collect();
                Some(Self::Anchored(resolve_repo_path(&refs, rel, windows)?))
            }
            Self::Relative(segs) => {
                let mut out = segs.clone();
                let is_sep = |c: char| c == '/' || (windows && c == '\\');
                for seg in rel.split(is_sep) {
                    match seg {
                        "" | "." => {}
                        ".." => {
                            if out.last().is_some_and(|s| s != "..") {
                                out.pop();
                            } else {
                                out.push("..".to_owned());
                            }
                        }
                        other => out.push(other.to_owned()),
                    }
                }
                Some(Self::Relative(out))
            }
        }
    }

    fn resolve(&self, base: &[&str]) -> Option<Vec<String>> {
        match self {
            Self::Anchored(parts) => Some(parts.clone()),
            Self::Relative(segs) => {
                let mut parts: Vec<String> = base.iter().map(|&s| s.to_owned()).collect();
                for seg in segs {
                    if seg == ".." {
                        parts.pop()?;
                    } else {
                        parts.push(seg.clone());
                    }
                }
                Some(parts)
            }
        }
    }
}

const FS_READ_FNS: [&str; 7] = [
    "read",
    "read_to_string",
    "read_dir",
    "canonicalize",
    "metadata",
    "symlink_metadata",
    "copy",
];

fn enclosing_block_start(code: &str, pos: usize) -> usize {
    let mut depth = 0usize;
    for i in (0..pos).rev() {
        match code.as_bytes()[i] {
            b'}' => depth += 1,
            b'{' if depth == 0 => return i + 1,
            b'{' => depth -= 1,
            _ => {}
        }
    }
    0
}

/// Scoped `use` imports of `fs` read functions: `(local_name, orig_name, scope_start, scope_end)`.
fn imported_fs_fns(code: &str) -> Vec<(String, String, usize, usize)> {
    let mut imports = Vec::new();
    let use_re = re!(r"\buse\s+([^;]+);");
    let fs_re = re!(r"(?s)(?:^|::)fs::(.+)$");
    for cap in use_re.captures_iter(code) {
        let (Some(whole), Some(tree)) = (cap.get(0), cap.get(1)) else {
            continue;
        };
        let tree = tree.as_str().trim();
        let Some(fs_pos) = tree.find("fs::") else {
            continue;
        };
        let Some(fc) = fs_re.captures(&tree[fs_pos..]) else {
            continue;
        };
        let Some(rest) = fc.get(1) else {
            continue;
        };
        let rest = rest.as_str().trim();
        let items: Vec<&str> = if let Some(inner) = rest.strip_prefix('{') {
            match inner.find('}') {
                Some(end) => inner[..end].split(',').collect(),
                None => Vec::new(),
            }
        } else {
            vec![rest.split(['}', ',']).next().unwrap_or(rest)]
        };
        let scope_start = enclosing_block_start(code, whole.start());
        let scope_end = enclosing_block_end(code, whole.start());
        for item in items {
            let item = item.trim();
            if item == "*" {
                for f in FS_READ_FNS {
                    imports.push((f.to_owned(), f.to_owned(), scope_start, scope_end));
                }
                continue;
            }
            let (orig, local) = match item.split_once(" as ") {
                Some((a, b)) => (a.trim(), b.trim()),
                None => (item, item),
            };
            if FS_READ_FNS.contains(&orig) && !local.is_empty() {
                imports.push((local.to_owned(), orig.to_owned(), scope_start, scope_end));
            }
        }
    }
    imports
}

/// Whether `mod` body `m_open..m_close` directly contains `use super::*` (not inside a
/// descendant module or nested block).
fn module_has_direct_super_glob(code: &str, m_open: usize, m_close: usize) -> bool {
    let super_glob = re!(r"\buse\s+super::\*");
    let body_start = m_open + 1;
    super_glob
        .find_iter(&code[body_start..m_close])
        .any(|m| enclosing_block_start(code, body_start + m.start()) == body_start)
}

/// Return the original `fs` function name if `name` at `at` resolves to an in-scope `use`
/// import (respecting inline `mod` boundaries unless the child module directly contains
/// `use super::*`).
fn lookup_imported_fs<'a>(
    code: &str,
    imports: &'a [(String, String, usize, usize)],
    mods: &[(usize, usize, String)],
    name: &str,
    at: usize,
) -> Option<&'a str> {
    for (local, orig, start, end) in imports {
        if local != name || at < *start || at >= *end {
            continue;
        }
        let blocked = mods.iter().any(|&(m_open, m_close, _)| {
            *start <= m_open
                && m_open < at
                && at < m_close
                && !module_has_direct_super_glob(code, m_open, m_close)
        });
        if !blocked {
            return Some(orig.as_str());
        }
    }
    None
}

fn strip_ref_prefix(code: &str, no_comments: &str, mut start: usize, end: usize) -> usize {
    loop {
        start = rust_source::skip_space(no_comments, start);
        if start >= end {
            return start;
        }
        if code.as_bytes()[start] == b'&' {
            start = rust_source::skip_space(no_comments, start + 1);
            if let Some(m) = re!(r"^mut\b").find(&code[start..end]) {
                start += m.end();
            }
            continue;
        }
        return start;
    }
}

/// Return `(after_pos, path_value, dir_ok)` if `env.code[pos..]` starts with a path root
/// (`Path::new`, `PathBuf::from`, `current_dir()`, `env::var[_os]("CARGO_MANIFEST_DIR")`,
/// or `env!("CARGO_MANIFEST_DIR")`).
fn parse_path_root(env: &ScanEnv<'_>, pos: usize) -> Option<(usize, PathVal, bool)> {
    let slice = &env.code[pos..];
    let windows = env.windows_at(pos);
    let path_re = re!(r"^(?:(?:std::)?path::)?(?:Path::new|PathBuf::from)\s*\(");
    if let Some(m) = path_re.find(slice) {
        let open = pos + m.end() - 1;
        let close = rust_source::matching_delimiter(env.code, open, b'(', b')')?;
        let args = split_args(env.code, env.no_comments, open + 1, close);
        let &(a_start, a_end) = args.first()?;
        let a_start = strip_ref_prefix(env.code, env.no_comments, a_start, a_end);
        if let Some(lit) = single_literal(env.code, env.no_comments, env.literals, a_start, a_end) {
            let val = PathVal::from_relative(lit, windows)?;
            return Some((close + 1, val, ends_with_sep(lit, windows)));
        }
        if is_manifest_dir_env(env.code, env.no_comments, env.literals, a_start, a_end) {
            let parts = env.unit_dir.iter().map(|&s| s.to_owned()).collect();
            return Some((close + 1, PathVal::Anchored(parts), true));
        }
        return None;
    }
    let cwd_re = re!(r"^(?:(?:std::)?env::)?current_dir\s*\(\s*\)");
    if let Some(m) = cwd_re.find(slice) {
        let parts = env.unit_dir.iter().map(|&s| s.to_owned()).collect();
        return Some((pos + m.end(), PathVal::Anchored(parts), true));
    }
    let var_re = re!(r"^(?:(?:std::)?env::)?var(?:_os)?\s*\(");
    if let Some(m) = var_re.find(slice) {
        let open = pos + m.end() - 1;
        let close = rust_source::matching_delimiter(env.code, open, b'(', b')')?;
        let args = split_args(env.code, env.no_comments, open + 1, close);
        let &(a_start, a_end) = args.first()?;
        let lit = single_literal(env.code, env.no_comments, env.literals, a_start, a_end);
        if lit == Some("CARGO_MANIFEST_DIR") {
            let parts = env.unit_dir.iter().map(|&s| s.to_owned()).collect();
            return Some((close + 1, PathVal::Anchored(parts), true));
        }
        return None;
    }
    let env_re = re!(r"^(?:(?:std|core)\s*::\s*)?(?:option_)?env\s*!\s*[\(\[\{]");
    if let Some(m) = env_re.find(slice) {
        let open = pos + m.end() - 1;
        let open_b = env.code.as_bytes()[open];
        let close_b = closing_delimiter(open_b);
        let close = rust_source::matching_delimiter(env.code, open, open_b, close_b)?;
        if is_manifest_dir_env(env.code, env.no_comments, env.literals, pos, close + 1) {
            let parts = env.unit_dir.iter().map(|&s| s.to_owned()).collect();
            return Some((close + 1, PathVal::Anchored(parts), true));
        }
    }
    None
}

/// Follow `.join(<lit>)`, `.canonicalize()` (which anchors a relative path to `unit_dir`),
/// and path-preserving suffixes (`.unwrap()`, `.expect(...)`, `.as_path()`, `.to_path_buf()`,
/// `.clone()`, `?`) from `pos`.
fn walk_join_chain(
    env: &ScanEnv<'_>,
    mut pos: usize,
    mut val: PathVal,
    mut dir_ok: bool,
) -> (usize, Option<(PathVal, bool)>) {
    let join_re = re!(r"^\.\s*join\s*\(");
    let canon_re = re!(r"^\.\s*canonicalize\s*\(\s*\)");
    let pass_re = re!(r"^\.\s*(?:unwrap|expect|as_path|to_path_buf|clone)\s*\(");
    loop {
        let next = rust_source::skip_space(env.no_comments, pos);
        if next >= env.code.len() {
            break;
        }
        if env.code.as_bytes()[next] == b'?' {
            pos = next + 1;
            continue;
        }
        if let Some(m) = join_re.find(&env.code[next..]) {
            let open = next + m.end() - 1;
            let Some(close) = rust_source::matching_delimiter(env.code, open, b'(', b')') else {
                break;
            };
            let args = split_args(env.code, env.no_comments, open + 1, close);
            let Some(&(a_start, a_end)) = args.first() else {
                break;
            };
            let Some(lit) = single_literal(env.code, env.no_comments, env.literals, a_start, a_end)
            else {
                break;
            };
            let windows = env.windows_at(next);
            let Some(joined) = val.join(lit, windows) else {
                return (close + 1, None);
            };
            val = joined;
            dir_ok = ends_with_sep(lit, windows);
            pos = close + 1;
            continue;
        }
        if let Some(m) = canon_re.find(&env.code[next..]) {
            let Some(anchored) = val.resolve(&env.unit_dir) else {
                return (next + m.end(), None);
            };
            val = PathVal::Anchored(anchored);
            pos = next + m.end();
            continue;
        }
        if let Some(m) = pass_re.find(&env.code[next..]) {
            let open = next + m.end() - 1;
            let Some(close) = rust_source::matching_delimiter(env.code, open, b'(', b')') else {
                break;
            };
            pos = close + 1;
            continue;
        }
        break;
    }
    (pos, Some((val, dir_ok)))
}

fn enclosing_block_end(code: &str, start: usize) -> usize {
    let mut depth = 0usize;
    for (offset, &byte) in code.as_bytes()[start..].iter().enumerate() {
        match byte {
            b'{' => depth += 1,
            b'}' if depth == 0 => return start + offset,
            b'}' => depth -= 1,
            _ => {}
        }
    }
    code.len()
}

/// Bounded deduplicated candidate set that records an explicit `overflow` flag whenever
/// distinct candidates exceed `MAX_PATH_CANDIDATES`, so overflow never silently passes.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct CandidateSet<T> {
    items: BTreeSet<T>,
    overflow: bool,
}

impl<T> Default for CandidateSet<T> {
    fn default() -> Self {
        Self {
            items: BTreeSet::new(),
            overflow: false,
        }
    }
}

impl<T: Ord + Clone> CandidateSet<T> {
    fn singleton(val: T) -> Self {
        let mut items = BTreeSet::new();
        items.insert(val);
        Self {
            items,
            overflow: false,
        }
    }

    fn insert(&mut self, val: T) {
        if self.items.contains(&val) {
            return;
        }
        if self.items.len() < MAX_PATH_CANDIDATES {
            self.items.insert(val);
        } else {
            self.overflow = true;
        }
    }
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum SingleVal {
    Uninit,
    Unknown,
    Path(PathVal, bool),
    OpenOptions,
    Command {
        decl_off: usize,
        cwd: Option<Vec<String>>,
        args: CandidateSet<(PathVal, bool)>,
        dirty: bool,
    },
    CmdAlias(VarKey),
}

impl SingleVal {
    fn new_command(decl_off: usize, unit_dir: Vec<String>) -> Self {
        Self::Command {
            decl_off,
            cwd: Some(unit_dir),
            args: CandidateSet::default(),
            dirty: false,
        }
    }

    fn is_path_like(&self) -> bool {
        matches!(self, Self::Uninit | Self::Unknown | Self::Path(..))
    }
}

type VarKey = (usize, usize, String);
type WorldMap = BTreeMap<VarKey, SingleVal>;

/// One connected component of correlated variables (`<= MAX_PATH_CANDIDATES` joint worlds).
/// Independent variables stay in separate groups so sequential branches on unrelated locals
/// never cross-multiply, while variables mutated in the same branch or combined in one call
/// share a group and stay correlated.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Group {
    keys: BTreeSet<VarKey>,
    worlds: CandidateSet<WorldMap>,
}

impl Group {
    fn singleton(key: VarKey, val: SingleVal) -> Self {
        let mut keys = BTreeSet::new();
        keys.insert(key.clone());
        let mut map = BTreeMap::new();
        map.insert(key, val);
        Self {
            keys,
            worlds: CandidateSet::singleton(map),
        }
    }
}

fn insert_world_into(
    group: &mut Group,
    world: WorldMap,
    overflowed: &mut BTreeSet<VarKey>,
    dirty_cmd_overflow: &mut BTreeMap<VarKey, usize>,
) {
    if group.worlds.items.contains(&world) {
        return;
    }
    if group.worlds.items.len() < MAX_PATH_CANDIDATES {
        group.worlds.items.insert(world);
        return;
    }
    group.worlds.overflow = true;
    if let Some(first) = group.worlds.items.first() {
        for k in &group.keys {
            if first.get(k) != world.get(k) {
                overflowed.insert(k.clone());
                if let Some(SingleVal::Command {
                    decl_off,
                    dirty: true,
                    ..
                }) = world.get(k)
                {
                    dirty_cmd_overflow.entry(k.clone()).or_insert(*decl_off);
                }
            }
        }
    }
}

fn product_groups(
    a: Group,
    b: Group,
    overflowed: &mut BTreeSet<VarKey>,
    dirty_cmd_overflow: &mut BTreeMap<VarKey, usize>,
) -> Group {
    let mut keys = a.keys;
    keys.extend(b.keys);
    let mut out = Group {
        keys,
        worlds: CandidateSet {
            items: BTreeSet::new(),
            overflow: a.worlds.overflow || b.worlds.overflow,
        },
    };
    for wa in &a.worlds.items {
        for wb in &b.worlds.items {
            let mut combined = wa.clone();
            combined.extend(wb.iter().map(|(k, v)| (k.clone(), v.clone())));
            insert_world_into(&mut out, combined, overflowed, dirty_cmd_overflow);
        }
    }
    out
}

/// Resolve a `Command` or `CmdAlias` chain inside a single correlated world, returning
/// `(resolved_cmd_key, any_key_in_chain_overflowed, visited_chain_keys)`.
fn resolve_cmd_in_world(
    world: &WorldMap,
    start_key: &VarKey,
    overflowed: &BTreeSet<VarKey>,
) -> Option<(VarKey, bool, Vec<VarKey>)> {
    let mut cur = start_key;
    let mut ov = false;
    let mut seen = BTreeSet::new();
    let mut chain = Vec::new();
    while seen.insert(cur) {
        ov |= overflowed.contains(cur);
        chain.push(cur.clone());
        match world.get(cur)? {
            SingleVal::Command { .. } => return Some((cur.clone(), ov, chain)),
            SingleVal::CmdAlias(next) => cur = next,
            _ => return None,
        }
    }
    None
}

/// Factored relational state: lexical scope `depth`, independent correlated variable
/// `groups`, and the exact `(depth, slot, name)` bindings that hit `MAX_PATH_CANDIDATES`.
#[derive(Clone, PartialEq, Eq)]
struct FlowState {
    depth: usize,
    groups: Vec<Group>,
    overflowed: BTreeSet<VarKey>,
    dirty_cmd_overflow: BTreeMap<VarKey, usize>,
}

impl FlowState {
    fn new() -> Self {
        Self {
            depth: 0,
            groups: Vec::new(),
            overflowed: BTreeSet::new(),
            dirty_cmd_overflow: BTreeMap::new(),
        }
    }

    fn push_scope(&mut self) {
        self.depth += 1;
    }

    fn find_key(&self, name: &str) -> Option<VarKey> {
        let mut best: Option<(usize, usize)> = None;
        for g in &self.groups {
            for (d, slot, n) in &g.keys {
                if n == name && *d <= self.depth && best.is_none_or(|b| (*d, *slot) > b) {
                    best = Some((*d, *slot));
                }
            }
        }
        best.map(|(d, slot)| (d, slot, name.to_owned()))
    }

    fn mark_dirty_cmd_overflow(&mut self, key: &VarKey, off: usize) {
        self.dirty_cmd_overflow.entry(key.clone()).or_insert(off);
    }

    fn is_aliased(&self, key: &VarKey) -> bool {
        for g in &self.groups {
            for w in &g.worlds.items {
                for v in w.values() {
                    if matches!(v, SingleVal::CmdAlias(t) if t == key) {
                        return true;
                    }
                }
            }
        }
        false
    }

    fn target_key_at(&self, depth: usize, name: &str, is_define: bool) -> VarKey {
        if is_define {
            let max_slot = self
                .groups
                .iter()
                .flat_map(|g| g.keys.iter())
                .filter(|(d, _, n)| *d == depth && n == name)
                .map(|(_, slot, _)| *slot)
                .max();
            let next_slot = match max_slot {
                Some(slot) if self.is_aliased(&(depth, slot, name.to_owned())) => slot + 1,
                Some(slot) => slot,
                None => 0,
            };
            (depth, next_slot, name.to_owned())
        } else {
            self.find_key(name)
                .unwrap_or_else(|| (0, 0, name.to_owned()))
        }
    }

    fn target_key(&self, name: &str, is_define: bool) -> VarKey {
        self.target_key_at(self.depth, name, is_define)
    }

    fn group_of(&self, key: &VarKey) -> Option<usize> {
        self.groups.iter().position(|g| g.keys.contains(key))
    }

    fn ensure_same_group(&mut self, k1: &VarKey, k2: &VarKey) -> Option<usize> {
        let i1 = self.group_of(k1)?;
        let i2 = self.group_of(k2)?;
        if i1 == i2 {
            return Some(i1);
        }
        let (hi, lo) = if i1 > i2 { (i1, i2) } else { (i2, i1) };
        let g_hi = self.groups.remove(hi);
        let g_lo = self.groups.remove(lo);
        let merged = product_groups(
            g_lo,
            g_hi,
            &mut self.overflowed,
            &mut self.dirty_cmd_overflow,
        );
        self.groups.push(merged);
        Some(self.groups.len() - 1)
    }

    fn detach_key(&mut self, key: &VarKey) -> Vec<SingleVal> {
        let Some(idx) = self.group_of(key) else {
            return Vec::new();
        };
        let mut g = self.groups.remove(idx);
        g.keys.remove(key);
        let mut removed = Vec::new();
        if g.keys.is_empty() {
            for mut w in g.worlds.items {
                if let Some(val) = w.remove(key) {
                    removed.push(val);
                }
            }
            return removed;
        }
        let mut projected = Group {
            keys: g.keys,
            worlds: CandidateSet {
                items: BTreeSet::new(),
                overflow: g.worlds.overflow,
            },
        };
        for mut w in g.worlds.items {
            if let Some(val) = w.remove(key) {
                removed.push(val);
            }
            insert_world_into(
                &mut projected,
                w,
                &mut self.overflowed,
                &mut self.dirty_cmd_overflow,
            );
        }
        self.groups.push(projected);
        self.groups.sort();
        removed
    }

    fn drop_top_scope(&mut self) {
        let d = self.depth;
        let to_drop: Vec<VarKey> = self
            .groups
            .iter()
            .flat_map(|g| g.keys.iter().filter(|(kd, _, _)| *kd == d).cloned())
            .collect();
        for key in to_drop {
            self.detach_key(&key);
            self.overflowed.remove(&key);
            self.dirty_cmd_overflow.remove(&key);
        }
        self.depth = self.depth.saturating_sub(1);
        self.groups.sort();
    }

    fn merge_from(&mut self, other: &Self) {
        *self = Self::merge(vec![self.clone(), other.clone()]);
    }

    fn merge(branches: Vec<Self>) -> Self {
        if branches.is_empty() {
            return Self::new();
        }
        if branches.len() == 1 {
            return branches.into_iter().next().unwrap();
        }
        let depth = branches[0].depth;
        let mut overflowed = BTreeSet::new();
        let mut dirty_cmd_overflow = BTreeMap::new();
        for b in &branches {
            overflowed.extend(b.overflowed.iter().cloned());
            for (k, off) in &b.dirty_cmd_overflow {
                dirty_cmd_overflow.entry(k.clone()).or_insert(*off);
            }
        }
        let mut result_groups = Vec::new();
        let mut unchanged_keys = BTreeSet::new();
        for g in &branches[0].groups {
            if branches[1..].iter().all(|b| b.groups.contains(g)) {
                unchanged_keys.extend(g.keys.iter().cloned());
                result_groups.push(g.clone());
            }
        }
        let mut changed_keys = BTreeSet::new();
        for b in &branches {
            for g in &b.groups {
                for k in &g.keys {
                    if !unchanged_keys.contains(k) {
                        changed_keys.insert(k.clone());
                    }
                }
            }
        }
        if !changed_keys.is_empty() {
            let mut merged_changed = Group {
                keys: changed_keys.clone(),
                worlds: CandidateSet::default(),
            };
            for b in branches {
                let mut acc: Option<Group> = None;
                for g in b.groups {
                    if g.keys.iter().all(|k| unchanged_keys.contains(k)) {
                        continue;
                    }
                    acc = Some(match acc {
                        None => g,
                        Some(prev) => {
                            product_groups(prev, g, &mut overflowed, &mut dirty_cmd_overflow)
                        }
                    });
                }
                let bg = acc.unwrap_or_else(|| Group {
                    keys: BTreeSet::new(),
                    worlds: CandidateSet::singleton(BTreeMap::new()),
                });
                merged_changed.worlds.overflow |= bg.worlds.overflow;
                for mut w in bg.worlds.items {
                    for k in &changed_keys {
                        w.entry(k.clone()).or_insert(SingleVal::Uninit);
                    }
                    insert_world_into(
                        &mut merged_changed,
                        w,
                        &mut overflowed,
                        &mut dirty_cmd_overflow,
                    );
                }
            }
            result_groups.push(merged_changed);
        }
        result_groups.sort();
        Self {
            depth,
            groups: result_groups,
            overflowed,
            dirty_cmd_overflow,
        }
    }

    fn has_var(&self, name: &str) -> bool {
        self.find_key(name).is_some()
    }

    fn has_path_like(&self, name: &str) -> bool {
        let Some(key) = self.find_key(name) else {
            return false;
        };
        let Some(idx) = self.group_of(&key) else {
            return false;
        };
        self.groups[idx]
            .worlds
            .items
            .iter()
            .any(|w| w.get(&key).is_some_and(SingleVal::is_path_like))
    }

    fn has_open_options(&self, name: &str) -> bool {
        let Some(key) = self.find_key(name) else {
            return false;
        };
        let Some(idx) = self.group_of(&key) else {
            return false;
        };
        self.groups[idx]
            .worlds
            .items
            .iter()
            .any(|w| matches!(w.get(&key), Some(SingleVal::OpenOptions)))
    }

    fn alias_reachable_keys(&self, start_key: &VarKey) -> Vec<VarKey> {
        let mut visited = BTreeSet::new();
        let mut stack = vec![start_key.clone()];
        while let Some(key) = stack.pop() {
            if !visited.insert(key.clone()) {
                continue;
            }
            let Some(idx) = self.group_of(&key) else {
                continue;
            };
            for w in &self.groups[idx].worlds.items {
                if let Some(SingleVal::CmdAlias(target)) = w.get(&key) {
                    stack.push(target.clone());
                }
            }
        }
        visited.into_iter().collect()
    }

    fn ensure_alias_group(&mut self, start_key: &VarKey) -> Option<usize> {
        let keys = self.alias_reachable_keys(start_key);
        for k in &keys {
            if k != start_key {
                self.ensure_same_group(start_key, k);
            }
        }
        self.group_of(start_key)
    }

    fn has_command(&self, name: &str) -> bool {
        let Some(start_key) = self.find_key(name) else {
            return false;
        };
        for k in self.alias_reachable_keys(&start_key) {
            if let Some(idx) = self.group_of(&k) {
                for w in &self.groups[idx].worlds.items {
                    if matches!(w.get(&k), Some(SingleVal::Command { .. })) {
                        return true;
                    }
                }
            }
        }
        false
    }
}

struct BlockOutcome {
    falls_through: bool,
    breaks: Vec<(Option<String>, FlowState)>,
    continues: Vec<(Option<String>, FlowState)>,
}

impl BlockOutcome {
    fn fallthrough() -> Self {
        Self {
            falls_through: true,
            breaks: Vec::new(),
            continues: Vec::new(),
        }
    }

    fn absorb(&mut self, other: Self) -> bool {
        self.breaks.extend(other.breaks);
        self.continues.extend(other.continues);
        other.falls_through
    }
}

/// Advance past any trailing `else if (...) { ... }` and `else { ... }` blocks starting at `pos`.
fn skip_else_chain(code: &str, mut pos: usize, end: usize) -> usize {
    loop {
        let next = rust_source::skip_space(code, pos);
        if next >= end || ident_at(code, next, end) != Some("else") {
            return pos;
        }
        let after_else = rust_source::skip_space(code, next + 4);
        if after_else < end && ident_at(code, after_else, end) == Some("if") {
            let Some((b'{', open)) = find_expr_end(code, after_else + 2, end) else {
                return end;
            };
            let Some(close) = rust_source::matching_delimiter(code, open, b'{', b'}') else {
                return end;
            };
            pos = close.min(end) + 1;
            continue;
        }
        if after_else < end
            && code.as_bytes()[after_else] == b'{'
            && let Some(close) = rust_source::matching_delimiter(code, after_else, b'{', b'}')
        {
            return close.min(end) + 1;
        }
        return end;
    }
}

fn next_char_pos(s: &str, pos: usize) -> usize {
    let mut next = pos + 1;
    while next < s.len() && !s.is_char_boundary(next) {
        next += 1;
    }
    next
}

fn ident_at(code: &str, pos: usize, end: usize) -> Option<&str> {
    if pos >= end || !code.is_char_boundary(pos) {
        return None;
    }
    let b = code.as_bytes()[pos];
    if !b.is_ascii_alphabetic() && b != b'_' {
        return None;
    }
    re!(r"^[A-Za-z_][A-Za-z0-9_]*")
        .find(&code[pos..end])
        .map(|m| m.as_str())
}

/// Find the `;` or `{` that terminates an expression starting at `start` (tracking nested
/// `()`, `[]`, `{}`). Returns `(terminator_byte, offset)`.
fn find_expr_end(code: &str, start: usize, end: usize) -> Option<(u8, usize)> {
    let bytes = code.as_bytes();
    let (mut paren, mut bracket, mut brace) = (0usize, 0usize, 0usize);
    let mut pos = start;
    while pos < end {
        let outer = paren == 0 && bracket == 0 && brace == 0;
        match bytes[pos] {
            b';' if outer => return Some((b';', pos)),
            b'{' if outer => return Some((b'{', pos)),
            b'}' if outer => return None,
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            b'{' => brace += 1,
            b'}' => brace = brace.saturating_sub(1),
            _ => {}
        }
        pos += 1;
    }
    None
}

/// Find the `;` or `{` that starts an item body (`fn`, `mod`, `impl`, `trait`, `struct`,
/// `enum`) starting at `start`, skipping balanced `()`, `[]`, `<>` and `->`.
fn find_item_body(code: &str, start: usize, end: usize) -> Option<(u8, usize)> {
    let bytes = code.as_bytes();
    let (mut paren, mut bracket, mut angle) = (0usize, 0usize, 0usize);
    let mut pos = start;
    while pos < end {
        if bytes.get(pos..pos + 2) == Some(b"->") {
            pos += 2;
            continue;
        }
        let outer = paren == 0 && bracket == 0 && angle == 0;
        match bytes[pos] {
            b';' if outer => return Some((b';', pos)),
            b'{' if outer => return Some((b'{', pos)),
            b'}' if outer => return None,
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            b'<' => angle += 1,
            b'>' => angle = angle.saturating_sub(1),
            _ => {}
        }
        pos += 1;
    }
    None
}

/// Find the `;` that terminates a `let` or assignment statement starting at `start`
/// (skipping balanced `()`, `[]`, and `{}`).
fn find_stmt_semi(code: &str, start: usize, end: usize) -> Option<usize> {
    let bytes = code.as_bytes();
    let (mut paren, mut bracket, mut brace) = (0usize, 0usize, 0usize);
    let mut pos = start;
    while pos < end {
        let outer = paren == 0 && bracket == 0 && brace == 0;
        match bytes[pos] {
            b';' if outer => return Some(pos),
            b'}' if outer => return None,
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            b'{' => brace += 1,
            b'}' => brace = brace.saturating_sub(1),
            _ => {}
        }
        pos += 1;
    }
    None
}

/// Find the end of a general statement in `code[start..end]`: stops at outer `;` or after
/// an outer `{ ... }` block that is not continued by an operator/method suffix.
fn find_stmt_end(code: &str, start: usize, end: usize) -> usize {
    let bytes = code.as_bytes();
    let (mut paren, mut bracket, mut brace) = (0usize, 0usize, 0usize);
    let mut pos = start;
    while pos < end {
        let outer = paren == 0 && bracket == 0 && brace == 0;
        match bytes[pos] {
            b';' if outer => return pos,
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            b'{' => brace += 1,
            b'}' => {
                if brace == 0 {
                    return pos;
                }
                brace -= 1;
                if paren == 0 && bracket == 0 && brace == 0 {
                    let next = rust_source::skip_space(code, pos + 1);
                    if next >= end {
                        return pos + 1;
                    }
                    let nb = bytes[next];
                    let continues = matches!(
                        nb,
                        b'.' | b'?'
                            | b','
                            | b';'
                            | b'+'
                            | b'-'
                            | b'*'
                            | b'/'
                            | b'%'
                            | b'&'
                            | b'|'
                            | b'^'
                            | b'='
                            | b'!'
                            | b'<'
                            | b'>'
                    ) || matches!(ident_at(code, next, end), Some("else" | "as"));
                    if !continues {
                        return pos + 1;
                    }
                }
            }
            _ => {}
        }
        pos += 1;
    }
    end
}

/// Find top-level `=` (not `==`, `=>`, `!=`, `<=`, `>=`) inside `code[start..end]`
/// skipping balanced `()`, `[]`, `<>`, `{}` and `->`.
fn find_assign_eq(code: &str, start: usize, end: usize) -> Option<usize> {
    let bytes = code.as_bytes();
    let (mut paren, mut bracket, mut angle, mut brace) = (0usize, 0usize, 0usize, 0usize);
    let mut pos = start;
    while pos < end {
        if bytes.get(pos..pos + 2) == Some(b"->") {
            pos += 2;
            continue;
        }
        let outer = paren == 0 && bracket == 0 && angle == 0 && brace == 0;
        match bytes[pos] {
            b'=' if outer => {
                let prev = pos.checked_sub(1).and_then(|i| bytes.get(i)).copied();
                let next = bytes.get(pos + 1).copied();
                if !matches!(prev, Some(b'!' | b'<' | b'>' | b'='))
                    && !matches!(next, Some(b'=' | b'>'))
                {
                    return Some(pos);
                }
            }
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            b'<' => angle += 1,
            b'>' => angle = angle.saturating_sub(1),
            b'{' => brace += 1,
            b'}' => brace = brace.saturating_sub(1),
            _ => {}
        }
        pos += 1;
    }
    None
}

/// Strip balanced outermost `(...)` pairs around `code[start..end]`.
fn strip_outer_parens(
    code: &str,
    no_comments: &str,
    mut start: usize,
    mut end: usize,
) -> (usize, usize) {
    let bytes = code.as_bytes();
    loop {
        start = rust_source::skip_space(code, start);
        while end > start && bytes[end - 1].is_ascii_whitespace() {
            end -= 1;
        }
        if start < end
            && bytes[start] == b'('
            && let Some(close) = rust_source::matching_delimiter(code, start, b'(', b')')
            && close + 1 == end
            && split_args(code, no_comments, start + 1, close).len() <= 1
        {
            start += 1;
            end = close;
            continue;
        }
        return (start, end);
    }
}

/// Parse an optional lifetime/block label `'ident` at `pos`, returning `(label, next_pos)`.
fn parse_opt_label(code: &str, pos: usize, end: usize) -> (Option<String>, usize) {
    let bytes = code.as_bytes();
    if pos < end && bytes[pos] == b'\'' {
        let mut cur = pos + 1;
        while cur < end && (bytes[cur].is_ascii_alphanumeric() || bytes[cur] == b'_') {
            cur += 1;
        }
        if cur > pos + 1 && bytes.get(cur) != Some(&b'\'') {
            let lbl = code[pos + 1..cur].to_owned();
            return (Some(lbl), rust_source::skip_space(code, cur));
        }
    }
    (None, pos)
}

/// Whether the token immediately preceding `pos` in `no_comments[start..pos]` can end a
/// value expression (so a following `||`, `&&`, or `|` is a binary operator rather than a
/// closure header or double reference).
fn can_end_expr(no_comments: &str, start: usize, pos: usize) -> bool {
    let trimmed = no_comments[start..pos].trim_end();
    let Some(last) = trimmed.chars().next_back() else {
        return false;
    };
    if matches!(last, ')' | ']' | '}' | '"' | '\'' | '?') {
        return true;
    }
    if last == '#' {
        return trimmed.trim_end_matches('#').ends_with('"');
    }
    if last == '.' {
        let before = trimmed.as_bytes()[..trimmed.len() - 1].last();
        return before.is_some_and(u8::is_ascii_digit);
    }
    if let Some(m) = re!(r"[\p{XID_Continue}_]+$").find(trimmed) {
        if trimmed[..m.start()].ends_with("r#") {
            return true;
        }
        return !matches!(
            m.as_str(),
            "as" | "async"
                | "break"
                | "const"
                | "else"
                | "extern"
                | "fn"
                | "for"
                | "if"
                | "impl"
                | "in"
                | "let"
                | "loop"
                | "match"
                | "mod"
                | "move"
                | "mut"
                | "pub"
                | "ref"
                | "return"
                | "static"
                | "struct"
                | "trait"
                | "type"
                | "unsafe"
                | "use"
                | "where"
                | "while"
        );
    }
    false
}

/// If `code[pos..end]` starts a Rust closure (`[for<...>] [async] [static] [move] |...| [-> Ret]
/// body`), return `(body_start, is_braced)` where `body_start` points to `{` when `is_braced` is
/// true, or to the start of the unbraced expression body otherwise.
fn parse_closure_at(code: &str, pos: usize, end: usize) -> Option<(usize, bool)> {
    let bytes = code.as_bytes();
    let mut cur = rust_source::skip_space(code, pos);
    if ident_at(code, cur, end) == Some("for") {
        let lt = rust_source::skip_space(code, cur + 3);
        if lt < end && bytes[lt] == b'<' {
            let mut angle = 1usize;
            let mut p = lt + 1;
            while p < end && angle > 0 {
                match bytes[p] {
                    b'<' => angle += 1,
                    b'>' => angle -= 1,
                    _ => {}
                }
                p += 1;
            }
            if angle != 0 {
                return None;
            }
            cur = rust_source::skip_space(code, p);
        }
    }
    while let Some(kw @ ("async" | "static" | "move")) = ident_at(code, cur, end) {
        cur = rust_source::skip_space(code, cur + kw.len());
    }
    if cur >= end || bytes[cur] != b'|' {
        return None;
    }
    let after_pipes = skip_closure_pipes(code, cur, end)?;
    let body_start = rust_source::skip_space(code, after_pipes);
    if body_start >= end {
        return None;
    }
    if bytes[body_start] == b'{' {
        return Some((body_start, true));
    }
    if bytes.get(body_start..body_start + 2) == Some(b"->") {
        let mut p = body_start + 2;
        let mut paren = 0usize;
        let mut bracket = 0usize;
        let mut angle = 0usize;
        while p < end {
            match bytes[p] {
                b'(' => paren += 1,
                b')' => paren = paren.saturating_sub(1),
                b'[' => bracket += 1,
                b']' => bracket = bracket.saturating_sub(1),
                b'-' if bytes.get(p + 1) == Some(&b'>') => {
                    p += 2;
                    continue;
                }
                b'<' => angle += 1,
                b'>' => angle = angle.saturating_sub(1),
                b'{' if paren == 0 && bracket == 0 && angle == 0 => {
                    return Some((p, true));
                }
                b';' if paren == 0 && bracket == 0 => return None,
                _ => {}
            }
            p += 1;
        }
        return None;
    }
    Some((body_start, false))
}

/// If `code[start..end]` (the RHS of a `let` statement) ends with a top-level `else { ... }`
/// diverging clause (not belonging to an `if` expression), return
/// `(else_pos, open_brace, close_brace)`.
fn find_let_else(code: &str, start: usize, end: usize) -> Option<(usize, usize, usize)> {
    let bytes = code.as_bytes();
    let mut pos = start;
    while pos < end {
        pos = rust_source::skip_space(code, pos);
        if pos >= end {
            break;
        }
        if matches!(bytes[pos], b'(' | b'[' | b'{') {
            let open_b = bytes[pos];
            let close_b = closing_delimiter(open_b);
            pos = rust_source::matching_delimiter(code, pos, open_b, close_b)
                .map_or(end, |c| (c + 1).min(end));
            continue;
        }
        if let Some(word) = ident_at(code, pos, end) {
            if !preceded_by_dot_or_colon(code, pos) {
                if word == "if" {
                    let Some((b'{', open)) = find_expr_end(code, pos + 2, end) else {
                        return None;
                    };
                    let close = rust_source::matching_delimiter(code, open, b'{', b'}')?;
                    pos = skip_else_chain(code, close.min(end) + 1, end);
                    continue;
                }
                if word == "else" {
                    let after_else = rust_source::skip_space(code, pos + 4);
                    if after_else < end
                        && bytes[after_else] == b'{'
                        && let Some(close) =
                            rust_source::matching_delimiter(code, after_else, b'{', b'}')
                        && close < end
                        && code[close + 1..end].trim().is_empty()
                    {
                        return Some((pos, after_else, close));
                    }
                }
            }
            pos += word.len();
            continue;
        }
        pos = next_char_pos(code, pos);
    }
    None
}

/// Split `code[start..end]` on a top-level binary two-byte operator `op` (`b"&&"` or `b"||"`),
/// ignoring zero-argument closures (`|| ...`) and double references (`&&x`).
fn split_top_op(
    code: &str,
    no_comments: &str,
    start: usize,
    end: usize,
    op: &[u8; 2],
) -> Vec<(usize, usize)> {
    let bytes = code.as_bytes();
    let mut out = Vec::new();
    let mut cur = start;
    let mut depth = 0usize;
    let mut pos = start;
    while pos < end {
        match bytes[pos] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            _ if depth == 0
                && bytes.get(pos..pos + 2) == Some(op.as_slice())
                && can_end_expr(no_comments, cur, pos) =>
            {
                out.push((cur, pos));
                pos += 2;
                cur = pos;
                continue;
            }
            _ => {}
        }
        pos += 1;
    }
    out.push((cur, end));
    out
}

/// Walk chained `.method(...)` calls (and `?`) starting at `pos`.
/// Returns `(method_name, arg_start, arg_end, method_offset)` for each call.
fn method_chain(code: &str, mut pos: usize) -> Vec<(&str, usize, usize, usize)> {
    let call_re = re!(r"^\.\s*([A-Za-z_][A-Za-z0-9_]*)\s*\(");
    let mut calls = Vec::new();
    loop {
        let next = rust_source::skip_space(code, pos);
        if next >= code.len() {
            break;
        }
        if code.as_bytes()[next] == b'?' {
            pos = next + 1;
            continue;
        }
        let Some(cap) = call_re.captures(&code[next..]) else {
            break;
        };
        let (Some(whole), Some(name)) = (cap.get(0), cap.get(1)) else {
            break;
        };
        let open = next + whole.end() - 1;
        let Some(close) = rust_source::matching_delimiter(code, open, b'(', b')') else {
            break;
        };
        calls.push((name.as_str(), open + 1, close, next));
        pos = close + 1;
    }
    calls
}

/// Whether `env.code[start..end]` is a pure path-constructing expression (literal or path
/// root/local chained only with path-manipulation methods such as `join`, `with_extension`,
/// `with_file_name`, `parent`, `to_path_buf`, etc., with literal/empty args) — safe to
/// exclude as a `fs::copy` destination without hiding nested file reads.
fn is_pure_path_dest(env: &ScanEnv<'_>, state: &FlowState, (start, end): (usize, usize)) -> bool {
    let pos = strip_ref_prefix(env.code, env.no_comments, start, end);
    if pos >= end {
        return false;
    }
    if single_literal(env.code, env.no_comments, env.literals, pos, end).is_some() {
        return true;
    }
    let after = if let Some((a, _, _)) = parse_path_root(env, pos) {
        a
    } else if let Some(ident) = ident_at(env.code, pos, end)
        && state.has_path_like(ident)
    {
        pos + ident.len()
    } else {
        return false;
    };
    let mut cur = after;
    for (name, a_start, a_end, _) in method_chain(env.code, after) {
        if a_end >= end {
            return false;
        }
        let pure_method = matches!(
            name,
            "join"
                | "with_extension"
                | "with_file_name"
                | "with_added_extension"
                | "parent"
                | "as_path"
                | "to_path_buf"
                | "to_owned"
                | "into_os_string"
                | "clone"
                | "unwrap"
                | "expect"
        );
        if !pure_method {
            return false;
        }
        let empty_arg = env.no_comments[a_start..a_end].trim().is_empty();
        let lit_arg =
            single_literal(env.code, env.no_comments, env.literals, a_start, a_end).is_some();
        if !empty_arg && !lit_arg {
            return false;
        }
        cur = a_end + 1;
    }
    while cur < end
        && matches!(
            env.code.as_bytes()[cur],
            b' ' | b'\t' | b'\r' | b'\n' | b'?'
        )
    {
        cur += 1;
    }
    cur == end
}

fn in_spans(spans: &[(usize, usize)], pos: usize) -> bool {
    spans.iter().any(|&(s, e)| s <= pos && pos < e)
}

enum UnitReadHit {
    Read {
        offset: usize,
        line: usize,
        target: String,
        raw: String,
    },
    Overflow {
        offset: usize,
        line: usize,
        detail: String,
    },
}

struct ReadHits<'a> {
    text: &'a str,
    own_unit: &'a str,
    units: &'a BTreeSet<&'a str>,
    hits: Vec<UnitReadHit>,
}

impl ReadHits<'_> {
    fn parts(&mut self, offset: usize, parts: &[String], raw: &str, dir_ok: bool, known: bool) {
        if let Some(other) = referenced_unit(parts, self.own_unit, self.units, dir_ok, known) {
            let line = line_of(self.text, offset);
            self.hits.push(UnitReadHit::Read {
                offset,
                line,
                target: other.to_owned(),
                raw: raw.to_owned(),
            });
        }
    }

    fn path(
        &mut self,
        offset: usize,
        base: &[&str],
        raw: &str,
        dir_ok: bool,
        known: bool,
        windows: bool,
    ) {
        if let Some(parts) = resolve_repo_path(base, raw, windows) {
            self.parts(offset, &parts, raw, dir_ok, known);
        }
    }

    fn overflow(&mut self, offset: usize, what: &str) {
        let line = line_of(self.text, offset);
        self.hits.push(UnitReadHit::Overflow {
            offset,
            line,
            detail: format!(
                "{what} exceeded the {MAX_PATH_CANDIDATES}-candidate analysis limit; \
                 simplify branching so cross-unit reads can be verified"
            ),
        });
    }
}

fn is_cmd_builder_method(name: &str) -> bool {
    matches!(
        name,
        "arg"
            | "args"
            | "current_dir"
            | "env"
            | "envs"
            | "env_clear"
            | "env_remove"
            | "stdin"
            | "stdout"
            | "stderr"
    )
}

type ClassifiedPath = (Option<(PathVal, bool)>, bool, Option<(VarKey, usize)>);

/// Forward lexical-scope and control-flow scanner for unit-anchored path expressions,
/// `fs::*`/`File::open`, `OpenOptions`, and `Command` builders.
struct FlowScanner<'a, 'b, 'c> {
    env: &'a ScanEnv<'a>,
    mods: &'a [(usize, usize, String)],
    imported_fs: &'a [(String, String, usize, usize)],
    is_build_rs: bool,
    emit: bool,
    hits: &'b mut ReadHits<'c>,
}

impl FlowScanner<'_, '_, '_> {
    fn unit_vec(&self) -> Vec<String> {
        self.env.unit_dir.iter().map(|&s| s.to_owned()).collect()
    }

    fn record_parts(&mut self, offset: usize, parts: &[String], raw: &str, dir_ok: bool) {
        if self.emit {
            self.hits.parts(
                offset,
                parts,
                raw,
                self.is_build_rs || dir_ok,
                !self.is_build_rs,
            );
        }
    }

    fn record_path(&mut self, offset: usize, base: &[&str], raw: &str, dir_ok: bool, win: bool) {
        if self.emit {
            self.hits.path(
                offset,
                base,
                raw,
                self.is_build_rs || dir_ok,
                !self.is_build_rs,
                win,
            );
        }
    }

    fn record_overflow(&mut self, offset: usize, what: &str) {
        if self.emit {
            self.hits.overflow(offset, what);
        }
    }

    fn check_command_val(&mut self, val: &mut SingleVal, off: usize, only_dirty: bool) {
        let SingleVal::Command {
            cwd, args, dirty, ..
        } = val
        else {
            return;
        };
        if !only_dirty || *dirty {
            let cwd_refs: Option<Vec<&str>> = cwd
                .as_ref()
                .map(|parts| parts.iter().map(String::as_str).collect());
            for (path_val, dir_ok) in &args.items {
                let resolved = match (&cwd_refs, path_val) {
                    (Some(base), _) => path_val.resolve(base),
                    (None, PathVal::Anchored(parts)) => Some(parts.clone()),
                    (None, PathVal::Relative(_)) => None,
                };
                if let Some(parts) = resolved {
                    let raw = parts.join("/");
                    self.record_parts(off, &parts, &raw, *dir_ok);
                }
            }
            if args.overflow {
                self.record_overflow(off, "Command state");
            }
        }
        *dirty = false;
    }

    fn flush_cmd_val(&mut self, mut val: SingleVal) {
        if let SingleVal::Command {
            decl_off, dirty, ..
        } = val
            && dirty
        {
            self.check_command_val(&mut val, decl_off, true);
        }
    }

    fn flush_detached(
        &mut self,
        removed: Vec<SingleVal>,
        key_overflowed: bool,
        dirty_ov_off: Option<usize>,
    ) {
        let mut dirty_off = None;
        for val in removed {
            if let SingleVal::Command {
                decl_off, dirty, ..
            } = &val
                && *dirty
                && dirty_off.is_none()
            {
                dirty_off = Some(*decl_off);
            }
            self.flush_cmd_val(val);
        }
        let ov_off = dirty_ov_off.or(if key_overflowed { dirty_off } else { None });
        if let Some(off) = ov_off {
            self.record_overflow(off, "Command state");
        }
    }

    fn pop_scope(&mut self, state: &mut FlowState) {
        let d = state.depth;
        let to_drop: Vec<VarKey> = state
            .groups
            .iter()
            .flat_map(|g| g.keys.iter().filter(|(kd, _, _)| *kd == d).cloned())
            .collect();
        for key in to_drop {
            let ov = state.overflowed.remove(&key);
            let dirty_ov = state.dirty_cmd_overflow.remove(&key);
            let removed = state.detach_key(&key);
            self.flush_detached(removed, ov, dirty_ov);
        }
        state.depth = state.depth.saturating_sub(1);
        state.groups.sort();
    }

    fn pop_all(&mut self, state: &mut FlowState) {
        loop {
            let d = state.depth;
            self.pop_scope(state);
            if d == 0 {
                break;
            }
        }
    }

    fn unwind_outcome(&mut self, outcome: &mut BlockOutcome) {
        for (_, b) in &mut outcome.breaks {
            self.pop_scope(b);
        }
        for (_, c) in &mut outcome.continues {
            self.pop_scope(c);
        }
    }

    fn set_singleton(
        &mut self,
        name: &str,
        is_define: bool,
        val: SingleVal,
        state: &mut FlowState,
    ) {
        let key = state.target_key(name, is_define);
        let ov = state.overflowed.remove(&key);
        let dirty_ov = state.dirty_cmd_overflow.remove(&key);
        let removed = state.detach_key(&key);
        if is_define {
            self.flush_detached(removed, ov, dirty_ov);
        }
        state.groups.push(Group::singleton(key, val));
        state.groups.sort();
    }

    fn set_cmd_alias(
        &mut self,
        target: &str,
        is_define: bool,
        src_key: VarKey,
        state: &mut FlowState,
    ) {
        let target_key = state.target_key(target, is_define);
        if src_key == target_key {
            return;
        }
        self.set_singleton(target, is_define, SingleVal::CmdAlias(src_key), state);
    }

    fn move_key_to(
        &mut self,
        src_name: &str,
        target: &str,
        is_define: bool,
        state: &mut FlowState,
    ) {
        let Some(src_key) = state.find_key(src_name) else {
            self.set_singleton(target, is_define, SingleVal::Unknown, state);
            return;
        };
        let target_key = state.target_key(target, is_define);
        if src_key == target_key {
            return;
        }
        let ov = state.overflowed.remove(&target_key);
        let dirty_ov = state.dirty_cmd_overflow.remove(&target_key);
        let removed = state.detach_key(&target_key);
        if is_define {
            self.flush_detached(removed, ov, dirty_ov);
        }
        if state.overflowed.remove(&src_key) {
            state.overflowed.insert(target_key.clone());
        }
        if let Some(off) = state.dirty_cmd_overflow.remove(&src_key) {
            state.dirty_cmd_overflow.insert(target_key.clone(), off);
        }
        let Some(idx) = state.group_of(&src_key) else {
            self.set_singleton(target, is_define, SingleVal::Unknown, state);
            return;
        };
        let mut g = state.groups.remove(idx);
        g.keys.remove(&src_key);
        g.keys.insert(target_key.clone());
        let mut rebuilt = Group {
            keys: g.keys,
            worlds: CandidateSet {
                items: BTreeSet::new(),
                overflow: g.worlds.overflow,
            },
        };
        for mut w in g.worlds.items {
            if let Some(val) = w.remove(&src_key) {
                w.insert(target_key.clone(), val);
            }
            insert_world_into(
                &mut rebuilt,
                w,
                &mut state.overflowed,
                &mut state.dirty_cmd_overflow,
            );
        }
        state.groups.push(rebuilt);
        state.groups.sort();
    }

    /// Evaluate a constant (literal or path root) or variable-backed pure path expression
    /// `env.code[start..end]`. For a constant expression, returns `Some((resolved, true, None))`.
    /// For a variable-backed expression, returns `Some((None, derived, Some((var_key, after))))`
    /// after verifying the chain reaches `end`. Returns `None` for non-path expressions.
    fn classify_path_expr(
        &self,
        state: &FlowState,
        start: usize,
        end: usize,
        allow_literal: bool,
    ) -> Option<ClassifiedPath> {
        let pos = strip_ref_prefix(self.env.code, self.env.no_comments, start, end);
        if pos >= end {
            return None;
        }
        let windows = self.env.windows_at(pos);
        if allow_literal
            && let Some(lit) = single_literal(
                self.env.code,
                self.env.no_comments,
                self.env.literals,
                pos,
                end,
            )
        {
            let val =
                PathVal::from_relative(lit, windows).map(|v| (v, ends_with_sep(lit, windows)));
            return Some((val, true, None));
        }
        if let Some((after, val, dir_ok)) = parse_path_root(self.env, pos) {
            let (chain_end, resolved) = walk_join_chain(self.env, after, val, dir_ok);
            if chain_end <= end && self.env.code[chain_end..end].trim().is_empty() {
                return Some((resolved, true, None));
            }
            return None;
        }
        let ident = ident_at(self.env.code, pos, end)?;
        let key = state.find_key(ident)?;
        let idx = state.group_of(&key)?;
        let all_path_like = state.groups[idx]
            .worlds
            .items
            .iter()
            .all(|w| w.get(&key).is_some_and(SingleVal::is_path_like));
        if !all_path_like {
            return None;
        }
        let after = pos + ident.len();
        let calls = method_chain(self.env.code, after);
        let derived = calls
            .iter()
            .any(|&(name, _, a_end, _)| a_end < end && matches!(name, "join" | "canonicalize"));
        let dummy = PathVal::Relative(Vec::new());
        let (dummy_end, _) = walk_join_chain(self.env, after, dummy, false);
        if dummy_end > end || !self.env.code[dummy_end..end].trim().is_empty() {
            return None;
        }
        Some((None, derived, Some((key, after))))
    }

    fn eval_var_in_world(
        &self,
        world: &WorldMap,
        key: &VarKey,
        after: usize,
        end: usize,
    ) -> Option<(PathVal, bool)> {
        let SingleVal::Path(val, dir_ok) = world.get(key)? else {
            return None;
        };
        let (chain_end, resolved) = walk_join_chain(self.env, after, val.clone(), *dir_ok);
        if chain_end > end || !self.env.code[chain_end..end].trim().is_empty() {
            return None;
        }
        resolved
    }

    fn check_path_arg(
        &mut self,
        off: usize,
        base: &[&str],
        (start, end): (usize, usize),
        state: &mut FlowState,
    ) -> BlockOutcome {
        let Some((const_val, _, var_info)) = self.classify_path_expr(state, start, end, true)
        else {
            return self.scan_expr(start, end, state);
        };
        if let Some((key, after)) = var_info {
            if let Some(idx) = state.group_of(&key) {
                for w in &state.groups[idx].worlds.items {
                    if let Some((val, dir_ok)) = self.eval_var_in_world(w, &key, after, end)
                        && let Some(parts) = val.resolve(base)
                    {
                        let raw = parts.join("/");
                        self.record_parts(off, &parts, &raw, dir_ok);
                    }
                }
            }
            if state.overflowed.contains(&key) {
                self.record_overflow(off, "path expression");
            }
        } else if let Some((val, dir_ok)) = const_val
            && let Some(parts) = val.resolve(base)
        {
            let raw = parts.join("/");
            self.record_parts(off, &parts, &raw, dir_ok);
        }
        BlockOutcome::fallthrough()
    }

    fn apply_cmd_cwd_span(
        &mut self,
        cmd_var: &str,
        (a_start, a_end): (usize, usize),
        state: &mut FlowState,
    ) -> BlockOutcome {
        let Some(start_key) = state.find_key(cmd_var) else {
            return self.scan_expr(a_start, a_end, state);
        };
        match self.classify_path_expr(state, a_start, a_end, true) {
            Some((_, _, Some((src_key, after)))) => {
                if state.ensure_alias_group(&start_key).is_none() {
                    return BlockOutcome::fallthrough();
                }
                let Some(idx) = state.ensure_same_group(&start_key, &src_key) else {
                    return BlockOutcome::fallthrough();
                };
                let src_ov = state.overflowed.contains(&src_key);
                let start_ov = state.overflowed.contains(&start_key);
                if start_ov {
                    state.mark_dirty_cmd_overflow(&start_key, a_start);
                }
                let g = state.groups.remove(idx);
                let mut rebuilt = Group {
                    keys: g.keys,
                    worlds: CandidateSet {
                        items: BTreeSet::new(),
                        overflow: g.worlds.overflow,
                    },
                };
                for mut w in g.worlds.items {
                    let resolved = self.eval_var_in_world(&w, &src_key, after, a_end);
                    let new_cwd = resolved.and_then(|(val, _)| val.resolve(&self.env.unit_dir));
                    if let Some((cmd_key, chain_ov, _)) =
                        resolve_cmd_in_world(&w, &start_key, &state.overflowed)
                    {
                        if src_ov {
                            state.overflowed.insert(cmd_key.clone());
                        }
                        if chain_ov {
                            state.mark_dirty_cmd_overflow(&start_key, a_start);
                        }
                        if let Some(SingleVal::Command { cwd, dirty, .. }) = w.get_mut(&cmd_key) {
                            *cwd = new_cwd;
                            *dirty = true;
                        }
                    }
                    insert_world_into(
                        &mut rebuilt,
                        w,
                        &mut state.overflowed,
                        &mut state.dirty_cmd_overflow,
                    );
                }
                state.groups.push(rebuilt);
                state.groups.sort();
                BlockOutcome::fallthrough()
            }
            Some((const_val, _, None)) => {
                let new_cwd = const_val.and_then(|(val, _)| val.resolve(&self.env.unit_dir));
                let Some(idx) = state.ensure_alias_group(&start_key) else {
                    return BlockOutcome::fallthrough();
                };
                if state.overflowed.contains(&start_key) {
                    state.mark_dirty_cmd_overflow(&start_key, a_start);
                }
                let g = state.groups.remove(idx);
                let mut rebuilt = Group {
                    keys: g.keys,
                    worlds: CandidateSet {
                        items: BTreeSet::new(),
                        overflow: g.worlds.overflow,
                    },
                };
                for mut w in g.worlds.items {
                    if let Some((cmd_key, chain_ov, _)) =
                        resolve_cmd_in_world(&w, &start_key, &state.overflowed)
                    {
                        if chain_ov {
                            state.mark_dirty_cmd_overflow(&start_key, a_start);
                        }
                        if let Some(SingleVal::Command { cwd, dirty, .. }) = w.get_mut(&cmd_key) {
                            *cwd = new_cwd.clone();
                            *dirty = true;
                        }
                    }
                    insert_world_into(
                        &mut rebuilt,
                        w,
                        &mut state.overflowed,
                        &mut state.dirty_cmd_overflow,
                    );
                }
                state.groups.push(rebuilt);
                state.groups.sort();
                BlockOutcome::fallthrough()
            }
            None => {
                let arg_out = self.scan_expr(a_start, a_end, state);
                if !arg_out.falls_through {
                    return arg_out;
                }
                let Some(idx) = state.ensure_alias_group(&start_key) else {
                    return arg_out;
                };
                if state.overflowed.contains(&start_key) {
                    state.mark_dirty_cmd_overflow(&start_key, a_start);
                }
                let g = state.groups.remove(idx);
                let mut rebuilt = Group {
                    keys: g.keys,
                    worlds: CandidateSet {
                        items: BTreeSet::new(),
                        overflow: g.worlds.overflow,
                    },
                };
                for mut w in g.worlds.items {
                    if let Some((cmd_key, chain_ov, _)) =
                        resolve_cmd_in_world(&w, &start_key, &state.overflowed)
                    {
                        if chain_ov {
                            state.mark_dirty_cmd_overflow(&start_key, a_start);
                        }
                        if let Some(SingleVal::Command { cwd, dirty, .. }) = w.get_mut(&cmd_key) {
                            *cwd = None;
                            *dirty = true;
                        }
                    }
                    insert_world_into(
                        &mut rebuilt,
                        w,
                        &mut state.overflowed,
                        &mut state.dirty_cmd_overflow,
                    );
                }
                state.groups.push(rebuilt);
                state.groups.sort();
                arg_out
            }
        }
    }

    fn apply_cmd_arg_span(
        &mut self,
        cmd_var: &str,
        (a_start, a_end): (usize, usize),
        state: &mut FlowState,
    ) -> BlockOutcome {
        let Some(start_key) = state.find_key(cmd_var) else {
            return self.scan_expr(a_start, a_end, state);
        };
        match self.classify_path_expr(state, a_start, a_end, true) {
            Some((_, _, Some((src_key, after)))) => {
                if state.ensure_alias_group(&start_key).is_none() {
                    return BlockOutcome::fallthrough();
                }
                let Some(idx) = state.ensure_same_group(&start_key, &src_key) else {
                    return BlockOutcome::fallthrough();
                };
                let src_ov = state.overflowed.contains(&src_key);
                if state.overflowed.contains(&start_key) {
                    state.mark_dirty_cmd_overflow(&start_key, a_start);
                }
                let g = state.groups.remove(idx);
                let mut rebuilt = Group {
                    keys: g.keys,
                    worlds: CandidateSet {
                        items: BTreeSet::new(),
                        overflow: g.worlds.overflow,
                    },
                };
                for mut w in g.worlds.items {
                    let resolved = self.eval_var_in_world(&w, &src_key, after, a_end);
                    if let Some((cmd_key, chain_ov, _)) =
                        resolve_cmd_in_world(&w, &start_key, &state.overflowed)
                    {
                        if chain_ov {
                            state.mark_dirty_cmd_overflow(&start_key, a_start);
                        }
                        if let Some(SingleVal::Command { args, dirty, .. }) = w.get_mut(&cmd_key) {
                            if let Some(pair) = resolved {
                                args.insert(pair);
                                *dirty = true;
                            }
                            if src_ov {
                                args.overflow = true;
                                *dirty = true;
                            }
                        }
                    }
                    insert_world_into(
                        &mut rebuilt,
                        w,
                        &mut state.overflowed,
                        &mut state.dirty_cmd_overflow,
                    );
                }
                state.groups.push(rebuilt);
                state.groups.sort();
                BlockOutcome::fallthrough()
            }
            Some((const_val, _, None)) => {
                let Some(pair) = const_val else {
                    return BlockOutcome::fallthrough();
                };
                let Some(idx) = state.ensure_alias_group(&start_key) else {
                    return BlockOutcome::fallthrough();
                };
                if state.overflowed.contains(&start_key) {
                    state.mark_dirty_cmd_overflow(&start_key, a_start);
                }
                let g = state.groups.remove(idx);
                let mut rebuilt = Group {
                    keys: g.keys,
                    worlds: CandidateSet {
                        items: BTreeSet::new(),
                        overflow: g.worlds.overflow,
                    },
                };
                for mut w in g.worlds.items {
                    if let Some((cmd_key, chain_ov, _)) =
                        resolve_cmd_in_world(&w, &start_key, &state.overflowed)
                    {
                        if chain_ov {
                            state.mark_dirty_cmd_overflow(&start_key, a_start);
                        }
                        if let Some(SingleVal::Command { args, dirty, .. }) = w.get_mut(&cmd_key) {
                            args.insert(pair.clone());
                            *dirty = true;
                        }
                    }
                    insert_world_into(
                        &mut rebuilt,
                        w,
                        &mut state.overflowed,
                        &mut state.dirty_cmd_overflow,
                    );
                }
                state.groups.push(rebuilt);
                state.groups.sort();
                BlockOutcome::fallthrough()
            }
            None => self.scan_expr(a_start, a_end, state),
        }
    }

    fn exec_cmd_var(&mut self, cmd_var: &str, off: usize, state: &mut FlowState) {
        let Some(start_key) = state.find_key(cmd_var) else {
            return;
        };
        let Some(idx) = state.ensure_alias_group(&start_key) else {
            return;
        };
        let g = state.groups.remove(idx);
        let mut rebuilt = Group {
            keys: g.keys,
            worlds: CandidateSet {
                items: BTreeSet::new(),
                overflow: g.worlds.overflow,
            },
        };
        let mut any_overflow = state.overflowed.contains(&start_key);
        let mut checked_keys = BTreeSet::new();
        for mut w in g.worlds.items {
            if let Some((cmd_key, chain_ov, chain)) =
                resolve_cmd_in_world(&w, &start_key, &state.overflowed)
            {
                any_overflow |= chain_ov;
                checked_keys.extend(chain);
                if let Some(val) = w.get_mut(&cmd_key) {
                    self.check_command_val(val, off, false);
                }
            }
            insert_world_into(
                &mut rebuilt,
                w,
                &mut state.overflowed,
                &mut state.dirty_cmd_overflow,
            );
        }
        if any_overflow {
            self.record_overflow(off, "Command state");
            state.dirty_cmd_overflow.remove(&start_key);
            for key in checked_keys {
                state.dirty_cmd_overflow.remove(&key);
            }
        }
        state.groups.push(rebuilt);
        state.groups.sort();
    }

    fn handle_fs_call(
        &mut self,
        call_pos: usize,
        is_copy: bool,
        open: usize,
        close: usize,
        state: &mut FlowState,
    ) -> BlockOutcome {
        let mut out = BlockOutcome::fallthrough();
        let args = split_args(self.env.code, self.env.no_comments, open + 1, close);
        if let Some(&(s, e)) = args.first() {
            if let Some(lit) =
                single_literal(self.env.code, self.env.no_comments, self.env.literals, s, e)
            {
                let win = self.env.windows_at(call_pos);
                self.record_path(
                    call_pos,
                    &self.env.unit_dir,
                    lit,
                    ends_with_sep(lit, win),
                    win,
                );
            } else {
                let arg_out = self.check_path_arg(call_pos, &self.env.unit_dir, (s, e), state);
                if !out.absorb(arg_out) {
                    out.falls_through = false;
                    return out;
                }
            }
        }
        for (idx, &(s, e)) in args.iter().enumerate().skip(1) {
            if is_copy && idx == 1 && is_pure_path_dest(self.env, state, (s, e)) {
                continue;
            }
            let arg_out = self.scan_expr(s, e, state);
            if !out.absorb(arg_out) {
                out.falls_through = false;
                return out;
            }
        }
        out
    }

    fn eval_and_bind(
        &mut self,
        target: &str,
        is_define: bool,
        start: usize,
        end: usize,
        state: &mut FlowState,
    ) -> BlockOutcome {
        let pos = rust_source::skip_space(self.env.code, start);
        if pos >= end {
            self.set_singleton(target, is_define, SingleVal::Unknown, state);
            return BlockOutcome::fallthrough();
        }
        let oo_re = re!(r"^(?:(?:(?:::)?std::)?fs::)?OpenOptions::new\s*\(\s*\)");
        if let Some(m) = oo_re.find(&self.env.code[pos..end]) {
            let mut out = BlockOutcome::fallthrough();
            let calls = method_chain(self.env.code, pos + m.end());
            let mut opened = false;
            let mut chain_end = pos + m.end();
            for (name, a_start, a_end, off) in calls {
                if a_end >= end {
                    break;
                }
                chain_end = a_end + 1;
                let call_out = if name == "open" {
                    opened = true;
                    self.check_path_arg(off, &self.env.unit_dir, (a_start, a_end), state)
                } else {
                    self.scan_expr(a_start, a_end, state)
                };
                if !out.absorb(call_out) {
                    out.falls_through = false;
                    return out;
                }
            }
            let trailing_empty = self.env.code[chain_end..end]
                .trim_matches(|c: char| c.is_whitespace() || c == '?')
                .is_empty();
            if !trailing_empty {
                let tail_out = self.scan_expr(chain_end, end, state);
                if !out.absorb(tail_out) {
                    out.falls_through = false;
                    return out;
                }
            }
            let val = if !opened && trailing_empty {
                SingleVal::OpenOptions
            } else {
                SingleVal::Unknown
            };
            self.set_singleton(target, is_define, val, state);
            return out;
        }
        let cmd_re = re!(r"^(?:(?:(?:::)?std::)?process::)?Command::new\s*\(");
        if let Some(m) = cmd_re.find(&self.env.code[pos..end]) {
            let open = pos + m.end() - 1;
            if let Some(close) = rust_source::matching_delimiter(self.env.code, open, b'(', b')')
                && close < end
            {
                let mut out = self.scan_expr(open + 1, close, state);
                if !out.falls_through {
                    return out;
                }
                let tmp = "$cmd_tmp";
                state.push_scope();
                self.set_singleton(
                    tmp,
                    true,
                    SingleVal::new_command(pos, self.unit_vec()),
                    state,
                );
                let mut tmp_out = BlockOutcome::fallthrough();
                let calls = method_chain(self.env.code, close + 1);
                let mut ran = false;
                let mut chain_end = close + 1;
                for (name, a_start, a_end, off) in calls {
                    if a_end >= end {
                        break;
                    }
                    chain_end = a_end + 1;
                    let call_out = if name == "current_dir" {
                        self.apply_cmd_cwd_span(tmp, (a_start, a_end), state)
                    } else if name == "arg" {
                        self.apply_cmd_arg_span(tmp, (a_start, a_end), state)
                    } else if matches!(name, "status" | "output" | "spawn") {
                        self.exec_cmd_var(tmp, off, state);
                        ran = true;
                        BlockOutcome::fallthrough()
                    } else {
                        self.scan_expr(a_start, a_end, state)
                    };
                    if !tmp_out.absorb(call_out) {
                        tmp_out.falls_through = false;
                        break;
                    }
                }
                let trailing_empty = self.env.code[chain_end..end]
                    .trim_matches(|c: char| c.is_whitespace() || c == '?')
                    .is_empty();
                if tmp_out.falls_through && !trailing_empty {
                    let tail_out = self.scan_expr(chain_end, end, state);
                    if !tmp_out.absorb(tail_out) {
                        tmp_out.falls_through = false;
                    }
                }
                self.unwind_outcome(&mut tmp_out);
                let tmp_falls = out.absorb(tmp_out);
                if !tmp_falls {
                    state.drop_top_scope();
                    out.falls_through = false;
                    return out;
                }
                if !ran && trailing_empty {
                    let outer_depth = state.depth - 1;
                    let target_key = state.target_key_at(outer_depth, target, is_define);
                    if let Some(tmp_key) = state.find_key(tmp) {
                        let ov = state.overflowed.remove(&target_key);
                        let dirty_ov = state.dirty_cmd_overflow.remove(&target_key);
                        let removed = state.detach_key(&target_key);
                        if is_define {
                            self.flush_detached(removed, ov, dirty_ov);
                        }
                        if state.overflowed.remove(&tmp_key) {
                            state.overflowed.insert(target_key.clone());
                        }
                        if let Some(off) = state.dirty_cmd_overflow.remove(&tmp_key) {
                            state.dirty_cmd_overflow.insert(target_key.clone(), off);
                        }
                        if let Some(idx) = state.group_of(&tmp_key) {
                            let mut g = state.groups.remove(idx);
                            g.keys.remove(&tmp_key);
                            g.keys.insert(target_key.clone());
                            let mut rebuilt = Group {
                                keys: g.keys,
                                worlds: CandidateSet {
                                    items: BTreeSet::new(),
                                    overflow: g.worlds.overflow,
                                },
                            };
                            for mut w in g.worlds.items {
                                if let Some(val) = w.remove(&tmp_key) {
                                    w.insert(target_key.clone(), val);
                                }
                                insert_world_into(
                                    &mut rebuilt,
                                    w,
                                    &mut state.overflowed,
                                    &mut state.dirty_cmd_overflow,
                                );
                            }
                            state.groups.push(rebuilt);
                            state.groups.sort();
                        }
                    }
                    state.drop_top_scope();
                } else {
                    self.pop_scope(state);
                    self.set_singleton(target, is_define, SingleVal::Unknown, state);
                }
                return out;
            }
        }
        // Chained builder mutation or reference returning `&mut Command` / `&mut OpenOptions`,
        // e.g. `let alias = c.arg("local");` or `let alias = &mut c;`, versus ownership move
        // `let moved = c;`.
        let ref_pos = strip_ref_prefix(self.env.code, self.env.no_comments, pos, end);
        let is_ref = ref_pos != pos;
        if let Some(src) = ident_at(self.env.code, ref_pos, end)
            && (state.has_command(src) || state.has_open_options(src))
        {
            let mut out = BlockOutcome::fallthrough();
            let calls = method_chain(self.env.code, ref_pos + src.len());
            let chain_end = calls
                .iter()
                .take_while(|&&(_, _, a_end, _)| a_end < end)
                .last()
                .map_or(ref_pos + src.len(), |&(_, _, a_end, _)| a_end + 1);
            let trailing_empty = self.env.code[chain_end..end]
                .trim_matches(|c: char| c.is_whitespace() || c == '?')
                .is_empty();
            if state.has_command(src) {
                let mut pure_builder = trailing_empty;
                let mut applied_calls = false;
                for &(name, a_start, a_end, off) in &calls {
                    if a_end >= end {
                        break;
                    }
                    applied_calls = true;
                    let call_out = if name == "current_dir" {
                        self.apply_cmd_cwd_span(src, (a_start, a_end), state)
                    } else if name == "arg" {
                        self.apply_cmd_arg_span(src, (a_start, a_end), state)
                    } else if matches!(name, "status" | "output" | "spawn") {
                        self.exec_cmd_var(src, off, state);
                        pure_builder = false;
                        BlockOutcome::fallthrough()
                    } else {
                        if !is_cmd_builder_method(name) {
                            pure_builder = false;
                        }
                        self.scan_expr(a_start, a_end, state)
                    };
                    if !out.absorb(call_out) {
                        out.falls_through = false;
                        return out;
                    }
                }
                if !trailing_empty {
                    let tail_out = self.scan_expr(chain_end, end, state);
                    if !out.absorb(tail_out) {
                        out.falls_through = false;
                        return out;
                    }
                }
                if pure_builder {
                    if applied_calls || is_ref {
                        if let Some(src_key) = state.find_key(src) {
                            self.set_cmd_alias(target, is_define, src_key, state);
                        } else {
                            self.set_singleton(target, is_define, SingleVal::Unknown, state);
                        }
                    } else {
                        self.move_key_to(src, target, is_define, state);
                    }
                } else {
                    self.set_singleton(target, is_define, SingleVal::Unknown, state);
                }
                return out;
            }
            if state.has_open_options(src) {
                let mut opened = false;
                for &(name, a_start, a_end, off) in &calls {
                    if a_end >= end {
                        break;
                    }
                    let call_out = if name == "open" {
                        opened = true;
                        self.check_path_arg(off, &self.env.unit_dir, (a_start, a_end), state)
                    } else {
                        self.scan_expr(a_start, a_end, state)
                    };
                    if !out.absorb(call_out) {
                        out.falls_through = false;
                        return out;
                    }
                }
                if !trailing_empty {
                    let tail_out = self.scan_expr(chain_end, end, state);
                    if !out.absorb(tail_out) {
                        out.falls_through = false;
                        return out;
                    }
                }
                let val = if !opened && trailing_empty {
                    SingleVal::OpenOptions
                } else {
                    SingleVal::Unknown
                };
                self.set_singleton(target, is_define, val, state);
                return out;
            }
        }
        if let Some((const_val, derived, var_info)) =
            self.classify_path_expr(state, pos, end, false)
        {
            if let Some((src_key, after)) = var_info {
                let target_key = state.target_key(target, is_define);
                let src_ov = state.overflowed.contains(&src_key);
                if target_key != src_key {
                    let ov = state.overflowed.remove(&target_key);
                    let dirty_ov = state.dirty_cmd_overflow.remove(&target_key);
                    let removed = state.detach_key(&target_key);
                    if is_define {
                        self.flush_detached(removed, ov, dirty_ov);
                    }
                }
                if let Some(idx) = state.group_of(&src_key) {
                    let mut g = state.groups.remove(idx);
                    g.keys.insert(target_key.clone());
                    let mut rebuilt = Group {
                        keys: g.keys,
                        worlds: CandidateSet {
                            items: BTreeSet::new(),
                            overflow: g.worlds.overflow,
                        },
                    };
                    for mut w in g.worlds.items {
                        let resolved = self.eval_var_in_world(&w, &src_key, after, end);
                        if derived
                            && let Some((val, dir_ok)) = &resolved
                            && let Some(parts) = val.resolve(&self.env.unit_dir)
                        {
                            let raw = parts.join("/");
                            self.record_parts(pos, &parts, &raw, *dir_ok);
                        }
                        let sv = match resolved {
                            Some((v, d)) => SingleVal::Path(v, d),
                            None => SingleVal::Unknown,
                        };
                        w.insert(target_key.clone(), sv);
                        insert_world_into(
                            &mut rebuilt,
                            w,
                            &mut state.overflowed,
                            &mut state.dirty_cmd_overflow,
                        );
                    }
                    state.groups.push(rebuilt);
                    state.groups.sort();
                }
                if derived && src_ov {
                    self.record_overflow(pos, "path expression");
                }
                state.dirty_cmd_overflow.remove(&target_key);
                if src_ov {
                    state.overflowed.insert(target_key);
                } else {
                    state.overflowed.remove(&target_key);
                }
            } else {
                if derived
                    && let Some((val, dir_ok)) = &const_val
                    && let Some(parts) = val.resolve(&self.env.unit_dir)
                {
                    let raw = parts.join("/");
                    self.record_parts(pos, &parts, &raw, *dir_ok);
                }
                let sv = match const_val {
                    Some((v, d)) => SingleVal::Path(v, d),
                    None => SingleVal::Unknown,
                };
                self.set_singleton(target, is_define, sv, state);
            }
            return BlockOutcome::fallthrough();
        }
        let expr_out = self.scan_expr(pos, end, state);
        if expr_out.falls_through {
            self.set_singleton(target, is_define, SingleVal::Unknown, state);
        }
        expr_out
    }

    /// Evaluate a boolean / `let`-chain condition `env.code[start..end]` with exact `&&`,
    /// `||`, `!`, and parenthesized short-circuiting. Returns
    /// `(arm_true_state, false_fallthrough_state, cond_exits)` where `arm_true_state` ALREADY
    /// has its inner scope pushed with any `if let` bindings defined.
    fn eval_cond(
        &mut self,
        start: usize,
        end: usize,
        state: &FlowState,
    ) -> (Option<FlowState>, Option<FlowState>, BlockOutcome) {
        let mut scoped = state.clone();
        scoped.push_scope();
        let (true_state, mut false_state, mut cond_out) = self.eval_cond_inner(start, end, &scoped);
        self.unwind_outcome(&mut cond_out);
        if let Some(ref mut fs) = false_state {
            fs.drop_top_scope();
        }
        (true_state, false_state, cond_out)
    }

    fn eval_cond_inner(
        &mut self,
        start: usize,
        end: usize,
        state: &FlowState,
    ) -> (Option<FlowState>, Option<FlowState>, BlockOutcome) {
        let (s, e) = strip_outer_parens(self.env.code, self.env.no_comments, start, end);
        if s >= e {
            return (
                Some(state.clone()),
                Some(state.clone()),
                BlockOutcome::fallthrough(),
            );
        }
        let or_parts = split_top_op(self.env.code, self.env.no_comments, s, e, b"||");
        if or_parts.len() > 1 {
            let mut true_exits = Vec::new();
            let mut out = BlockOutcome::fallthrough();
            let mut cur = Some(state.clone());
            for (os, oe) in or_parts {
                let Some(c) = cur else {
                    break;
                };
                let (t, f, part_out) = self.eval_cond_inner(os, oe, &c);
                out.breaks.extend(part_out.breaks);
                out.continues.extend(part_out.continues);
                if let Some(ts) = t {
                    true_exits.push(ts);
                }
                cur = f;
            }
            let t_res = (!true_exits.is_empty()).then(|| FlowState::merge(true_exits));
            return (t_res, cur, out);
        }
        let and_parts = split_top_op(self.env.code, self.env.no_comments, s, e, b"&&");
        if and_parts.len() > 1 {
            let mut false_exits = Vec::new();
            let mut out = BlockOutcome::fallthrough();
            let mut cur = Some(state.clone());
            for (as_, ae) in and_parts {
                let Some(c) = cur else {
                    break;
                };
                let (t, f, part_out) = self.eval_cond_inner(as_, ae, &c);
                out.breaks.extend(part_out.breaks);
                out.continues.extend(part_out.continues);
                if let Some(fs) = f {
                    false_exits.push(fs);
                }
                cur = t;
            }
            let f_res = (!false_exits.is_empty()).then(|| FlowState::merge(false_exits));
            return (cur, f_res, out);
        }
        if self.env.code.as_bytes()[s] == b'!' {
            let (t, f, out) = self.eval_cond_inner(s + 1, e, state);
            return (f, t, out);
        }
        let mut next = state.clone();
        let out = if ident_at(self.env.code, s, e) == Some("let") {
            let mut cur = rust_source::skip_space(self.env.code, s + 3);
            if ident_at(self.env.code, cur, e) == Some("mut") {
                cur = rust_source::skip_space(self.env.code, cur + 3);
            }
            let mut handled = false;
            let mut let_out = BlockOutcome::fallthrough();
            if let Some(ident) = ident_at(self.env.code, cur, e) {
                let after_ident = rust_source::skip_space(self.env.code, cur + ident.len());
                let simple = self
                    .env
                    .code
                    .as_bytes()
                    .get(after_ident)
                    .is_some_and(|&b| b == b'=' || b == b':');
                if simple && let Some(eq) = find_assign_eq(self.env.code, after_ident, e) {
                    let_out = if ident == "_" {
                        self.scan_expr(eq + 1, e, &mut next)
                    } else {
                        self.eval_and_bind(ident, true, eq + 1, e, &mut next)
                    };
                    handled = true;
                }
            }
            if !handled && let Some(eq) = find_assign_eq(self.env.code, s + 3, e) {
                let_out = self.scan_expr(eq + 1, e, &mut next);
            }
            let_out
        } else {
            self.scan_expr(s, e, &mut next)
        };
        if out.falls_through {
            (Some(next.clone()), Some(next), out)
        } else {
            (None, None, out)
        }
    }

    fn scan_if_chain(
        &mut self,
        start: usize,
        end: usize,
        state: &mut FlowState,
    ) -> (usize, BlockOutcome) {
        let mut fallthrough = state.clone();
        let mut arm_states = Vec::new();
        let mut combined = BlockOutcome {
            falls_through: false,
            breaks: Vec::new(),
            continues: Vec::new(),
        };
        let mut cur = start;
        loop {
            let after_if = cur + 2;
            let Some((b'{', open)) = find_expr_end(self.env.code, after_if, end) else {
                let expr_out = self.scan_expr(after_if, end, &mut fallthrough);
                if combined.absorb(expr_out) {
                    *state = fallthrough;
                    combined.falls_through = true;
                }
                return (end, combined);
            };
            let Some(close) = rust_source::matching_delimiter(self.env.code, open, b'{', b'}')
            else {
                combined.falls_through = true;
                return (end, combined);
            };
            let close = close.min(end);
            let (arm_opt, next_false, cond_out) = self.eval_cond(after_if, open, &fallthrough);
            combined.breaks.extend(cond_out.breaks);
            combined.continues.extend(cond_out.continues);
            if let Some(mut arm) = arm_opt {
                let mut arm_out = self.scan_block(open + 1, close, &mut arm);
                self.unwind_outcome(&mut arm_out);
                combined.breaks.extend(arm_out.breaks);
                combined.continues.extend(arm_out.continues);
                if arm_out.falls_through {
                    self.pop_scope(&mut arm);
                    arm_states.push(arm);
                }
            }
            let Some(next_fall) = next_false else {
                let end_pos = skip_else_chain(self.env.code, close + 1, end);
                if !arm_states.is_empty() {
                    *state = FlowState::merge(arm_states);
                    combined.falls_through = true;
                }
                return (end_pos, combined);
            };
            fallthrough = next_fall;

            let next = rust_source::skip_space(self.env.code, close + 1);
            if next < end && ident_at(self.env.code, next, end) == Some("else") {
                let after_else = rust_source::skip_space(self.env.code, next + 4);
                if after_else < end && ident_at(self.env.code, after_else, end) == Some("if") {
                    cur = after_else;
                    continue;
                }
                if after_else < end && self.env.code.as_bytes()[after_else] == b'{' {
                    let Some(else_close) =
                        rust_source::matching_delimiter(self.env.code, after_else, b'{', b'}')
                    else {
                        if !arm_states.is_empty() {
                            *state = FlowState::merge(arm_states);
                            combined.falls_through = true;
                        }
                        return (end, combined);
                    };
                    let else_close = else_close.min(end);
                    fallthrough.push_scope();
                    let mut else_out =
                        self.scan_block(after_else + 1, else_close, &mut fallthrough);
                    self.unwind_outcome(&mut else_out);
                    combined.breaks.extend(else_out.breaks);
                    combined.continues.extend(else_out.continues);
                    if else_out.falls_through {
                        self.pop_scope(&mut fallthrough);
                        arm_states.push(fallthrough);
                    }
                    if !arm_states.is_empty() {
                        *state = FlowState::merge(arm_states);
                        combined.falls_through = true;
                    }
                    return (else_close + 1, combined);
                }
            }
            arm_states.insert(0, fallthrough);
            *state = FlowState::merge(arm_states);
            combined.falls_through = true;
            return (close + 1, combined);
        }
    }

    fn scan_match(&mut self, open: usize, close: usize, state: &mut FlowState) -> BlockOutcome {
        let bytes = self.env.code.as_bytes();
        let mut arm_states = Vec::new();
        let mut combined = BlockOutcome {
            falls_through: false,
            breaks: Vec::new(),
            continues: Vec::new(),
        };
        let mut cur = open + 1;
        while cur < close {
            cur = rust_source::skip_space(self.env.code, cur);
            if cur >= close {
                break;
            }
            if bytes[cur] == b',' {
                cur += 1;
                continue;
            }
            let mut depth = 0usize;
            let mut arrow = None;
            let mut guard_if = None;
            let mut p = cur;
            while p < close {
                match bytes[p] {
                    b'(' | b'[' | b'{' => depth += 1,
                    b')' | b']' | b'}' => depth = depth.saturating_sub(1),
                    b'=' if depth == 0 && bytes.get(p + 1) == Some(&b'>') => {
                        arrow = Some(p);
                        break;
                    }
                    b if depth == 0
                        && guard_if.is_none()
                        && b == b'i'
                        && ident_at(self.env.code, p, close) == Some("if") =>
                    {
                        guard_if = Some(p);
                        p += 2;
                        continue;
                    }
                    _ => {}
                }
                p += 1;
            }
            let Some(arrow_pos) = arrow else {
                break;
            };
            let mut arm = state.clone();
            arm.push_scope();
            let mut guard_falls = true;
            if let Some(if_pos) = guard_if {
                let mut g_out = self.scan_expr(if_pos + 2, arrow_pos, &mut arm);
                self.unwind_outcome(&mut g_out);
                guard_falls = combined.absorb(g_out);
            }
            let body_start = rust_source::skip_space(self.env.code, arrow_pos + 2);
            if body_start >= close {
                if guard_falls {
                    self.pop_scope(&mut arm);
                    arm_states.push(arm);
                }
                break;
            }
            let (body_s, body_e) = if bytes[body_start] == b'{'
                && let Some(body_close) =
                    rust_source::matching_delimiter(self.env.code, body_start, b'{', b'}')
            {
                let body_close = body_close.min(close);
                cur = body_close + 1;
                (body_start + 1, body_close)
            } else {
                let mut d = 0usize;
                let mut body_end = close;
                let mut q = body_start;
                while q < close {
                    match bytes[q] {
                        b'(' | b'[' | b'{' => d += 1,
                        b')' | b']' | b'}' => d = d.saturating_sub(1),
                        b',' if d == 0 => {
                            body_end = q;
                            break;
                        }
                        _ => {}
                    }
                    q += 1;
                }
                cur = if body_end < close {
                    body_end + 1
                } else {
                    close
                };
                (body_start, body_end)
            };
            if !guard_falls {
                continue;
            }
            let mut arm_out = self.scan_block(body_s, body_e, &mut arm);
            self.unwind_outcome(&mut arm_out);
            combined.breaks.extend(arm_out.breaks);
            combined.continues.extend(arm_out.continues);
            if arm_out.falls_through {
                self.pop_scope(&mut arm);
                arm_states.push(arm);
            }
        }
        if !arm_states.is_empty() {
            *state = FlowState::merge(arm_states);
            combined.falls_through = true;
        }
        combined
    }

    fn scan_loop_like(
        &mut self,
        kw: &str,
        label: Option<&str>,
        start: usize,
        end: usize,
        state: &mut FlowState,
    ) -> (usize, BlockOutcome) {
        let after_kw = start + kw.len();
        let Some((b'{', open)) = find_expr_end(self.env.code, after_kw, end) else {
            return (end, BlockOutcome::fallthrough());
        };
        let Some(close) = rust_source::matching_delimiter(self.env.code, open, b'{', b'}') else {
            return (end, BlockOutcome::fallthrough());
        };
        let close = close.min(end);
        let matches_loop = |t: &Option<String>| t.is_none() || t.as_deref() == label;
        let mut loop_out = BlockOutcome {
            falls_through: false,
            breaks: Vec::new(),
            continues: Vec::new(),
        };
        if kw == "for"
            && let Some(m) = re!(r"\bin\b").find(&self.env.code[after_kw..open])
        {
            let iter_out = self.scan_expr(after_kw + m.end(), open, state);
            if !loop_out.absorb(iter_out) {
                return (close + 1, loop_out);
            }
        }
        let saved_emit = self.emit;
        self.emit = false;
        let mut head = state.clone();
        for _ in 0..(MAX_PATH_CANDIDATES + 2) {
            let (body_opt, cond_out) = if kw == "while" {
                let (arm, _, out) = self.eval_cond(after_kw, open, &head);
                (arm, out)
            } else {
                let mut s = head.clone();
                s.push_scope();
                (Some(s), BlockOutcome::fallthrough())
            };
            let mut back_edges = Vec::new();
            for (c_lbl, c_state) in cond_out.continues {
                if matches_loop(&c_lbl) {
                    back_edges.push(c_state);
                }
            }
            if let Some(mut body_state) = body_opt {
                let mut out = self.scan_block(open + 1, close, &mut body_state);
                self.unwind_outcome(&mut out);
                if out.falls_through {
                    self.pop_scope(&mut body_state);
                    back_edges.push(body_state);
                }
                for (c_lbl, c_state) in out.continues {
                    if matches_loop(&c_lbl) {
                        back_edges.push(c_state);
                    }
                }
            }
            if back_edges.is_empty() {
                break;
            }
            let mut next_head = head.clone();
            for b in back_edges {
                next_head.merge_from(&b);
            }
            if next_head == head {
                break;
            }
            head = next_head;
        }
        self.emit = saved_emit;

        let (body_opt, cond_false, cond_out) = if kw == "while" {
            self.eval_cond(after_kw, open, &head)
        } else {
            let mut s = head.clone();
            s.push_scope();
            (Some(s), None, BlockOutcome::fallthrough())
        };
        let mut all_breaks = cond_out.breaks;
        let mut all_continues = cond_out.continues;
        if let Some(mut body_state) = body_opt {
            let mut out = self.scan_block(open + 1, close, &mut body_state);
            self.unwind_outcome(&mut out);
            if out.falls_through {
                self.pop_scope(&mut body_state);
            }
            all_breaks.extend(out.breaks);
            all_continues.extend(out.continues);
        }
        let mut exits = Vec::new();
        if kw == "while" {
            if let Some(f) = cond_false {
                exits.push(f);
            }
        } else if kw == "for" {
            exits.push(head);
        }
        for (b_lbl, b_state) in all_breaks {
            if matches_loop(&b_lbl) {
                exits.push(b_state);
            } else {
                loop_out.breaks.push((b_lbl, b_state));
            }
        }
        for (c_lbl, c_state) in all_continues {
            if !matches_loop(&c_lbl) {
                loop_out.continues.push((c_lbl, c_state));
            }
        }
        if !exits.is_empty() {
            *state = FlowState::merge(exits);
            loop_out.falls_through = true;
        }
        (close + 1, loop_out)
    }

    fn scan_block(&mut self, start: usize, end: usize, state: &mut FlowState) -> BlockOutcome {
        let bytes = self.env.code.as_bytes();
        let mut outcome = BlockOutcome::fallthrough();
        let mut pending_cfg = false;
        let mut pending_label: Option<String> = None;
        let mut pos = start;
        while pos < end {
            pos = rust_source::skip_space(self.env.code, pos);
            if pos >= end {
                break;
            }
            let prev_pos = pos;
            if bytes[pos] == b';' {
                pending_cfg = false;
                pending_label = None;
                pos += 1;
                continue;
            }
            if bytes[pos] == b'#' {
                let mut cur = pos + 1;
                let is_inner = bytes.get(cur) == Some(&b'!');
                if is_inner {
                    cur += 1;
                }
                cur = rust_source::skip_space(self.env.code, cur);
                if cur < end
                    && bytes[cur] == b'['
                    && let Some(close) =
                        rust_source::matching_delimiter(self.env.code, cur, b'[', b']')
                {
                    if !is_inner {
                        let attr = self.env.no_comments[cur + 1..close].trim();
                        if let Some(cap) = re!(r"^cfg\s*\(").captures(attr)
                            && let Some(inner) = rust_source::predicate_args(attr, &cap)
                            && !cfg_always_true(
                                rust_source::cfg_predicate(inner),
                                self.env.platforms,
                            )
                        {
                            pending_cfg = true;
                        }
                    }
                    pos = (close + 1).min(end);
                    continue;
                }
                pos = next_char_pos(self.env.code, pos);
                continue;
            }
            if bytes[pos] == b'\'' {
                let mut cur = pos + 1;
                while cur < end && (bytes[cur].is_ascii_alphanumeric() || bytes[cur] == b'_') {
                    cur += 1;
                }
                let name_end = cur;
                cur = rust_source::skip_space(self.env.code, cur);
                if name_end > pos + 1 && cur < end && bytes[cur] == b':' {
                    pending_label = Some(self.env.code[pos + 1..name_end].to_owned());
                    pos = cur + 1;
                    continue;
                }
            }
            if bytes[pos] == b'{' {
                if let Some(close) = rust_source::matching_delimiter(self.env.code, pos, b'{', b'}')
                {
                    let is_cfg = std::mem::take(&mut pending_cfg);
                    let label = pending_label.take();
                    let close = close.min(end);
                    let mut block_state = state.clone();
                    block_state.push_scope();
                    let mut inner = self.scan_block(pos + 1, close, &mut block_state);
                    self.unwind_outcome(&mut inner);
                    let mut exits = if is_cfg {
                        vec![state.clone()]
                    } else {
                        Vec::new()
                    };
                    if inner.falls_through {
                        self.pop_scope(&mut block_state);
                        exits.push(block_state);
                    }
                    for (b_lbl, b_state) in inner.breaks {
                        if label.is_some() && b_lbl == label {
                            exits.push(b_state);
                        } else {
                            outcome.breaks.push((b_lbl, b_state));
                        }
                    }
                    outcome.continues.extend(inner.continues);
                    if exits.is_empty() {
                        outcome.falls_through = false;
                        break;
                    }
                    *state = FlowState::merge(exits);
                    pos = close + 1;
                    continue;
                }
                pos = next_char_pos(self.env.code, pos);
                continue;
            }
            if let Some(word) = ident_at(self.env.code, pos, end) {
                let after = rust_source::skip_space(self.env.code, pos + word.len());
                match word {
                    "pub" => {
                        if after < end
                            && bytes[after] == b'('
                            && let Some(close) =
                                rust_source::matching_delimiter(self.env.code, after, b'(', b')')
                        {
                            pos = (close + 1).min(end);
                        } else {
                            pos = after;
                        }
                        continue;
                    }
                    "extern" => {
                        if ident_at(self.env.code, after, end) == Some("crate") {
                            pending_cfg = false;
                            pending_label = None;
                            let semi = find_stmt_semi(self.env.code, after, end).unwrap_or(end);
                            pos = (semi + 1).min(end);
                            continue;
                        }
                        pos = after;
                        continue;
                    }
                    "async" | "unsafe" | "default" => {
                        if after < end
                            && (bytes[after] == b'{'
                                || matches!(
                                    ident_at(self.env.code, after, end),
                                    Some("fn" | "trait" | "impl" | "extern" | "move")
                                ))
                        {
                            pos = after;
                            continue;
                        }
                    }
                    "const" => {
                        if after < end
                            && (bytes[after] == b'{'
                                || matches!(
                                    ident_at(self.env.code, after, end),
                                    Some("fn" | "unsafe" | "extern")
                                ))
                        {
                            pos = after;
                            continue;
                        }
                    }
                    "fn" | "mod" | "impl" | "trait" => {
                        if let Some((term, term_pos)) = find_item_body(self.env.code, after, end) {
                            pending_cfg = false;
                            pending_label = None;
                            if term == b'{'
                                && let Some(close) = rust_source::matching_delimiter(
                                    self.env.code,
                                    term_pos,
                                    b'{',
                                    b'}',
                                )
                            {
                                let close = close.min(end);
                                let mut fresh = FlowState::new();
                                let inner = self.scan_block(term_pos + 1, close, &mut fresh);
                                if inner.falls_through {
                                    self.pop_all(&mut fresh);
                                }
                                pos = close + 1;
                                continue;
                            }
                            pos = (term_pos + 1).min(end);
                            continue;
                        }
                    }
                    "struct" | "enum" | "union" => {
                        if let Some((term, term_pos)) = find_item_body(self.env.code, after, end) {
                            pending_cfg = false;
                            pending_label = None;
                            if term == b'{'
                                && let Some(close) = rust_source::matching_delimiter(
                                    self.env.code,
                                    term_pos,
                                    b'{',
                                    b'}',
                                )
                            {
                                pos = (close + 1).min(end);
                                continue;
                            }
                            pos = (term_pos + 1).min(end);
                            continue;
                        }
                    }
                    "use" | "type" => {
                        pending_cfg = false;
                        pending_label = None;
                        let semi = find_stmt_semi(self.env.code, after, end).unwrap_or(end);
                        pos = (semi + 1).min(end);
                        continue;
                    }
                    "macro_rules" if after < end && bytes[after] == b'!' => {
                        let name_pos = rust_source::skip_space(self.env.code, after + 1);
                        let after_name = ident_at(self.env.code, name_pos, end)
                            .map_or(name_pos, |n| name_pos + n.len());
                        let delim = rust_source::skip_space(self.env.code, after_name);
                        if delim < end && matches!(bytes[delim], b'{' | b'(' | b'[') {
                            let open_b = bytes[delim];
                            let close_b = closing_delimiter(open_b);
                            if let Some(close) = rust_source::matching_delimiter(
                                self.env.code,
                                delim,
                                open_b,
                                close_b,
                            ) {
                                pending_cfg = false;
                                pending_label = None;
                                let close = close.min(end);
                                let mut fresh = FlowState::new();
                                self.scan_expr(delim + 1, close, &mut fresh);
                                self.pop_all(&mut fresh);
                                pos = close + 1;
                                continue;
                            }
                        }
                    }
                    "return" => {
                        let is_cfg = std::mem::take(&mut pending_cfg);
                        pending_label = None;
                        let stmt_end = find_stmt_end(self.env.code, after, end);
                        if is_cfg {
                            let mut cfg_state = state.clone();
                            if after < stmt_end {
                                let expr_out = self.scan_expr(after, stmt_end, &mut cfg_state);
                                outcome.absorb(expr_out);
                            }
                            pos = if stmt_end < end && bytes[stmt_end] == b';' {
                                stmt_end + 1
                            } else {
                                stmt_end
                            };
                            continue;
                        }
                        if after < stmt_end {
                            let expr_out = self.scan_expr(after, stmt_end, state);
                            outcome.absorb(expr_out);
                        }
                        outcome.falls_through = false;
                        break;
                    }
                    "break" => {
                        let is_cfg = std::mem::take(&mut pending_cfg);
                        pending_label = None;
                        let (target_label, cur) = parse_opt_label(self.env.code, after, end);
                        let stmt_end = find_stmt_end(self.env.code, cur, end);
                        if is_cfg {
                            let mut cfg_state = state.clone();
                            let falls = if cur < stmt_end {
                                let expr_out = self.scan_expr(cur, stmt_end, &mut cfg_state);
                                outcome.absorb(expr_out)
                            } else {
                                true
                            };
                            if falls {
                                outcome.breaks.push((target_label, cfg_state));
                            }
                            pos = if stmt_end < end && bytes[stmt_end] == b';' {
                                stmt_end + 1
                            } else {
                                stmt_end
                            };
                            continue;
                        }
                        let falls = if cur < stmt_end {
                            let expr_out = self.scan_expr(cur, stmt_end, state);
                            outcome.absorb(expr_out)
                        } else {
                            true
                        };
                        if falls {
                            outcome.breaks.push((target_label, state.clone()));
                        }
                        outcome.falls_through = false;
                        break;
                    }
                    "continue" => {
                        let is_cfg = std::mem::take(&mut pending_cfg);
                        pending_label = None;
                        let (target_label, cur) = parse_opt_label(self.env.code, after, end);
                        let stmt_end = find_stmt_end(self.env.code, cur, end);
                        outcome.continues.push((target_label, state.clone()));
                        if is_cfg {
                            pos = if stmt_end < end && bytes[stmt_end] == b';' {
                                stmt_end + 1
                            } else {
                                stmt_end
                            };
                            continue;
                        }
                        outcome.falls_through = false;
                        break;
                    }
                    "panic" | "unreachable" | "todo" | "unimplemented"
                        if after < end && bytes[after] == b'!' =>
                    {
                        let is_cfg = std::mem::take(&mut pending_cfg);
                        pending_label = None;
                        let stmt_end = find_stmt_end(self.env.code, pos, end);
                        if is_cfg {
                            let mut cfg_state = state.clone();
                            let expr_out = self.scan_expr(pos, stmt_end, &mut cfg_state);
                            outcome.absorb(expr_out);
                            pos = if stmt_end < end && bytes[stmt_end] == b';' {
                                stmt_end + 1
                            } else {
                                stmt_end
                            };
                            continue;
                        }
                        let expr_out = self.scan_expr(pos, stmt_end, state);
                        outcome.absorb(expr_out);
                        outcome.falls_through = false;
                        break;
                    }
                    "let" => {
                        let is_cfg = std::mem::take(&mut pending_cfg);
                        pending_label = None;
                        let semi = find_stmt_semi(self.env.code, after, end).unwrap_or(end);
                        let mut cur = after;
                        if ident_at(self.env.code, cur, semi) == Some("mut") {
                            cur = rust_source::skip_space(self.env.code, cur + 3);
                        }
                        let mut cfg_state = is_cfg.then(|| state.clone());
                        let dst = cfg_state.as_mut().unwrap_or(state);
                        let mut bound = false;
                        let mut expr_out = BlockOutcome::fallthrough();
                        let mut let_else_block = None;
                        if let Some(ident) = ident_at(self.env.code, cur, semi) {
                            let after_ident =
                                rust_source::skip_space(self.env.code, cur + ident.len());
                            let simple = after_ident >= semi
                                || matches!(bytes[after_ident], b';' | b':' | b'=');
                            if simple {
                                if let Some(eq) = find_assign_eq(self.env.code, after_ident, semi) {
                                    let le = find_let_else(self.env.code, eq + 1, semi);
                                    let rhs_end = le.map_or(semi, |(ep, _, _)| ep);
                                    let_else_block = le.map(|(_, eo, ec)| (eo, ec));
                                    expr_out = if ident == "_" {
                                        self.scan_expr(eq + 1, rhs_end, dst)
                                    } else {
                                        self.eval_and_bind(ident, true, eq + 1, rhs_end, dst)
                                    };
                                } else if ident != "_" {
                                    self.set_singleton(ident, true, SingleVal::Uninit, dst);
                                }
                                bound = true;
                            }
                        }
                        if !bound && let Some(eq) = find_assign_eq(self.env.code, after, semi) {
                            let le = find_let_else(self.env.code, eq + 1, semi);
                            let rhs_end = le.map_or(semi, |(ep, _, _)| ep);
                            let_else_block = le.map(|(_, eo, ec)| (eo, ec));
                            expr_out = self.scan_expr(eq + 1, rhs_end, dst);
                        }
                        let falls = outcome.absorb(expr_out);
                        if falls && let Some((e_open, e_close)) = let_else_block {
                            let mut else_state = dst.clone();
                            else_state.push_scope();
                            let mut else_out =
                                self.scan_block(e_open + 1, e_close, &mut else_state);
                            self.unwind_outcome(&mut else_out);
                            if outcome.absorb(else_out) {
                                self.pop_scope(&mut else_state);
                                dst.merge_from(&else_state);
                            }
                        }
                        if let Some(cs) = cfg_state {
                            if falls {
                                state.merge_from(&cs);
                            }
                        } else if !falls {
                            outcome.falls_through = false;
                            break;
                        }
                        pos = (semi + 1).min(end);
                        continue;
                    }
                    "if" => {
                        let is_cfg = std::mem::take(&mut pending_cfg);
                        pending_label = None;
                        let mut target_state = if is_cfg {
                            state.clone()
                        } else {
                            std::mem::replace(state, FlowState::new())
                        };
                        let (next_pos, if_out) = self.scan_if_chain(pos, end, &mut target_state);
                        outcome.breaks.extend(if_out.breaks);
                        outcome.continues.extend(if_out.continues);
                        if is_cfg {
                            if if_out.falls_through {
                                state.merge_from(&target_state);
                            }
                        } else if !if_out.falls_through {
                            outcome.falls_through = false;
                            break;
                        } else {
                            *state = target_state;
                        }
                        pos = next_pos;
                        continue;
                    }
                    "while" | "for" | "loop" => {
                        let is_cfg = std::mem::take(&mut pending_cfg);
                        let label = pending_label.take();
                        let mut target_state = if is_cfg {
                            state.clone()
                        } else {
                            std::mem::replace(state, FlowState::new())
                        };
                        let (next_pos, loop_out) = self.scan_loop_like(
                            word,
                            label.as_deref(),
                            pos,
                            end,
                            &mut target_state,
                        );
                        outcome.breaks.extend(loop_out.breaks);
                        outcome.continues.extend(loop_out.continues);
                        if is_cfg {
                            if loop_out.falls_through {
                                state.merge_from(&target_state);
                            }
                        } else if !loop_out.falls_through {
                            outcome.falls_through = false;
                            break;
                        } else {
                            *state = target_state;
                        }
                        pos = next_pos;
                        continue;
                    }
                    "match" => {
                        if let Some((b'{', open)) = find_expr_end(self.env.code, after, end)
                            && let Some(close) =
                                rust_source::matching_delimiter(self.env.code, open, b'{', b'}')
                        {
                            let is_cfg = std::mem::take(&mut pending_cfg);
                            pending_label = None;
                            let close = close.min(end);
                            let mut target_state = if is_cfg {
                                state.clone()
                            } else {
                                std::mem::replace(state, FlowState::new())
                            };
                            let scr_out = self.scan_expr(after, open, &mut target_state);
                            let falls = if outcome.absorb(scr_out) {
                                let m_out = self.scan_match(open, close, &mut target_state);
                                outcome.absorb(m_out)
                            } else {
                                false
                            };
                            if is_cfg {
                                if falls {
                                    state.merge_from(&target_state);
                                }
                            } else if !falls {
                                outcome.falls_through = false;
                                break;
                            } else {
                                *state = target_state;
                            }
                            pos = close + 1;
                            continue;
                        }
                    }
                    _ => {
                        if after < end
                            && bytes[after] == b'='
                            && !matches!(bytes.get(after + 1), Some(b'=' | b'>'))
                        {
                            let is_cfg = std::mem::take(&mut pending_cfg);
                            pending_label = None;
                            let stmt_end =
                                find_stmt_semi(self.env.code, after + 1, end).unwrap_or(end);
                            if is_cfg {
                                let mut cfg_state = state.clone();
                                let expr_out = self.eval_and_bind(
                                    word,
                                    false,
                                    after + 1,
                                    stmt_end,
                                    &mut cfg_state,
                                );
                                if outcome.absorb(expr_out) {
                                    state.merge_from(&cfg_state);
                                }
                            } else {
                                let expr_out =
                                    self.eval_and_bind(word, false, after + 1, stmt_end, state);
                                if !outcome.absorb(expr_out) {
                                    outcome.falls_through = false;
                                    break;
                                }
                            }
                            pos = (stmt_end + 1).min(end);
                            continue;
                        }
                    }
                }
            }
            let is_cfg = std::mem::take(&mut pending_cfg);
            pending_label = None;
            let stmt_end = find_stmt_end(self.env.code, pos, end);
            if is_cfg {
                let mut cfg_state = state.clone();
                let expr_out = self.scan_expr(pos, stmt_end, &mut cfg_state);
                if outcome.absorb(expr_out) {
                    state.merge_from(&cfg_state);
                }
            } else {
                let expr_out = self.scan_expr(pos, stmt_end, state);
                if !outcome.absorb(expr_out) {
                    outcome.falls_through = false;
                    break;
                }
            }
            pos = if stmt_end < end && bytes[stmt_end] == b';' {
                stmt_end + 1
            } else {
                stmt_end
            };
            if pos <= prev_pos {
                pos = next_char_pos(self.env.code, prev_pos);
            }
        }
        outcome
    }

    fn scan_closure_body(
        &mut self,
        body_start: usize,
        is_braced: bool,
        end: usize,
        state: &mut FlowState,
    ) -> usize {
        if is_braced
            && let Some(close) =
                rust_source::matching_delimiter(self.env.code, body_start, b'{', b'}')
        {
            let close = close.min(end);
            let mut body_state = state.clone();
            body_state.push_scope();
            let inner = self.scan_block(body_start + 1, close, &mut body_state);
            if inner.falls_through {
                self.pop_scope(&mut body_state);
                state.merge_from(&body_state);
            }
            return close + 1;
        }
        let mut body_state = state.clone();
        body_state.push_scope();
        let body_out = self.scan_expr(body_start, end, &mut body_state);
        if body_out.falls_through {
            self.pop_scope(&mut body_state);
            state.merge_from(&body_state);
        }
        end
    }

    fn scan_short_circuit(
        &mut self,
        parts: &[(usize, usize)],
        state: &mut FlowState,
    ) -> BlockOutcome {
        let mut cur = state.clone();
        let mut out = self.scan_expr(parts[0].0, parts[0].1, &mut cur);
        if !out.falls_through {
            return out;
        }
        let mut exits = vec![cur.clone()];
        for &(ps, pe) in &parts[1..] {
            let part_out = self.scan_expr(ps, pe, &mut cur);
            if !out.absorb(part_out) {
                break;
            }
            exits.push(cur.clone());
        }
        *state = FlowState::merge(exits);
        out.falls_through = true;
        out
    }

    fn scan_expr(&mut self, start: usize, end: usize, state: &mut FlowState) -> BlockOutcome {
        let (start, end) = strip_outer_parens(self.env.code, self.env.no_comments, start, end);
        if start >= end {
            return BlockOutcome::fallthrough();
        }
        if let Some((body_start, is_braced)) = parse_closure_at(self.env.code, start, end) {
            let next_pos = self.scan_closure_body(body_start, is_braced, end, state);
            if next_pos < end {
                return self.scan_expr(next_pos, end, state);
            }
            return BlockOutcome::fallthrough();
        }
        let or_parts = split_top_op(self.env.code, self.env.no_comments, start, end, b"||");
        if or_parts.len() > 1 {
            return self.scan_short_circuit(&or_parts, state);
        }
        let and_parts = split_top_op(self.env.code, self.env.no_comments, start, end, b"&&");
        if and_parts.len() > 1 {
            return self.scan_short_circuit(&and_parts, state);
        }
        let bytes = self.env.code.as_bytes();
        let oo_re = re!(r"^(?:(?:std::)?fs::)?OpenOptions::new\s*\(\s*\)");
        let cmd_re = re!(r"^(?:(?:std::)?process::)?Command::new\s*\(");
        let qual_fs_re = re!(
            "^(?:(?:std::)?fs::(?:File::open|(read|read_to_string|read_dir\
             |canonicalize|metadata|symlink_metadata|copy))|File::open)\\s*\\("
        );
        let mut expr_out = BlockOutcome::fallthrough();
        let mut pending_label: Option<String> = None;
        let mut pos = start;
        while pos < end {
            pos = rust_source::skip_space(self.env.code, pos);
            if pos >= end {
                break;
            }
            let prev_pos = pos;
            if bytes[pos] == b'\'' {
                let mut cur = pos + 1;
                while cur < end && (bytes[cur].is_ascii_alphanumeric() || bytes[cur] == b'_') {
                    cur += 1;
                }
                let name_end = cur;
                cur = rust_source::skip_space(self.env.code, cur);
                if name_end > pos + 1 && cur < end && bytes[cur] == b':' {
                    pending_label = Some(self.env.code[pos + 1..name_end].to_owned());
                    pos = cur + 1;
                    continue;
                }
            }
            if !can_end_expr(self.env.no_comments, start, pos)
                && let Some((body_start, is_braced)) = parse_closure_at(self.env.code, pos, end)
            {
                pending_label = None;
                pos = self.scan_closure_body(body_start, is_braced, end, state);
                continue;
            }
            if bytes[pos] == b'{' {
                let label = pending_label.take();
                if let Some(close) = rust_source::matching_delimiter(self.env.code, pos, b'{', b'}')
                {
                    let close = close.min(end);
                    let mut block_state = state.clone();
                    block_state.push_scope();
                    let mut inner = self.scan_block(pos + 1, close, &mut block_state);
                    self.unwind_outcome(&mut inner);
                    let mut exits = Vec::new();
                    if inner.falls_through {
                        self.pop_scope(&mut block_state);
                        exits.push(block_state);
                    }
                    for (b_lbl, b_state) in inner.breaks {
                        if label.is_some() && b_lbl == label {
                            exits.push(b_state);
                        } else {
                            expr_out.breaks.push((b_lbl, b_state));
                        }
                    }
                    expr_out.continues.extend(inner.continues);
                    if exits.is_empty() {
                        expr_out.falls_through = false;
                        break;
                    }
                    *state = FlowState::merge(exits);
                    pos = close + 1;
                    continue;
                }
                pos = next_char_pos(self.env.code, pos);
                continue;
            }
            if matches!(bytes[pos], b'(' | b'[') {
                pending_label = None;
                let open_b = bytes[pos];
                let close_b = closing_delimiter(open_b);
                if let Some(close) =
                    rust_source::matching_delimiter(self.env.code, pos, open_b, close_b)
                {
                    let close = close.min(end);
                    let mut diverged = false;
                    for (a_s, a_e) in
                        split_args(self.env.code, self.env.no_comments, pos + 1, close)
                    {
                        let arg_out = self.scan_expr(a_s, a_e, state);
                        if !expr_out.absorb(arg_out) {
                            diverged = true;
                            break;
                        }
                    }
                    if diverged {
                        expr_out.falls_through = false;
                        break;
                    }
                    pos = close + 1;
                    continue;
                }
                pos = next_char_pos(self.env.code, pos);
                continue;
            }
            let expr_label = pending_label.take();
            if !preceded_by_dot(self.env.code, pos) {
                let slice = &self.env.code[pos..end];
                if let Some(m) = oo_re.find(slice) {
                    let calls = method_chain(self.env.code, pos + m.end());
                    let mut chain_end = pos + m.end();
                    let mut diverged = false;
                    for (name, a_start, a_end, off) in calls {
                        if a_end >= end {
                            break;
                        }
                        chain_end = a_end + 1;
                        let call_out = if name == "open" {
                            self.check_path_arg(off, &self.env.unit_dir, (a_start, a_end), state)
                        } else {
                            self.scan_expr(a_start, a_end, state)
                        };
                        if !expr_out.absorb(call_out) {
                            diverged = true;
                            break;
                        }
                    }
                    if diverged {
                        expr_out.falls_through = false;
                        break;
                    }
                    pos = chain_end;
                    continue;
                }
                if let Some(m) = cmd_re.find(slice) {
                    let open = pos + m.end() - 1;
                    if let Some(close) =
                        rust_source::matching_delimiter(self.env.code, open, b'(', b')')
                        && close < end
                    {
                        let new_out = self.scan_expr(open + 1, close, state);
                        if !expr_out.absorb(new_out) {
                            expr_out.falls_through = false;
                            break;
                        }
                        let tmp = "$cmd_tmp";
                        state.push_scope();
                        self.set_singleton(
                            tmp,
                            true,
                            SingleVal::new_command(pos, self.unit_vec()),
                            state,
                        );
                        let mut tmp_out = BlockOutcome::fallthrough();
                        let calls = method_chain(self.env.code, close + 1);
                        let mut chain_end = close + 1;
                        for (name, a_start, a_end, off) in calls {
                            if a_end >= end {
                                break;
                            }
                            chain_end = a_end + 1;
                            let call_out = if name == "current_dir" {
                                self.apply_cmd_cwd_span(tmp, (a_start, a_end), state)
                            } else if name == "arg" {
                                self.apply_cmd_arg_span(tmp, (a_start, a_end), state)
                            } else if matches!(name, "status" | "output" | "spawn") {
                                self.exec_cmd_var(tmp, off, state);
                                BlockOutcome::fallthrough()
                            } else {
                                self.scan_expr(a_start, a_end, state)
                            };
                            if !tmp_out.absorb(call_out) {
                                tmp_out.falls_through = false;
                                break;
                            }
                        }
                        self.unwind_outcome(&mut tmp_out);
                        if !expr_out.absorb(tmp_out) {
                            state.drop_top_scope();
                            expr_out.falls_through = false;
                            break;
                        }
                        self.pop_scope(state);
                        pos = chain_end;
                        continue;
                    }
                }
                if let Some(cap) = qual_fs_re.captures(slice)
                    && let Some(whole) = cap.get(0)
                {
                    let open = pos + whole.end() - 1;
                    if let Some(close) =
                        rust_source::matching_delimiter(self.env.code, open, b'(', b')')
                        && close < end
                    {
                        let is_copy = cap.get(1).is_some_and(|m| m.as_str() == "copy");
                        let fs_out = self.handle_fs_call(pos, is_copy, open, close, state);
                        if !expr_out.absorb(fs_out) {
                            expr_out.falls_through = false;
                            break;
                        }
                        pos = close + 1;
                        continue;
                    }
                }
                if let Some((after, val, dir_ok)) = parse_path_root(self.env, pos)
                    && after <= end
                {
                    let (chain_end, resolved) = walk_join_chain(self.env, after, val, dir_ok);
                    if let Some((final_val, final_dir_ok)) = resolved
                        && let Some(parts) = final_val.resolve(&self.env.unit_dir)
                    {
                        let raw = parts.join("/");
                        self.record_parts(pos, &parts, &raw, final_dir_ok);
                    }
                    pos = chain_end.min(end);
                    continue;
                }
            }
            if let Some(word) = ident_at(self.env.code, pos, end) {
                let word_end = pos + word.len();
                if !preceded_by_dot_or_colon(self.env.code, pos) {
                    let next = rust_source::skip_space(self.env.code, word_end);
                    match word {
                        "if" => {
                            let (next_pos, if_out) = self.scan_if_chain(pos, end, state);
                            if !expr_out.absorb(if_out) {
                                expr_out.falls_through = false;
                                break;
                            }
                            pos = next_pos;
                            continue;
                        }
                        "while" | "for" | "loop" => {
                            let (next_pos, loop_out) =
                                self.scan_loop_like(word, expr_label.as_deref(), pos, end, state);
                            if !expr_out.absorb(loop_out) {
                                expr_out.falls_through = false;
                                break;
                            }
                            pos = next_pos;
                            continue;
                        }
                        "match" => {
                            if let Some((b'{', open)) = find_expr_end(self.env.code, word_end, end)
                                && let Some(close) =
                                    rust_source::matching_delimiter(self.env.code, open, b'{', b'}')
                            {
                                let close = close.min(end);
                                let scr_out = self.scan_expr(word_end, open, state);
                                if !expr_out.absorb(scr_out) {
                                    expr_out.falls_through = false;
                                    break;
                                }
                                let m_out = self.scan_match(open, close, state);
                                if !expr_out.absorb(m_out) {
                                    expr_out.falls_through = false;
                                    break;
                                }
                                pos = close + 1;
                                continue;
                            }
                        }
                        "return" => {
                            let val_end = find_stmt_end(self.env.code, next, end);
                            if next < val_end {
                                let val_out = self.scan_expr(next, val_end, state);
                                expr_out.absorb(val_out);
                            }
                            expr_out.falls_through = false;
                            break;
                        }
                        "break" => {
                            let (target_label, cur) = parse_opt_label(self.env.code, next, end);
                            let val_end = find_stmt_end(self.env.code, cur, end);
                            let falls = if cur < val_end {
                                let val_out = self.scan_expr(cur, val_end, state);
                                expr_out.absorb(val_out)
                            } else {
                                true
                            };
                            if falls {
                                expr_out.breaks.push((target_label, state.clone()));
                            }
                            expr_out.falls_through = false;
                            break;
                        }
                        "continue" => {
                            let (target_label, _) = parse_opt_label(self.env.code, next, end);
                            expr_out.continues.push((target_label, state.clone()));
                            expr_out.falls_through = false;
                            break;
                        }
                        _ => {}
                    }
                    if next < end
                        && bytes[next] == b'('
                        && !self.imported_fs.is_empty()
                        && let Some(orig) = lookup_imported_fs(
                            self.env.code,
                            self.imported_fs,
                            self.mods,
                            word,
                            pos,
                        )
                        && let Some(close) =
                            rust_source::matching_delimiter(self.env.code, next, b'(', b')')
                        && close < end
                    {
                        let fs_out = self.handle_fs_call(pos, orig == "copy", next, close, state);
                        if !expr_out.absorb(fs_out) {
                            expr_out.falls_through = false;
                            break;
                        }
                        pos = close + 1;
                        continue;
                    }
                    if state.has_var(word) {
                        if state.has_open_options(word) {
                            let calls = method_chain(self.env.code, word_end);
                            let mut chain_end = word_end;
                            let mut diverged = false;
                            for (name, a_start, a_end, off) in calls {
                                if a_end >= end {
                                    break;
                                }
                                chain_end = a_end + 1;
                                let call_out = if name == "open" {
                                    self.check_path_arg(
                                        off,
                                        &self.env.unit_dir,
                                        (a_start, a_end),
                                        state,
                                    )
                                } else {
                                    self.scan_expr(a_start, a_end, state)
                                };
                                if !expr_out.absorb(call_out) {
                                    diverged = true;
                                    break;
                                }
                            }
                            if diverged {
                                expr_out.falls_through = false;
                                break;
                            }
                            pos = chain_end;
                            continue;
                        }
                        if state.has_command(word) {
                            let calls = method_chain(self.env.code, word_end);
                            let mut chain_end = word_end;
                            let mut diverged = false;
                            for (name, a_start, a_end, off) in calls {
                                if a_end >= end {
                                    break;
                                }
                                chain_end = a_end + 1;
                                let call_out = if name == "current_dir" {
                                    self.apply_cmd_cwd_span(word, (a_start, a_end), state)
                                } else if name == "arg" {
                                    self.apply_cmd_arg_span(word, (a_start, a_end), state)
                                } else if matches!(name, "status" | "output" | "spawn") {
                                    self.exec_cmd_var(word, off, state);
                                    BlockOutcome::fallthrough()
                                } else {
                                    self.scan_expr(a_start, a_end, state)
                                };
                                if !expr_out.absorb(call_out) {
                                    diverged = true;
                                    break;
                                }
                            }
                            if diverged {
                                expr_out.falls_through = false;
                                break;
                            }
                            pos = chain_end;
                            continue;
                        }
                        if state.has_path_like(word) {
                            let calls = method_chain(self.env.code, word_end);
                            let has_join = calls.iter().any(|&(name, _, a_end, _)| {
                                a_end < end && matches!(name, "join" | "canonicalize")
                            });
                            if has_join {
                                let mut chain_end = word_end;
                                if let Some(key) = state.find_key(word) {
                                    if let Some(idx) = state.group_of(&key) {
                                        for w in &state.groups[idx].worlds.items {
                                            if let Some(SingleVal::Path(val, dir_ok)) = w.get(&key)
                                            {
                                                let (ce, resolved) = walk_join_chain(
                                                    self.env,
                                                    word_end,
                                                    val.clone(),
                                                    *dir_ok,
                                                );
                                                chain_end = chain_end.max(ce.min(end));
                                                if let Some((final_val, final_dir_ok)) = resolved
                                                    && let Some(parts) =
                                                        final_val.resolve(&self.env.unit_dir)
                                                {
                                                    let raw = parts.join("/");
                                                    self.record_parts(
                                                        pos,
                                                        &parts,
                                                        &raw,
                                                        final_dir_ok,
                                                    );
                                                }
                                            }
                                        }
                                    }
                                    if state.overflowed.contains(&key) {
                                        self.record_overflow(pos, "path expression");
                                    }
                                }
                                // Only advance over literal `.join(...)`/`.canonicalize()`
                                // segments consumed by `walk_join_chain`, so any following
                                // `.join(nested_expr)` still has its argument scanned.
                                pos = chain_end;
                                continue;
                            }
                        }
                    }
                }
                pos = word_end;
                continue;
            }
            pos = next_char_pos(self.env.code, pos);
            if pos <= prev_pos {
                pos = next_char_pos(self.env.code, prev_pos);
            }
        }
        expr_out
    }
}

/// Cross-unit file references found in one Rust source file.
fn rust_unit_reads(
    path: &str,
    own_unit: &str,
    rel: &str,
    text: &str,
    units: &BTreeSet<&str>,
    platforms: &[(Platform, Arch)],
) -> Vec<UnitReadHit> {
    let windows = platforms.iter().any(|&(os, _)| os == Platform::Windows);
    let (no_comments, code) = rust_source::strip_comments(text);
    let literals: BTreeMap<_, _> = rust_source::string_literals(text).into_iter().collect();
    let unix_only = if windows {
        unix_only_spans(&code, &no_comments)
    } else {
        Vec::new()
    };
    let env = ScanEnv {
        code: &code,
        no_comments: &no_comments,
        literals: &literals,
        unit_dir: ["units", own_unit],
        platforms,
        windows,
        unix_only,
    };
    let file_dir: Vec<&str> = match path.rsplit_once('/') {
        Some((dir, _)) => dir.split('/').collect(),
        None => Vec::new(),
    };
    let mut hits = ReadHits {
        text,
        own_unit,
        units,
        hits: Vec::new(),
    };

    // 1. `include_str!`, `include_bytes!`, `include!`
    let include_re = re!(r"\b(?:include_str|include_bytes|include)\s*!\s*[\(\[\{]");
    for m in include_re.find_iter(&code) {
        let open = m.end() - 1;
        let open_b = code.as_bytes()[open];
        let close_b = closing_delimiter(open_b);
        let Some(close) = rust_source::matching_delimiter(&code, open, open_b, close_b) else {
            continue;
        };
        let win = env.windows_at(m.start());
        let Some((from_manifest, raw)) = include_path_arg(&env, open + 1, close, win) else {
            continue;
        };
        if from_manifest {
            let trimmed = if win {
                raw.trim_start_matches(['/', '\\'])
            } else {
                raw.trim_start_matches('/')
            };
            let dir_ok = ends_with_sep(trimmed, win);
            hits.path(m.start(), &env.unit_dir, trimmed, dir_ok, false, win);
        } else {
            let dir_ok = ends_with_sep(&raw, win);
            hits.path(m.start(), &file_dir, &raw, dir_ok, false, win);
        }
    }

    // 2. `#[path = "..."]` and `#[cfg_attr(..., path = "...")]` (honoring inline `mod` dirs
    //    and non-`mod.rs` submodule stems)
    let attrs = path_attributes(&code, &no_comments, &literals);
    let mods = inline_mod_spans(&code, &attrs);
    let stem = submodule_stem(rel);
    for (attr_start, _, path_off, lit) in attrs {
        let win = env.windows_at(path_off);
        let mut base: Vec<String> = file_dir.iter().map(|&s| s.to_owned()).collect();
        let mut ok = true;
        let mut pushed_stem = false;
        for &(m_open, m_close, ref seg) in &mods {
            if m_open < attr_start && attr_start < m_close {
                if !pushed_stem {
                    if let Some(stem) = stem {
                        base.push(stem.to_owned());
                    }
                    pushed_stem = true;
                }
                let base_refs: Vec<&str> = base.iter().map(String::as_str).collect();
                let Some(next) = resolve_repo_path(&base_refs, seg, win) else {
                    ok = false;
                    break;
                };
                base = next;
            }
        }
        if ok {
            let base_refs: Vec<&str> = base.iter().map(String::as_str).collect();
            hits.path(path_off, &base_refs, &lit, false, false, win);
        }
    }

    // 3. Build-time and test-time path expressions anchored at the unit directory.
    let imported_fs = imported_fs_fns(&code);
    let mut scanner = FlowScanner {
        env: &env,
        mods: &mods,
        imported_fs: &imported_fs,
        is_build_rs: rel == "build.rs",
        emit: true,
        hits: &mut hits,
    };
    let mut state = FlowState::new();
    let out = scanner.scan_block(0, code.len(), &mut state);
    if out.falls_through {
        scanner.pop_all(&mut state);
    }

    hits.hits
}

fn unit_read_message(other: &str, raw: &str) -> String {
    format!(
        "reads unit `{other}` ({raw}); declare it in `{UNIT_READS}` \
         and update `units/lander/src/past.rs`"
    )
}

/// A file of a unit or library that must be there and of the right form.
fn form(
    out: &mut Report,
    head: &dyn Source,
    root: &str,
    name: &str,
    file: &str,
    rule: &'static str,
    read: impl Fn(&str) -> Result<Recipe, crate::recipe::RecipeError>,
) -> Result<Option<Recipe>> {
    let path = format!("{root}/{file}");
    let Some(text) = head.read(&path)? else {
        out.push(Finding::new(rule, path, format!("{file} is missing")));
        return Ok(None);
    };
    match read(&text) {
        Err(error) => {
            out.push(Finding::new(rule, path, error.to_string()));
            Ok(None)
        }
        Ok(recipe) => {
            if recipe.unit.as_deref().is_some_and(|u| u != name) {
                out.push(Finding::new(
                    rule,
                    path,
                    format!("`unit` is not its directory's, {name:?}"),
                ));
            }
            Ok(Some(recipe))
        }
    }
}

/// Record a `recipe` finding for any required platform neither built nor recorded in `left_out`,
/// returning the list of missing platform names.
fn check_missing_platforms<'a>(
    recipe: &Recipe,
    root: &str,
    required: &BTreeMap<&'a str, (Platform, Arch)>,
    tracked: &BTreeSet<&str>,
    out: &mut Report,
) -> Vec<&'a str> {
    let missing: Vec<&'a str> = required
        .iter()
        .filter(|&(_, &(os, arch))| {
            !platform_left_out(recipe, os, arch)
                && !builds_platform(recipe, root, os, arch, tracked)
        })
        .map(|(&name, _)| name)
        .collect();
    if !missing.is_empty() {
        out.push(Finding::new(
            "recipe",
            format!("{root}/recipe.toml"),
            format!(
                "no step builds on {} and none is recorded in `left_out`",
                missing.join(", ")
            ),
        ));
    }
    missing
}

/// Check integration-test lint requirements for a unit or library package with the
/// `integration` feature in `Cargo.toml`.
fn check_integration_lint(
    head: &dyn Source,
    root: &str,
    platforms: &[String],
    recipe: &Recipe,
    missing: &[&str],
    out: &mut Report,
) -> Result<()> {
    if !head
        .read(&format!("{root}/Cargo.toml"))?
        .is_some_and(|manifest| has_integration(&manifest))
    {
        return Ok(());
    }
    let (manifest_rule, manifest_file) = if root.starts_with("libs/") {
        ("lib-toml", "lib.toml")
    } else {
        ("unit-toml", "unit.toml")
    };
    if platforms.is_empty() {
        out.push(Finding::new(
            manifest_rule,
            format!("{root}/{manifest_file}"),
            "`platforms` is empty: no build lints the integration tests",
        ));
    }
    let path = format!("{root}/integration.toml");
    let Some(integration) = head
        .read(&path)?
        .and_then(|s| Recipe::parse_integration(&s).ok())
    else {
        out.push(Finding::new(
            "recipe",
            path,
            "missing or invalid integration recipe",
        ));
        return Ok(());
    };
    let without: Vec<&str> = platforms
        .iter()
        .map(String::as_str)
        .filter(|p| {
            !missing.contains(p)
                && platform(p).is_some_and(|(os, arch)| {
                    has_pr_step(recipe, os, arch) && !lints_every_feature(&integration, (os, arch))
                })
        })
        .collect();
    if !without.is_empty() {
        out.push(Finding::new(
            "recipe",
            path,
            format!(
                "no step lints the integration tests and fails with the lint on {}: \
                 run `{LINT}` in a step of its own, with no `env` in the step or the recipe",
                without.join(", ")
            ),
        ));
    }
    Ok(())
}

pub fn check(input: &Input) -> Result<Report> {
    let head = input.head.as_ref();
    let paths = head.paths()?;
    let mut out = Report::new("units");
    crate::versions::check(input, &mut out)?;
    crate::tiers::check(head, &paths, &mut out)?;
    crate::settings::check(head, &paths, &mut out)?;
    crate::reads::check(head, &paths, &mut out)?;
    crate::release_workflow::check(head, &paths, &mut out)?;
    out.extend(crate::scripts::check(head, &paths)?);
    let tracked: BTreeSet<&str> = paths.iter().map(String::as_str).collect();
    let units: BTreeSet<&str> = paths
        .iter()
        .filter_map(|p| p.strip_prefix("units/")?.split_once('/').map(|(u, _)| u))
        .collect();
    let libs = crate::libs::names(&paths);
    // Every contract by id, and the ids that every unit shares (`contracts/common/`).
    let mut ids = BTreeSet::new();
    let mut common = BTreeSet::new();
    for (dir, id) in paths.iter().filter_map(|p| contract_id(p)) {
        ids.insert(id);
        if dir == "common" {
            common.insert(id);
        }
    }
    let mut schemas = Schemas::built();
    let parsed_libs = crate::libs::check(head, &tracked, &units, &libs, &mut schemas, &mut out)?;
    let mut parsed: BTreeMap<&str, UnitToml> = BTreeMap::new();
    for &unit in &units {
        let path = format!("units/{unit}/unit.toml");
        let text = if tracked.contains(path.as_str()) {
            head.read(&path)?
        } else {
            None
        };
        match text {
            None => out.push(Finding::new("unit-toml", path, "unit.toml is missing")),
            Some(text) => match unit_toml(&mut schemas, unit, &text) {
                Ok(toml) => {
                    parsed.insert(unit, toml);
                }
                Err(message) => out.push(Finding::new("unit-toml", path, message)),
            },
        }
    }
    // A unit.toml that cannot be read may provide what another consumes: not judged then.
    let judge_provided = parsed.len() == units.len();
    let provided: BTreeSet<&str> = parsed
        .values()
        .flat_map(|u| u.provides.iter().map(String::as_str))
        .collect();
    for (unit, toml) in &parsed {
        let path = format!("units/{unit}/unit.toml");
        for (verb, list) in [("provides", &toml.provides), ("consumes", &toml.consumes)] {
            for id in list {
                if !ids.contains(id.as_str()) {
                    out.push(Finding::new(
                        "unknown-contract",
                        &path,
                        format!("{verb} {id}, which no contract has"),
                    ));
                }
            }
        }
        for id in &toml.consumes {
            if judge_provided
                && ids.contains(id.as_str())
                && !common.contains(id.as_str())
                && !provided.contains(id.as_str())
            {
                out.push(
                    Finding::new(
                        "unprovided",
                        &path,
                        format!("consumes {id}, which no unit provides"),
                    )
                    .advisory(),
                );
            }
        }
    }
    let mut recipes: BTreeMap<&str, Recipe> = BTreeMap::new();
    for &unit in &units {
        let root = format!("units/{unit}");
        let recipe = form(
            &mut out,
            head,
            &root,
            unit,
            "recipe.toml",
            "recipe",
            Recipe::parse,
        )?;
        if let Some(recipe) = recipe {
            recipes.insert(unit, recipe);
        }
        form(
            &mut out,
            head,
            &root,
            unit,
            "tests.toml",
            "tests",
            Recipe::parse_tests,
        )?;
    }
    for &lib in &libs {
        let root = format!("libs/{lib}");
        let recipe = form(
            &mut out,
            head,
            &root,
            lib,
            "recipe.toml",
            "recipe",
            Recipe::parse,
        )?;
        form(
            &mut out,
            head,
            &root,
            lib,
            "tests.toml",
            "tests",
            Recipe::parse_tests,
        )?;
        if let (Some(recipe), Some(toml)) = (recipe, parsed_libs.get(lib)) {
            let required: BTreeMap<&str, (Platform, Arch)> = toml
                .platforms
                .iter()
                .filter_map(|p| Some((p.as_str(), platform(p)?)))
                .collect();
            let missing = check_missing_platforms(&recipe, &root, &required, &tracked, &mut out);
            check_integration_lint(head, &root, &toml.platforms, &recipe, &missing, &mut out)?;
        }
    }
    let release = match head.read(RELEASE_LIST)? {
        None => None,
        Some(text) => match release_list(&text) {
            Ok(list) => Some(list),
            Err(message) => {
                out.push(Finding::new("release-list", RELEASE_LIST, message));
                None
            }
        },
    };
    let mut carried: BTreeMap<&str, Vec<&ReleasePlatform>> = BTreeMap::new();
    if let Some(release) = &release {
        for plat in &release.platforms {
            for unit in &plat.units {
                if units.contains(unit.as_str()) {
                    carried.entry(unit.as_str()).or_default().push(plat);
                } else {
                    out.push(Finding::new(
                        "release-list",
                        RELEASE_LIST,
                        format!("platform {} carries unknown unit {unit:?}", plat.name),
                    ));
                }
            }
        }
    }
    for &unit in &units {
        let Some(recipe) = recipes.get(unit) else {
            continue;
        };
        let mut required: BTreeMap<&str, (Platform, Arch)> = BTreeMap::new();
        if let Some(toml) = parsed.get(unit) {
            for p in &toml.platforms {
                if let Some(pa) = platform(p) {
                    required.insert(p.as_str(), pa);
                }
            }
        }
        if let Some(rows) = carried.get(unit) {
            for rp in rows {
                required.insert(rp.name.as_str(), (rp.os, rp.arch));
            }
        }
        if unit == "release"
            && let Some(release) = &release
        {
            for pkg in &release.packages {
                required.insert(pkg.made_on.as_str(), (pkg.os, pkg.arch));
            }
        }
        let unit_root = format!("units/{unit}");
        let missing = check_missing_platforms(recipe, &unit_root, &required, &tracked, &mut out);
        if let Some(rows) = carried.get(unit) {
            for rp in rows {
                if !target_left_out(recipe, rp.os, rp.arch, &rp.target)
                    && !builds_release_target(recipe, rp.os, rp.arch, &rp.target, &rp.options)
                {
                    let opts = if rp.options.is_empty() {
                        String::new()
                    } else {
                        format!(" with {}", rp.options.join(" "))
                    };
                    out.push(Finding::new(
                        "recipe",
                        format!("units/{unit}/recipe.toml"),
                        format!(
                            "no step builds release target {} on {}{opts} \
                             and none is recorded in `left_out`",
                            rp.target, rp.name
                        ),
                    ));
                }
            }
        }
        // Keep the integration lint (#4320) in the opt-in recipe (#5807).
        if let Some(toml) = parsed.get(unit) {
            check_integration_lint(
                head,
                &unit_root,
                &toml.platforms,
                recipe,
                &missing,
                &mut out,
            )?;
        }
    }
    if let Some(release) = &release
        && let Some(recipe) = recipes.get("release")
    {
        for pkg in &release.packages {
            if !package_left_out(recipe, pkg.os, pkg.arch, &pkg.name)
                && !builds_package(recipe, pkg.os, pkg.arch, &pkg.name, &tracked)
            {
                out.push(Finding::new(
                    "recipe",
                    "units/release/recipe.toml",
                    format!(
                        "no step builds release package {:?} on {} \
                         and none is recorded in `left_out`",
                        pkg.name, pkg.made_on
                    ),
                ));
            }
        }
    }
    // Rule 3: the locks of the kit, of each library, and of each unit that has a manifest.
    let mut locks_of: Vec<String> = Vec::new();
    if tracked.contains("kit/Cargo.toml") {
        locks_of.push("kit/Cargo.lock".into());
    }
    locks_of.extend(crate::libs::locks_of(&libs));
    for &unit in &units {
        if tracked.contains(format!("units/{unit}/Cargo.toml").as_str()) {
            locks_of.push(format!("units/{unit}/Cargo.lock"));
        }
    }
    if !locks_of.is_empty() {
        // v2's root lock names the versions, as long as git tracks one. Without it the
        // locks of v3 are compared with each other alone.
        let rooted = tracked.contains("Cargo.lock");
        let root = match rooted {
            false => Ok(BTreeSet::new()),
            true => match head.read("Cargo.lock")? {
                None => Err("tracked by git and not on the disk".to_owned()),
                Some(text) => locks::sourced(&text),
            },
        };
        let mut known = match root {
            Ok(known) => Some(known),
            Err(message) => {
                out.push(Finding::new("lock-source", "Cargo.lock", message));
                None
            }
        };
        let mut read = Vec::new();
        for lock in locks_of {
            let text = match tracked.contains(lock.as_str()) {
                true => head.read(&lock)?,
                false => None,
            };
            match text {
                None => out.push(Finding::new(
                    "lock-source",
                    &lock,
                    "missing; a v3 package keeps its own lock file",
                )),
                Some(text) => {
                    if rooted {
                        if let Some(known) = &known {
                            out.extend(locks::lock_errors(&lock, &text, known));
                        }
                    } else {
                        let (found, errors) = locks::from_registry(&lock, &text);
                        out.extend(errors);
                        known.get_or_insert_default().extend(found);
                    }
                    read.push((lock, text));
                }
            }
        }
        if let Some(known) = &known {
            out.extend(locks::lagging(&read, known));
        }
    }
    // Cross-unit file reads: every read of another unit must be declared in `unit-reads.tsv`.
    let allowed_reads = match head.read(UNIT_READS)? {
        None => BTreeMap::new(),
        Some(text) => unit_reads(&text, &units, &mut out),
    };
    let declared = |reader: &str, target: &str| {
        let Some(targets) = allowed_reads.get(reader) else {
            return false;
        };
        targets.contains(target)
    };
    for path in &paths {
        let Some((unit, rel)) = unit_scan_file(path) else {
            continue;
        };
        let Some(text) = head.read(path)? else {
            continue;
        };
        let mut unit_platforms: Vec<(Platform, Arch)> = Vec::new();
        if let Some(toml) = parsed.get(unit) {
            for p in &toml.platforms {
                if let Some(pa) = platform(p)
                    && !unit_platforms.contains(&pa)
                {
                    unit_platforms.push(pa);
                }
            }
        }
        if let Some(rows) = carried.get(unit) {
            for rp in rows {
                let pa = (rp.os, rp.arch);
                if !unit_platforms.contains(&pa) {
                    unit_platforms.push(pa);
                }
            }
        }
        let windows = unit_platforms.iter().any(|p| p.0 == Platform::Windows);
        if rel == "Cargo.toml" {
            let unit_dir = ["units", unit];
            for raw in cargo_manifest_paths(&text) {
                if let Some(parts) = resolve_repo_path(&unit_dir, &raw, windows)
                    && let Some(other) = referenced_unit(&parts, unit, &units, true, false)
                    && !declared(unit, other)
                {
                    let msg = unit_read_message(other, &raw);
                    out.push(Finding::new("unit-read", path, msg));
                }
            }
        } else {
            let file_hits = rust_unit_reads(path, unit, rel, &text, &units, &unit_platforms);
            let mut reported_reads: BTreeSet<(usize, String)> = BTreeSet::new();
            let mut reported_offsets: BTreeSet<usize> = BTreeSet::new();
            for hit in &file_hits {
                if let UnitReadHit::Read {
                    offset,
                    line,
                    target,
                    raw,
                } = hit
                    && !declared(unit, target)
                    && reported_reads.insert((*offset, target.clone()))
                {
                    let msg = unit_read_message(target, raw);
                    out.push(Finding::new("unit-read", path, msg).at(*line));
                    reported_offsets.insert(*offset);
                }
            }
            for hit in file_hits {
                if let UnitReadHit::Overflow {
                    offset,
                    line,
                    detail,
                } = hit
                    && reported_offsets.insert(offset)
                {
                    out.push(Finding::new("unit-read", path, detail).at(line));
                }
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::Mem;

    const REG: &str = "registry+https://github.com/rust-lang/crates.io-index";

    fn lock(packages: &[(&str, &str)]) -> String {
        let mut text = String::from("version = 4\n");
        for (name, version) in packages {
            text += &format!(
                "\n[[package]]\nname = \"{name}\"\nversion = \"{version}\"\nsource = \"{REG}\"\n"
            );
        }
        text
    }

    fn unit(name: &str, provides: &str, consumes: &str) -> Vec<(String, String)> {
        let f = |file: &str, text: String| (format!("units/{name}/{file}"), text);
        vec![
            f(
                "unit.toml",
                format!(
                    "name = \"{name}\"\njob = \"x\"\nplatforms = [\"linux-x86_64\"]\n\
                     provides = [{provides}]\nconsumes = [{consumes}]\n"
                ),
            ),
            f(
                "recipe.toml",
                format!(
                    "repo = \"r\"\nunit = \"{name}\"\n[[step]]\nname = \"fmt\"\nrun = \"cargo fmt\"\n"
                ),
            ),
            f(
                "tests.toml",
                format!(
                    "repo = \"r\"\nunit = \"{name}\"\n[[step]]\nname = \"unit\"\nrun = \"tests/unit\"\n"
                ),
            ),
            f("Cargo.toml", "[package]\n".into()),
            f("Cargo.lock", lock(&[("serde", "1.0.200")])),
        ]
    }

    fn tree() -> Mem {
        let mut files = vec![
            ("Cargo.lock".to_owned(), lock(&[("serde", "1.0.200")])),
            (
                "contracts/tree/evt.tree.changed.v1.schema.json".into(),
                "{}".into(),
            ),
            ("contracts/common/health.v1.schema.json".into(), "{}".into()),
        ];
        files.extend(unit("tree", "\"evt.tree.changed.v1\"", ""));
        files.extend(unit("cap", "", "\"evt.tree.changed.v1\", \"health.v1\""));
        Mem::new(files)
    }

    fn judged(tree: Mem) -> Vec<(&'static str, String)> {
        let input = Input {
            head: Box::new(tree),
            base: None,
            git: None,
        };
        check(&input)
            .unwrap()
            .findings()
            .iter()
            .map(|f| (f.rule, f.file.clone()))
            .collect()
    }

    fn with(path: &str, text: Option<&str>) -> Mem {
        let mut mem = tree();
        match text {
            Some(text) => mem.0.insert(path.into(), text.into()),
            None => mem.0.remove(path),
        };
        mem
    }

    #[test]
    fn a_clean_tree_passes_and_shared_shapes_need_no_provider() {
        assert_eq!(judged(tree()), []);
    }

    #[test]
    fn each_unit_has_a_unit_toml_of_its_own_name_and_form() {
        let at = "units/tree/unit.toml";
        let rule = ("unit-toml", at.to_owned());
        let toml_only = |mem: Mem| {
            judged(mem)
                .into_iter()
                .filter(|(rule, _)| *rule == "unit-toml")
                .collect::<Vec<_>>()
        };
        assert_eq!(toml_only(with(at, None)), std::slice::from_ref(&rule));
        for bad in [
            "name = \"trees\"\njob = \"x\"\nplatforms = []\n",
            "name = \"tree\"\nplatforms = []\n",
            "name = \"tree\"\njob = \"x\"\nplatforms = [\"linux\"]\n",
            "name = \"tree\"\njob = \"x\"\n",
            "name = \"tree\"\njob = \"x\"\nplatforms = []\nprovides = [\"Bad.v1\"]\n",
            "name = \"tree\"\njob = \"x\"\nplatforms = []\ncommands = [\"A\"]\n",
            "name = \"tree\"\njob = \"x\"\nplatforms = []\nsettings = \"account\"\n",
            "name = \"tree\"\njob = \"x\"\nplatforms = []\nsettings = [\"api-key\"]\n",
            "name = [",
        ] {
            let found: Vec<_> = judged(with(at, Some(bad)))
                .into_iter()
                .filter(|(rule, _)| *rule == "unit-toml")
                .collect();
            assert_eq!(found, std::slice::from_ref(&rule), "{bad}");
        }
        let ok = "name = \"tree\"\njob = \"x\"\nplatforms = []\nprovides = [\"evt.tree.changed.v1\"]\nsettings = [\"account\", \"api_key\"]\nmore = 1\n";
        assert_eq!(judged(with(at, Some(ok))), []);
    }

    #[test]
    fn a_named_contract_must_exist_and_a_consumed_one_have_a_provider() {
        let cap = "units/cap/unit.toml";
        let with_cap = |consumes: &str| {
            with(
                cap,
                Some(&format!(
                    "name = \"cap\"\njob = \"x\"\nplatforms = []\nconsumes = [{consumes}]\n"
                )),
            )
        };
        assert_eq!(
            judged(with_cap("\"evt.nothing.v1\"")),
            [("unknown-contract", cap.to_owned())]
        );
        let mut orphan = with_cap("\"evt.tree.changed.v1\"");
        orphan.0.insert(
            "units/tree/unit.toml".into(),
            "name = \"tree\"\njob = \"x\"\nplatforms = []\n".into(),
        );
        assert_eq!(judged(orphan), [("unprovided", cap.to_owned())]);
    }

    #[test]
    fn each_unit_has_a_recipe_and_a_tests_file_of_the_right_form() {
        for (file, rule) in [("recipe.toml", "recipe"), ("tests.toml", "tests")] {
            let at = format!("units/tree/{file}");
            let found = (rule, at.clone());
            assert_eq!(judged(with(&at, None)), std::slice::from_ref(&found));
            for bad in [
                "repo = \"r\"\n",
                "repo = \"r\"\n[[step]]\nname = \"a\"\n",
                "repo = \"r\"\nunit = \"cap\"\n[[step]]\nname = \"a\"\nrun = \"x\"\n",
                "not toml [",
            ] {
                assert_eq!(
                    judged(with(&at, Some(bad))),
                    std::slice::from_ref(&found),
                    "{bad}"
                );
            }
        }
        // A tests file names nothing that a build reads.
        let tests = "repo = \"r\"\ninert = []\n[[step]]\nname = \"a\"\nrun = \"x\"\n";
        assert_eq!(
            judged(with("units/tree/tests.toml", Some(tests))),
            [("tests", "units/tree/tests.toml".to_owned())]
        );
    }

    /// A recipe that does not lint the tests behind the feature `integration` is refused.
    #[test]
    fn a_recipe_lints_the_integration_tests_of_its_unit() {
        const PLAIN: &str = "cargo clippy --all-targets --locked -- -D warnings";
        const FULL: &str =
            "cargo clippy --test 'integration*' --all-features --locked -- -D warnings";
        let judge = |manifest: &str, step: &str| {
            let recipe = format!("repo = \"r\"\n[[step]]\nname = \"clippy\"\n{step}\n");
            let mut tree = with("units/tree/integration.toml", Some(&recipe));
            tree.0
                .insert("units/tree/Cargo.toml".into(), manifest.into());
            judged(tree)
        };
        let tier = "[package]\n[features]\nintegration = []\n";
        for step in [
            format!("run = \"{FULL}\""),
            format!("run = \"{PLAIN} && {FULL}\""),
            format!("run = \"\"\"\nset -e\n{PLAIN}\n{FULL}\n\"\"\""),
            format!("run = \"{FULL}\"\non = [\"pull-request\"]"),
            format!("run = {{ linux = \"{FULL}\", default = \"{FULL}\" }}"),
            format!("run = {{ linux = \"{FULL}\", default = \"{PLAIN}\" }}"),
            format!("run = \"{FULL} && {PLAIN}\""),
            format!("run = \"\"\"\n# Both forms.\n{PLAIN}\n{FULL}\n\"\"\""),
            format!("run = \"\"\"\nset -e\n{FULL}\n{PLAIN}\n\"\"\""),
        ] {
            assert_eq!(judge(tier, &step), [], "{step}");
        }
        let found = [("recipe", "units/tree/integration.toml".to_owned())];
        for step in [
            format!("run = \"{PLAIN}\""),
            format!("run = \"{FULL} || true\""),
            format!("run = \"echo {FULL}\""),
            format!("run = \"{FULL}\"\non = [\"nightly\"]"),
            format!("run = {{ linux = \"{PLAIN}\", default = \"{FULL}\" }}"),
            format!("run = {{ macos = \"{FULL}\" }}"),
            // The script passes where the lint fails, or never runs it.
            format!("run = \"{FULL}; true\""),
            format!("run = \"{FULL} &\""),
            format!("run = \"{FULL} | cat\""),
            format!("run = \"! {FULL}\""),
            format!("run = \"{PLAIN} # && {FULL}\""),
            format!("run = \"true || {PLAIN} && {FULL}\""),
            format!("run = \"\"\"\n{FULL}\n{PLAIN}\n\"\"\""),
            format!("run = \"\"\"\nset -e\n{FULL} && {PLAIN}\n{PLAIN}\n\"\"\""),
            format!("run = \"\"\"\nset -e\n{PLAIN} && {FULL}\ncargo --version\n\"\"\""),
            format!("run = \"\"\"\nexit 0\n{FULL}\n\"\"\""),
            // No blank for the shell: `set` is not the command, and `-e` is not set.
            format!("run = \"\\u00A0set -e\\n{FULL}\\ncargo --version\""),
            format!("run = \"set -e\\r\\n{FULL}\\ncargo --version\""),
            // A variable can turn the lint off, from the step or from the recipe.
            format!("run = \"{FULL}\"\nenv = {{ RUSTFLAGS = \"--cap-lints=allow\" }}"),
            format!("run = \"{FULL}\"\n[env]\nRUSTFLAGS = \"--cap-lints=allow\""),
            format!("run = \"\"\"\nif false; then\n{FULL}\nfi\n\"\"\""),
            // Not the lint: the lock may move, or another package is read.
            "run = \"cargo clippy --all-targets --all-features -- -D warnings\"".into(),
            format!("run = \"{FULL}\"\ncwd = \"fuzz\""),
            // A step that `left_out` can name.
            format!("run = \"{FULL}\"\ntarget = \"x86_64-unknown-linux-gnu\""),
        ] {
            assert_eq!(judge(tier, &step), found, "{step}");
        }
        // A unit without that tier has nothing more to lint.
        assert_eq!(judge("[package]\n", &format!("run = \"{PLAIN}\"")), []);
    }

    /// The lint runs on each platform that the unit has, in one step or in several.
    #[test]
    fn a_recipe_lints_the_integration_tests_on_each_platform_of_its_unit() {
        const PLAIN: &str = "cargo clippy --all-targets --locked -- -D warnings";
        const FULL: &str =
            "cargo clippy --test 'integration*' --all-features --locked -- -D warnings";
        // The messages of the findings, where each step after the first has the lint.
        let judge = |platforms: &str, steps: &[&str]| {
            let mut recipe =
                format!("repo = \"r\"\n[[step]]\nname = \"clippy\"\nrun = \"{PLAIN}\"\n");
            for (n, only) in steps.iter().enumerate() {
                recipe += &format!("[[step]]\nname = \"full-{n}\"\nrun = \"{FULL}\"\n{only}\n");
            }
            let mut tree = with("units/tree/integration.toml", Some(&recipe));
            tree.0.insert(
                "units/tree/Cargo.toml".into(),
                "[package]\n[features]\nintegration = []\n".into(),
            );
            tree.0.insert(
                "units/tree/unit.toml".into(),
                format!(
                    "name = \"tree\"\njob = \"x\"\nplatforms = [{platforms}]\n\
                     provides = [\"evt.tree.changed.v1\"]\n"
                ),
            );
            let input = Input {
                head: Box::new(tree),
                base: None,
                git: None,
            };
            let report = check(&input).unwrap();
            let messages = report.findings().iter().map(|f| f.message.clone());
            messages.collect::<Vec<String>>()
        };
        let linux = "\"linux-x86_64\", \"linux-arm64\"";
        let all = "\"linux-x86_64\", \"linux-arm64\", \"macos-arm64\"";
        let clean = |platforms: &str, steps: &[&str]| {
            let found = judge(platforms, steps);
            assert!(found.is_empty(), "{steps:?}: {found:?}");
        };
        clean(all, &[""]);
        clean(linux, &["platforms = [\"linux\"]"]);
        clean(linux, &["arch = [\"x86_64\"]", "arch = [\"aarch64\"]"]);
        clean(all, &["platforms = [\"linux\"]", "platforms = [\"macos\"]"]);
        for (platforms, only, without) in [
            (
                linux,
                "platforms = [\"windows\"]",
                " on linux-x86_64, linux-arm64: ",
            ),
            (linux, "arch = [\"x86_64\"]", " on linux-arm64: "),
            (all, "platforms = [\"linux\"]", " on macos-arm64: "),
        ] {
            let found = judge(platforms, &[only]);
            assert_eq!(found.len(), 1, "{only}: {found:?}");
            assert!(found[0].contains(without), "{only}: {found:?}");
        }
        // With no platform, no build lints anything.
        let found = judge("", &[""]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("`platforms` is empty"), "{found:?}");
    }

    #[test]
    fn a_lock_takes_the_root_locks_packages_and_does_not_lag() {
        let at = "units/tree/Cargo.lock";
        let found = ("lock-source", at.to_owned());
        assert_eq!(
            judged(with(at, Some(&lock(&[("serde", "1.0.201")])))),
            std::slice::from_ref(&found)
        );
        assert_eq!(judged(with(at, None)), [found]);
        let mut lag = with(at, Some(&lock(&[("serde", "1.0.199")])));
        lag.0.insert(
            "Cargo.lock".into(),
            lock(&[("serde", "1.0.199"), ("serde", "1.0.200")]),
        );
        assert_eq!(judged(lag), [("lock-lag", at.to_owned())]);
        // The kit's lock is read where there is a kit.
        let mut kit = tree();
        kit.0.insert("kit/Cargo.toml".into(), "[package]\n".into());
        assert_eq!(
            judged(kit.clone()),
            [("lock-source", "kit/Cargo.lock".to_owned())]
        );
        kit.0
            .insert("kit/Cargo.lock".into(), lock(&[("serde", "1.0.200")]));
        assert_eq!(judged(kit), []);
    }

    /// v2's root lock goes with v2.
    #[test]
    fn with_no_root_lock_the_locks_are_judged_by_each_other() {
        let at = "units/tree/Cargo.lock";
        let judged_with = |text: Option<&str>| {
            let mut tree = with(at, text);
            tree.0.remove("Cargo.lock");
            judged(tree)
        };
        let source = ("lock-source", at.to_owned());
        assert_eq!(judged_with(Some(&lock(&[("serde", "1.0.200")]))), []);
        assert_eq!(judged_with(Some(&lock(&[("anyhow", "1.0.1")]))), []);
        assert_eq!(
            judged_with(Some(&lock(&[("serde", "1.0.199")]))),
            [("lock-lag", at.to_owned())]
        );
        // A registry has two spellings in a lock.
        let sparse = lock(&[("serde", "1.0.200")]).replace("registry+", "sparse+");
        assert_eq!(judged_with(Some(&sparse)), []);
        let git = lock(&[("serde", "1.0.200")]).replace("registry+", "git+");
        for bad in [None, Some("[[package]\n"), Some(git.as_str())] {
            assert_eq!(judged_with(bad), std::slice::from_ref(&source), "{bad:?}");
        }
    }

    fn findings(tree: Mem) -> Vec<(&'static str, String, String)> {
        let input = Input {
            head: Box::new(tree),
            base: None,
            git: None,
        };
        check(&input)
            .unwrap()
            .findings()
            .iter()
            .map(|f| (f.rule, f.file.clone(), f.message.clone()))
            .collect()
    }

    fn set(mem: &mut Mem, path: &str, text: &str) {
        mem.0.insert(path.into(), text.into());
    }

    fn with_release_unit(release_toml: &str, release_recipe: &str) -> Mem {
        let mut mem = tree();
        for (path, text) in unit("release", "", "") {
            mem.0.insert(path, text);
        }
        set(&mut mem, "units/release/recipe.toml", release_recipe);
        set(&mut mem, "units/release/release.toml", release_toml);
        mem
    }

    #[test]
    fn each_unit_platform_is_built_by_its_recipe_or_recorded_in_left_out() {
        let all_platforms = "name = \"tree\"\njob = \"x\"\n\
             platforms = [\"linux-x86_64\", \"linux-arm64\", \"macos-arm64\"]\n\
             provides = [\"evt.tree.changed.v1\"]\n";
        let split_steps = "repo = \"r\"\nunit = \"tree\"\n\
             [[step]]\nname = \"lx\"\nrun = \"sh pack.sh\"\nplatforms = [\"linux\"]\narch = [\"x86_64\"]\n\
             [[step]]\nname = \"la\"\nrun = \"sh pack.sh\"\nplatforms = [\"linux\"]\narch = [\"aarch64\"]\n\
             [[step]]\nname = \"ma\"\nrun = \"sh pack.sh\"\nplatforms = [\"macos\"]\narch = [\"aarch64\"]\n";
        let mut ok = with("units/tree/unit.toml", Some(all_platforms));
        set(&mut ok, "units/tree/pack.sh", "#!/bin/sh\n");
        set(&mut ok, "units/tree/recipe.toml", split_steps);
        assert_eq!(judged(ok), []);

        // x86_64 Linux does not cover arm64 Linux or macOS arm64.
        let lx_only = "repo = \"r\"\nunit = \"tree\"\n\
             [[step]]\nname = \"lx\"\nrun = \"sh pack.sh\"\nplatforms = [\"linux\"]\narch = [\"x86_64\"]\n";
        let mut missing = with("units/tree/unit.toml", Some(all_platforms));
        set(&mut missing, "units/tree/pack.sh", "#!/bin/sh\n");
        set(&mut missing, "units/tree/recipe.toml", lx_only);
        let found = findings(missing.clone());
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].0, "recipe");
        assert_eq!(found[0].1, "units/tree/recipe.toml");
        let msg = &found[0].2;
        assert!(
            msg.contains("linux-arm64") && msg.contains("macos-arm64"),
            "{found:?}"
        );

        // Recording both missing platforms in `left_out` passes.
        let left_out = format!(
            "{lx_only}\
             [[left_out]]\nwhat = \"platform\"\nplatform = \"linux\"\narch = \"aarch64\"\n\
             by = \"owner\"\non = \"2026-12-25\"\nwhy = \"no arm64 builder yet\"\n\
             [[left_out]]\nwhat = \"platform\"\nplatform = \"macos\"\narch = \"aarch64\"\n\
             by = \"owner\"\non = \"2026-12-25\"\nwhy = \"hub only\"\n"
        );
        set(&mut missing, "units/tree/recipe.toml", &left_out);
        assert_eq!(judged(missing), []);

        // A nightly-only or no-op step does not build the platform for pull requests.
        for bad_recipe in [
            "repo = \"r\"\nunit = \"tree\"\n\
             [[step]]\nname = \"n\"\nrun = \"sh pack.sh\"\non = [\"nightly\"]\n",
            "repo = \"r\"\nunit = \"tree\"\n\
             [[step]]\nname = \"n\"\nrun = \"true\"\n",
        ] {
            assert_eq!(
                judged(with("units/tree/recipe.toml", Some(bad_recipe))),
                [("recipe", "units/tree/recipe.toml".to_owned())],
                "{bad_recipe}"
            );
        }

        // A step whose own target is left out does not cover the platform.
        let omitted_only = "repo = \"r\"\nunit = \"tree\"\n\
             [[step]]\nname = \"m\"\nrun = \"cargo build --target x86_64-unknown-linux-musl\"\n\
             target = \"x86_64-unknown-linux-musl\"\n\
             [[left_out]]\nwhat = \"target\"\nplatform = \"linux\"\narch = \"x86_64\"\n\
             target = \"x86_64-unknown-linux-musl\"\nby = \"owner\"\non = \"2026-12-25\"\nwhy = \"pending\"\n";
        assert_eq!(
            judged(with("units/tree/recipe.toml", Some(omitted_only))),
            [("recipe", "units/tree/recipe.toml".to_owned())]
        );

        // Deleting the compile/pack step (even if `pack.sh` is also deleted while `src/`
        // exists), or replacing it with syntax-check `sh -n pack.sh` or `cargo clean`, is
        // rejected.
        let mut with_src = with("units/tree/unit.toml", Some(all_platforms));
        set(&mut with_src, "units/tree/src/lib.rs", "pub fn x() {}\n");
        let fmt_and_clippy = "repo = \"r\"\nunit = \"tree\"\n\
             [[step]]\nname = \"fmt\"\nrun = \"cargo fmt --check\"\n\
             [[step]]\nname = \"clippy\"\nrun = \"cargo clippy --all-targets --locked -- -D warnings\"\n";
        set(&mut with_src, "units/tree/recipe.toml", fmt_and_clippy);
        assert_eq!(
            judged(with_src.clone()),
            [("recipe", "units/tree/recipe.toml".to_owned())]
        );
        set(&mut with_src, "units/tree/pack.sh", "#!/bin/sh\n");
        for bad_compile in [
            "[[step]]\nname = \"compile\"\nrun = \"sh -n pack.sh\"\n",
            "[[step]]\nname = \"compile\"\nrun = \"sh Cargo.toml\"\n",
            "[[step]]\nname = \"compile\"\nrun = \"./Cargo.toml\"\n",
            "[[step]]\nname = \"compile\"\nrun = \"./pack.sh\"\n",
            "[[step]]\nname = \"compile\"\nrun = \"cargo clean\"\n",
            "[[step]]\nname = \"compile\"\nrun = \"cargo build --help\"\n",
            "[[step]]\nname = \"compile\"\nrun = \"cargo build -vh\"\n",
            "[[step]]\nname = \"compile\"\nrun = \"cargo rustc --help\"\n",
            "[[step]]\nname = \"compile\"\nrun = \"exec true\\nsh pack.sh\"\n",
            "[[step]]\nname = \"compile\"\nrun = \"true && exec true\\nsh pack.sh\"\n",
            "[[step]]\nname = \"compile\"\nrun = \"cargo fmt --check && exec sh pack.sh\\ntrue\"\n",
            "[[step]]\nname = \"compile\"\nrun = \"sh missing.sh\"\n",
        ] {
            let mut mem = with_src.clone();
            let recipe = format!("{fmt_and_clippy}{bad_compile}");
            set(&mut mem, "units/tree/recipe.toml", &recipe);
            assert_eq!(
                judged(mem),
                [("recipe", "units/tree/recipe.toml".to_owned())],
                "{bad_compile}"
            );
        }
        for ok_compile in [
            "[[step]]\nname = \"compile\"\nrun = \"sh pack.sh\"\n",
            "[[step]]\nname = \"compile\"\nrun = \"exec sh pack.sh\"\n",
            "[[step]]\nname = \"compile\"\nrun = \"true && exec sh pack.sh\\necho done\"\n",
        ] {
            let mut mem = with_src.clone();
            let recipe = format!("{fmt_and_clippy}{ok_compile}");
            set(&mut mem, "units/tree/recipe.toml", &recipe);
            assert_eq!(judged(mem), [], "{ok_compile}");
        }

        // A unit with `integration` may leave out a platform that has no steps, but a
        // `left_out` beside a still-applicable step (normal or omitted-target) does not
        // bypass the lint check.
        let lint_left_out = format!(
            "repo = \"r\"\nunit = \"tree\"\n\
             [[step]]\nname = \"clippy\"\nrun = \"{LINT}\"\nplatforms = [\"linux\"]\narch = [\"x86_64\"]\n\
             [[left_out]]\nwhat = \"platform\"\nplatform = \"linux\"\narch = \"aarch64\"\n\
             by = \"owner\"\non = \"2026-12-25\"\nwhy = \"no arm64 builder\"\n"
        );
        let mut integ = with(
            "units/tree/unit.toml",
            Some(
                "name = \"tree\"\njob = \"x\"\nplatforms = [\"linux-x86_64\", \"linux-arm64\"]\n\
                 provides = [\"evt.tree.changed.v1\"]\n",
            ),
        );
        set(
            &mut integ,
            "units/tree/Cargo.toml",
            "[package]\n[features]\nintegration = []\n",
        );
        set(&mut integ, "units/tree/integration.toml", &lint_left_out);
        set(
            &mut integ,
            "units/tree/recipe.toml",
            &lint_left_out.replace(LINT, "cargo fmt"),
        );
        assert_eq!(judged(integ.clone()), []);
        for bypass in [
            format!(
                "repo = \"r\"\nunit = \"tree\"\n\
                 [[step]]\nname = \"compile\"\nrun = \"sh pack.sh\"\n\
                 [[step]]\nname = \"clippy\"\nrun = \"{LINT}\"\nplatforms = [\"linux\"]\narch = [\"x86_64\"]\n\
                 [[left_out]]\nwhat = \"platform\"\nplatform = \"linux\"\narch = \"aarch64\"\n\
                 by = \"owner\"\non = \"2026-12-25\"\nwhy = \"no arm64 builder\"\n"
            ),
            format!(
                "repo = \"r\"\nunit = \"tree\"\n\
                 [[step]]\nname = \"clippy\"\nrun = \"{LINT}\"\nplatforms = [\"linux\"]\narch = [\"x86_64\"]\n\
                 [[step]]\nname = \"arm-musl\"\nplatforms = [\"linux\"]\narch = [\"aarch64\"]\n\
                 target = \"aarch64-unknown-linux-musl\"\n\
                 run = \"cargo build --release --locked --target aarch64-unknown-linux-musl\"\n\
                 [[left_out]]\nwhat = \"target\"\nplatform = \"linux\"\narch = \"aarch64\"\n\
                 target = \"aarch64-unknown-linux-musl\"\nby = \"owner\"\non = \"2026-12-25\"\nwhy = \"pending\"\n\
                 [[left_out]]\nwhat = \"platform\"\nplatform = \"linux\"\narch = \"aarch64\"\n\
                 by = \"owner\"\non = \"2026-12-25\"\nwhy = \"no arm64 builder\"\n"
            ),
        ] {
            let mut mem = integ.clone();
            set(
                &mut mem,
                "units/tree/recipe.toml",
                &bypass.replace(LINT, "cargo fmt"),
            );
            assert_eq!(
                judged(mem),
                [("recipe", "units/tree/integration.toml".to_owned())],
                "{bypass}"
            );
        }
    }

    #[test]
    fn release_list_platforms_require_matching_target_and_options_or_left_out() {
        let release_toml = "\
            [[release]]\n\
            version = { scheme = \"year.month.count\", tag = \"{version}\", sources = [] }\n\
            trigger = { kind = \"none\", timeout = \"10m\" }\n\
            [[release.platform]]\n\
            name = \"linux-x86_64\"\n\
            target = \"x86_64-unknown-linux-musl\"\n\
            options = [\"--release\", \"--locked\"]\n\
            units = [\"tree\"]\n\
            [[release.platform]]\n\
            name = \"linux-arm64\"\n\
            target = \"aarch64-unknown-linux-musl\"\n\
            options = [\"--release\", \"--locked\"]\n\
            units = [\"tree\"]\n";
        let release_recipe = "repo = \"r\"\nunit = \"release\"\n\
             [[step]]\nname = \"fmt\"\nrun = \"cargo fmt\"\n";
        let make = |tree_recipe: &str| {
            let mut mem = with_release_unit(release_toml, release_recipe);
            set(&mut mem, "units/tree/recipe.toml", tree_recipe);
            mem
        };

        // Matching steps on both platforms pass (including `--target=`, reordered options,
        // output formatting flags, CC_* env prefix, `set -eu` multi-line, `&&` chain, and
        // trigger-split PR + main/release steps), even though `unit.toml` lists only x86_64.
        let valid = "repo = \"r\"\nunit = \"tree\"\n\
             [[step]]\nname = \"fmt\"\nrun = \"cargo fmt\"\n\
             [[step]]\nname = \"musl-x86\"\nplatforms = [\"linux\"]\narch = [\"x86_64\"]\n\
             target = \"x86_64-unknown-linux-musl\"\n\
             run = \"CC_x86_64_unknown_linux_musl=musl-gcc cargo build --release --locked --target x86_64-unknown-linux-musl --message-format=json && echo ok\"\n\
             [[step]]\nname = \"musl-arm-pr\"\nplatforms = [\"linux\"]\narch = [\"aarch64\"]\n\
             on = [\"pull-request\"]\ntarget = \"aarch64-unknown-linux-musl\"\n\
             run = \"set -eu\\ncargo build --locked --release --target=aarch64-unknown-linux-musl\\necho done\"\n\
             [[step]]\nname = \"musl-arm-rel\"\nplatforms = [\"linux\"]\narch = [\"aarch64\"]\n\
             on = [\"main\", \"release\"]\ntarget = \"aarch64-unknown-linux-musl\"\n\
             run = \"cargo build --release --locked --target aarch64-unknown-linux-musl\"\n";
        assert_eq!(judged(make(valid)), []);

        // Target or build-option mismatches on `linux-x86_64` are rejected (with `linux-arm64` left out).
        let arm_left_out = "[[left_out]]\nwhat = \"platform\"\nplatform = \"linux\"\n\
             arch = \"aarch64\"\nby = \"owner\"\non = \"2026-12-25\"\nwhy = \"no arm64\"\n";
        for bad_step in [
            // Plain build without `target` field.
            "run = \"cargo build --release --locked --target x86_64-unknown-linux-musl\"",
            // Wrong `target` field (GNU instead of musl).
            "target = \"x86_64-unknown-linux-gnu\"\nrun = \"cargo build --release --locked --target x86_64-unknown-linux-gnu\"",
            // Missing `--target` in command.
            "target = \"x86_64-unknown-linux-musl\"\nrun = \"cargo build --release --locked\"",
            // Conflicting `--target` in command.
            "target = \"x86_64-unknown-linux-musl\"\nrun = \"cargo build --release --locked --target x86_64-unknown-linux-musl --target x86_64-unknown-linux-gnu\"",
            // Missing `--locked`.
            "target = \"x86_64-unknown-linux-musl\"\nrun = \"cargo build --release --target x86_64-unknown-linux-musl\"",
            // Missing `--release`.
            "target = \"x86_64-unknown-linux-musl\"\nrun = \"cargo build --locked --target x86_64-unknown-linux-musl\"",
            // Extra build-altering flag changes the artifact.
            "target = \"x86_64-unknown-linux-musl\"\nrun = \"cargo build --release --locked --all-features --target x86_64-unknown-linux-musl\"",
            // Build-altering env var.
            "target = \"x86_64-unknown-linux-musl\"\nrun = \"RUSTFLAGS=-Copt-level=0 cargo build --release --locked --target x86_64-unknown-linux-musl\"",
            "target = \"x86_64-unknown-linux-musl\"\nenv = { RUSTFLAGS = \"-Copt-level=0\" }\nrun = \"cargo build --release --locked --target x86_64-unknown-linux-musl\"",
            // Non-cargo program with matching flags.
            "target = \"x86_64-unknown-linux-musl\"\nrun = \"sh -c true --target=x86_64-unknown-linux-musl --release --locked\"",
            // Wrong cargo subcommand (`check` is not `build`).
            "target = \"x86_64-unknown-linux-musl\"\nrun = \"cargo check --release --locked --target x86_64-unknown-linux-musl\"",
            // Wrong working directory.
            "target = \"x86_64-unknown-linux-musl\"\ncwd = \"sub\"\nrun = \"cargo build --release --locked --target x86_64-unknown-linux-musl\"",
            // Options hidden in a comment or after `--`.
            "target = \"x86_64-unknown-linux-musl\"\nrun = \"cargo build --locked # --release --target x86_64-unknown-linux-musl\"",
            "target = \"x86_64-unknown-linux-musl\"\nrun = \"cargo build --release --locked --target x86_64-unknown-linux-musl -- -C opt-level=0\"",
            // Failure swallowed, skipped before `&&`, `set +e` / `set -e +e`, prior `export`/`cd`, or trigger-restricted.
            "target = \"x86_64-unknown-linux-musl\"\nrun = \"cargo build --release --locked --target x86_64-unknown-linux-musl || true\"",
            "target = \"x86_64-unknown-linux-musl\"\nrun = \"false && cargo build --release --locked --target x86_64-unknown-linux-musl\"",
            "target = \"x86_64-unknown-linux-musl\"\nrun = \"true && exec cargo build --release --locked --target x86_64-unknown-linux-musl\"",
            "target = \"x86_64-unknown-linux-musl\"\nrun = \"true && exec cargo build --release --locked --target x86_64-unknown-linux-musl\\necho done\"",
            "target = \"x86_64-unknown-linux-musl\"\nrun = \"set -e\\nset +e\\ncargo build --release --locked --target x86_64-unknown-linux-musl\\ntrue\"",
            "target = \"x86_64-unknown-linux-musl\"\nrun = \"set -e +e\\ncargo build --release --locked --target x86_64-unknown-linux-musl\\ntrue\"",
            "target = \"x86_64-unknown-linux-musl\"\nrun = \"set -en\\ncargo build --release --locked --target x86_64-unknown-linux-musl\"",
            "target = \"x86_64-unknown-linux-musl\"\nrun = \"X=1 exit 0\\ncargo build --release --locked --target x86_64-unknown-linux-musl\"",
            "target = \"x86_64-unknown-linux-musl\"\nrun = \"export RUSTFLAGS=-Copt-level=0\\ncargo build --release --locked --target x86_64-unknown-linux-musl\"",
            "target = \"x86_64-unknown-linux-musl\"\nrun = \"cd sub\\ncargo build --release --locked --target x86_64-unknown-linux-musl\"",
            "target = \"x86_64-unknown-linux-musl\"\nrun = \"cargo build --release --locked --target x86_64-unknown-linux-musl\"\non = [\"release\"]",
            "target = \"x86_64-unknown-linux-musl\"\nrun = \"if false; then\\ncargo build --release --locked --target x86_64-unknown-linux-musl\\nfi\"",
            // Step skipped by `left_out` on another field (`package`) does not cover `target`.
            "target = \"x86_64-unknown-linux-musl\"\npackage = \"assets\"\nrun = \"cargo build --release --locked --target x86_64-unknown-linux-musl\"\n[[left_out]]\nwhat = \"package\"\npackage = \"assets\"\nby = \"owner\"\non = \"2026-12-25\"\nwhy = \"skip pkg\"",
        ] {
            let recipe = format!(
                "repo = \"r\"\nunit = \"tree\"\n\
                 [[step]]\nname = \"fmt\"\nrun = \"cargo fmt\"\n\
                 [[step]]\nname = \"musl\"\nplatforms = [\"linux\"]\narch = [\"x86_64\"]\n\
                 {bad_step}\n{arm_left_out}"
            );
            assert_eq!(
                judged(make(&recipe))
                    .into_iter()
                    .filter(|(rule, _)| *rule == "recipe")
                    .collect::<Vec<_>>(),
                [("recipe", "units/tree/recipe.toml".to_owned())],
                "{bad_step}"
            );
        }

        // Repeated override flags (such as `--config`) preserve order.
        let ordered_list = "\
            [[release]]\n\
            version = { scheme = \"year.month.count\", tag = \"{version}\", sources = [] }\n\
            trigger = { kind = \"none\", timeout = \"10m\" }\n\
            [[release.platform]]\n\
            name = \"linux-x86_64\"\n\
            target = \"x86_64-unknown-linux-musl\"\n\
            options = [\"--release\", \"--config=profile.release.opt-level=0\", \"--config=profile.release.opt-level=3\"]\n\
            units = [\"tree\"]\n";
        let ordered_ok = "repo = \"r\"\nunit = \"tree\"\n\
             [[step]]\nname = \"musl\"\nplatforms = [\"linux\"]\narch = [\"x86_64\"]\n\
             target = \"x86_64-unknown-linux-musl\"\n\
             run = \"cargo build --config=profile.release.opt-level=0 --release --config=profile.release.opt-level=3 --target x86_64-unknown-linux-musl\"\n";
        let ordered_swapped = ordered_ok
            .replace("opt-level=0", "TMP_OPT")
            .replace("opt-level=3", "opt-level=0")
            .replace("TMP_OPT", "opt-level=3");
        let mut mem_ok = with_release_unit(ordered_list, release_recipe);
        set(&mut mem_ok, "units/tree/recipe.toml", ordered_ok);
        assert_eq!(judged(mem_ok), []);
        let mut mem_bad = with_release_unit(ordered_list, release_recipe);
        set(&mut mem_bad, "units/tree/recipe.toml", &ordered_swapped);
        assert_eq!(
            judged(mem_bad),
            [("recipe", "units/tree/recipe.toml".to_owned())]
        );

        // Recording the target in `left_out` (`what = "target"`) accepts the omission.
        let left_out_target = format!(
            "repo = \"r\"\nunit = \"tree\"\n\
             [[step]]\nname = \"fmt\"\nrun = \"cargo fmt\"\n\
             [[left_out]]\nwhat = \"target\"\nplatform = \"linux\"\narch = \"x86_64\"\n\
             target = \"x86_64-unknown-linux-musl\"\nby = \"owner\"\non = \"2026-12-25\"\nwhy = \"pending\"\n\
             {arm_left_out}"
        );
        assert_eq!(judged(make(&left_out_target)), []);

        // Recording a different target in `left_out` does not excuse the release target.
        let wrong_left_out = left_out_target.replace(
            "target = \"x86_64-unknown-linux-musl\"",
            "target = \"x86_64-unknown-linux-gnu\"",
        );
        assert_eq!(
            judged(make(&wrong_left_out)),
            [("recipe", "units/tree/recipe.toml".to_owned())]
        );

        // An unknown unit named in `release.toml` is reported under `release-list`.
        let unknown_unit = release_toml.replace("units = [\"tree\"]", "units = [\"ghost\"]");
        let found = judged(with_release_unit(&unknown_unit, release_recipe));
        assert_eq!(
            found,
            [
                ("release-list", "units/release/release.toml".to_owned()),
                ("release-list", "units/release/release.toml".to_owned()),
            ]
        );

        // Malformed `release.toml` (syntax error or missing required fields) is refused.
        for bad_list in [
            "not toml [",
            "[[release]]\n",
            "[[release]]\nversion = { scheme = \"semver\", tag = \"{version}\" }\n",
        ] {
            assert_eq!(
                judged(with_release_unit(bad_list, release_recipe)),
                [("release-list", "units/release/release.toml".to_owned())],
                "{bad_list}"
            );
        }
    }

    #[test]
    fn release_list_packages_are_built_by_the_release_recipe_or_left_out() {
        let release_toml = "\
            [[release]]\n\
            version = { scheme = \"year.month.count\", tag = \"{version}\", sources = [] }\n\
            trigger = { kind = \"none\", timeout = \"10m\" }\n\
            [[release.package]]\n\
            name = \"assets\"\n\
            made_on = \"linux-x86_64\"\n\
            [[release.package]]\n\
            name = \"tap\"\n\
            made_on = \"macos-arm64\"\n\
            platforms = [\"linux-x86_64\", \"macos-arm64\"]\n";
        let base_recipe = "repo = \"r\"\nunit = \"release\"\n\
             [[step]]\nname = \"fmt\"\nrun = \"cargo fmt\"\n\
             [[step]]\nname = \"pack-assets\"\nplatforms = [\"linux\"]\narch = [\"x86_64\"]\n\
             package = \"assets\"\nrun = \"sh pack-assets.sh\"\n";

        let with_scripts = |recipe: &str| {
            let mut mem = with_release_unit(release_toml, recipe);
            set(&mut mem, "units/release/pack-assets.sh", "#!/bin/sh\n");
            set(&mut mem, "units/release/pack-tap.sh", "#!/bin/sh\n");
            mem
        };

        // Missing `tap` package on `macos-arm64` is rejected.
        let found = findings(with_scripts(base_recipe));
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].0, "recipe");
        assert_eq!(found[0].1, "units/release/recipe.toml");
        let msg = &found[0].2;
        assert!(
            msg.contains("\"tap\"") && msg.contains("macos-arm64"),
            "{found:?}"
        );

        // Step on the wrong platform, trigger, no-op/unreachable/non-pack run, omitted
        // target, or wrong left_out does not cover `tap`.
        for bad in [
            "[[step]]\nname = \"pack-tap\"\nplatforms = [\"linux\"]\narch = [\"x86_64\"]\n\
             package = \"tap\"\nrun = \"sh pack-tap.sh\"\n",
            "[[step]]\nname = \"pack-tap\"\nplatforms = [\"macos\"]\narch = [\"aarch64\"]\n\
             package = \"tap\"\nrun = \"sh pack-tap.sh\"\non = [\"nightly\"]\n",
            "[[step]]\nname = \"pack-tap\"\nplatforms = [\"macos\"]\narch = [\"aarch64\"]\n\
             package = \"tap\"\nrun = \"true\"\n",
            "[[step]]\nname = \"pack-tap\"\nplatforms = [\"macos\"]\narch = [\"aarch64\"]\n\
             package = \"tap\"\nrun = \"exit 0\\nsh pack-tap.sh\"\n",
            "[[step]]\nname = \"pack-tap\"\nplatforms = [\"macos\"]\narch = [\"aarch64\"]\n\
             package = \"tap\"\nrun = \"X=1 exit 0\\nsh pack-tap.sh\"\n",
            "[[step]]\nname = \"pack-tap\"\nplatforms = [\"macos\"]\narch = [\"aarch64\"]\n\
             package = \"tap\"\nrun = \"exec true\\nsh pack-tap.sh\"\n",
            "[[step]]\nname = \"pack-tap\"\nplatforms = [\"macos\"]\narch = [\"aarch64\"]\n\
             package = \"tap\"\nrun = \"sh -n pack-tap.sh\"\n",
            "[[step]]\nname = \"pack-tap\"\nplatforms = [\"macos\"]\narch = [\"aarch64\"]\n\
             package = \"tap\"\nrun = \"sh Cargo.toml\"\n",
            "[[step]]\nname = \"pack-tap\"\nplatforms = [\"macos\"]\narch = [\"aarch64\"]\n\
             package = \"tap\"\nrun = \"./Cargo.toml\"\n",
            "[[step]]\nname = \"pack-tap\"\nplatforms = [\"macos\"]\narch = [\"aarch64\"]\n\
             package = \"tap\"\nrun = \"cargo build --help\"\n",
            "[[step]]\nname = \"pack-tap\"\nplatforms = [\"macos\"]\narch = [\"aarch64\"]\n\
             package = \"tap\"\nrun = \"cargo build -vh\"\n",
            "[[step]]\nname = \"pack-tap\"\nplatforms = [\"macos\"]\narch = [\"aarch64\"]\n\
             package = \"tap\"\nrun = \"cargo clean\"\n",
            "[[step]]\nname = \"pack-tap\"\nplatforms = [\"macos\"]\narch = [\"aarch64\"]\n\
             package = \"tap\"\nrun = \"cargo fmt --check\"\n",
            "[[step]]\nname = \"pack-tap\"\nplatforms = [\"macos\"]\narch = [\"aarch64\"]\n\
             package = \"tap\"\ntarget = \"aarch64-apple-darwin\"\nrun = \"sh pack-tap.sh\"\n\
             [[left_out]]\nwhat = \"target\"\nplatform = \"macos\"\narch = \"aarch64\"\n\
             target = \"aarch64-apple-darwin\"\nby = \"owner\"\non = \"2026-12-25\"\nwhy = \"skip target\"\n",
            "[[left_out]]\nwhat = \"package\"\npackage = \"tap\"\n\
             platform = \"linux\"\narch = \"x86_64\"\n\
             by = \"owner\"\non = \"2026-12-25\"\nwhy = \"wrong platform\"\n",
        ] {
            let recipe = format!("{base_recipe}{bad}");
            assert_eq!(
                judged(with_scripts(&recipe)),
                [("recipe", "units/release/recipe.toml".to_owned())],
                "{bad}"
            );
        }

        // Package omission alone does not excuse missing platform coverage on `made_on`.
        let linux_only = "repo = \"r\"\nunit = \"release\"\n\
             [[step]]\nname = \"fmt\"\nrun = \"cargo fmt\"\nplatforms = [\"linux\"]\n\
             [[step]]\nname = \"pack-assets\"\nplatforms = [\"linux\"]\narch = [\"x86_64\"]\n\
             package = \"assets\"\nrun = \"sh pack-assets.sh\"\n\
             [[left_out]]\nwhat = \"package\"\npackage = \"tap\"\n\
             by = \"owner\"\non = \"2026-12-25\"\nwhy = \"tap pending\"\n";
        let found = findings(with_scripts(linux_only));
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].0, "recipe");
        assert!(found[0].2.contains("macos-arm64"), "{found:?}");

        // Building `tap` on `macos-arm64` (one step or split by trigger), leaving `tap` out
        // on a built platform, or leaving `macos-arm64` out as a platform all pass.
        for ok in [
            "[[step]]\nname = \"pack-tap\"\nplatforms = [\"macos\"]\narch = [\"aarch64\"]\n\
             package = \"tap\"\nrun = \"sh pack-tap.sh\"\n",
            "[[step]]\nname = \"pack-tap\"\nplatforms = [\"macos\"]\narch = [\"aarch64\"]\n\
             package = \"tap\"\nrun = \"exec sh pack-tap.sh\"\n",
            "[[step]]\nname = \"pack-tap-pr\"\nplatforms = [\"macos\"]\narch = [\"aarch64\"]\n\
             on = [\"pull-request\"]\npackage = \"tap\"\nrun = \"sh pack-tap.sh\"\n\
             [[step]]\nname = \"pack-tap-rel\"\nplatforms = [\"macos\"]\narch = [\"aarch64\"]\n\
             on = [\"main\", \"release\"]\npackage = \"tap\"\nrun = \"sh pack-tap.sh\"\n",
            "[[left_out]]\nwhat = \"package\"\npackage = \"tap\"\n\
             by = \"owner\"\non = \"2026-12-25\"\nwhy = \"tap pending\"\n",
            "[[left_out]]\nwhat = \"package\"\npackage = \"tap\"\n\
             platform = \"macos\"\narch = \"aarch64\"\n\
             by = \"owner\"\non = \"2026-12-25\"\nwhy = \"tap pending\"\n",
            "[[left_out]]\nwhat = \"platform\"\nplatform = \"macos\"\narch = \"aarch64\"\n\
             by = \"owner\"\non = \"2026-12-25\"\nwhy = \"no macos packager\"\n",
        ] {
            let recipe = format!("{base_recipe}{ok}");
            assert_eq!(judged(with_scripts(&recipe)), [], "{ok}");
        }
    }

    #[test]
    fn release_list_without_platform_or_package_rows_passes() {
        let release_toml = "\
            [[sync]]\nrepo = \"example-sync\"\n\
            [[release]]\nrepo = \"example-main\"\ncut = \"version-landing\"\n\
            proof = [{ platform = \"linux-arm64\" }]\n\
            [release.version]\nscheme = \"year.month.count\"\ntag = \"{version}\"\nsources = []\n\
            [release.trigger]\nkind = \"tag\"\nworkflows = [\"Release\"]\ntimeout = \"60m\"\n";
        let release_recipe = "repo = \"r\"\nunit = \"release\"\n\
             [[step]]\nname = \"fmt\"\nrun = \"cargo fmt\"\n";
        assert_eq!(judged(with_release_unit(release_toml, release_recipe)), []);
    }

    fn with_unit_reads(tsv: Option<&str>) -> Mem {
        let mut mem = tree();
        set(
            &mut mem,
            "units/tree/recipe.toml",
            "repo = \"r\"\nunit = \"tree\"\n\
             [[step]]\nname = \"build\"\nrun = \"cargo build --locked\"\n",
        );
        if let Some(tsv) = tsv {
            for (path, text) in unit("checks", "", "") {
                mem.0.insert(path, text);
            }
            set(&mut mem, UNIT_READS, tsv);
        }
        mem
    }

    #[test]
    fn declared_cross_unit_reads_pass_and_undeclared_ones_fail() {
        // Undeclared reads reaching another unit fail with `unit-read`.
        for (file, body, want_target) in [
            (
                "units/tree/src/tests/first.rs",
                "const X: &str = include_str!(\"../../../cap/unit.toml\");\n",
                "`cap`",
            ),
            (
                "units/tree/src/tests/first.rs",
                "const X: &str = include_str!(\"../../../other/unit.toml\");\n",
                "`other`",
            ),
            (
                "units/tree/src/lib.rs",
                "const B: &[u8] = include_bytes!(\"../../cap/data.bin\");\n",
                "`cap`",
            ),
            (
                "units/tree/src/lib.rs",
                "const U: &str = include_str!(\"../../c\\u{61}p/unit.toml\");\n",
                "`cap`",
            ),
            (
                "units/tree/src/lib.rs",
                "const N: &str = include_str!(concat!(\"../../\", concat!(\"cap/\", \"unit.toml\")));\n",
                "`cap`",
            ),
            (
                "units/tree/src/lib.rs",
                "include!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/../cap/part.rs\"));\n",
                "`cap`",
            ),
            (
                "units/tree/src/lib.rs",
                "const D: &str = include_str!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"//../cap/unit.toml\"));\n",
                "`cap`",
            ),
            (
                "units/tree/src/lib.rs",
                "#[path = \"../../cap/src/part.rs\"]\nmod part;\n",
                "`cap`",
            ),
            (
                "units/tree/src/lib.rs",
                "mod inner { #[path = \"../../../cap/src/part.rs\"] mod part; }\n",
                "`cap`",
            ),
            (
                "units/tree/src/outer.rs",
                "mod inner { #[path = \"../../../../cap/src/part.rs\"] mod part; }\n",
                "`cap`",
            ),
            (
                "units/tree/tests/suite/main.rs",
                "mod inner { #[path = \"../../../../cap/src/part.rs\"] mod part; }\n",
                "`cap`",
            ),
            (
                "units/tree/build.rs",
                "fn main() { let _ = std::path::Path::new(\"../cap/unit.toml\"); }\n",
                "`cap`",
            ),
            (
                "units/tree/build.rs",
                "use std::fs::{\n    read_to_string,\n};\nfn main() { let _ = read_to_string(\"../cap/unit.toml\"); }\n",
                "`cap`",
            ),
            (
                "units/tree/build.rs",
                "fn main() { let _ = std::fs::read_to_string(\"./../cap/unit.toml\"); }\n",
                "`cap`",
            ),
            (
                "units/tree/build.rs",
                "fn main() { let _ = std::path::Path::new(\"..\").join(\"cap/unit.toml\"); }\n",
                "`cap`",
            ),
            (
                "units/tree/build.rs",
                "fn main() { let mut base = std::path::PathBuf::from(\"src\"); { base = std::path::PathBuf::from(\"..\"); } let _ = std::fs::read(base.join(\"cap/unit.toml\")); }\n",
                "`cap`",
            ),
            (
                "units/tree/build.rs",
                "fn main() { let mut base = std::path::PathBuf::from(\"..\"); if false { base = std::path::PathBuf::from(\"src\"); } let _ = std::fs::read(base.join(\"cap/unit.toml\")); }\n",
                "`cap`",
            ),
            (
                "units/tree/build.rs",
                "fn main(a: bool, b: bool) { let mut base = std::path::PathBuf::from(\"..\"); if a { if b { base = std::path::PathBuf::from(\"src\"); } } else { base = std::path::PathBuf::from(\"tests\"); } let _ = std::fs::read(base.join(\"cap/unit.toml\")); }\n",
                "`cap`",
            ),
            (
                "units/tree/build.rs",
                "fn main(flag: bool) { let p; if flag { p = std::path::PathBuf::from(\"..\"); } else { p = std::path::PathBuf::from(\"src\"); } let _ = std::fs::read(p.join(\"cap/unit.toml\")); }\n",
                "`cap`",
            ),
            (
                "units/tree/build.rs",
                "macro_rules! load { () => { std::fs::read_to_string(\"../cap/unit.toml\") } }\nfn main() { let _ = load!(); }\n",
                "`cap`",
            ),
            (
                "units/tree/build.rs",
                "fn main(temp: &tempfile::TempDir) { let base = temp.path(); let _ = base.join(std::fs::read_to_string(\"../cap/unit.toml\").unwrap()); }\n",
                "`cap`",
            ),
            (
                "units/tree/build.rs",
                "fn main() { let mut p = std::path::PathBuf::from(\"src\"); for _ in 0..2 { let _ = std::fs::read(p.join(\"cap/unit.toml\")); p = std::path::PathBuf::from(\"..\"); } }\n",
                "`cap`",
            ),
            (
                "units/tree/build.rs",
                "fn main(flag: bool) { let mut p = std::path::PathBuf::from(\"src\"); match flag { true => p = std::path::PathBuf::from(\"..\"), false => p = std::path::PathBuf::from(\"tests\") } let _ = std::fs::read(p.join(\"cap/unit.toml\")); }\n",
                "`cap`",
            ),
            (
                "units/tree/integration/live.rs",
                "fn t() { let mut c = std::process::Command::new(\"cat\"); let c = c.arg(\"../cap/unit.toml\"); let _ = c.status(); }\n",
                "`cap`",
            ),
            (
                "units/tree/integration/live.rs",
                "fn t() { let mut c = std::process::Command::new(\"cat\"); let alias = c.arg(\"local\"); let _ = alias.status(); let _ = c.arg(\"../cap/unit.toml\").status(); }\n",
                "`cap`",
            ),
            (
                "units/tree/integration/live.rs",
                "fn t() { let mut c = std::process::Command::new(\"cat\"); let alias = &mut c; alias.current_dir(\"..\"); let _ = c.arg(\"cap/unit.toml\").status(); }\n",
                "`cap`",
            ),
            (
                "units/tree/integration/live.rs",
                "fn t() { let mut c = std::process::Command::new(\"cat\"); let alias = c.arg(\"local\"); let c = 0; let _ = c; let _ = alias.arg(\"../cap/unit.toml\").status(); }\n",
                "`cap`",
            ),
            (
                "units/tree/integration/live.rs",
                "fn t(flag: bool) { let mut c = std::process::Command::new(\"cat\"); if flag && c.current_dir(\"src\").status().is_ok() {} let _ = c.arg(\"../cap/unit.toml\").status(); }\n",
                "`cap`",
            ),
            (
                "units/tree/integration/live.rs",
                "fn t(flag: bool) { let mut c = std::process::Command::new(\"cat\"); if (flag && c.current_dir(\"src\").status().is_ok()) {} let _ = c.arg(\"../cap/unit.toml\").status(); }\n",
                "`cap`",
            ),
            (
                "units/tree/integration/live.rs",
                "fn t(flag: bool) { let mut c = std::process::Command::new(\"cat\"); if !(flag && c.current_dir(\"src\").status().is_ok()) {} let _ = c.arg(\"../cap/unit.toml\").status(); }\n",
                "`cap`",
            ),
            (
                "units/tree/build.rs",
                "fn main() { #[cfg(windows)] return; let _ = std::fs::read(\"../cap/unit.toml\"); }\n",
                "`cap`",
            ),
            (
                "units/tree/build.rs",
                "fn main() { #[cfg(not(target_os = r\"linux\"))] return; let _ = std::fs::read(\"../cap/unit.toml\"); }\n",
                "`cap`",
            ),
            (
                "units/tree/build.rs",
                "fn main() { #[cfg(windows)] panic!(\"win\"); let _ = std::fs::read(\"../cap/unit.toml\"); }\n",
                "`cap`",
            ),
            (
                "units/tree/build.rs",
                "fn main() { 'done: { break 'done; } let _ = std::fs::read(\"../cap/unit.toml\"); }\n",
                "`cap`",
            ),
            (
                "units/tree/build.rs",
                "fn main() { let mut p = std::path::PathBuf::from(\"src\"); let _ = 'done: { p = std::path::PathBuf::from(\"..\"); break 'done; }; let _ = std::fs::read(p.join(\"cap/unit.toml\")); }\n",
                "`cap`",
            ),
            (
                "units/tree/build.rs",
                "fn main() { let mut p = std::path::PathBuf::from(\"src\"); let _ = 'done: { let _ = { p = std::path::PathBuf::from(\"..\"); break 'done; }; }; let _ = std::fs::read(p.join(\"cap/unit.toml\")); }\n",
                "`cap`",
            ),
            (
                "units/tree/build.rs",
                "fn main() { let mut p = std::path::PathBuf::from(\"src\"); let _ = 'done: { let _ = loop { p = std::path::PathBuf::from(\"..\"); break 'done; }; }; let _ = std::fs::read(p.join(\"cap/unit.toml\")); }\n",
                "`cap`",
            ),
            (
                "units/tree/build.rs",
                "fn main() { let Some(_) = std::env::var_os(\"X\") else { return; }; let _ = std::fs::read(\"../cap/unit.toml\"); }\n",
                "`cap`",
            ),
            (
                "units/tree/build.rs",
                "fn main() { let mut p = std::path::PathBuf::from(\"src\"); 'done: { let Some(_) = std::env::var_os(\"X\") else { p = std::path::PathBuf::from(\"..\"); break 'done; }; } let _ = std::fs::read(p.join(\"cap/unit.toml\")); }\n",
                "`cap`",
            ),
            (
                "units/tree/build.rs",
                "fn t(flag: bool) -> bool { let _ = flag && { return false; }; let _ = std::fs::read(\"../cap/unit.toml\"); true }\n",
                "`cap`",
            ),
            (
                "units/tree/build.rs",
                "fn t(café: bool) -> bool { let _ = café && { return false; }; let _ = std::fs::read(\"../cap/unit.toml\"); true }\n",
                "`cap`",
            ),
            (
                "units/tree/build.rs",
                "fn t(x\u{0301}: bool) -> bool { let _ = x\u{0301} && { return false; }; let _ = std::fs::read(\"../cap/unit.toml\"); true }\n",
                "`cap`",
            ),
            (
                "units/tree/build.rs",
                "fn t(s: &str) -> bool { let _ = s == r#\"ok\"# && { return false; }; let _ = std::fs::read(\"../cap/unit.toml\"); true }\n",
                "`cap`",
            ),
            (
                "units/tree/build.rs",
                "fn t() { let f = || return; let _ = f; let _ = std::fs::read(\"../cap/unit.toml\"); }\n",
                "`cap`",
            ),
            (
                "units/tree/build.rs",
                "fn t() { let f = || -> () { return; }; let _ = f; let _ = std::fs::read(\"../cap/unit.toml\"); }\n",
                "`cap`",
            ),
            (
                "units/tree/build.rs",
                "fn main() { let _ = Some(|a: i32, b: i32| { return; }); let _ = std::fs::read(\"../cap/unit.toml\"); }\n",
                "`cap`",
            ),
            (
                "units/tree/build.rs",
                "fn main(flag: bool) { let _ = Some((flag || false, |a: i32, b: i32| { return; })); let _ = std::fs::read(\"../cap/unit.toml\"); }\n",
                "`cap`",
            ),
            (
                "units/tree/build.rs",
                "fn main() { let mut p = std::path::PathBuf::from(\"src\"); 'outer: loop { loop { p = std::path::PathBuf::from(\"..\"); break 'outer; } } let _ = std::fs::read(p.join(\"cap/unit.toml\")); }\n",
                "`cap`",
            ),
            (
                "units/tree/build.rs",
                "fn main() { let _ = std::fs::copy(\"input\", std::fs::read_to_string(std::path::Path::new(\"../cap/unit.toml\")).unwrap()); }\n",
                "`cap`",
            ),
            (
                "units/tree/integration/live.rs",
                "fn t() { let _ = std::fs::canonicalize(\"../cap/unit.toml\"); }\n",
                "`cap`",
            ),
            (
                "units/tree/integration/live.rs",
                "fn t() { let here = std::env::current_dir().unwrap(); let _ = here.join(\"../cap/helper\"); }\n",
                "`cap`",
            ),
            (
                "units/tree/integration/live.rs",
                "fn t() { let _ = std::fs::OpenOptions::new().read(true).open(&std::path::Path::new(\"../cap/unit.toml\")); }\n",
                "`cap`",
            ),
            (
                "units/tree/integration/live.rs",
                "fn t() { let mut opts = std::fs::OpenOptions::new(); { let opts = 0; let _ = opts; } opts.read(true); let _ = opts.open(\"../cap/unit.toml\"); }\n",
                "`cap`",
            ),
            (
                "units/tree/integration/live.rs",
                "fn t() { let _ = std::process::Command::new(\"cargo\").arg(&std::path::Path::new(\"../cap/Cargo.toml\")); }\n",
                "`cap`",
            ),
            (
                "units/tree/integration/live.rs",
                "fn t() { let mut cmd = std::process::Command::new(\"cat\"); if let cmd = cmd.arg(\"../cap/unit.toml\").status() { let _ = cmd; } }\n",
                "`cap`",
            ),
            (
                "units/tree/integration/live.rs",
                "fn t(flag: bool) { let mut cmd = std::process::Command::new(\"cat\"); if flag { cmd.current_dir(\"..\"); } else { cmd.current_dir(\"src\"); } let _ = cmd.arg(\"cap/unit.toml\").status(); }\n",
                "`cap`",
            ),
            (
                "units/tree/integration/live.rs",
                "fn t() { let mut cmd = std::process::Command::new(\"cat\"); if let cmd = 0 { let _ = cmd; } let _ = cmd.arg(\"../cap/unit.toml\").status(); }\n",
                "`cap`",
            ),
            (
                "units/tree/integration/live.rs",
                "fn t() { let mut cmd = std::process::Command::new(\"cat\"); cmd.arg(\"../cap/unit.toml\"); if false { cmd = std::process::Command::new(\"cat\"); } let _ = cmd.status(); }\n",
                "`cap`",
            ),
            (
                "units/tree/integration/live.rs",
                "fn t() { let mut cmd = std::process::Command::new(\"echo\"); cmd = std::process::Command::new(\"cat\"); let _ = cmd.arg(\"../cap/unit.toml\").status(); }\n",
                "`cap`",
            ),
            (
                "units/tree/integration/live.rs",
                "fn t() { let mut cmd = std::process::Command::new(\"cat\"); let _ = cmd.arg(\"cap/unit.toml\").status(); let _ = cmd.current_dir(\"..\").status(); }\n",
                "`cap`",
            ),
            (
                "units/tree/integration/live.rs",
                "fn t() { let p = std::path::Path::new(\"cap/unit.toml\"); let _ = std::process::Command::new(\"cat\").current_dir(\"..\").arg(p).status(); }\n",
                "`cap`",
            ),
            (
                "units/tree/integration/live.rs",
                "fn t() { let _ = std::process::Command::new(\"cat\").current_dir(\"src\").arg(std::path::Path::new(\"../cap/unit.toml\").canonicalize().unwrap()); }\n",
                "`cap`",
            ),
            (
                "units/tree/integration/live.rs",
                "fn t() { let _ = std::process::Command::new(\"cat\").current_dir(\"..\").arg(std::path::Path::new(\"cap/unit.toml\")); }\n",
                "`cap`",
            ),
            (
                "units/tree/Cargo.toml",
                "[package]\n[dependencies]\ncap = { path = \"../cap\" }\n",
                "`cap`",
            ),
            (
                "units/tree/Cargo.toml",
                "[package]\n[build_dependencies]\ncap = { path = \"../cap\" }\n",
                "`cap`",
            ),
            (
                "units/tree/Cargo.toml",
                "[package]\n[target.'cfg(unix)'.dev_dependencies]\ncap = { path = \"../cap\" }\n",
                "`cap`",
            ),
            (
                "units/tree/Cargo.toml",
                "[package]\n[[test]]\nname = \"x\"\npath = \"../cap/tests/x.rs\"\n",
                "`cap`",
            ),
        ] {
            let mut mem = with_unit_reads(None);
            set(&mut mem, file, body);
            let found: Vec<_> = findings(mem)
                .into_iter()
                .filter(|f| f.0 == "unit-read")
                .collect();
            assert_eq!(found.len(), 1, "{file}: {body} -> {found:?}");
            assert_eq!(found[0].0, "unit-read", "{found:?}");
            assert_eq!(found[0].1, file, "{found:?}");
            assert!(found[0].2.contains(want_target), "{found:?}");
        }

        // Candidate-limit overflow never silently passes: whether the sibling path is first
        // (retained) or added past the 32-candidate cap (for both path locals and `Command`
        // working directories), a `unit-read` finding is still reported.
        let mut overflow_first = String::from(
            "fn main(flag: bool) {\n    let mut p = std::path::PathBuf::from(\"..\");\n",
        );
        let mut overflow_last = String::from(
            "fn main(flag: bool) {\n    let mut p = std::path::PathBuf::from(\"d00\");\n",
        );
        let mut cmd_overflow = String::from(
            "fn t(flag: bool) {\n    let mut c = std::process::Command::new(\"cat\");\n",
        );
        let mut cmd_overflow_scope = String::from(
            "fn t(flag: bool) {\n    let mut c = std::process::Command::new(\"cat\");\n",
        );
        for i in 0..32 {
            overflow_first.push_str(&format!(
                "    if flag {{ p = std::path::PathBuf::from(\"d{i:02}\"); }}\n"
            ));
            overflow_last.push_str(&format!(
                "    if flag {{ p = std::path::PathBuf::from(\"d{:02}\"); }}\n",
                i + 1
            ));
            cmd_overflow.push_str(&format!("    if flag {{ c.current_dir(\"d{i:02}\"); }}\n"));
            cmd_overflow_scope
                .push_str(&format!("    if flag {{ c.current_dir(\"d{i:02}\"); }}\n"));
        }
        overflow_first.push_str("    let _ = std::fs::read(p.join(\"cap/unit.toml\"));\n}\n");
        overflow_last.push_str("    if flag { p = std::path::PathBuf::from(\"..\"); }\n");
        overflow_last.push_str("    let _ = std::fs::read(p.join(\"cap/unit.toml\"));\n}\n");
        cmd_overflow.push_str("    if flag { c.current_dir(\"..\"); }\n");
        cmd_overflow.push_str("    let _ = c.arg(\"cap/unit.toml\").status();\n}\n");
        cmd_overflow_scope.push_str("    if flag { c.current_dir(\"..\"); }\n");
        cmd_overflow_scope.push_str("    c.arg(\"cap/unit.toml\");\n}\n");
        let mut alias_overflow = String::from("fn t(flag: bool) {\n");
        let mut alias_overflow_scope = String::from("fn t(f: &[bool]) {\n");
        for i in 0..33 {
            let decl = format!("    let mut c{i} = std::process::Command::new(\"cat\");\n");
            alias_overflow.push_str(&decl);
            alias_overflow_scope.push_str(&decl);
        }
        alias_overflow.push_str("    c32.current_dir(\"..\");\n    let r;\n");
        alias_overflow_scope.push_str("    c32.current_dir(\"..\");\n    let r;\n");
        for i in 0..32 {
            let kw = if i == 0 { "if" } else { "else if" };
            alias_overflow.push_str(&format!("    {kw} flag {{ r = &mut c{i}; }}\n"));
            alias_overflow_scope.push_str(&format!("    {kw} f[{i}] {{ r = &mut c{i}; }}\n"));
        }
        alias_overflow.push_str("    else { r = &mut c32; }\n");
        alias_overflow.push_str("    let _ = r.arg(\"cap/unit.toml\").status();\n}\n");
        alias_overflow_scope.push_str("    else { r = &mut c32; }\n");
        alias_overflow_scope.push_str("    let alias = &mut r;\n");
        alias_overflow_scope.push_str("    alias.arg(\"cap/unit.toml\");\n}\n");
        let mut long_alias_chain = String::from(
            "fn t() {\n    let mut c = std::process::Command::new(\"cat\");\n    let a0 = &mut c;\n",
        );
        for i in 1..=15 {
            long_alias_chain.push_str(&format!("    let a{i} = a{}.arg(\"local\");\n", i - 1));
        }
        long_alias_chain.push_str("    let _ = a15.arg(\"../cap/unit.toml\").status();\n}\n");
        for (file, body, needle) in [
            ("units/tree/build.rs", overflow_first.as_str(), "`cap`"),
            ("units/tree/build.rs", overflow_last.as_str(), "limit"),
            (
                "units/tree/integration/live.rs",
                cmd_overflow.as_str(),
                "limit",
            ),
            (
                "units/tree/integration/live.rs",
                cmd_overflow_scope.as_str(),
                "limit",
            ),
            (
                "units/tree/integration/live.rs",
                alias_overflow.as_str(),
                "limit",
            ),
            (
                "units/tree/integration/live.rs",
                alias_overflow_scope.as_str(),
                "limit",
            ),
            (
                "units/tree/integration/live.rs",
                long_alias_chain.as_str(),
                "`cap`",
            ),
        ] {
            let mut mem = with_unit_reads(None);
            set(&mut mem, file, body);
            let found: Vec<_> = findings(mem)
                .into_iter()
                .filter(|f| f.0 == "unit-read")
                .collect();
            assert_eq!(found.len(), 1, "{file}: {found:?}");
            assert_eq!(found[0].1, file, "{found:?}");
            assert!(found[0].2.contains(needle), "{found:?}");
        }

        // A concrete undeclared read and an independent overflowing command on the same line
        // both report findings (deduplicated by expression offset, not line).
        let mut same_line = String::from(
            "fn t(flag: bool) {\n    let mut c = std::process::Command::new(\"cat\");\n",
        );
        for i in 0..32 {
            same_line.push_str(&format!("    if flag {{ c.current_dir(\"d{i:02}\"); }}\n"));
        }
        same_line.push_str("    if flag { c.current_dir(\"..\"); }\n");
        same_line.push_str(
            "    let _ = std::fs::read(\"../cap/unit.toml\"); let _ = c.arg(\"cap/unit.toml\").status();\n}\n",
        );
        let mut mem = with_unit_reads(None);
        set(&mut mem, "units/tree/integration/live.rs", &same_line);
        let found = findings(mem);
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found.iter().any(|f| f.2.contains("`cap`")), "{found:?}");
        assert!(found.iter().any(|f| f.2.contains("limit")), "{found:?}");

        // Declaring `tree -> cap` in `units/checks/unit-reads.tsv` permits all of those reads.
        let mut declared = with_unit_reads(Some("# declared\ntree\tcap\tshared test fixture\n"));
        set(
            &mut declared,
            "units/tree/src/tests/first.rs",
            "const X: &str = include_str!(\"../../../cap/unit.toml\");\n",
        );
        set(
            &mut declared,
            "units/tree/src/lib.rs",
            "const B: &[u8] = include_bytes!(\"../../cap/data.bin\");\n\
             const U: &str = include_str!(\"../../c\\u{61}p/unit.toml\");\n\
             const N: &str = include_str!(concat!(\"../../\", concat!(\"cap/\", \"unit.toml\")));\n\
             include!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/../cap/part.rs\"));\n\
             #[path = \"../../cap/src/part.rs\"]\nmod part;\n\
             mod inner { #[path = \"../../../cap/src/part.rs\"] mod nested; }\n",
        );
        set(
            &mut declared,
            "units/tree/build.rs",
            "fn main() {\n\
             let _ = std::path::Path::new(\"../cap/unit.toml\");\n\
             let _ = std::path::Path::new(\"..\").join(\"cap/unit.toml\");\n\
             let _ = std::fs::read_to_string(\"./../cap/unit.toml\");\n}\n",
        );
        set(
            &mut declared,
            "units/tree/integration/live.rs",
            "fn t() {\n\
             let here = std::env::current_dir().unwrap();\n\
             let _ = std::fs::canonicalize(\"../cap/unit.toml\");\n\
             let _ = here.join(\"../cap/helper\");\n\
             let _ = std::process::Command::new(\"cargo\").arg(\"../cap/Cargo.toml\");\n}\n",
        );
        set(
            &mut declared,
            "units/tree/Cargo.toml",
            "[package]\n[[test]]\nname = \"x\"\npath = \"../cap/tests/x.rs\"\n",
        );
        assert_eq!(judged(declared.clone()), []);
        // A declared file read still does not permit a Cargo dependency on another unit (V4).
        set(
            &mut declared,
            "units/tree/Cargo.toml",
            "[package]\n[build_dependencies]\ncap = { path = \"../cap\" }\n",
        );
        assert_eq!(
            judged(declared),
            [("library", "units/tree/Cargo.toml".into())]
        );
    }

    #[test]
    fn contracts_kit_own_unit_and_comments_are_allowed_by_unit_read() {
        let mut mem = with_unit_reads(None);
        set(
            &mut mem,
            "units/tree/Cargo.toml",
            "[package]\n[dependencies]\nhgl-ai-kit = { path = \"../../kit\" }\n\
             [[test]]\nname = \"proc\"\npath = \"../../kit/tests/proc.rs\"\n",
        );
        set(
            &mut mem,
            "units/tree/build.rs",
            "use std::fs::{copy, read};\nfn main() {\n\
             let _ = std::path::Path::new(\"../../contracts\");\n\
             let _ = std::path::Path::new(\"../../kit/src\");\n\
             let _ = std::path::Path::new(\"../tree/unit.toml\");\n\
             let _ = std::path::Path::new(\"src\").join(\"../cap/unit.toml\");\n\
             let _ = copy(\"input\", \"../cap/output\");\n\
             let _ = std::fs::copy(\"input\", std::path::Path::new(\"../cap/output\"));\n\
             let _ = std::fs::copy(\"input\", std::path::Path::new(\"../cap/out\").with_extension(\"txt\"));\n\
             let _ = store::read(\"../cap/unit.toml\");\n\
             }\n\
             mod a { fn read(_: &str) {} fn f() { read(\"../cap/unit.toml\"); } mod b { use super::*; } }\n",
        );
        set(
            &mut mem,
            "units/tree/src/lib.rs",
            "// include_str!(\"../../cap/unit.toml\")\n\
             /* include_bytes!(\"../../cap/unit.toml\") */\n\
             const S: &str = include_str!(\"../../../contracts/tree/evt.tree.changed.v1.schema.json\");\n\
             const K: &str = include_str!(\"../../../kit/tests/fixtures/redaction.json\");\n\
             const C: &str = include_str!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/../../contracts/common/health.v1.schema.json\"));\n\
             const OWN: &str = include_str!(\"../unit.toml\");\n\
             const TEXT: &str = \"include_str!(\\\"../../cap/unit.toml\\\")\";\n\
             const UNIX_BS: &str = include_str!(r\"../../cap\\data/file\");\n\
             const UNIX_ONLY_BS: &str = include_str!(r\"..\\..\\cap\\unit.toml\");\n\
             const WIN_DRV: &str = include_str!(\"C:/units/cap/unit.toml\");\n\
             const WIN_UNC: &str = include_str!(r\"\\\\server\\share\\cap\\unit.toml\");\n\
             const PARTIAL: &str = include_str!(concat!(\"../../ca\", env!(\"X\")));\n\
             fn isolated(temp: &tempfile::TempDir, other: &mut MyStore, flag: bool, a: bool, b: bool, digest: &str) {\n\
                 let end = format!(\"…{}\", &digest[..16]);\n\
                 let _ = end;\n\
                 let _ = temp.path().join(\"../cap/unit.toml\");\n\
                 let _ = std::path::Path::new(\"src\").join(\"../cap/unit.toml\");\n\
                 let _ = other.open(\"../cap/unit.toml\");\n\
                 let _ = std::process::Command::new(\"cargo\").current_dir(temp.path()).arg(\"../cap/Cargo.toml\");\n\
                 let _ = std::process::Command::new(\"cat\").current_dir(\"src\").arg(std::path::Path::new(\"../cap/unit.toml\"));\n\
                 let p = std::path::Path::new(\"cap/unit.toml\").canonicalize().unwrap();\n\
                 let _ = std::process::Command::new(\"cat\").current_dir(\"..\").arg(p).status();\n\
                 let mut base = std::path::PathBuf::from(\"..\");\n\
                 if flag { base = std::path::PathBuf::from(\"src\"); } else { base = std::path::PathBuf::from(\"tests\"); }\n\
                 let _ = std::fs::read(base.join(\"cap/unit.toml\"));\n\
                 let mut nested = std::path::PathBuf::from(\"..\");\n\
                 if a { if b { nested = std::path::PathBuf::from(\"src\"); } else { nested = std::path::PathBuf::from(\"tests\"); } } else { nested = std::path::PathBuf::from(\"data\"); }\n\
                 let _ = std::fs::read(nested.join(\"cap/unit.toml\"));\n\
                 let mut looped = std::path::PathBuf::from(\"..\");\n\
                 loop { looped = std::path::PathBuf::from(\"src\"); break; }\n\
                 let _ = std::fs::read(looped.join(\"cap/unit.toml\"));\n\
                 let mut outer_p = std::path::PathBuf::from(\"..\");\n\
                 'outer: loop { outer_p = std::path::PathBuf::from(\"src\"); loop { break 'outer; } outer_p = std::path::PathBuf::from(\"..\"); break; }\n\
                 let _ = std::fs::read(outer_p.join(\"cap/unit.toml\"));\n\
                 let mut c1 = std::process::Command::new(\"cat\");\n\
                 if flag { c1.current_dir(\"..\"); } else { c1.current_dir(\"src\"); c1.arg(\"cap/unit.toml\"); }\n\
                 let _ = c1.status();\n\
                 let mut c2 = std::process::Command::new(\"cat\");\n\
                 if a { if b { c2.current_dir(\"..\"); } else { let _ = c2.arg(\"cap/unit.toml\").status(); } }\n\
                 let mut c3 = std::process::Command::new(\"cat\");\n\
                 let corr;\n\
                 if flag { c3.current_dir(\"..\"); corr = std::path::PathBuf::from(\"tree/unit.toml\"); } else { c3.current_dir(\"src\"); corr = std::path::PathBuf::from(\"cap/unit.toml\"); }\n\
                 let _ = c3.arg(corr).status();\n\
                 let mut ca = std::process::Command::new(\"cat\");\n\
                 let mut cb = std::process::Command::new(\"cat\");\n\
                 let alias_r;\n\
                 if flag { ca.current_dir(\"..\"); alias_r = &mut cb; } else { cb.current_dir(\"..\"); alias_r = &mut ca; }\n\
                 let _ = alias_r.arg(\"cap/unit.toml\").status();\n\
                 let mut cfg_p = std::path::PathBuf::from(\"..\");\n\
                 #[cfg(unix)]\n\
                 cfg_p = std::path::PathBuf::from(\"src\");\n\
                 let _ = std::fs::read(cfg_p.join(\"cap/unit.toml\"));\n\
                 let mut two = std::path::PathBuf::from(\"src\");\n\
                 if flag { two = std::path::PathBuf::from(\"..\"); two = std::path::PathBuf::from(\"tests\"); }\n\
                 let _ = std::fs::read(two.join(\"cap/unit.toml\"));\n\
                 let mut cloned = std::path::PathBuf::from(\"src\");\n\
                 if flag { cloned = cloned.clone(); }\n\
                 if flag { cloned = cloned.clone(); }\n\
                 let _ = std::fs::read(cloned.join(\"cap/unit.toml\"));\n\
                 if let local = std::path::PathBuf::from(\"..\") { let _ = local; }\n\
                 let _ = local.join(\"cap/unit.toml\");\n\
             }\n\
             fn early_return(flag: bool) {\n\
                 let mut p = std::path::PathBuf::from(\"src\");\n\
                 if flag { p = std::path::PathBuf::from(\"..\"); return; }\n\
                 let _ = std::fs::read(p.join(\"cap/unit.toml\"));\n\
             }\n",
        );
        assert_eq!(judged(mem), []);

        // A unit targeting both Unix and Windows respects compound `#[cfg(...)]` (including
        // trailing commas) and module-scoped `#![cfg(unix)]`, while flagging Windows items.
        let mut win = with_unit_reads(None);
        set(
            &mut win,
            "units/tree/unit.toml",
            "name = \"tree\"\njob = \"x\"\nplatforms = [\"linux-x86_64\", \"windows-x86_64\"]\n\
             provides = [\"evt.tree.changed.v1\"]\n",
        );
        set(
            &mut win,
            "units/tree/src/lib.rs",
            "mod local { #![cfg(unix)] const U0: &str = include_str!(r\"..\\..\\cap\\unit.toml\"); }\n\
             #[cfg(all(unix, feature = \"x\"))]\nconst U1: &str = include_str!(r\"..\\..\\cap\\unit.toml\");\n\
             #[cfg(not(target_os = \"windows\",))]\nconst U2: &str = include_str!(r\"..\\..\\cap\\unit.toml\");\n\
             #[cfg(windows)]\nconst MIXED: &str = include_str!(r\"..\\..\\cap/unit.toml\");\n",
        );
        let found = findings(win);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].0, "unit-read");
        assert!(found[0].2.contains("`cap`"), "{found:?}");
    }

    #[test]
    fn unit_reads_tsv_refuses_unknown_units_self_reads_duplicates_and_bad_rows() {
        for (tsv, needle) in [
            ("ghost\tcap\treason\n", "unknown unit \"ghost\""),
            ("tree\tghost\treason\n", "unknown unit \"ghost\""),
            ("tree\ttree\treason\n", "read of itself"),
            ("tree\tcap\tone\ntree\tcap\ttwo\n", "listed twice"),
            ("tree\tcap\n", "expected"),
            ("tree\tcap\t   \n", "empty"),
            ("only-one\n", "expected"),
        ] {
            let found = findings(with_unit_reads(Some(tsv)));
            assert_eq!(found.len(), 1, "{tsv:?} -> {found:?}");
            assert_eq!(found[0].0, "unit-read", "{found:?}");
            assert_eq!(found[0].1, UNIT_READS, "{found:?}");
            assert!(found[0].2.contains(needle), "{tsv:?} -> {found:?}");
        }

        // The repository's own `unit-reads.tsv` parses with no format, self-read, or
        // duplicate findings when all of its named units exist.
        let mut out = Report::new("units");
        let known: BTreeSet<&str> = "\
            bridge builder cap checks cli console coordinator deploy forge install \
            lander notifier owner release roles rules seat-agy seat-claude seat-codex \
            state tester tree usage"
            .split_whitespace()
            .collect();
        let allowed = unit_reads(include_str!("../unit-reads.tsv"), &known, &mut out);
        assert!(out.findings().is_empty(), "{:?}", out.findings());
        assert!(allowed["builder"].contains("cap"));
        assert!(allowed["builder"].contains("checks"));
        assert!(allowed["builder"].contains("usage"));
        assert!(allowed["install"].contains("rules"));
        assert!(allowed["install"].contains("release"));
        assert!(allowed["install"].contains("deploy"));
        assert!(allowed["install"].contains("seat-agy"));
        assert!(allowed["install"].contains("cli"));
        assert!(allowed["release"].contains("cli"));
        assert!(allowed["tester"].contains("builder"));
        assert!(allowed["tester"].contains("cap"));
    }
}
