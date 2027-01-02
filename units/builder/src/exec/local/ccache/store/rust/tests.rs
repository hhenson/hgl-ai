use super::super::tests::tree_workspace;
use super::*;
use std::time::Duration;

const ID: &str = "20270101-123541-0a1b2c";
const LINKED: &str = "120000 ";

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

/// A blob with [`LINKED`] before it is a link's.
fn index(rows: &[(&str, &str)]) -> BTreeMap<String, Source> {
    let row = |(path, blob): &(&str, &str)| match blob.starts_with(LINKED) {
        true => format!("{blob} 0\t{path}\0"),
        false => format!("100644 {blob} 0\t{path}\0"),
    };
    let text: String = rows.iter().map(row).collect();
    listed(&text).unwrap()
}

fn roots(generation: u64) -> BuildRoots {
    BuildRoots {
        root: "root".into(),
        generation,
    }
}

fn store(work: &Path) -> CxxStore {
    CxxStore::for_rust(work, "demo", Some(&roots(1)), 1 << 30)
}

/// Write each file of `files`, a path with its blob and text, and give the rows of the index.
/// The text of a link is where it leads.
fn checked_out<'a>(
    src: &Path,
    files: &[(&'a str, &'a str, &str)],
    time: SystemTime,
) -> Vec<(&'a str, &'a str)> {
    let file = |&(path, blob, text): &(&'a str, &'a str, &str)| {
        match blob.starts_with(LINKED) {
            true => std::os::unix::fs::symlink(text, src.join(path)).unwrap(),
            false => write(&src.join(path), text, time),
        }
        (path, blob)
    };
    files.iter().map(file).collect()
}

/// A task's place whose build saved `tree`, with one source and one output.
fn saved(work: &Path, tree: &str) -> Workspace {
    saved_with(work, tree, &[("a.rs", "1", "a")])
}

fn saved_with(work: &Path, tree: &str, files: &[(&str, &str, &str)]) -> Workspace {
    let ws = tree_workspace(work, "demo#1");
    let rows = checked_out(Path::new(&ws.src), files, at(1_000));
    write(&Path::new(&ws.build).join("target/one"), "1", at(2_000));
    let seed = begun(work, &ws, &rows);
    let cancel = Cancel::default();
    assert_eq!(seed.publish_with(&ws, tree, copy, &cancel).unwrap(), None);
    ws
}

fn landed(work: &Path, tree: &str) -> Option<Seed> {
    let history = format!("{} {tree}", "b".repeat(40));
    store(work).select(&history).unwrap()
}

/// The index with what the checkout holds.
fn read(ws: &Workspace, rows: &[(&str, &str)]) -> BTreeMap<String, Source> {
    let mut sources = index(rows);
    let cancel = Cancel::default();
    read_bytes(Path::new(&ws.src), &mut sources, SOURCE_BYTES, &cancel).unwrap();
    sources
}

/// A build's hold on the trial, with the sources as they are now.
fn begun(work: &Path, ws: &Workspace, rows: &[(&str, &str)]) -> RustSeed {
    let mut sources = read(ws, rows);
    measure(Path::new(&ws.src), &mut sources).unwrap();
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
    let now = read(
        &next,
        &[
            ("a/same.rs", "1"),
            ("a/changed.rs", "4"),
            ("b/written.rs", "3"),
        ],
    );
    let note = landed.fill(&next, &now, copy, at(10_000), &cancel).unwrap();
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
    for name in ["a/changed.rs", "b/written.rs"] {
        assert_eq!(modified(&src.join(name)), at(10_000), "{name}");
    }
}

/// hgl-ai#8279: a task's checkout from before the seed had a change older than the output of
/// main, so Cargo took main's program for the task's.
#[test]
fn an_old_change_in_a_checkout_that_is_used_again_is_newer_than_the_seed() {
    let disk = tempfile::tempdir().unwrap();
    let work = disk.path().canonicalize().unwrap();
    let tree = "a".repeat(40);
    saved(&work, &tree);
    let seed = landed(&work, &tree).unwrap();
    // Its cold build is there. The place was reset and has no other output.
    let ws = tree_workspace(&work, "demo#2");
    let (src, build) = (Path::new(&ws.src), Path::new(&ws.build));
    write(&build.join(ID).join("target/one"), "cold", at(500));
    write(&src.join("a.rs"), "changed", at(500));
    write(&src.join("sub/new.rs"), "new", at(500));
    let mut checkout = Checkout::open(src).unwrap();
    for dir in ["", "sub"] {
        checkout.set_modified(dir, at(500)).unwrap();
    }
    assert!(is_fresh(build).unwrap());
    let sources = read(&ws, &[("a.rs", "2"), ("sub/new.rs", "3")]);
    seed.fill(&ws, &sources, copy, at(10_000), &Cancel::default())
        .unwrap();
    assert_eq!(modified(&build.join("target/one")), at(2_000));
    for path in ["", "a.rs", "sub", "sub/new.rs"] {
        assert_eq!(modified(&src.join(path)), at(10_000), "{path}");
    }

    // Cargo asks for the time of what a link leads to.
    let linked = listed("120000 9 0\ta.rs\0").unwrap();
    let other = tree_workspace(&work, "demo#3");
    let error = seed.fill(&other, &linked, copy, at(10_000), &Cancel::default());
    let error = error.unwrap_err().to_string();
    assert!(error.starts_with("the link a.rs changed"), "{error}");
    assert!(listed("100644 1 0\tb\u{fffd}\0").is_err());
}

/// hgl-ai#8509: attributes and filters change the bytes of a file, and not its blob.
#[test]
fn a_blob_that_the_checkout_holds_with_other_bytes_is_no_unchanged_source() {
    let disk = tempfile::tempdir().unwrap();
    let work = disk.path().canonicalize().unwrap();
    let tree = "a".repeat(40);
    let old = [
        ("sub/.gitattributes", "1", ""),
        ("sub/crlf.txt", "2", "a\n"),
        ("sub/filter.txt", "3", "old"),
        ("sub/same.txt", "4", "same"),
    ];
    saved_with(&work, &tree, &old);
    let seed = landed(&work, &tree).unwrap();
    let ws = tree_workspace(&work, "demo#2");
    let src = Path::new(&ws.src);
    // Each has its blob. The filter's text is as long as before.
    let now = [
        ("sub/.gitattributes", "5", "*.txt eol=crlf"),
        ("sub/crlf.txt", "2", "a\r\n"),
        ("sub/filter.txt", "3", "new"),
        ("sub/same.txt", "4", "same"),
    ];
    let sources = read(&ws, &checked_out(src, &now, at(500)));
    seed.fill(&ws, &sources, copy, at(10_000), &Cancel::default())
        .unwrap();
    for (path, _, text) in &now[..3] {
        assert_eq!(modified(&src.join(path)), at(10_000), "{path} {text}");
    }
    assert_eq!(modified(&src.join("sub/same.txt")), at(1_000));
}

/// hgl-ai#8509: what an unchanged link leads to can differ, and no source comparison sees it.
#[test]
fn a_link_to_an_untracked_input_takes_no_seed() {
    // The last one is used as `link.rs/made.rs`.
    for (target, taken) in [("a.rs", true), ("made.rs", false), ("data", false)] {
        let disk = tempfile::tempdir().unwrap();
        let work = disk.path().canonicalize().unwrap();
        let tree = "a".repeat(40);
        let files = [
            ("a.rs", "1", "a"),
            ("data/b.rs", "3", "b"),
            ("link.rs", "120000 2", target),
        ];
        let first = saved_with(&work, &tree, &files);
        let made = |src: &Path, text: &str, time| {
            write(&src.join("made.rs"), text, time);
            write(&src.join("data/made.rs"), text, time);
        };
        made(Path::new(&first.src), "old", at(900));
        let seed = landed(&work, &tree).unwrap();
        let ws = tree_workspace(&work, "demo#2");
        let src = Path::new(&ws.src);
        made(src, "new", at(950));
        let sources = read(&ws, &checked_out(src, &files, at(500)));
        let filled = seed.fill(&ws, &sources, copy, at(10_000), &Cancel::default());
        assert_eq!(filled.is_ok(), taken, "{target}: {filled:?}");
        assert_eq!(Path::new(&ws.build).join("target").exists(), taken);
    }
}

#[test]
fn a_link_leads_to_a_tracked_file_as_the_system_follows_it() {
    let disk = tempfile::tempdir().unwrap();
    let work = disk.path().canonicalize().unwrap();
    let ws = tree_workspace(&work, "demo#1");
    let src = Path::new(&ws.src);
    let inside = format!("{}/a.rs", src.display());
    let links = [
        ("sub/up", "../a.rs", true),
        // It can hold files that are not tracked.
        ("sub/dir", "./deep/", false),
        ("sub/over", "dir/b.rs", true),
        ("sub/twice", "over", true),
        // Up from where the link leads, and not from the link.
        ("sub/back", "dir/../up", true),
        // A file is no directory on the way.
        ("sub/slash", "../a.rs/", false),
        ("sub/dot", "../a.rs/.", false),
        ("sub/through", "../a.rs/../a.rs", false),
        ("sub/after", "up/", false),
        ("sub/loop", "loop", false),
        ("sub/none", "none.rs", false),
        ("sub/untracked", "deep/made.rs", false),
        ("sub/onward", "untracked", false),
        ("sub/out", "../../outside", false),
        ("sub/absolute", inside.as_str(), false),
    ];
    let mut files = vec![("a.rs", "1", "a"), ("sub/deep/b.rs", "2", "b")];
    files.extend(links.map(|(path, target, _)| (path, "120000 3", target)));
    write(&src.join("sub/deep/made.rs"), "made", at(1));
    let sources = read(&ws, &checked_out(src, &files, at(1)));
    for (path, target, leads) in links {
        assert_eq!(!sources[path].bytes.is_empty(), leads, "{path} to {target}");
    }
}

/// hgl-ai#8509: a checkout that is used again can hold another thing than its index says.
#[test]
fn only_what_the_index_names_is_read_and_within_its_bounds() {
    let disk = tempfile::tempdir().unwrap();
    let work = disk.path().canonicalize().unwrap();
    let ws = tree_workspace(&work, "demo#1");
    let src = Path::new(&ws.src);
    write(&work.join("outside/a.rs"), "a", at(1));
    write(&src.join("sub/a.rs"), "a", at(1));
    write(&src.join("b.rs"), "b", at(1));
    write(&src.join("c.rs"), "", at(1));
    let link = |to: &str, name: &str| std::os::unix::fs::symlink(to, src.join(name)).unwrap();
    link("b.rs", "link.rs");
    link("b.rs", "was-a-file.rs");
    link("../../outside", "away");
    let rows = [
        "100644 1 0\tsub/a.rs",
        "100644 2 0\tb.rs",
        "100644 6 0\tc.rs",
        "120000 3 0\tlink.rs",
        "100644 4 0\twas-a-file.rs",
        "100644 1 0\taway/a.rs",
    ];
    let mut sources = listed(&rows.join("\0")).unwrap();
    // A link by the index, and a directory in the checkout.
    sources.get_mut("sub").unwrap().id = "120000 5 0".into();
    let cancel = Cancel::default();
    read_bytes(src, &mut sources, 2, &cancel).unwrap();
    let digest = |text: &str| hex::encode(Sha256::digest(text));
    for (path, bytes) in [
        ("", DIRECTORY.to_owned()),
        ("sub/a.rs", digest("a")),
        ("b.rs", digest("b")),
        ("link.rs", digest("b.rs")),
        ("was-a-file.rs", String::new()),
        ("away", String::new()),
        ("away/a.rs", String::new()),
        ("sub", String::new()),
    ] {
        assert_eq!(sources[path].bytes, bytes, "{path}");
    }

    // A seed from before the digests, or of an entry that could not be read.
    let mut old = sources.clone();
    old.values_mut().for_each(|source| source.bytes.clear());
    for (path, same) in [
        ("", true),
        ("link.rs", false),
        ("b.rs", false),
        ("was-a-file.rs", false),
        ("sub", false),
    ] {
        assert_eq!(unchanged(&old[path], &sources[path]), same, "{path}");
    }
    for path in ["b.rs", "link.rs"] {
        assert!(unchanged(&sources[path], &sources[path]), "{path}");
    }
    // It leads elsewhere, and its index is as before.
    let then = sources["link.rs"].clone();
    fs::remove_file(src.join("link.rs")).unwrap();
    link("c.rs", "link.rs");
    read_bytes(src, &mut sources, 2, &cancel).unwrap();
    assert_eq!(then.id, sources["link.rs"].id);
    assert_eq!(sources["link.rs"].bytes, digest("c.rs"));
    assert!(!unchanged(&then, &sources["link.rs"]));

    // No time is read or set through a link on the way, and a link gets its own.
    let mut checkout = Checkout::open(src).unwrap();
    assert!(checkout.stat("away/a.rs").is_none());
    checkout.set_modified("away/a.rs", at(9)).unwrap_err();
    assert_eq!(modified(&work.join("outside/a.rs")), at(1));
    checkout.set_modified("link.rs", at(9)).unwrap();
    assert_eq!(checkout.stat("link.rs").unwrap().1, at(9));
    assert_eq!(modified(&src.join("c.rs")), at(1));

    let error = read_bytes(src, &mut sources, 1, &cancel).unwrap_err();
    assert!(error.to_string().contains("too large"), "{error}");
    cancel.cancel();
    let error = read_bytes(src, &mut sources, 2, &cancel).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
}

/// hgl-ai#8279: after a correction of the clock the output of main can be newer than a change.
#[test]
fn a_seed_with_an_output_that_is_not_older_than_now_is_not_taken() {
    let disk = tempfile::tempdir().unwrap();
    let work = disk.path().canonicalize().unwrap();
    let tree = "a".repeat(40);
    saved(&work, &tree);
    let seed = landed(&work, &tree).unwrap();
    let ws = tree_workspace(&work, "demo#2");
    let source = Path::new(&ws.src).join("a.rs");
    write(&source, "a", at(500));
    // The output is of 2000. Without a change yet, the task's next one would be hidden.
    for (now, taken) in [(1_999, false), (2_000, false), (2_001, true)] {
        for blob in ["2", "1"] {
            let sources = read(&ws, &[("a.rs", blob)]);
            let filled = seed.fill(&ws, &sources, copy, at(now), &Cancel::default());
            assert_eq!(filled.is_ok(), taken, "{now} {blob}: {filled:?}");
            if taken {
                break;
            }
            assert_eq!(names(Path::new(&ws.build)), ["ccache"]);
            assert_eq!(modified(&source), at(500));
        }
    }
    assert_eq!(modified(&source), at(2_001));
}

/// hgl-ai#8279: the look at the folder stopped the build.
#[test]
fn a_build_folder_that_cannot_be_listed_goes_without_a_seed() {
    let (lane, disk) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let work = disk.path().canonicalize().unwrap();
    let local = Local::new(lane.path().into(), Default::default(), Default::default());
    let ws = tree_workspace(&work, "demo#1");
    fs::remove_dir_all(&ws.build).unwrap();
    write(Path::new(&ws.build), "", at(1));
    assert!(is_fresh(Path::new(&ws.build)).is_err());
    let seed = local.begin_rust_seed(&ws, "demo", None, 1, &Cancel::default());
    let seed = seed.unwrap().unwrap();
    assert!(seed.note.unwrap().starts_with("no Rust seed: "));
    assert!(seed.sources.is_empty(), "it saves none either");
}

#[test]
fn a_seed_goes_into_a_fresh_folder_whole_or_not_at_all() {
    let disk = tempfile::tempdir().unwrap();
    let work = disk.path().canonicalize().unwrap();
    let ws = tree_workspace(&work, "demo#1");
    let (build, job) = (Path::new(&ws.build), ws.job.as_ref().unwrap());
    let roots = || BuildRoots::read(Path::new(job)).unwrap();
    self::roots(1).record(Path::new(job)).unwrap();
    assert!(is_fresh(build).unwrap());
    let incoming = build.join(INCOMING);
    for name in ["native-cache/lib.a", "target/one", "zone/two"] {
        write(&incoming.join(name), "main", at(1));
    }
    // A step that runs no Cargo left this.
    fs::create_dir(build.join("native-cache")).unwrap();
    assert!(!is_fresh(build).unwrap());
    let error = install(&ws, &incoming).unwrap_err();
    assert!(error.to_string().contains("native-cache"), "{error}");
    assert_eq!(names(build), [INCOMING, "ccache", "native-cache"]);
    assert_eq!(names(&incoming), ["native-cache", "target", "zone"]);
    assert_eq!(roots(), Some(self::roots(1)));

    // SAFETY: geteuid has no preconditions.
    if cfg!(target_os = "linux") && unsafe { libc::geteuid() } != 0 {
        // Linux moves a directory to another one only with the right to write it.
        fs::remove_dir(build.join("native-cache")).unwrap();
        let zone = incoming.join("zone");
        fs::set_permissions(&zone, fs::Permissions::from_mode(0o500)).unwrap();
        install(&ws, &incoming).unwrap_err();
        assert_eq!(names(build), [INCOMING, "ccache"]);
        assert!(is_fresh(build).unwrap());
        // If the builder had ended in between, the next build would clear the folder.
        assert_eq!(roots(), None);
        fs::set_permissions(&zone, fs::Permissions::from_mode(0o700)).unwrap();
    }
}

#[test]
fn a_seed_of_other_builder_roots_is_not_taken_and_goes() {
    let disk = tempfile::tempdir().unwrap();
    let work = disk.path().canonicalize().unwrap();
    let tree = "a".repeat(40);
    let ws = saved(&work, &tree);
    assert!(landed(&work, &tree).is_some());
    let next = || CxxStore::for_rust(&work, "demo", Some(&roots(2)), 1 << 30);
    let history = format!("{} {tree}", "b".repeat(40));
    assert!(next().select(&history).unwrap().is_none());
    // The same tree is saved anew for these roots.
    let mut seed = begun(&work, &ws, &[("a.rs", "1")]);
    seed.store = next();
    let cancel = Cancel::default();
    assert_eq!(seed.publish_with(&ws, &tree, copy, &cancel).unwrap(), None);
    assert!(next().select(&history).unwrap().is_some());
    assert!(landed(&work, &tree).is_none());
    assert_eq!(entries(&work), 1);
}

#[test]
fn a_candidate_does_not_take_the_room_of_the_seed_of_main() {
    let disk = tempfile::tempdir().unwrap();
    let work = disk.path().canonicalize().unwrap();
    let (main, other) = ("a".repeat(40), "c".repeat(40));
    let ws = saved(&work, &main);
    drop(landed(&work, &main).unwrap());
    let mut seed = begun(&work, &ws, &[("a.rs", "1")]);
    let one = seed.store.index().unwrap().records[0].bytes;
    // The list of sources, a directory and a file.
    assert_eq!(one, 3 * ENTRY);
    seed.store.limit = one;
    let cancel = Cancel::default();
    let why = seed.publish_with(&ws, &other, copy, &cancel).unwrap();
    assert_eq!(why, Some("no room beside the seed of main"));
    assert!(landed(&work, &main).is_some());
    assert_eq!(entries(&work), 1);
}

#[test]
fn a_build_without_output_pays_for_its_list_of_sources() {
    let disk = tempfile::tempdir().unwrap();
    let work = disk.path().canonicalize().unwrap();
    let ws = tree_workspace(&work, "demo#1");
    let names: Vec<_> = (0..200).map(|i| format!("source-{i}.rs")).collect();
    for name in &names {
        write(&Path::new(&ws.src).join(name), "a", at(1_000));
    }
    let rows: Vec<_> = names.iter().map(|name| (name.as_str(), "1")).collect();
    let cancel = Cancel::default();
    let publish = |limit, tree: &str| {
        let mut seed = begun(&work, &ws, &rows);
        seed.store.limit = limit;
        seed.publish_with(&ws, &tree.repeat(40), copy, &cancel)
    };
    let error = publish(2 * ENTRY, "a").unwrap_err();
    assert!(error.to_string().contains("exceeds the room"), "{error}");
    assert_eq!(publish(1 << 30, "a").unwrap(), None);
    let entry = store(&work).index().unwrap().records[0].id.clone();
    let list = fs::metadata(store(&work).entry(&entry).join(SOURCES));
    let bytes = store(&work).index().unwrap().records[0].bytes;
    assert_eq!(bytes, list.unwrap().len());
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
    let sources = read(&next, &[("a.rs", "1")]);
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
    let error = seed
        .fill(&next, &sources, half, at(10_000), &cancel)
        .unwrap_err();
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
    let off = |repo: &str| local.begin_rust_seed(&ws, repo, None, 0, &cancel).unwrap();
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
            .unwrap()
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
    assert_eq!(incremental_bytes(build).unwrap(), 0);
    write(&build.join("intermediates/debug/build/out"), "x", at(1));
    write(&build.join("intermediates/debug/.cargo-lock"), "", at(1));
    assert_eq!(incremental_bytes(build).unwrap(), 0);
    let mut before = 0;
    for root in [
        "intermediates/debug",
        "groups/lint/intermediates/triple/debug",
    ] {
        write(&build.join(root).join(".cargo-lock"), "", at(1));
        let state = build.join(root).join("incremental/crate/state");
        write(&state, &"x".repeat(1 << 16), at(1));
        File::open(&state).unwrap().sync_all().unwrap();
        let now = incremental_bytes(build).unwrap();
        assert!(now > before, "{root}");
        before = now;
    }

    // Two sessions share a file. Only the directory of the second one adds to it. A file
    // system can settle the blocks late, so this counts entries.
    let count = || incremental_sum(build, |_| 1).unwrap();
    assert_eq!(count(), 6);
    let state = build.join("intermediates/debug/incremental");
    fs::create_dir(state.join("again")).unwrap();
    fs::hard_link(state.join("crate/state"), state.join("again/state")).unwrap();
    assert_eq!(count(), 7);

    // A step can leave a link in place of an output.
    let outside = tempfile::tempdir().unwrap();
    write(&outside.path().join("debug/.cargo-lock"), "", at(1));
    write(
        &outside.path().join("debug/incremental/state"),
        "state",
        at(1),
    );
    std::os::unix::fs::symlink(outside.path(), build.join("target")).unwrap();
    assert_eq!(count(), 7);
}
