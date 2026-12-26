//! Builders deserialize the entire document before selecting steps for a platform.

use std::collections::BTreeSet;

use crate::placement::BuilderRecord;
use crate::redact::single_line;
use serde::Serialize;

use super::live;

// Bump independently of the package version when a strict table gains a key.
// Old binaries report only their release, or nothing before 2026.12.9.
const ORIGINAL: u32 = 1;
const SOURCES: u32 = 2;
const WORKSPACE: u32 = 3;
const PARALLEL: u32 = 4;
const FLAKES: u32 = 5;
const CXX_CACHE: u32 = 6;
const RELEASE: u32 = 7;
const UNIT: u32 = 8;
// v2 reports 9 too, without the fields of `UNIT`: its 9 does not imply 8.
const MIN_JOBS: u32 = 9;
pub const RECIPE_SCHEMA: u32 = 10;

fn schema(builder: &BuilderRecord) -> u32 {
    let Some(version) = parse_version(&builder.running_version) else {
        // No proof of support beyond the last unversioned release, 2026.12.8.
        return builder.recipe_schema.unwrap_or(WORKSPACE).min(WORKSPACE);
    };
    builder.recipe_schema.unwrap_or(match version {
        v if v < (2026, 12, 4) => ORIGINAL,
        v if v < (2026, 12, 7) => SOURCES,
        v if v < (2026, 12, 9) => WORKSPACE,
        _ => FLAKES,
    })
}

pub fn reader_version(builder: &BuilderRecord) -> String {
    if builder.running_version.trim().is_empty() {
        "unreported".into()
    } else {
        single_line(&builder.running_version, 64)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OldReader {
    pub repo: String,
    pub builder: String,
    pub version: String,
    pub schema: u32,
    pub fields: Vec<String>,
}

// The local parser has already checked types. Unregistered fields fail closed.
fn first_reader(path: &str) -> Option<u32> {
    Some(match path {
        "repo"
        | "env"
        | "step"
        | "step.name"
        | "step.run"
        | "step.cwd"
        | "step.env"
        | "step.platforms"
        | "step.paths"
        | "step.memcap_gb"
        | "step.address_limit"
        | "step.time"
        | "step.parser"
        | "step.needs"
        | "step.artifacts"
        | "step.patterns"
        | "step.patterns.error"
        | "step.patterns.warning" => ORIGINAL,
        "source" | "source.name" | "source.url" | "source.sha256" => SOURCES,
        "git" | "git.name" | "git.repo" | "git.rev" | "git.cargo" | "generated"
        | "generated.step" | "generated.paths" | "inert" | "step.on" | "step.cargo_group"
        | "step.macos_debug" => WORKSPACE,
        "step.parallel_safe" | "step.memory_per_job_mib" | "step.job_budget_mib" => PARALLEL,
        "flakes" | "flakes.percent" | "flakes.min_runs" => FLAKES,
        "step.cxx_cache"
        | "step.cxx_cache.source"
        | "step.cxx_cache.mode"
        | "step.cxx_cache.direct" => CXX_CACHE,
        "release" | "release.paths" | "release.steps" => RELEASE,
        "unit" | "left_out" | "step.arch" | "step.package" | "step.target" => UNIT,
        s if s.starts_with("left_out.") => UNIT,
        "step.min_jobs" => MIN_JOBS,
        "step.jobs" => RECIPE_SCHEMA,
        _ => return None,
    })
}

fn collect_fields(table: &toml::Table, prefix: &str, fields: &mut BTreeSet<String>) {
    for (key, value) in table {
        let path = format!("{prefix}{key}");
        // Open maps contain user-chosen names or platform commands, not schema keys.
        if !matches!(path.as_str(), "env" | "step.env" | "step.run") {
            match value {
                toml::Value::Table(t) => collect_fields(t, &format!("{path}."), fields),
                toml::Value::Array(items) => {
                    for t in items.iter().filter_map(toml::Value::as_table) {
                        collect_fields(t, &format!("{path}."), fields);
                    }
                }
                _ => {}
            }
        }
        fields.insert(path);
    }
}

/// Check the original, already validated TOML. Re-serializing the typed recipe
/// would lose explicitly written defaults such as `parallel_safe = false`.
pub fn check_readers(
    repo: &str,
    text: &str,
    builders: &[BuilderRecord],
    now: i64,
    allow_old_readers: bool,
) -> Result<Vec<OldReader>, String> {
    let gaps = reader_gaps(repo, text, builders, now)?;
    if !allow_old_readers && !gaps.is_empty() {
        return Err(format!(
            "recipe {repo} was not activated\n{}\nupgrade the builders or explicitly override with --allow-old-readers",
            reader_diagnostics(&gaps)
        ));
    }
    Ok(gaps)
}

/// Keep incompatibilities separate from failures to inspect the document.
pub fn reader_gaps(
    repo: &str,
    text: &str,
    builders: &[BuilderRecord],
    now: i64,
) -> Result<Vec<OldReader>, String> {
    let document = toml::from_str::<toml::Table>(text)
        .map_err(|_| format!("cannot check recipe {repo} reader compatibility"))?;
    let mut required = BTreeSet::new();
    collect_fields(&document, "", &mut required);
    let mut gaps = Vec::new();
    for builder in builders.iter().filter(|b| live(b, now)) {
        let schema = schema(builder);
        let fields: Vec<_> = required
            .iter()
            .filter(|field| first_reader(field).is_none_or(|min| schema < min))
            .cloned()
            .collect();
        if !fields.is_empty() {
            gaps.push(OldReader {
                repo: repo.into(),
                builder: single_line(&builder.label, 80),
                version: reader_version(builder),
                schema,
                fields,
            });
        }
    }
    Ok(gaps)
}

pub fn reader_diagnostics(gaps: &[OldReader]) -> String {
    gaps.iter()
        .map(|gap| {
            format!(
                "builder {} (version {}, schema {}) cannot read recipe {} fields {}",
                gap.builder,
                gap.version,
                gap.schema,
                gap.repo,
                gap.fields.join(", ")
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}
pub fn parse_version(v: &str) -> Option<(u32, u32, u32)> {
    let core = v.trim().trim_start_matches('v');
    let core = core.split(['+', '-']).next()?;
    let mut it = core.split('.');
    let major = it.next()?.parse().ok()?;
    let minor = it.next()?.parse().ok()?;
    let patch = it.next()?.parse().ok()?;
    it.next().is_none().then_some((major, minor, patch))
}
