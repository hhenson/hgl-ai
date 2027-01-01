//! The contracts that this program was built with: each schema and each `hub.toml` of the
//! tree's `contracts/`, in the program itself (hgl-ai#4083). `Contracts::built` and
//! `Layout::built` open them. So an old and a new version of a unit on one host each read
//! their own.

use std::path::{Component, Path, PathBuf};

/// Each file by its path from the root of the tree, `contracts/<unit>/<file>`, in order.
static FILES: &[(&str, &str)] = include!(concat!(env!("OUT_DIR"), "/contracts.rs"));

/// Each file: its path in the tree, which names it and is no path of this host, and its text.
pub(crate) fn files() -> impl Iterator<Item = (&'static str, &'static str)> {
    FILES.iter().copied()
}

/// Each schema: its contract's id and its path in the tree.
pub(crate) fn schemas() -> impl Iterator<Item = (&'static str, &'static str)> {
    files().filter_map(|(path, _)| {
        let id = path.strip_suffix(".schema.json")?.rsplit('/').next()?;
        Some((id, path))
    })
}

/// The path of the file that `path` names, with its `..` taken out: the one key of a file.
pub(crate) fn resolve(path: &Path) -> Result<PathBuf, String> {
    let missing = || format!("{}: not built into this program", path.display());
    let mut parts: Vec<&str> = Vec::new();
    for part in path.components() {
        match part {
            Component::Normal(p) => parts.push(p.to_str().ok_or_else(missing)?),
            Component::ParentDir => drop(parts.pop().ok_or_else(missing)?),
            Component::CurDir => {}
            Component::RootDir | Component::Prefix(_) => return Err(missing()),
        }
    }
    let name = parts.join("/");
    let at = FILES.binary_search_by(|(p, _)| (*p).cmp(&name));
    at.map(|i| FILES[i].0.into()).map_err(|_| missing())
}

/// The text of the file at a path that [`resolve`] gave.
pub(crate) fn text(path: &Path) -> Result<&'static str, String> {
    let file = files().find(|(p, _)| Path::new(p) == path);
    file.map(|(_, text)| text)
        .ok_or_else(|| format!("{}: not built into this program", path.display()))
}
