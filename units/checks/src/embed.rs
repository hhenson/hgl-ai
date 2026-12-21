//! What `build.rs` embeds in the test programs, so that a tester needs no checkout. The
//! build script includes this file; the library compiles it only for its tests.
//! No link is followed: an entry that is neither a directory nor a regular file is an
//! error that names it, never a file that silently goes missing.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

fn sorted(dir: &Path) -> io::Result<Vec<fs::DirEntry>> {
    let mut entries = fs::read_dir(dir)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(|e| e.file_name());
    Ok(entries)
}

fn not_regular(path: &Path) -> io::Error {
    io::Error::other(format!(
        "{}: neither a directory nor a regular file",
        path.display()
    ))
}

/// The files under `dir` with one of `extensions`, sorted, below its subdirectories too
/// when `recurse`.
pub fn data_files(dir: &Path, extensions: &[&str], recurse: bool) -> io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    walk(dir, extensions, recurse, &mut out)?;
    Ok(out)
}

fn walk(dir: &Path, extensions: &[&str], recurse: bool, out: &mut Vec<PathBuf>) -> io::Result<()> {
    for e in sorted(dir)? {
        let path = e.path();
        let ty = e.file_type()?;
        if ty.is_dir() {
            if recurse {
                walk(&path, extensions, recurse, out)?;
            }
        } else if !ty.is_file() {
            return Err(not_regular(&path));
        } else if path
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|x| extensions.contains(&x))
        {
            out.push(path);
        }
    }
    Ok(())
}

/// The integration test sources Cargo finds by itself in `tests/` (`NAME.rs` and
/// `NAME/main.rs`), as `tests/...` paths, sorted.
pub fn test_sources(dir: &Path) -> io::Result<Vec<String>> {
    let mut out = Vec::new();
    for e in sorted(dir)? {
        let name = e.file_name().to_string_lossy().into_owned();
        if e.file_type()?.is_dir() {
            if e.path().join("main.rs").exists() {
                out.push(format!("tests/{name}/main.rs"));
            }
        } else if name.ends_with(".rs") {
            out.push(format!("tests/{name}"));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for file in ["a/one.json", "a/b/two.toml", "a/notes.md", "three.toml"] {
            let path = dir.path().join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "{}").unwrap();
        }
        dir
    }

    fn names(root: &Path, files: Vec<PathBuf>) -> Vec<String> {
        files
            .iter()
            .map(|f| f.strip_prefix(root).unwrap().display().to_string())
            .collect()
    }

    #[test]
    fn data_files_are_the_matching_regular_files() {
        let dir = tree();
        let root = dir.path();
        let all = data_files(root, &["json", "toml"], true).unwrap();
        assert_eq!(
            names(root, all),
            ["a/b/two.toml", "a/one.json", "three.toml"]
        );
        let top = data_files(root, &["toml"], false).unwrap();
        assert_eq!(names(root, top), ["three.toml"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_an_error_that_names_it_even_when_it_resolves() {
        use std::os::unix::fs::symlink;
        for (link, to) in [
            ("a/b/gone.json", "missing.json"),
            ("a/b/kept.json", "two.toml"),
            ("a/linked", "b"),
            ("four.toml", "three.toml"),
        ] {
            let dir = tree();
            let path = dir.path().join(link);
            symlink(to, &path).unwrap();
            let err = data_files(dir.path(), &["json", "toml"], true).unwrap_err();
            assert!(
                err.to_string()
                    .starts_with(&format!("{}: ", path.display())),
                "{link}: {err}"
            );
        }
    }

    #[test]
    fn test_sources_are_what_cargo_discovers() {
        let dir = tempfile::tempdir().unwrap();
        for file in ["one.rs", "suite/main.rs", "support/mod.rs", "data.json"] {
            let path = dir.path().join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        }
        assert_eq!(
            test_sources(dir.path()).unwrap(),
            ["tests/one.rs", "tests/suite/main.rs"]
        );
    }
}
