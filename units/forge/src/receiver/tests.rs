use super::*;

fn config(extra: &str) -> Result<Config> {
    let text = format!(
        "[receiver]\nlander = 2\nrepositories = \"/r\"\ndatabase = \"/r/forge.db\"\n{extra}"
    );
    Config::parse(&text, Path::new("receiver.toml"))
}

#[test]
fn a_bad_figure_is_refused_and_the_defaults_are_stated() {
    let cfg = config("").unwrap();
    assert_eq!(cfg.hold_limit, "10s");
    assert_eq!(cfg.schema, [305]);
    for bad in [
        "hold_limit = \"0\"",
        "source_wait = \"soon\"",
        "database_wait = \"11m\"",
        "schema = []",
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
    };
    let write = |limit: &str| {
        let text = format!(
            "[receiver]\nlander = 2\nrepositories = \"/r\"\ndatabase = \"/d\"\nhold_limit = \"{limit}\"\n"
        );
        std::fs::write(&place.file, text).unwrap();
    };
    write("never");
    assert!(place.config().is_err());
    for (text, in_force) in [("7s", "7s"), ("never", "7s"), ("8s", "8s")] {
        write(text);
        assert_eq!(place.config().unwrap().hold_limit, in_force);
    }
}

#[test]
fn only_main_or_the_mark_needs_the_settings() {
    let one = |name: &str| updates(&format!("{} {} {name}\n", "a".repeat(40), "b".repeat(40)));
    let main = || Ok("main".to_owned());
    let unread = || bail!("unreadable");
    assert!(concerns(&one(MARK), unread).unwrap());
    assert!(!concerns(&one("refs/pull/3/head"), unread).unwrap());
    assert!(concerns(&one("refs/heads/main"), main).unwrap());
    assert!(!concerns(&one("refs/heads/task"), main).unwrap());
}

#[test]
fn a_visit_survives_expiry_and_not_a_return_within_a_second() {
    let (a, b, z) = ("a".repeat(40), "b".repeat(40), "0".repeat(40));
    let line =
        |old: &str, new: &str, at: u32| format!("{old} {new} Forge <f@x> {at} +0400\tpush\n");
    let visit = |log: &str| facts::newest(log, &a);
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
