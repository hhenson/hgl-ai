//! The `units` command: each `unit.toml` names contracts that exist; a version that is
//! consumed and that no unit provides is reported; a lock file takes its third-party
//! packages only at versions that the root `Cargo.lock` names; third-party versions that
//! lag are reported; each unit has a `recipe.toml` and a `tests.toml` of the right form,
//! its recipe builds every platform of its `unit.toml` and of `units/release/release.toml`
//! (with the release's target and build options) or records each in `left_out`,
//! `units/release/recipe.toml` builds each package of `units/release/release.toml` or
//! records it in `left_out`, and its recipe lints its integration tests on each platform
//! of the unit.
//!
//! Rules: `unit-toml`, `unknown-contract`, `unprovided`, `recipe`, `tests`, `release-list`,
//! `lock-source`, `lock-lag` and `unit-read`. v2 has no code for the first three,
//! `release-list`, `lock-lag` and `unit-read`: they are new and small. `recipe` and `tests`
//! are `crate::recipe`, copied from v2's `Recipe`; `lock-source` is `crate::locks`, moved
//! from v2's `v3-locks`.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use hgl_ai_kit::command::{Ctx, Done};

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
/// The declared cross-unit file reads (`unit-read` rule, hgl-ai#4751, hgl-ai#5470).
const UNIT_READS: &str = "units/checks/unit-reads.tsv";

pub fn run(ctx: &Ctx) -> Result<Done> {
    let options = Options::parse(ctx, false)?;
    check(&Input::read(ctx, &options, false)?)?.finish()
}

/// `contracts/<dir>/<id>.schema.json`: the id and the directory.
fn contract_id(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix("contracts/")?;
    let (dir, file) = rest.split_once('/')?;
    Some((dir, file.strip_suffix(".schema.json")?))
}

/// `^[a-z][a-z0-9_-]*(\.[a-z][a-z0-9_-]*)*\.v[1-9][0-9]*$`: `file.unit.v1`'s id.
fn id_ok(id: &str) -> bool {
    let Some((name, version)) = id.rsplit_once(".v") else {
        return false;
    };
    !version.is_empty()
        && !version.starts_with('0')
        && version.bytes().all(|b| b.is_ascii_digit())
        && name.split('.').all(|part| {
            part.starts_with(|c: char| c.is_ascii_lowercase())
                && part
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "_-".contains(c))
        })
}

fn name_ok(name: &str) -> bool {
    name.len() <= 32
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// A platform of a `unit.toml`, `linux-arm64`, as a recipe's step names its two parts.
fn platform(p: &str) -> Option<(Platform, Arch)> {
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

/// `unit.toml` read as `file.unit.v1`: its form, by the directory's name.
fn unit_toml(dir: &str, text: &str) -> Result<UnitToml, String> {
    let doc: toml::Table = text
        .parse()
        .map_err(|e: toml::de::Error| format!("does not parse: {}", e.message()))?;
    let string = |key: &str| doc.get(key).and_then(toml::Value::as_str);
    match string("name") {
        None => return Err("`name` is missing or not text".into()),
        Some(name) if !name_ok(name) => return Err(format!("name {name:?} is not a unit name")),
        Some(name) if name != dir => {
            return Err(format!("name {name:?} is not its directory's, {dir:?}"));
        }
        Some(_) => {}
    }
    if string("job").is_none_or(str::is_empty) {
        return Err("`job` is missing or empty".into());
    }
    let list = |key: &str, required: bool, ok: &dyn Fn(&str) -> bool| match doc.get(key) {
        None if required => Err(format!("`{key}` is missing")),
        None => Ok(Vec::new()),
        Some(toml::Value::Array(items)) => items
            .iter()
            .map(|item| match item.as_str() {
                Some(s) if ok(s) => Ok(s.to_owned()),
                _ => Err(format!("`{key}` has an entry that is not valid: {item}")),
            })
            .collect(),
        Some(_) => Err(format!("`{key}` is not a list")),
    };
    let platforms = list("platforms", true, &|p| platform(p).is_some())?;
    list("commands", false, &|c| {
        c.starts_with(|ch: char| ch.is_ascii_lowercase())
            && c.chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
    })?;
    Ok(UnitToml {
        platforms,
        provides: list("provides", false, &id_ok)?,
        consumes: list("consumes", false, &id_ok)?,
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

fn tracked_unit_script(unit: &str, script: &str, ext: &str, files: &BTreeSet<&str>) -> bool {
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
    files.contains(format!("units/{unit}/{rel}").as_str())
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
/// `.sh`/`.ps1` script under `units/<unit>/` via an explicit interpreter without shell flags.
fn is_build_or_pack_command(raw: &[&str], unit: &str, tracked: &BTreeSet<&str>) -> bool {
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
        let ok = |s: &str| tracked_unit_script(unit, s, ".sh", tracked);
        return cmd.get(1).copied().is_some_and(ok);
    }
    if prog == "pwsh" {
        let script = match cmd.get(1).copied() {
            Some("-File") => cmd.get(2).copied(),
            other => other,
        };
        let ok = |s: &str| tracked_unit_script(unit, s, ".ps1", tracked);
        return script.is_some_and(ok);
    }
    false
}

fn unit_needs_build(unit: &str, tracked: &BTreeSet<&str>) -> bool {
    let src = format!("units/{unit}/src/");
    let pack = format!("units/{unit}/pack.sh");
    tracked.contains(pack.as_str()) || tracked.iter().any(|p| p.starts_with(&src))
}

/// Whether the recipe has a non-omitted pull-request step that builds `(os, arch)`.
/// Units with tracked sources or `pack.sh` require a build or tracked-script pack command.
fn builds_platform(
    recipe: &Recipe,
    unit: &str,
    os: Platform,
    arch: Arch,
    tracked: &BTreeSet<&str>,
) -> bool {
    let needs_build = unit_needs_build(unit, tracked);
    let ok = |cmd: &[&str]| is_build_or_pack_command(cmd, unit, tracked);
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
    let ok = |cmd: &[&str]| is_build_or_pack_command(cmd, "release", tracked);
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
const LINT: &str = "cargo clippy --all-targets --all-features --locked -- -D warnings";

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
        word.chars()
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

/// Whether a build of a change on this platform fails where the integration tests do not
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
        || ((rel.starts_with("src/") || rel.starts_with("tests/")) && rel.ends_with(".rs"));
    scanned.then_some((unit, rel))
}

fn line_of(text: &str, offset: usize) -> usize {
    let before = &text.as_bytes()[..offset];
    before.iter().filter(|&&b| b == b'\n').count() + 1
}

/// Resolve a relative path from `base` (segments from the repository root). Returns `None`
/// for absolute paths, URLs, or paths escaping above the repository root.
fn resolve_repo_path(base: &[&str], rel: &str) -> Option<Vec<String>> {
    if rel.is_empty() || rel.starts_with('/') || rel.contains("://") {
        return None;
    }
    let mut parts: Vec<String> = base.iter().map(|&s| s.to_owned()).collect();
    for seg in rel.split(['/', '\\']) {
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
    let mut paths = Vec::new();
    let collect_deps = |table: &toml::Table, out: &mut Vec<String>| {
        for dep in table.values() {
            let Some(dep) = dep.as_table() else {
                continue;
            };
            if let Some(p) = dep.get("path").and_then(toml::Value::as_str) {
                out.push(p.to_owned());
            }
        }
    };
    for key in [
        "dependencies",
        "dev-dependencies",
        "build-dependencies",
        "replace",
    ] {
        if let Some(table) = doc.get(key).and_then(toml::Value::as_table) {
            collect_deps(table, &mut paths);
        }
    }
    if let Some(targets) = doc.get("target").and_then(toml::Value::as_table) {
        for target in targets.values().filter_map(toml::Value::as_table) {
            for key in ["dependencies", "dev-dependencies", "build-dependencies"] {
                if let Some(table) = target.get(key).and_then(toml::Value::as_table) {
                    collect_deps(table, &mut paths);
                }
            }
        }
    }
    if let Some(patches) = doc.get("patch").and_then(toml::Value::as_table) {
        for patch in patches.values().filter_map(toml::Value::as_table) {
            collect_deps(patch, &mut paths);
        }
    }
    if let Some(pkg) = doc.get("package").and_then(toml::Value::as_table) {
        for key in ["build", "readme", "license-file"] {
            if let Some(p) = pkg.get(key).and_then(toml::Value::as_str) {
                paths.push(p.to_owned());
            }
        }
    }
    if let Some(lib) = doc.get("lib").and_then(toml::Value::as_table)
        && let Some(p) = lib.get("path").and_then(toml::Value::as_str)
    {
        paths.push(p.to_owned());
    }
    for key in ["bin", "example", "test", "bench"] {
        if let Some(items) = doc.get(key).and_then(toml::Value::as_array) {
            for item in items.iter().filter_map(toml::Value::as_table) {
                if let Some(p) = item.get("path").and_then(toml::Value::as_str) {
                    paths.push(p.to_owned());
                }
            }
        }
    }
    if let Some(ws) = doc.get("workspace").and_then(toml::Value::as_table)
        && let Some(members) = ws.get("members").and_then(toml::Value::as_array)
    {
        for member in members.iter().filter_map(toml::Value::as_str) {
            paths.push(member.to_owned());
        }
    }
    paths
}

fn closing_delimiter(open: u8) -> u8 {
    match open {
        b'(' => b')',
        b'[' => b']',
        b'{' => b'}',
        other => other,
    }
}

/// Split `code[start..end]` on top-level commas (outside nested `()`, `[]`, `{}`).
fn split_args(code: &str, start: usize, end: usize) -> Vec<(usize, usize)> {
    let mut parts = Vec::new();
    let mut cur = start;
    let mut depth = 0usize;
    for (offset, &byte) in code.as_bytes()[start..end].iter().enumerate() {
        match byte {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                parts.push((cur, start + offset));
                cur = start + offset + 1;
            }
            _ => {}
        }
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
    let args = split_args(code, open + 1, close);
    let Some(&(a_start, a_end)) = args.first() else {
        return false;
    };
    single_literal(code, no_comments, literals, a_start, a_end) == Some("CARGO_MANIFEST_DIR")
}

/// Extract `(from_manifest_dir, path)` from the argument list of `include_str!`,
/// `include_bytes!`, or `include!`.
fn include_path_arg(
    code: &str,
    no_comments: &str,
    literals: &BTreeMap<usize, String>,
    start: usize,
    end: usize,
) -> Option<(bool, String)> {
    let args = split_args(code, start, end);
    let &(first_start, first_end) = args.first()?;
    if let Some(lit) = single_literal(code, no_comments, literals, first_start, first_end) {
        return Some((false, lit.to_owned()));
    }
    let pos = rust_source::skip_space(no_comments, first_start);
    let concat_re = re!(r"^(?:(?:std|core)\s*::\s*)?concat\s*!\s*[\(\[\{]");
    let m = concat_re.find(&code[pos..first_end])?;
    let open = pos + m.end() - 1;
    let open_byte = code.as_bytes()[open];
    let close_byte = closing_delimiter(open_byte);
    let close = rust_source::matching_delimiter(code, open, open_byte, close_byte)?;
    if close >= first_end {
        return None;
    }
    let c_args = split_args(code, open + 1, close);
    let mut from_manifest = false;
    let mut joined = String::new();
    for (idx, &(s, e)) in c_args.iter().enumerate() {
        if no_comments[s..e].trim().is_empty() {
            continue;
        }
        if idx == 0 && is_manifest_dir_env(code, no_comments, literals, s, e) {
            from_manifest = true;
            continue;
        }
        if let Some(lit) = single_literal(code, no_comments, literals, s, e) {
            joined.push_str(lit);
        } else {
            break;
        }
    }
    (!joined.is_empty()).then_some((from_manifest, joined))
}

/// Cross-unit file references found in one Rust source file: `(line, target_unit, raw_path)`.
fn rust_unit_reads(
    path: &str,
    own_unit: &str,
    rel: &str,
    text: &str,
    units: &BTreeSet<&str>,
) -> Vec<(usize, String, String)> {
    let (no_comments, code) = rust_source::strip_comments(text);
    let literals: BTreeMap<_, _> = rust_source::string_literals(text).into_iter().collect();
    let unit_dir = ["units", own_unit];
    let file_dir: Vec<&str> = match path.rsplit_once('/') {
        Some((dir, _)) => dir.split('/').collect(),
        None => Vec::new(),
    };
    let mut hits = Vec::new();
    let mut record = |offset: usize, base: &[&str], raw: &str, dir_ok: bool, only_known: bool| {
        if let Some(parts) = resolve_repo_path(base, raw)
            && let Some(other) = referenced_unit(&parts, own_unit, units, dir_ok, only_known)
        {
            hits.push((line_of(text, offset), other.to_owned(), raw.to_owned()));
        }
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
        let Some((from_manifest, raw)) =
            include_path_arg(&code, &no_comments, &literals, open + 1, close)
        else {
            continue;
        };
        if from_manifest {
            let trimmed = raw.trim_start_matches(['/', '\\']);
            let dir_ok = trimmed.ends_with('/') || trimmed.ends_with('\\');
            record(m.start(), &unit_dir, trimmed, dir_ok, false);
        } else {
            let dir_ok = raw.ends_with('/') || raw.ends_with('\\');
            record(m.start(), &file_dir, &raw, dir_ok, false);
        }
    }

    // 2. `#[path = "..."]` and `#[cfg_attr(..., path = "...")]`
    let attr_re = re!(r"#\s*\[");
    let path_re = re!(r"\bpath\s*=");
    for m in attr_re.find_iter(&code) {
        let bracket = m.end() - 1;
        let Some(close) = rust_source::matching_delimiter(&code, bracket, b'[', b']') else {
            continue;
        };
        for pm in path_re.find_iter(&code[bracket + 1..close]) {
            let eq_end = bracket + 1 + pm.end();
            let pos = rust_source::skip_space(&no_comments, eq_end);
            if pos < close
                && let Some(lit) = literals.get(&pos)
            {
                record(bracket + 1 + pm.start(), &file_dir, lit, false, false);
            }
        }
    }

    // 3. Build-time and test-time filesystem / path calls (`../...` relative to the unit dir).
    let is_build_rs = rel == "build.rs";
    let call_re = re!(concat!(
        r"(?:",
        r"\bPath::new",
        r"|\bPathBuf::from",
        r"|\.\s*join",
        r"|\bfs::(?:read|read_to_string|read_dir|canonicalize|metadata|symlink_metadata|copy)",
        r"|\bFile::open",
        r"|\.\s*open",
        r"|\.\s*arg",
        r")\s*\("
    ));
    for m in call_re.find_iter(&code) {
        let open = m.end() - 1;
        let Some(close) = rust_source::matching_delimiter(&code, open, b'(', b')') else {
            continue;
        };
        for (s, e) in split_args(&code, open + 1, close) {
            if let Some(lit) = single_literal(&code, &no_comments, &literals, s, e)
                && lit.starts_with("..")
            {
                let dir_ok = is_build_rs || lit.ends_with('/') || lit.ends_with('\\');
                record(m.start(), &unit_dir, lit, dir_ok, !is_build_rs);
            }
        }
    }

    hits
}

fn unit_read_message(other: &str, raw: &str) -> String {
    format!(
        "reads unit `{other}` ({raw}); declare it in `{UNIT_READS}` \
         and update `units/lander/src/past.rs`"
    )
}

/// A file of a unit that must be there and of the right form.
fn form(
    out: &mut Report,
    head: &dyn Source,
    unit: &str,
    file: &str,
    rule: &'static str,
    read: impl Fn(&str) -> Result<Recipe, crate::recipe::RecipeError>,
) -> Result<Option<Recipe>> {
    let path = format!("units/{unit}/{file}");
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
            if recipe.unit.as_deref().is_some_and(|u| u != unit) {
                out.push(Finding::new(
                    rule,
                    path,
                    format!("`unit` is not its directory's, {unit:?}"),
                ));
            }
            Ok(Some(recipe))
        }
    }
}

pub fn check(input: &Input) -> Result<Report> {
    let head = input.head.as_ref();
    let paths = head.paths()?;
    let mut out = Report::new("units");
    let tracked: BTreeSet<&str> = paths.iter().map(String::as_str).collect();
    let units: BTreeSet<&str> = paths
        .iter()
        .filter_map(|p| p.strip_prefix("units/")?.split_once('/').map(|(u, _)| u))
        .collect();
    // Every contract by id, and the ids that every unit shares (`contracts/common/`).
    let mut ids = BTreeSet::new();
    let mut common = BTreeSet::new();
    for (dir, id) in paths.iter().filter_map(|p| contract_id(p)) {
        ids.insert(id);
        if dir == "common" {
            common.insert(id);
        }
    }
    let mut parsed: BTreeMap<&str, UnitToml> = BTreeMap::new();
    for &unit in &units {
        let path = format!("units/{unit}/unit.toml");
        match head.read(&path)? {
            None => out.push(Finding::new("unit-toml", path, "unit.toml is missing")),
            Some(text) => match unit_toml(unit, &text) {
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
        let recipe = form(&mut out, head, unit, "recipe.toml", "recipe", Recipe::parse)?;
        if let Some(recipe) = recipe {
            recipes.insert(unit, recipe);
        }
        form(
            &mut out,
            head,
            unit,
            "tests.toml",
            "tests",
            Recipe::parse_tests,
        )?;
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
        let missing: Vec<&str> = required
            .iter()
            .filter(|&(_, &(os, arch))| {
                !platform_left_out(recipe, os, arch)
                    && !builds_platform(recipe, unit, os, arch, &tracked)
            })
            .map(|(&name, _)| name)
            .collect();
        if !missing.is_empty() {
            out.push(Finding::new(
                "recipe",
                format!("units/{unit}/recipe.toml"),
                format!(
                    "no step builds on {} and none is recorded in `left_out`",
                    missing.join(", ")
                ),
            ));
        }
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
        // Without it, a lint error in these tests lands and v2's gate then fails on main
        // (hgl-ai#4320). A unit.toml that cannot be read has a finding of its own.
        if let Some(toml) = parsed.get(unit)
            && head
                .read(&format!("units/{unit}/Cargo.toml"))?
                .is_some_and(|manifest| has_integration(&manifest))
        {
            if toml.platforms.is_empty() {
                out.push(Finding::new(
                    "unit-toml",
                    format!("units/{unit}/unit.toml"),
                    "`platforms` is empty: no build lints the integration tests",
                ));
            }
            let without: Vec<&str> = toml
                .platforms
                .iter()
                .map(String::as_str)
                .filter(|p| {
                    !missing.contains(p)
                        && platform(p).is_some_and(|(os, arch)| {
                            has_pr_step(recipe, os, arch)
                                && !lints_every_feature(recipe, (os, arch))
                        })
                })
                .collect();
            if !without.is_empty() {
                out.push(Finding::new(
                    "recipe",
                    format!("units/{unit}/recipe.toml"),
                    format!(
                        "no step lints the integration tests and fails with the lint on {}: \
                         run `{LINT}` in a step of its own, with no `env` in the step or the recipe",
                        without.join(", ")
                    ),
                ));
            }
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
    // Rule 3: the locks of the kit and of each unit that has a manifest.
    let mut locks_of: Vec<String> = Vec::new();
    if tracked.contains("kit/Cargo.toml") {
        locks_of.push("kit/Cargo.lock".into());
    }
    for &unit in &units {
        if tracked.contains(format!("units/{unit}/Cargo.toml").as_str()) {
            locks_of.push(format!("units/{unit}/Cargo.lock"));
        }
    }
    if !locks_of.is_empty() {
        let known = match head.read("Cargo.lock")? {
            None => {
                out.push(Finding::new(
                    "lock-source",
                    "Cargo.lock",
                    "the root lock is missing",
                ));
                None
            }
            Some(text) => match locks::sourced(&text) {
                Ok(known) => Some(known),
                Err(message) => {
                    out.push(Finding::new("lock-source", "Cargo.lock", message));
                    None
                }
            },
        };
        let mut read = Vec::new();
        for lock in locks_of {
            match head.read(&lock)? {
                None => out.push(Finding::new(
                    "lock-source",
                    &lock,
                    "missing; a v3 package keeps its own lock file",
                )),
                Some(text) => {
                    if let Some(known) = &known {
                        out.extend(locks::lock_errors(&lock, &text, known));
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
        if rel == "Cargo.toml" {
            let unit_dir = ["units", unit];
            for raw in cargo_manifest_paths(&text) {
                if let Some(parts) = resolve_repo_path(&unit_dir, &raw)
                    && let Some(other) = referenced_unit(&parts, unit, &units, true, false)
                    && !declared(unit, other)
                {
                    let msg = unit_read_message(other, &raw);
                    out.push(Finding::new("unit-read", path, msg));
                }
            }
        } else {
            for (line, other, raw) in rust_unit_reads(path, unit, rel, &text, &units) {
                if !declared(unit, &other) {
                    let msg = unit_read_message(&other, &raw);
                    out.push(Finding::new("unit-read", path, msg).at(line));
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
            "name = [",
        ] {
            let found: Vec<_> = judged(with(at, Some(bad)))
                .into_iter()
                .filter(|(rule, _)| *rule == "unit-toml")
                .collect();
            assert_eq!(found, std::slice::from_ref(&rule), "{bad}");
        }
        let ok = "name = \"tree\"\njob = \"x\"\nplatforms = []\nprovides = [\"evt.tree.changed.v1\"]\nmore = 1\n";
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
        const FULL: &str = "cargo clippy --all-targets --all-features --locked -- -D warnings";
        let judge = |manifest: &str, step: &str| {
            let recipe = format!("repo = \"r\"\n[[step]]\nname = \"clippy\"\n{step}\n");
            let mut tree = with("units/tree/recipe.toml", Some(&recipe));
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
        let found = [("recipe", "units/tree/recipe.toml".to_owned())];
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
        const FULL: &str = "cargo clippy --all-targets --all-features --locked -- -D warnings";
        // The messages of the findings, where each step after the first has the lint.
        let judge = |platforms: &str, steps: &[&str]| {
            let mut recipe =
                format!("repo = \"r\"\n[[step]]\nname = \"clippy\"\nrun = \"{PLAIN}\"\n");
            for (n, only) in steps.iter().enumerate() {
                recipe += &format!("[[step]]\nname = \"full-{n}\"\nrun = \"{FULL}\"\n{only}\n");
            }
            let mut tree = with("units/tree/recipe.toml", Some(&recipe));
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
        // With no root lock, no lock can be judged.
        assert_eq!(
            judged(with("Cargo.lock", None)),
            [("lock-source", "Cargo.lock".to_owned())]
        );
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
        set(&mut integ, "units/tree/recipe.toml", &lint_left_out);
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
            set(&mut mem, "units/tree/recipe.toml", &bypass);
            assert_eq!(
                judged(mem),
                [("recipe", "units/tree/recipe.toml".to_owned())],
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
                judged(make(&recipe)),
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
        // Undeclared `include_str!` reaching another unit (both an existing unit and an
        // unlisted name) fails with `unit-read`.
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
                "include!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/../cap/part.rs\"));\n",
                "`cap`",
            ),
            (
                "units/tree/src/lib.rs",
                "#[path = \"../../cap/src/part.rs\"]\nmod part;\n",
                "`cap`",
            ),
            (
                "units/tree/build.rs",
                "fn main() { let _ = std::path::Path::new(\"../cap/unit.toml\"); }\n",
                "`cap`",
            ),
            (
                "units/tree/tests/integration.rs",
                "fn t() { let _ = std::fs::canonicalize(\"../cap/unit.toml\"); }\n",
                "`cap`",
            ),
            (
                "units/tree/tests/integration.rs",
                "fn t(here: &std::path::Path) { let _ = here.join(\"../cap/helper\"); }\n",
                "`cap`",
            ),
            (
                "units/tree/tests/integration.rs",
                "fn t(mut cmd: std::process::Command) { cmd.arg(\"../cap/Cargo.toml\"); }\n",
                "`cap`",
            ),
            (
                "units/tree/Cargo.toml",
                "[package]\n[dependencies]\ncap = { path = \"../cap\" }\n",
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
            let found = findings(mem);
            assert_eq!(found.len(), 1, "{file}: {body} -> {found:?}");
            assert_eq!(found[0].0, "unit-read", "{found:?}");
            assert_eq!(found[0].1, file, "{found:?}");
            assert!(found[0].2.contains(want_target), "{found:?}");
        }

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
             include!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/../cap/part.rs\"));\n\
             #[path = \"../../cap/src/part.rs\"]\nmod part;\n",
        );
        set(
            &mut declared,
            "units/tree/build.rs",
            "fn main() { let _ = std::path::Path::new(\"../cap/unit.toml\"); }\n",
        );
        set(
            &mut declared,
            "units/tree/tests/integration.rs",
            "fn t(here: &std::path::Path, mut cmd: std::process::Command) {\n\
             let _ = std::fs::canonicalize(\"../cap/unit.toml\");\n\
             let _ = here.join(\"../cap/helper\");\n\
             cmd.arg(\"../cap/Cargo.toml\");\n}\n",
        );
        set(
            &mut declared,
            "units/tree/Cargo.toml",
            "[package]\n[dependencies]\ncap = { path = \"../cap\" }\n",
        );
        assert_eq!(judged(declared), []);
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
            "fn main() {\n\
             let _ = std::path::Path::new(\"../../contracts\");\n\
             let _ = std::path::Path::new(\"../../kit/src\");\n\
             let _ = std::path::Path::new(\"../tree/unit.toml\");\n\
             }\n",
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
             fn tempdir_join(work: &std::path::Path) { let _ = work.join(\"../out/s\"); }\n",
        );
        assert_eq!(judged(mem), []);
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
        let known: BTreeSet<&str> = [
            "builder", "cap", "deploy", "install", "release", "rules", "seat-agy", "tester",
        ]
        .into_iter()
        .collect();
        let allowed = unit_reads(include_str!("../unit-reads.tsv"), &known, &mut out);
        assert!(out.findings().is_empty(), "{:?}", out.findings());
        assert!(allowed["install"].contains("rules"));
        assert!(allowed["install"].contains("release"));
        assert!(allowed["install"].contains("deploy"));
        assert!(allowed["install"].contains("seat-agy"));
        assert!(allowed["tester"].contains("builder"));
        assert!(allowed["tester"].contains("cap"));
    }
}
