//! The checks of `ci/v3-gate.sh` that read files (hgl-ai#2382): the contracts
//! parse and have examples, and a v3 lock file takes the root lock's packages.
//! The script owns which targets run; `units/README.md` states the rules.

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};

use crate::common::report;

const CONTRACTS: &str = "contracts";
const SCHEMA: &str = ".schema.json";

/// Every JSON file under `contracts/` parses, and each `<id>.schema.json` has a
/// `<id>.examples/ok` and a `<id>.examples/bad` directory with a `.json` file each.
pub(crate) fn contracts(root: &Path) -> Result<u8> {
    let errors = contract_errors(root)?;
    for error in &errors {
        eprintln!("{error}");
    }
    Ok(report("v3 contracts", &errors))
}

fn contract_errors(root: &Path) -> Result<Vec<String>> {
    let dir = root.join(CONTRACTS);
    let mut files = vec![];
    // The check is asked for by name, so a tree without contracts/ fails it; the
    // script leaves out an early tree that has none.
    if !dir.is_dir() {
        return Ok(vec![format!("{CONTRACTS}/: missing")]);
    }
    walk(&dir, &mut files)?;
    let rel = |path: &Path| {
        path.strip_prefix(root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/")
    };
    let mut errors = vec![];
    let mut schemas = 0;
    for file in &files {
        let name = rel(file);
        if !name.ends_with(".json") {
            continue;
        }
        let text = fs::read_to_string(file).with_context(|| format!("read {name}"))?;
        if let Err(error) = serde_json::from_str::<serde_json::Value>(&text) {
            errors.push(format!("{name}: does not parse as JSON: {error}"));
        }
        let Some(id) = name.strip_suffix(SCHEMA) else {
            continue;
        };
        schemas += 1;
        for kind in ["ok", "bad"] {
            let examples = root.join(format!("{id}.examples/{kind}"));
            let found = files.iter().any(|f| {
                f.parent() == Some(examples.as_path()) && f.extension().is_some_and(|e| e == "json")
            });
            if !found {
                errors.push(format!(
                    "{name}: no {kind} example in {id}.examples/{kind}/"
                ));
            }
        }
    }
    println!("v3 contracts: {schemas} schemas, {} files", files.len());
    Ok(errors)
}

fn walk(dir: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    let mut entries = fs::read_dir(dir)
        .with_context(|| format!("read {}", dir.display()))?
        .collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            walk(&path, files)?;
        } else {
            files.push(path);
        }
    }
    Ok(())
}

/// Rule 3 of hgl-ai#2379: each entry of `locks` with a `source` is in the root
/// `Cargo.lock`, with that name, version and source.
pub(crate) fn locks(root: &Path, locks: &[String]) -> Result<u8> {
    let read =
        |path: &str| fs::read_to_string(root.join(path)).with_context(|| format!("read {path}"));
    let known = sourced(&read("Cargo.lock")?).map_err(|e| anyhow::anyhow!("Cargo.lock: {e}"))?;
    let mut errors = vec![];
    for lock in locks {
        match fs::read_to_string(root.join(lock)) {
            Ok(text) => errors.extend(lock_errors(lock, &text, &known)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                errors.push(format!(
                    "{lock}: missing; a v3 package keeps its own lock file"
                ));
            }
            Err(error) => return Err(error).with_context(|| format!("read {lock}")),
        }
    }
    for error in &errors {
        eprintln!("{error}");
    }
    Ok(report("v3 locks", &errors))
}

type Package = (String, String, String);

fn lock_errors(lock: &str, text: &str, known: &BTreeSet<Package>) -> Vec<String> {
    match sourced(text) {
        Err(error) => vec![format!("{lock}: {error}")],
        Ok(found) => found
            .difference(known)
            .map(|(name, version, source)| {
                format!(
                    "{lock}: {name} {version} ({source}) is not in the root Cargo.lock; \
                     a package that v2 does not have needs a change to v2 first"
                )
            })
            .collect(),
    }
}

/// The `[[package]]` entries of a lock file that have a `source`. Copied from the
/// head of `cargo_gaps` (crates/seatbelt/src/deps.rs): every package needs a name and
/// a version, and one without a source is a path package. Its registry, HTTPS and
/// fetch-cache checks are the fetch's, and stay there; its messages drop the
/// `Cargo.lock:` prefix, since the caller names the lock.
fn sourced(lock: &str) -> Result<BTreeSet<Package>, String> {
    let doc: toml::Table = lock
        .parse()
        .map_err(|e: toml::de::Error| format!("does not parse: {}", e.message()))?;
    let packages = match doc.get("package") {
        None => return Ok(BTreeSet::new()),
        Some(toml::Value::Array(a)) => a,
        Some(_) => return Err("`package` is not an array".into()),
    };
    let mut found = BTreeSet::new();
    for p in packages {
        let field = |k: &str| p.get(k).and_then(toml::Value::as_str);
        let (Some(name), Some(version)) = (field("name"), field("version")) else {
            return Err("a package without a name or version".into());
        };
        let Some(source) = field("source") else {
            continue;
        };
        found.insert((name.to_owned(), version.to_owned(), source.to_owned()));
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    const REGISTRY: &str = "registry+https://github.com/rust-lang/crates.io-index";

    fn lock(entries: &[(&str, &str, Option<&str>)]) -> String {
        let mut text = String::from("version = 4\n");
        for (name, version, source) in entries {
            text += &format!("\n[[package]]\nname = \"{name}\"\nversion = \"{version}\"\n");
            if let Some(source) = source {
                text += &format!("source = \"{source}\"\n");
            }
        }
        text
    }

    #[test]
    fn a_lock_takes_only_the_root_locks_packages() {
        let root = sourced(&lock(&[
            ("serde", "1.0.200", Some(REGISTRY)),
            ("hgl-ai-ci", "1.0.0", None),
        ]))
        .unwrap();
        let unit = lock(&[
            ("demo", "0.1.0", None),
            ("serde", "1.0.200", Some(REGISTRY)),
        ]);
        assert!(lock_errors("units/demo/Cargo.lock", &unit, &root).is_empty());
        for (entry, source) in [
            (("serde", "1.0.201"), REGISTRY),
            (("anyhow", "1.0.0"), REGISTRY),
            (
                ("serde", "1.0.200"),
                "git+https://example.invalid/serde?rev=1#1",
            ),
        ] {
            let unit = lock(&[("demo", "0.1.0", None), (entry.0, entry.1, Some(source))]);
            let errors = lock_errors("units/demo/Cargo.lock", &unit, &root);
            assert_eq!(errors.len(), 1, "{entry:?}");
            assert!(
                errors[0].starts_with(&format!("units/demo/Cargo.lock: {} {}", entry.0, entry.1)),
                "{errors:?}"
            );
        }
        let errors = lock_errors("kit/Cargo.lock", "[[package]\n", &root);
        assert!(
            errors[0].starts_with("kit/Cargo.lock: does not parse"),
            "{errors:?}"
        );
        let errors = lock_errors("kit/Cargo.lock", "[[package]]\nname = \"kit\"\n", &root);
        assert_eq!(
            errors,
            ["kit/Cargo.lock: a package without a name or version"]
        );
    }

    fn tree<P: AsRef<str>>(files: &[(P, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (path, text) in files {
            let file = dir.path().join(path.as_ref());
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
        }
        dir
    }

    #[test]
    fn each_contract_parses_and_has_an_ok_and_a_bad_example() {
        let id = "contracts/demo/evt.demo.done.v1";
        let complete = [
            (format!("{id}.schema.json"), "{}"),
            (format!("{id}.examples/ok/one.json"), "{}"),
            (format!("{id}.examples/bad/one.json"), "[]"),
            ("contracts/demo/hub.toml".into(), "unit = 'demo'"),
        ];
        assert!(contract_errors(tree(&complete).path()).unwrap().is_empty());
        assert_eq!(
            contract_errors(tree::<&str>(&[]).path()).unwrap(),
            ["contracts/: missing"]
        );
        let errors = contract_errors(tree(&complete[..2]).path()).unwrap();
        assert_eq!(
            errors,
            [format!(
                "{id}.schema.json: no bad example in {id}.examples/bad/"
            )]
        );
        let mut broken = complete.to_vec();
        broken[2].1 = "{";
        let errors = contract_errors(tree(&broken).path()).unwrap();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].starts_with(&format!("{id}.examples/bad/one.json: does not parse")));
        // An example only in a nested directory is not one of the contract's examples.
        let nested = [
            complete[0].clone(),
            (format!("{id}.examples/ok/more/one.json"), "{}"),
            complete[2].clone(),
        ];
        let errors = contract_errors(tree(&nested).path()).unwrap();
        assert_eq!(
            errors,
            [format!(
                "{id}.schema.json: no ok example in {id}.examples/ok/"
            )]
        );
    }
}
