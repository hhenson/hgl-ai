//! Indexes and loads JSON Schema files under a `contracts/` directory, resolving relative
//! `$ref` pointers without leaving `contracts_dir`.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;

pub(crate) const MAX_DEPTH: usize = 64;

/// A loaded schema tree under one `contracts/` root.
pub(crate) struct Store {
    root: PathBuf,
    ids: BTreeMap<String, PathBuf>,
    files: BTreeMap<PathBuf, Arc<Value>>,
    loaded: BTreeSet<PathBuf>,
}

impl Store {
    /// Index every `<id>.schema.json` recursively under `contracts_dir`.
    pub(crate) fn open(contracts_dir: &Path) -> io::Result<Self> {
        let root = std::fs::canonicalize(contracts_dir)?;
        let mut ids = BTreeMap::new();
        let mut stack = vec![root.clone()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir)? {
                let entry = entry?;
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                if !path.is_file() {
                    continue;
                }
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                let Some(id) = name.strip_suffix(".schema.json") else {
                    continue;
                };
                let canonical = std::fs::canonicalize(&path)?;
                if let Some(first) = ids.insert(id.to_owned(), canonical.clone()) {
                    return Err(io::Error::new(
                        ErrorKind::InvalidData,
                        format!(
                            "contract {id} appears in {} and {}",
                            first.display(),
                            canonical.display()
                        ),
                    ));
                }
            }
        }
        Ok(Self {
            root,
            ids,
            files: BTreeMap::new(),
            loaded: BTreeSet::new(),
        })
    }

    /// All contract ids indexed in `contracts_dir`, sorted.
    pub(crate) fn all_ids(&self) -> Vec<String> {
        self.ids.keys().cloned().collect()
    }

    /// Canonical path of the schema for `id`.
    pub(crate) fn path_of(&self, id: &str) -> io::Result<PathBuf> {
        self.ids.get(id).cloned().ok_or_else(|| {
            io::Error::new(
                ErrorKind::NotFound,
                format!("contract {id} not found under {}", self.root.display()),
            )
        })
    }

    /// Every schema file loaded so far, in sorted order.
    pub(crate) fn loaded_files(&self) -> BTreeSet<PathBuf> {
        self.loaded.clone()
    }

    /// Load and cache a JSON schema file under `self.root`.
    pub(crate) fn load(&mut self, path: &Path) -> io::Result<(PathBuf, Arc<Value>)> {
        let canonical = std::fs::canonicalize(path)?;
        if !canonical.starts_with(&self.root) {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                format!(
                    "$ref target {} escapes contracts root {}",
                    canonical.display(),
                    self.root.display()
                ),
            ));
        }
        if let Some(v) = self.files.get(&canonical) {
            return Ok((canonical, Arc::clone(v)));
        }
        let text = std::fs::read_to_string(&canonical)?;
        let value: Value = serde_json::from_str(&text).map_err(|e| {
            io::Error::new(
                ErrorKind::InvalidData,
                format!("{}: {e}", canonical.display()),
            )
        })?;
        let arc = Arc::new(value);
        self.files.insert(canonical.clone(), Arc::clone(&arc));
        self.loaded.insert(canonical.clone());
        Ok((canonical, arc))
    }

    /// Resolve a `$ref` string relative to `from_file`.
    pub(crate) fn resolve(
        &mut self,
        from_file: &Path,
        reference: &str,
    ) -> io::Result<(PathBuf, Value)> {
        let (file_part, pointer) = reference.split_once('#').unwrap_or((reference, ""));
        let target_path = if file_part.is_empty() {
            from_file.to_owned()
        } else {
            from_file
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(file_part)
        };
        let (canonical, doc) = self.load(&target_path)?;
        let sub = if pointer.is_empty() {
            (*doc).clone()
        } else {
            doc.pointer(pointer).cloned().ok_or_else(|| {
                io::Error::new(
                    ErrorKind::InvalidData,
                    format!(
                        "{}: $ref {reference:?} names no schema at pointer {pointer:?}",
                        from_file.display()
                    ),
                )
            })?
        };
        Ok((canonical, sub))
    }
}
