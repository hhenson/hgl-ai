//! Builders deserialize the entire document before selecting steps for a platform.

use std::collections::BTreeSet;

use hgl_ai_proto::build::BuilderRecord;
use hgl_ai_proto::redact::single_line;
use serde::Serialize;

use super::live;

type Version = (u32, u32, u32);

// The last deployed schema before version reporting. Missing versions cannot
// establish support for any addition since that release.
const UNREPORTED: Version = (2026, 12, 8);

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
    pub fields: Vec<String>,
}

// The local parser has already validated types and nested tables. For each
// document and step key, check the first reader that accepts it. A new key
// without an entry must never be silently accepted by an older reader.
fn first_reader(section: &str, key: &str) -> Option<Version> {
    Some(match (section, key) {
        ("recipe", "repo" | "env" | "step")
        | (
            "step",
            "name" | "run" | "cwd" | "env" | "platforms" | "paths" | "memcap_gb" | "address_limit"
            | "time" | "parser" | "needs" | "artifacts" | "patterns",
        ) => (0, 0, 0),
        ("recipe", "source") => (2026, 12, 4),
        ("recipe", "git" | "generated" | "inert")
        | ("step", "on" | "cargo_group" | "macos_debug") => (2026, 12, 7),
        ("recipe", "flakes")
        | ("step", "parallel_safe" | "memory_per_job_mib" | "job_budget_mib") => (2026, 12, 9),
        _ => return None,
    })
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
    let document = toml::from_str::<toml::Table>(text)
        .map_err(|_| format!("cannot check recipe {repo} reader compatibility"))?;
    let steps = document
        .get("step")
        .and_then(toml::Value::as_array)
        .ok_or_else(|| format!("recipe {repo} has no steps"))?;
    let mut required = BTreeSet::new();
    for field in document.keys() {
        required.insert((field, first_reader("recipe", field)));
    }
    for step in steps {
        let table = step
            .as_table()
            .ok_or_else(|| format!("invalid recipe {repo} step"))?;
        for field in table.keys() {
            required.insert((field, first_reader("step", field)));
        }
    }
    let mut gaps = Vec::new();
    for builder in builders.iter().filter(|b| live(b, now)) {
        let version = hgl_ai_config::parse_version(&builder.running_version).unwrap_or(UNREPORTED);
        let fields: Vec<_> = required
            .iter()
            .filter(|(_, since)| since.is_none_or(|min| version < min))
            .map(|(field, _)| (*field).clone())
            .collect();
        if !fields.is_empty() {
            gaps.push(OldReader {
                repo: repo.into(),
                builder: single_line(&builder.label, 80),
                version: reader_version(builder),
                fields,
            });
        }
    }
    if !allow_old_readers && !gaps.is_empty() {
        return Err(format!(
            "recipe {repo} was not activated\n{}\nupgrade the builders or explicitly override with --allow-old-readers",
            reader_diagnostics(&gaps)
        ));
    }
    Ok(gaps)
}

pub fn reader_diagnostics(gaps: &[OldReader]) -> String {
    gaps.iter()
        .map(|gap| {
            format!(
                "builder {} (version {}) cannot read recipe {} fields {}",
                gap.builder,
                gap.version,
                gap.repo,
                gap.fields.join(", ")
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}
