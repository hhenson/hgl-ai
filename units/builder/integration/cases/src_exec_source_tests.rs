/// The real tar (bsdtar or GNU tar) lists and extracts an archive made here, with a
/// link and a hard link; the listing parses, the tree is installed in the build's
/// claimed directory, and nothing is left in its `runs/`. Cap waits for memory each time,
/// and what it says of that is in the log and not in the listing (hgl-ai#8164).
#[cfg(feature = "integration")]
#[test]
fn a_real_archive_is_extracted_and_installed() {
    let f = fixture();
    let made = f.dir.path().join("made");
    fs::create_dir_all(made.join("date-3.0.4/include")).unwrap();
    fs::write(made.join("date-3.0.4/include/date.h"), "// date\n").unwrap();
    std::os::unix::fs::symlink("include/date.h", made.join("date-3.0.4/date.h")).unwrap();
    fs::hard_link(
        made.join("date-3.0.4/include/date.h"),
        made.join("date-3.0.4/include/again.h"),
    )
    .unwrap();
    // Names that differ only in their spaces (#863 review 5914).
    for name in ["a b", "a  b", " lead"] {
        fs::write(made.join("date-3.0.4").join(name), name).unwrap();
    }
    let archive = f.dir.path().join("date.tar.gz");
    let st = Command::new("tar")
        .arg("-czf")
        .arg(&archive)
        .arg("-C")
        .arg(&made)
        .arg("date-3.0.4")
        .status()
        .unwrap();
    assert!(st.success());
    let bytes = fs::read(&archive).unwrap();
    let src = Source {
        sha256: sum(&bytes),
        ..date()
    };
    let tools = Tools {
        curl: "/unused".into(),
        tar: crate::exec::local::find_on_path("tar").unwrap(),
        profiled: false,
        limits: LIMITS,
    };
    let cancel = Cancel::default();
    let mut runner = |cmd: &Command, log: &Path, run: &Path, phase| match phase {
        Phase::Download => {
            fs::write(run.join("archive"), &bytes).unwrap();
            ok()
        }
        _ => {
            let waits = "hgl-ai cap: waiting for memory for 0s\n";
            fs::write(run.join("cap-waits"), waits).unwrap();
            let r = run_child(
                crate::exec::launch::Launcher::unrecorded()
                    .start("source", &[run], &[])
                    .unwrap(),
                cmd,
                crate::cap::CapSpec::new(1 << 30).with_time(std::time::Duration::from_secs(60)),
                (log, run),
                phase,
                &cancel,
            );
            assert!(fs::read_to_string(log).unwrap().contains(waits));
            r
        }
    };
    let c = claim(
        &f.dir.path().join("build/hgl-ai-sources"),
        &src.sha256,
        &cancel,
    )
    .unwrap();
    let env = stage(
        std::slice::from_ref(&src),
        &Store::PerBuild {
            archives: &f.archives,
            out: &c.dir,
        },
        &tools,
        &mut PlainRuns(c.runs.clone()),
        &f.logs,
        &cancel,
        &mut runner,
    )
    .unwrap();
    let tree = PathBuf::from(&env[0].1);
    assert_eq!(
        fs::read_to_string(tree.join("date-3.0.4/date.h")).unwrap(),
        "// date\n"
    );
    assert!(tree.join("date-3.0.4/include/again.h").is_file());
    assert_eq!(
        fs::read_to_string(tree.join("date-3.0.4/a  b")).unwrap(),
        "a  b"
    );

    // This tar's own listing counts every entry exactly: the top directory,
    // include/, two headers, the link and the three spaced names.
    let out = Command::new(&tools.tar)
        .env("LC_ALL", "C")
        .args(["-t", "-v", "-f"])
        .arg(&archive)
        .output()
        .unwrap();
    assert!(out.status.success());
    let listing = String::from_utf8(out.stdout).unwrap();
    let at = |entries| Limits { entries, ..LIMITS };
    check_listing(&listing, &at(8)).unwrap();
    let e = check_listing(&listing, &at(7)).unwrap_err();
    assert!(e.contains("more than 7 entries"), "{e}\n{listing}");
    assert!(entries(&c.runs).is_empty());
}
