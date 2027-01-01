use super::super::tests::tree_workspace;
use super::*;
use std::time::Duration;

const ID: &str = "20270101-123541-0a1b2c";

/// Stands for the clone of a file, which not every file system has.
fn copy(mut from: &File, mut to: &File) -> io::Result<()> {
    io::copy(&mut from, &mut to).map(drop)
}

fn at(secs: u64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
}

fn write(path: &Path, text: &str, time: SystemTime) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
    File::open(path).unwrap().set_modified(time).unwrap();
}

fn modified(path: &Path) -> SystemTime {
    fs::symlink_metadata(path).unwrap().modified().unwrap()
}

fn index(rows: &[(&str, &str)]) -> BTreeMap<String, Source> {
    let text: String = rows
        .iter()
        .map(|(path, blob)| format!("100644 {blob} 0\t{path}\0"))
        .collect();
    listed(&text)
}

fn store(work: &Path) -> CxxStore {
    CxxStore::for_rust(work, "demo", 1 << 30)
}

/// A build's hold on the trial, with the sources as they are now.
fn begun(work: &Path, ws: &Workspace, rows: &[(&str, &str)]) -> RustSeed {
    let mut sources = index(rows);
    measure(Path::new(&ws.src), &mut sources);
    RustSeed {
        store: store(work),
        sources,
        note: None,
    }
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn entries(work: &Path) -> usize {
    let names = names(&store(work).root);
    names.iter().filter(|n| n.starts_with("entry-")).count()
}

#[test]
fn a_first_build_begins_with_the_folder_and_the_source_times_of_main() {
    let disk = tempfile::tempdir().unwrap();
    let work = disk.path().canonicalize().unwrap();
    let cancel = Cancel::default();
    let first = tree_workspace(&work, "demo#1");
    let (src, build) = (Path::new(&first.src), Path::new(&first.build));
    for name in ["a/same.rs", "a/changed.rs", "b/written.rs"] {
        write(&src.join(name), name, at(1_000));
    }
    let program = build.join("target/debug/hgl");
    write(&program, "program", at(2_000));
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink("hgl", build.join("target/debug/link")).unwrap();
    write(&build.join("native-cache/lib.a"), "native", at(2_001));
    let profile = build.join("groups/lint/intermediates/debug");
    write(&profile.join(".cargo-lock"), "", at(2_002));
    write(&profile.join("incremental/state"), "state", at(2_003));
    // A package of that name is no state.
    write(&profile.join("build/incremental/out"), "crate", at(2_004));
    for own in ["ccache", "cargo-home", "hgl-ai-sources", ID] {
        write(&build.join(own).join("file"), "own", at(2_005));
    }

    let rows = [
        ("a/same.rs", "1"),
        ("a/changed.rs", "2"),
        ("b/written.rs", "3"),
    ];
    let seed = begun(&work, &first, &rows);
    // A step writes a source after the build has begun.
    write(&src.join("b/written.rs"), "b/written.rs", at(3_000));
    let tree = "a".repeat(40);
    assert_eq!(
        seed.publish_with(&first, &tree, copy, &cancel).unwrap(),
        None
    );
    assert!(program.exists(), "the task keeps its own folder");
    // The same tree again is no second copy.
    let again = begun(&work, &first, &rows);
    assert_eq!(
        again.publish_with(&first, &tree, copy, &cancel).unwrap(),
        None
    );
    assert_eq!(entries(&work), 1);

    let (commit, other) = ("b".repeat(40), "c".repeat(40));
    let unlanded = format!("{commit} {other}");
    assert!(store(&work).select(&unlanded).unwrap().is_none());
    let landed = store(&work).select(&format!("{commit} {tree}"));
    let landed = landed.unwrap().unwrap();

    let next = tree_workspace(&work, "demo#2");
    let (src, build) = (Path::new(&next.src), Path::new(&next.build));
    for (name, text) in [("same", "a/same.rs"), ("changed", "new")] {
        write(&src.join(format!("a/{name}.rs")), text, at(9_000));
    }
    write(&src.join("b/written.rs"), "b/written.rs", at(9_000));
    write(&build.join("cargo-home/file"), "mine", at(9_000));
    let now = index(&[
        ("a/same.rs", "1"),
        ("a/changed.rs", "4"),
        ("b/written.rs", "3"),
    ]);
    let note = landed.fill(&next, &now, copy, &cancel).unwrap();
    assert!(
        note.starts_with("Rust seed of main bbbbbbbbbbbb: "),
        "{note}"
    );

    let program = build.join("target/debug/hgl");
    assert_eq!(fs::read_to_string(&program).unwrap(), "program");
    assert_eq!(fs::metadata(&program).unwrap().mode() & 0o777, 0o755);
    assert_eq!(modified(&program), at(2_000));
    let link = fs::read_link(build.join("target/debug/link")).unwrap();
    assert_eq!(link, Path::new("hgl"));
    assert!(build.join("native-cache/lib.a").exists());
    let profile = build.join("groups/lint/intermediates/debug");
    assert!(!profile.join("incremental").exists());
    assert!(profile.join("build/incremental/out").exists());
    let all = ["cargo-home", "ccache", "groups", "native-cache", "target"];
    assert_eq!(names(build), all);
    assert_eq!(names(&build.join("ccache")), [""; 0]);
    let mine = fs::read_to_string(build.join("cargo-home/file")).unwrap();
    assert_eq!(mine, "mine");

    // Cargo takes only what is the same as then for older than its output.
    assert_eq!(modified(&src.join("a/same.rs")), at(1_000));
    assert_eq!(modified(&src.join("a/changed.rs")), at(9_000));
    assert_eq!(modified(&src.join("b/written.rs")), at(9_000));
}

#[test]
fn a_seed_that_cannot_be_taken_whole_leaves_the_build_folder_as_it_was() {
    let disk = tempfile::tempdir().unwrap();
    let work = disk.path().canonicalize().unwrap();
    let cancel = Cancel::default();
    let ws = tree_workspace(&work, "demo#1");
    write(&Path::new(&ws.src).join("a.rs"), "a", at(1_000));
    write(&Path::new(&ws.build).join("target/one"), "1", at(2_000));
    write(&Path::new(&ws.build).join("zone/two"), "2", at(2_000));
    let tree = "a".repeat(40);
    let seed = begun(&work, &ws, &[("a.rs", "1")]);
    assert_eq!(seed.publish_with(&ws, &tree, copy, &cancel).unwrap(), None);
    let history = format!("{} {tree}", "b".repeat(40));
    let seed = store(&work).select(&history).unwrap().unwrap();

    let next = tree_workspace(&work, "demo#2");
    write(&Path::new(&next.src).join("a.rs"), "a", at(9_000));
    let sources = index(&[("a.rs", "1")]);
    let half: CloneFile = |from, to| {
        if from.metadata()?.modified()? == at(2_000) && from.metadata()?.len() == 1 {
            let mut text = String::new();
            (&*from).read_to_string(&mut text)?;
            if text == "2" {
                return Err(io::Error::other("full"));
            }
        }
        copy(from, to)
    };
    let error = seed.fill(&next, &sources, half, &cancel).unwrap_err();
    assert_eq!(error.to_string(), "full");
    assert_eq!(names(Path::new(&next.build)), ["ccache"]);
    assert_eq!(modified(&Path::new(&next.src).join("a.rs")), at(9_000));
}

#[test]
fn a_file_system_without_clones_or_without_room_keeps_no_candidate() {
    let disk = tempfile::tempdir().unwrap();
    let work = disk.path().canonicalize().unwrap();
    let ws = tree_workspace(&work, "demo#1");
    write(&Path::new(&ws.src).join("a.rs"), "a", at(1_000));
    write(&Path::new(&ws.build).join("target/one"), "1", at(2_000));
    let tree = "a".repeat(40);
    let refused: CloneFile = |_, _| Err(io::Error::other("does not clone"));
    let stopped = Cancel::default();
    stopped.cancel();
    for (copy, limit, cancel, want) in [
        (refused, 1 << 30, Cancel::default(), "does not clone"),
        (
            copy as CloneFile,
            4095,
            Cancel::default(),
            "exceeds the room",
        ),
        (copy, 1 << 30, stopped, "interrupted"),
    ] {
        let mut seed = begun(&work, &ws, &[("a.rs", "1")]);
        seed.store.limit = limit;
        let error = seed.publish_with(&ws, &tree, copy, &cancel).unwrap_err();
        assert!(error.to_string().contains(want), "{error}");
        assert_eq!(entries(&work), 0, "{want}");
        assert!(Path::new(&ws.build).join("target/one").exists());
    }
}

#[test]
fn a_store_that_is_switched_off_is_cleared_and_others_stay() {
    let (lane, disk) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let work = disk.path().canonicalize().unwrap();
    let cancel = Cancel::default();
    let local = Local::new(lane.path().into(), Default::default(), Default::default());
    let ws = tree_workspace(&work, "demo#1");
    let off = |repo: &str| local.begin_rust_seed(&ws, repo, None, 0, &cancel);
    assert!(off("demo").is_none());
    assert!(!work.join(".builder").exists());
    write(&Path::new(&ws.src).join("a.rs"), "a", at(1_000));
    write(&Path::new(&ws.build).join("target/one"), "1", at(2_000));
    let seed = begun(&work, &ws, &[("a.rs", "1")]);
    let tree = "a".repeat(40);
    assert_eq!(seed.publish_with(&ws, &tree, copy, &cancel).unwrap(), None);
    assert!(off("other").is_none());
    assert_eq!(entries(&work), 1);
    assert!(off("demo").is_none());
    assert_eq!(entries(&work), 0);

    // The private folder of a reader of a shared checkout.
    let mut reader = ws.clone();
    reader.build = format!("{}/id/build", ws.tmp);
    assert!(
        local
            .begin_rust_seed(&reader, "demo", None, 1, &cancel)
            .is_none()
    );
}

#[test]
fn a_directory_is_the_same_while_its_tracked_names_are() {
    let then = index(&[("a/b/one", "1"), ("a/two", "2"), ("c/three", "3")]);
    let now = index(&[
        ("a/b/one", "9"),
        ("a/b/new", "1"),
        ("a/two", "2"),
        ("c/three", "3"),
    ]);
    let same = |path: &str| then[path] == now[path];
    let dirs = ["", "a", "a/b", "c"];
    assert_eq!(dirs.map(same), [true, true, false, true]);
    assert!(!same("a/b/one"));
}

#[test]
fn the_state_of_incremental_compiling_is_counted_in_each_group() {
    let dir = tempfile::tempdir().unwrap();
    let build = dir.path();
    assert_eq!(incremental_bytes(build), 0);
    write(&build.join("intermediates/debug/build/out"), "x", at(1));
    write(&build.join("intermediates/debug/.cargo-lock"), "", at(1));
    assert_eq!(incremental_bytes(build), 0);
    let mut before = 0;
    for root in [
        "intermediates/debug",
        "groups/lint/intermediates/triple/debug",
    ] {
        write(&build.join(root).join(".cargo-lock"), "", at(1));
        let state = build.join(root).join("incremental/crate/state");
        write(&state, &"x".repeat(1 << 16), at(1));
        File::open(&state).unwrap().sync_all().unwrap();
        let now = incremental_bytes(build);
        assert!(now > before, "{root}");
        before = now;
    }
}
