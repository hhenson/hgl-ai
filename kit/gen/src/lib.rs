//! Generates typed Rust contract readers from schemas under `contracts/` for the ids named
//! in a unit's `unit.toml`.
//!
//! A unit's `build.rs` calls [`contracts`], and its `src/contracts.rs` is one `include!` of
//! `concat!(env!("OUT_DIR"), "/contracts.rs")`. Only the ids that the unit's `unit.toml`
//! lists are generated, so a unit cannot read a contract it does not name.

use std::collections::BTreeSet;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

mod emit;
mod lower;
mod store;
mod unit_toml;

use store::Store;

/// Result of generating Rust code for a set of contracts.
#[derive(Debug)]
pub struct Generated {
    /// Complete Rust source text.
    pub code: String,
    /// Number of fields/values that fell back to `serde_json::Value`.
    pub value_fields: usize,
    /// Every schema file loaded while generating `code`.
    pub files: BTreeSet<PathBuf>,
}

/// Generate `$OUT_DIR/contracts.rs` for the contracts listed in `unit_toml` (`provides` and
/// `consumes`), using schemas under `contracts_dir`.
///
/// Emits `cargo:rerun-if-changed` lines for `unit_toml` and every schema file read, and prints
/// the count of fields that stayed `serde_json::Value`.
pub fn contracts(unit_toml: &Path, contracts_dir: &Path, out_dir: &Path) -> io::Result<()> {
    let text = std::fs::read_to_string(unit_toml)?;
    let parsed = unit_toml::parse(&text)?;
    let mut ids: BTreeSet<String> = BTreeSet::new();
    ids.extend(parsed.provides);
    ids.extend(parsed.consumes);
    let ids: Vec<String> = ids.into_iter().collect();

    let generated = generate_for_ids(&ids, contracts_dir, false)?;
    std::fs::create_dir_all(out_dir)?;
    std::fs::write(out_dir.join("contracts.rs"), &generated.code)?;

    println!("cargo:rerun-if-changed={}", unit_toml.display());
    for file in &generated.files {
        println!("cargo:rerun-if-changed={}", file.display());
    }
    eprintln!(
        "hgl-ai-kit-gen: {} contract(s), {} Value field(s)",
        ids.len(),
        generated.value_fields
    );
    Ok(())
}

/// Generate Rust types for every contract schema under `contracts_dir` into `out_file`,
/// including a `roundtrip` dispatch helper for contract verification tests.
#[allow(dead_code)] // Used by `kit/build.rs` for the kit's contract tests.
pub fn all_contracts(contracts_dir: &Path, out_file: &Path) -> io::Result<usize> {
    let store = Store::open(contracts_dir)?;
    let ids = store.all_ids();
    let generated = generate_for_ids(&ids, contracts_dir, true)?;
    if let Some(parent) = out_file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(out_file, &generated.code)?;
    Ok(generated.value_fields)
}

/// Pure code generation for an explicit list of contract ids (no Cargo directives written).
pub fn generate_for_ids(
    ids: &[String],
    contracts_dir: &Path,
    include_dispatch: bool,
) -> io::Result<Generated> {
    let mut store = Store::open(contracts_dir)?;
    let unique: BTreeSet<&str> = ids.iter().map(String::as_str).collect();
    let mut irs = Vec::with_capacity(unique.len());
    for id in unique {
        let (kind, version) = contract_kind_and_version(id)?;
        let path = store.path_of(id)?;
        let (canonical, doc) = store.load(&path)?;
        let ir = lower::lower_contract(&mut store, id, &kind, version, canonical, (*doc).clone())?;
        irs.push(ir);
    }
    let value_fields: usize = irs.iter().map(|c| c.value_fields).sum();
    let code = emit::emit_file(&irs, include_dispatch);
    Ok(Generated {
        code,
        value_fields,
        files: store.loaded_files(),
    })
}

/// Split a contract id into `(KIND, V)`:
/// - `evt.tester.verdict.v2` -> `("evt.tester.verdict", 2)`
/// - `override.lander.v1` -> `("req.lander.override", 1)`
fn contract_kind_and_version(id: &str) -> io::Result<(String, u32)> {
    let (stem, v_str) = id.rsplit_once(".v").ok_or_else(|| {
        io::Error::new(
            ErrorKind::InvalidData,
            format!("contract id {id:?} has no .v<N> version suffix"),
        )
    })?;
    let version: u32 = v_str.parse().map_err(|_| {
        io::Error::new(
            ErrorKind::InvalidData,
            format!("contract id {id:?} has invalid version {v_str:?}"),
        )
    })?;
    let kind = if let Some(unit) = stem.strip_prefix("override.") {
        format!("req.{unit}.override")
    } else {
        stem.to_owned()
    };
    Ok((kind, version))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_contract_kind_and_version() {
        assert_eq!(
            contract_kind_and_version("evt.tester.verdict.v2").unwrap(),
            ("evt.tester.verdict".into(), 2)
        );
        assert_eq!(
            contract_kind_and_version("override.lander.v3").unwrap(),
            ("req.lander.override".into(), 3)
        );
        assert_eq!(
            contract_kind_and_version("override.v2").unwrap(),
            ("override".into(), 2)
        );
        assert_eq!(
            contract_kind_and_version("doc.rules.v2").unwrap(),
            ("doc.rules".into(), 2)
        );
        assert!(contract_kind_and_version("no-version").is_err());
    }
}
