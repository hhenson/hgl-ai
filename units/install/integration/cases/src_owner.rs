#[cfg(all(test, feature = "integration"))]
mod fixtures {
    use super::*;
    use crate::sys::RealSystem;
    use hgl_ai_kit::testing::hub_process::OwnedDir;

    #[test]
    fn copies_are_private_whole_and_leave_nothing_with_the_forge() {
        let dir = OwnedDir::new("copies").unwrap();
        let at = |p: &str| dir.path().join(p).to_str().unwrap().to_owned();
        for d in ["hub/store/a", "out", "forge"] {
            fs::create_dir_all(at(d)).unwrap();
        }
        fs::write(at("hub/store/a/1.blk"), "records").unwrap();
        fs::set_permissions(at("hub/store/a/1.blk"), fs::Permissions::from_mode(0o644)).unwrap();
        let database = at("forge/f.db");
        let sql = |file: &str, query: &str| {
            let cmd = Cmd::new("sqlite3").args([file, query]);
            RealSystem.run(&cmd).unwrap().stdout
        };
        sql(
            &database,
            "pragma journal_mode = wal; create table t (n); insert into t values (7);",
        );
        let run = |script: &str, out: String, from: &[&str]| {
            let cmd = Cmd::new("bash")
                .args(["-o", "pipefail", "-c", script, "sh"])
                .arg(out)
                .args(from.iter().copied());
            RealSystem.run(&cmd).unwrap().ok()
        };
        assert!(run(
            TO_DIR,
            at("out"),
            &["tar", "-cf", "-", "-C", &at("hub"), "store"]
        ));
        assert!(run(
            TO_FILE,
            at("out/forge.db"),
            &["sh", "-c", DUMP, "sh", &database, &at("forge"), "30000"]
        ));
        let mode = |p: &str| fs::metadata(at(p)).unwrap().mode() & 0o777;
        assert_eq!(fs::read(at("out/store/a/1.blk")).unwrap(), b"records");
        assert_eq!(
            (mode("out/store"), mode("out/store/a/1.blk")),
            (0o700, 0o600)
        );
        assert_eq!(mode("out/forge.db"), 0o600);
        assert_eq!(sql(&at("out/forge.db"), "select n from t"), "7\n");
        let left = fs::read_dir(at("forge")).unwrap().flatten();
        assert!(left.into_iter().all(|e| !e.path().is_dir()));
        // A producer that fails is never taken for an empty store or database.
        assert!(!run(
            TO_DIR,
            at("out"),
            &["tar", "-cf", "-", "-C", &at("none"), "store"]
        ));
        let none = at("none.db");
        assert!(!run(
            TO_FILE,
            at("out/none.db"),
            &["sh", "-c", DUMP, "sh", &none, &at("forge"), "30000"]
        ));
    }
}
