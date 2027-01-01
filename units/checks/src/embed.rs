//! What `build.rs` embeds in the test programs, so that a tester needs no checkout. The
//! build script includes this file; the library compiles it only for its tests.
//! No link is followed: an entry that is neither a directory nor a regular file is an
//! error that names it, never a file that silently goes missing.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use crate::link::is_link;

/// An embedded key uses Git separators, even when Cargo reads the file on Windows.
pub fn name(root: &Path, path: &Path) -> io::Result<String> {
    let relative = path.strip_prefix(root).map_err(io::Error::other)?;
    let text = relative
        .to_str()
        .ok_or_else(|| io::Error::other(format!("{}: not UTF-8", path.display())))?;
    Ok(text.replace(std::path::MAIN_SEPARATOR, "/"))
}

fn sorted(dir: &Path) -> io::Result<Vec<fs::DirEntry>> {
    let meta = fs::symlink_metadata(dir)?;
    if is_link(&meta) || !meta.is_dir() {
        return Err(not_regular(dir));
    }
    let mut entries = fs::read_dir(dir)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(|e| e.file_name());
    #[cfg(windows)]
    for entry in &entries {
        if is_link(&entry.metadata()?) {
            return Err(not_regular(&entry.path()));
        }
    }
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

fn matches(path: &Path, extensions: &[&str]) -> bool {
    path.extension()
        .and_then(|s| s.to_str())
        .is_some_and(|x| extensions.contains(&x))
}

fn walk(dir: &Path, extensions: &[&str], recurse: bool, out: &mut Vec<PathBuf>) -> io::Result<()> {
    for e in sorted(dir)? {
        let path = e.path();
        let ty = e.file_type()?;
        if ty.is_dir() {
            // A directory with an input's name would hide that input.
            if matches(&path, extensions) {
                return Err(io::Error::other(format!(
                    "{}: a directory with the name of an input",
                    path.display()
                )));
            }
            if recurse {
                walk(&path, extensions, recurse, out)?;
            }
        } else if !ty.is_file() {
            return Err(not_regular(&path));
        } else if matches(&path, extensions) {
            out.push(path);
        }
    }
    Ok(())
}

/// The integration test sources Cargo finds by itself in `tests/` (`NAME.rs` and
/// `NAME/main.rs`, leaving out names that start with a dot, as Cargo does), as
/// `tests/...` paths, sorted as paths. Any other entry that is neither a directory nor a
/// regular file is an error, as in `data_files`: Cargo would follow a link.
pub fn test_sources(dir: &Path) -> io::Result<Vec<String>> {
    let mut out = Vec::new();
    for e in sorted(dir)? {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let ty = e.file_type()?;
        if ty.is_dir() {
            let main = e.path().join("main.rs");
            match fs::symlink_metadata(&main) {
                Ok(meta) if !is_link(&meta) && meta.is_file() => {
                    out.push(format!("tests/{name}/main.rs"))
                }
                Ok(_) => return Err(not_regular(&main)),
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        } else if !ty.is_file() {
            return Err(not_regular(&e.path()));
        } else if name.ends_with(".rs") {
            out.push(format!("tests/{name}"));
        }
    }
    out.sort();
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
        files.iter().map(|f| name(root, f).unwrap()).collect()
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

    #[cfg(unix)]
    #[test]
    fn a_linked_input_root_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        fs::create_dir(&real).unwrap();
        let file = real.join("one.json");
        fs::write(&file, "{}").unwrap();
        let linked = dir.path().join("linked");
        std::os::unix::fs::symlink(&real, &linked).unwrap();
        assert_eq!(data_files(&real, &["json"], true).unwrap(), [file]);
        assert!(test_sources(&real).unwrap().is_empty());
        for err in [
            data_files(&linked, &["json"], true).unwrap_err(),
            test_sources(&linked).unwrap_err(),
        ] {
            assert!(
                err.to_string()
                    .starts_with(&format!("{}: ", linked.display())),
                "{err}"
            );
        }
    }

    #[test]
    fn a_directory_with_an_inputs_name_is_an_error_that_names_it() {
        for (dir, recurse) in [("a/b/extra.json", true), ("extra.toml", false)] {
            let tree = tree();
            let path = tree.path().join(dir.split('/').collect::<PathBuf>());
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("README.md"), "").unwrap();
            let err = data_files(tree.path(), &["json", "toml"], recurse).unwrap_err();
            assert!(
                err.to_string()
                    .starts_with(&format!("{}: ", path.display())),
                "{dir}: {err}"
            );
        }
    }

    #[test]
    fn test_sources_are_what_cargo_discovers() {
        let dir = tempfile::tempdir().unwrap();
        for file in [
            "one.rs",
            "suite/main.rs",
            "suite-extra.rs",
            "support/mod.rs",
            "data.json",
            ".hidden.rs",
            ".local/main.rs",
        ] {
            let path = dir.path().join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        }
        // Sorted as the paths are, as the manifest's are sorted: `-` before `/`.
        assert_eq!(
            test_sources(dir.path()).unwrap(),
            [
                "tests/one.rs",
                "tests/suite-extra.rs",
                "tests/suite/main.rs"
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_test_source_that_is_no_regular_file_is_an_error_that_names_it() {
        use std::os::unix::fs::symlink;
        type Make = fn(&Path);
        let cases: [(&str, Make); 6] = [
            ("suite", |at| symlink("real", at).unwrap()),
            ("extra.rs", |at| symlink("one.rs", at).unwrap()),
            ("gone.rs", |at| symlink("missing.rs", at).unwrap()),
            ("more/main.rs", |at| symlink("../one.rs", at).unwrap()),
            ("more/main.rs", |at| symlink("missing.rs", at).unwrap()),
            ("more/main.rs", |at| fs::create_dir(at).unwrap()),
        ];
        let tests = || {
            let dir = tempfile::tempdir().unwrap();
            for name in ["real", "more"] {
                fs::create_dir(dir.path().join(name)).unwrap();
            }
            for file in ["one.rs", "real/main.rs"] {
                fs::write(dir.path().join(file), "").unwrap();
            }
            dir
        };
        assert_eq!(
            test_sources(tests().path()).unwrap(),
            ["tests/one.rs", "tests/real/main.rs"]
        );
        for (name, make) in cases {
            let dir = tests();
            let path = dir.path().join(name);
            make(&path);
            let err = test_sources(dir.path()).unwrap_err().to_string();
            assert!(err.starts_with(&format!("{}: ", path.display())), "{err}");
        }
    }
}
