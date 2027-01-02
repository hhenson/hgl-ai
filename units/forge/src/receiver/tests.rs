use super::*;

pub(super) fn config(extra: &str) -> Result<Config> {
    let text = format!(
        "[receiver]\nlander = 2\nrepositories = \"/r\"\ndatabase = \"/r/forge.db\"\n{extra}"
    );
    Config::parse(&text, Path::new("receiver.toml"))
}

#[test]
fn a_bad_figure_is_refused_and_the_defaults_are_stated() {
    let cfg = config("").unwrap();
    assert_eq!(cfg.check_limit, "10s");
    assert_eq!(cfg.schema, [305]);
    assert_eq!(cfg.gate_parallelism.get(), 8);
    assert_eq!(
        config("gate_parallelism=2").unwrap().gate_parallelism.get(),
        2
    );
    assert_eq!(
        (
            cfg.max_gate_file_bytes,
            cfg.max_gate_diff_bytes,
            cfg.max_gate_tree_bytes
        ),
        (1 << 20, 1 << 20, 4 << 20)
    );
    for bad in [
        "check_limit = \"0\"",
        "answer_wait = \"0\"",
        "source_wait = \"soon\"",
        "gate_parallelism=0",
        "database_wait = \"600h\"",
        "schema = []",
        "unit_train_repositories = ['demo']",
        "judge_repository = 'a/b'",
        "judge_repository = 'Demo'\nunit_train_repositories = ['a/b']",
        "judge_repository = 'Demo'\nunit_train_repositories = ['Demo','demo']",
        "train_repositories = ['a/b']",
        "train_repositories = ['Demo','demo']",
        "group_proof.demo = 'other'",
        "group_proof = {Demo='full',demo='full'}",
        "repository_train_repositories = ['a/b']",
        "repository_train_repositories = ['Demo','demo']",
        "max_gate_file_bytes = 0",
        "max_gate_diff_bytes = 0",
        "max_gate_tree_bytes = 0",
        "other = 1",
    ] {
        assert!(config(bad).is_err(), "{bad}");
    }
}

#[test]
fn a_bad_file_keeps_the_last_good_settings() {
    let dir = tempfile::tempdir().unwrap();
    let place = Place {
        file: dir.path().join("receiver.toml"),
        state: dir.path().into(),
        push: 1,
        nonce: Arc::default(),
    };
    let write = |limit: &str| {
        let text = format!(
            "[receiver]\nlander = 2\nrepositories = \"/r\"\ndatabase = \"/d\"\ncheck_limit = \"{limit}\"\n"
        );
        std::fs::write(&place.file, text).unwrap();
    };
    // Git's own check of the name is in the integration tier.
    let config = || {
        place.config_if(|name| {
            ensure!(!name.contains(' '), "not a branch");
            Ok(())
        })
    };
    write("never");
    assert!(config().is_err());
    assert_eq!(place.known(), None);
    for (text, in_force) in [("7s", "7s"), ("never", "7s"), ("8s", "8s")] {
        write(text);
        assert_eq!(config().unwrap().check_limit, in_force);
        assert_eq!(place.known().unwrap(), "refs/heads/main");
    }
    // Not a branch in Git, so the real main would be unguarded.
    let text = std::fs::read_to_string(&place.file).unwrap() + "main = \"main branch\"\n";
    std::fs::write(&place.file, text).unwrap();
    assert_eq!(config().unwrap().main, "main");
    // A second run waits, and reads the file only when its turn comes.
    let first = place.lock("receiver.lock").unwrap();
    std::thread::scope(|scope| {
        let second = scope.spawn(|| config().unwrap());
        write("9s");
        drop(first);
        assert_eq!(second.join().unwrap().check_limit, "9s");
    });
    write("never");
    assert_eq!(config().unwrap().check_limit, "9s");
    // Every hook of every push reads that file. The log says it once.
    let said = || std::fs::read_to_string(report::file(&place)).unwrap_or_default();
    let before = said();
    assert!(before.contains("settings refused"), "{before}");
    assert_eq!(config().unwrap().check_limit, "9s");
    assert_eq!(said(), before);
    // Another branch is guarded from the first good file that names it.
    write("9s");
    let text = std::fs::read_to_string(&place.file).unwrap() + "main = \"release\"\n";
    std::fs::write(&place.file, text).unwrap();
    assert_eq!(config().unwrap().main, "release");
    for file in [&place.file, &place.good()] {
        std::fs::remove_file(file).unwrap();
    }
    assert!(config().is_err());
    assert_eq!(place.known().unwrap(), "refs/heads/release");
}

#[test]
fn only_main_or_the_mark_needs_the_settings() {
    let one = |name: &str| updates(&format!("{} {} {name}\n", "a".repeat(40), "b".repeat(40)));
    let known = || Some("refs/heads/main".to_owned());
    let guarded = |name: &str| {
        concerns(&one(name), || config(""), known)
            .unwrap()
            .is_some()
    };
    assert!(guarded(MARK) && guarded("refs/heads/main"));
    assert!(!guarded("refs/heads/task") && !guarded("refs/pull/3/head"));
    assert!(guarded("refs/lander") && guarded("refs/lander/mark/x"));
    assert!(!guarded("refs/landers/x"));
    let unread = |name: &str, known: Option<String>| {
        concerns(&one(name), || bail!("unreadable"), || known).map(|cfg| cfg.is_some())
    };
    for name in [MARK, "refs/heads/main"] {
        assert!(unread(name, known()).is_err(), "{name}");
    }
    for name in ["refs/heads/task", "refs/pull/3/head"] {
        assert!(!unread(name, known()).unwrap(), "{name}");
    }
    assert!(unread("refs/heads/task", None).is_err(), "any may be main");
}

#[test]
fn a_pack_is_told_from_a_move() {
    let (a, b, z) = ("a".repeat(40), "b".repeat(40), "0".repeat(40));
    let packed = |oid: &str| format!("# pack-refs with: peeled \n{oid} {MARK}\n^{oid}\n");
    let stands = |old: &str, new: &str, now: &str, packed: &str, locked, committed| {
        let refs = Refs {
            now: listed(now),
            packed: listed(packed),
            locked,
            committed,
        };
        refs.stands(&updates(&format!("{old} {new} {MARK}\n"))[0])
    };
    let now = format!("{a} {MARK}\n");
    // Into `packed-refs`, over an older value, before and after the commit.
    assert!(stands(&z, &a, &now, &packed(&b), true, false));
    assert!(stands(&z, &a, &now, &packed(&a), true, true));
    // Then the ref's own file goes.
    assert!(stands(&a, &z, &now, &packed(&a), false, false));
    assert!(stands(&a, &z, &now, &packed(&a), false, true));
    // The first mark, and a forced one.
    assert!(!stands(&z, &a, "", "", false, false));
    assert!(!stands(&z, &a, &now, "", false, true));
    // Another process packed the first mark before its `committed` hook.
    assert!(!stands(&z, &a, &now, &packed(&a), false, true));
    assert!(!stands(&z, &b, &now, &packed(&a), false, false));
    // Deletions: of a packed ref, of one that is not packed or is out of date.
    assert!(!stands(&a, &z, &now, &packed(&a), true, false));
    assert!(!stands(&a, &z, &now, "", false, false));
    assert!(!stands(&a, &z, &now, &packed(&b), false, false));
    assert!(!stands(&a, &z, "", "", false, true));
    assert!(!stands(&a, &b, &now, &packed(&a), false, false));
}

#[test]
fn a_visit_survives_expiry_and_not_a_return_within_a_second() {
    let (a, b, z) = ("a".repeat(40), "b".repeat(40), "0".repeat(40));
    let line =
        |old: &str, new: &str, at: u32| format!("{old} {new} Forge <f@x> {at} +0400\tpush\n");
    let visit = |log: &str| facts::newest(log, &a).map(|(text, _)| text);
    let first = line(&z, &b, 1) + &line(&b, &a, 5);
    let expired = line(&b, &a, 5);
    assert_eq!(visit(&first).unwrap(), visit(&expired).unwrap());
    let back = first.clone() + &line(&a, &b, 5) + &line(&b, &a, 5);
    assert_ne!(visit(&first).unwrap(), visit(&back).unwrap());
    let later = first.clone() + &line(&a, &b, 6) + &line(&b, &a, 7);
    assert_ne!(visit(&first).unwrap(), visit(&later).unwrap());
    assert!(visit("").is_err());
    assert!(visit(&(first + &line(&a, &b, 8))).is_err());
}

#[test]
fn a_visit_is_told_once_its_second_is_over() {
    let (a, z) = ("a".repeat(40), "0".repeat(40));
    let log = format!("{z} {a} Forge <f@x> 7 +0400\tpush\n");
    let (_, moved) = facts::newest(&log, &a).unwrap();
    let ms = Duration::from_millis;
    let left = |now: i64, part| facts::left(moved, (now, ms(part)));
    assert_eq!(left(8, 0).unwrap(), None);
    assert_eq!(left(7, 0).unwrap(), Some(ms(1000)));
    assert_eq!(left(7, 999).unwrap(), Some(ms(1)));
    // The clock went back: the same second can come again.
    assert!(left(6, 999).is_err());
}

#[test]
fn an_interrupted_renewal_leaves_an_unreadable_record_in_force() {
    let dir = tempfile::tempdir().unwrap();
    let place = Place {
        file: dir.path().join("receiver.toml"),
        state: dir.path().into(),
        push: 1,
        nonce: Arc::default(),
    };
    let [id, refs, beside] = ["7.id", "7.refs", "7.refs.unread"].map(|n| dir.path().join(n));
    std::fs::write(&id, "old\n").unwrap();
    std::fs::write(&refs, "{").unwrap();
    // The new identity cannot be written, so the renewal stops there.
    let block = id.with_extension(format!("{}.new", std::process::id()));
    std::fs::create_dir(&block).unwrap();
    assert!(renew(&place, 7, "test").is_err());
    assert_eq!(std::fs::read_to_string(&id).unwrap(), "old\n");
    assert!(
        record::Record::open(&place, 7).is_err(),
        "an old push passes"
    );
    assert!(!beside.exists());
    // Run again, it ends.
    std::fs::remove_dir(&block).unwrap();
    renew(&place, 7, "test").unwrap();
    assert_ne!(std::fs::read_to_string(&id).unwrap(), "old\n");
    assert_eq!(std::fs::read_to_string(&beside).unwrap(), "{");
    assert!(record::Record::open(&place, 7).is_ok());
}
