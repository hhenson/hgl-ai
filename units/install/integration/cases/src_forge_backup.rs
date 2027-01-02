#[cfg(all(test, feature = "integration"))]
mod fixtures {
    use super::*;
    use crate::forge::store;
    use hgl_ai_kit::{Level, testing::hub_process::OwnedDir};
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::process::Command;

    const REPO: &str = "repos/example/active.git";

    #[test]
    fn restore_cannot_discard_an_interrupted_holder() {
        let dir = OwnedDir::new("restore-held").unwrap();
        let root = private(dir.path().join(".local/share/hgl-v3/nats"));
        let held = crate::maintenance::shared(dir.path()).unwrap();
        assert!(files::DirectoryLock::acquire(files::directory(&root, false).unwrap()).is_err());
        drop(held);
        let _exclusive =
            files::DirectoryLock::acquire(files::directory(&root, false).unwrap()).unwrap();
        assert!(crate::maintenance::shared(dir.path()).is_err());
        let lock = private(root.join("store/jetstream/HUB/streams/MAINT_doc_builder"));
        let stage = private(root.join(".restore-test"));
        let err = place(&stage, &root).unwrap_err();
        assert!(err.to_string().contains("MAINT_doc_builder"));
        assert!(lock.exists());
    }

    fn put(path: &Path, data: &str) {
        fs::write(path, data).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    fn private(path: PathBuf) -> PathBuf {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&path)
            .unwrap();
        path
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(["-c", "user.name=x", "-c", "user.email=x@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}");
        String::from_utf8(out.stdout).unwrap().trim().into()
    }

    fn owner_only(path: &Path) {
        let dir = path.is_dir();
        let mode = if dir { 0o700 } else { 0o600 };
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        if dir {
            for entry in path.read_dir().unwrap() {
                owner_only(&entry.unwrap().path());
            }
        }
    }

    /// Every file and directory below `root`.
    fn tree(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
        let mut all = BTreeMap::new();
        let mut left = vec![root.to_path_buf()];
        while let Some(dir) = left.pop() {
            for entry in dir.read_dir().unwrap() {
                let path = entry.unwrap().path();
                let name = path.strip_prefix(root).unwrap().to_path_buf();
                if path.is_dir() {
                    all.insert(name, None);
                    left.push(path);
                } else {
                    all.insert(name, Some(fs::read(path).unwrap()));
                }
            }
        }
        all
    }

    /// A snapshot with an opaque dump, whose text is `dump`.
    fn snapshot(path: PathBuf, dump: &str, repository: bool) -> PathBuf {
        let root = private(path);
        put(&root.join("forge.zip"), dump);
        for name in store::required_streams(None).unwrap() {
            let dir = private(root.join("store/jetstream/HUB/streams").join(name));
            put(&dir.join("meta.inf"), "header");
            put(&dir.join("meta.sum"), "header");
            put(&private(dir.join("msgs")).join("1.blk"), dump);
        }
        if repository {
            let repo = private(root.join(REPO));
            git(&repo, &["init", "--quiet", "--bare", "--template="]);
            let tree = git(&repo, &["hash-object", "-w", "-t", "tree", "/dev/null"]);
            let commit = git(&repo, &["commit-tree", &tree, "-m", dump]);
            git(&repo, &["update-ref", "refs/heads/main", &commit]);
            // This leaves directories with no file in them.
            git(&repo, &["pack-refs", "--all"]);
            owner_only(&root.join(REPOS));
        }
        root
    }

    fn back_up(from: &Path, to: PathBuf) -> (PathBuf, String) {
        let to = private(to);
        transfer(from, &to, None).unwrap();
        let pin = sha256_file(&to.join(MANIFEST)).unwrap();
        (to, pin)
    }

    #[test]
    fn a_backup_holds_whole_repositories_and_restores_them() -> Result<()> {
        let tmp = OwnedDir::new("repos")?;
        let root = tmp.path();
        let src = snapshot(root.join("source"), "one", true);
        let hook = private(src.join(REPO).join("hooks")).join("update");
        put(&hook, "hook");
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o700))?;
        let (off, pin) = back_up(&src, root.join("off"));
        let manifest: LatestDump = serde_json::from_slice(&fs::read(off.join(MANIFEST))?)?;
        for file in ["HEAD", "packed-refs", "hooks/update"] {
            let name = Path::new(REPO).join(file);
            assert_eq!(manifest.files[&name], sha256_file(&src.join(&name))?);
        }
        let back = private(root.join("back"));
        transfer(&off, &back, Some(&pin))?;
        assert!(tree(&back) == tree(&off));
        assert!(back.join(REPO).join("refs/heads").is_dir());
        let mode = back.join(REPO).join("hooks/update").metadata()?.mode();
        assert_eq!(mode & 0o777, 0o700);
        let log = |root: &Path| git(&root.join(REPO), &["log", "--format=%H %s", "main"]);
        assert_eq!(log(&back), log(&src));
        // Whether a hook runs is part of the backup, and not taken from the mount.
        let hook = off.join(REPO).join("hooks/update");
        assert!(manifest.executables.contains(hook.strip_prefix(&off)?));
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o600))?;
        let unset = private(root.join("unset"));
        assert!(transfer(&off, &unset, Some(&pin)).is_err());
        assert_eq!(practise(&off, &pin, root).level, Level::Fail);
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o700))?;
        transfer(&off, &unset, Some(&pin))?;
        // So is a directory with no file in it.
        fs::remove_dir(off.join(REPO).join("refs/heads"))?;
        assert!(transfer(&off, &private(root.join("cut")), Some(&pin)).is_err());

        // What the source may not hold.
        let none = private(root.join("none"));
        let refused = |why: &str| {
            let error = format!("{:#}", transfer(&src, &none, None).unwrap_err());
            assert!(error.contains(why), "{error}");
            assert!(none.read_dir().unwrap().next().is_none());
        };
        let repo = src.join(REPO);
        let extra = repo.join("extra");
        symlink("HEAD", &extra)?;
        refused("unsafe repository entry");
        fs::remove_file(&extra)?;
        fs::hard_link(repo.join("HEAD"), &extra)?;
        refused("unsafe repository entry");
        fs::remove_file(&extra)?;
        put(&extra, "x");
        fs::set_permissions(&extra, fs::Permissions::from_mode(0o640))?;
        refused("unsafe repository entry");
        fs::remove_file(&extra)?;
        fs::set_permissions(repo.join("refs"), fs::Permissions::from_mode(0o750))?;
        refused("unsafe repository entry");
        fs::set_permissions(repo.join("refs"), fs::Permissions::from_mode(0o700))?;
        let alternates = private(repo.join("objects/info")).join("alternates");
        put(&alternates, "/elsewhere");
        refused("not complete in itself");
        fs::remove_file(alternates)?;
        let bundle = src.join("repos/example/active.bundle");
        put(&bundle, "x");
        refused("unsafe repository entry");
        fs::remove_file(bundle)?;
        let refs = fs::read_to_string(repo.join("packed-refs"))?;
        let commit = git(&repo, &["rev-parse", "main"]);
        fs::remove_file(repo.join("packed-refs"))?;
        refused("no refs");
        put(&repo.join("packed-refs"), &refs);
        let object = repo.join("objects").join(&commit[..2]).join(&commit[2..]);
        let bytes = fs::read(&object)?;
        fs::remove_file(&object)?;
        refused("git fsck refuses");
        fs::write(&object, bytes)?;
        fs::set_permissions(&object, fs::Permissions::from_mode(0o600))?;

        // The database names each repository that has to be there.
        fs::remove_file(src.join("forge.zip"))?;
        let run = |sql: &str| {
            let db = src.join("forge.db").display().to_string();
            let cmd = Cmd::new("sqlite3").args(["-batch", "-init", "/dev/null", &db, sql]);
            assert!(RealSystem.run(&cmd).unwrap().ok());
            fs::set_permissions(&db, fs::Permissions::from_mode(0o600)).unwrap();
        };
        run(
            "CREATE TABLE repository(owner_name TEXT, lower_name TEXT, is_archived INTEGER);
             INSERT INTO repository VALUES ('Example','active',0),('Example','other',0);",
        );
        refused("no example/other.git");
        let only = "DELETE FROM repository
                    WHERE owner_name IS NOT 'Example' OR lower_name IS NOT 'active';";
        for row in ["(NULL,'active',0)", "('Example',NULL,0)", "('','',0)"] {
            run(&format!("{only} INSERT INTO repository VALUES {row};"));
            refused("which the database names");
        }
        run(only);
        transfer(&src, &none, None)
    }

    #[test]
    fn a_failed_restore_leaves_live_data_and_a_good_one_keeps_it_aside() -> Result<()> {
        let tmp = OwnedDir::new("replace")?;
        let root = tmp.path();
        let src = snapshot(root.join("source"), "new", true);
        let (off, pin) = back_up(&src, root.join("off"));
        let live = snapshot(root.join("live"), "old", true);
        put(&live.join("forge.db-wal"), "journal");
        put(&live.join("notes"), "not of a backup");
        let before = tree(&live);
        let unchanged = |result: Result<()>| {
            assert!(result.is_err());
            assert!(tree(&live) == before, "the live data changed");
        };
        unchanged(transfer(&off, &live, Some(&pin)));
        unchanged(replace(&off, &live, &"0".repeat(64)));
        for name in [
            "forge.zip",
            "store/jetstream/HUB/streams/KV_doc_state/meta.inf",
            "repos/example/active.git/HEAD",
        ] {
            let path = off.join(name);
            let good = fs::read_to_string(&path)?;
            put(&path, "corrupt");
            unchanged(replace(&off, &live, &pin));
            fs::remove_file(&path)?;
            unchanged(replace(&off, &live, &pin));
            put(&path, &good);
        }
        // A backup without repositories does not take those that are there.
        let bare = snapshot(root.join("bare"), "bare", false);
        let (bare, bare_pin) = back_up(&bare, root.join("bare-off"));
        unchanged(replace(&bare, &live, &bare_pin));

        // Cut off at the manifest, then at each move.
        let mut cuts = 0;
        loop {
            crate::managed::CUT.set(Some(cuts));
            let result = replace(&off, &live, &pin);
            crate::managed::CUT.set(None);
            if result.is_ok() {
                break;
            }
            unchanged(result);
            cuts += 1;
        }
        // The manifest, four that go and four that come.
        assert_eq!(cuts, 9);
        let mut after = tree(&live);
        let notes = after.remove(Path::new("notes"));
        assert!(notes.is_some());
        let aside = after
            .keys()
            .find(|p| p.to_string_lossy().starts_with(REPLACED))
            .unwrap()
            .clone();
        let mut kept = tree(&live.join(&aside));
        kept.insert("notes".into(), notes.unwrap());
        assert!(kept == before);
        after.retain(|path, _| !path.starts_with(&aside));
        assert!(after == tree(&off));

        // Nothing says whose a directory like a stage is, so none is removed.
        let back = private(root.join("back"));
        put(&private(back.join(".restore-notes")).join("mine"), "notes");
        let before = tree(&back);
        assert!(transfer(&off, &back, Some(&pin)).is_err());
        assert!(replace(&off, &back, &"0".repeat(64)).is_err());
        assert!(tree(&back) == before);
        replace(&off, &back, &pin)?;
        assert_eq!(fs::read(back.join(".restore-notes/mine"))?, b"notes");
        Ok(())
    }

    #[test]
    fn a_practised_restore_passes_or_fails_and_leaves_nothing() -> Result<()> {
        let tmp = OwnedDir::new("practise")?;
        let root = tmp.path();
        let scratch = private(root.join("scratch"));
        let level = |off: &Path, pin: &str| {
            let check = practise(off, pin, &scratch);
            assert!(scratch.read_dir().unwrap().next().is_none());
            check.level
        };
        let src = snapshot(root.join("source"), "one", true);
        let (off, pin) = back_up(&src, root.join("off"));
        assert_eq!(level(&off, &pin), Level::Ok);
        assert_eq!(level(&off, &"0".repeat(64)), Level::Fail);

        // The digests hold and the repository is not whole: only Git can tell.
        fs::remove_file(off.join(MANIFEST))?;
        put(&off.join(REPO).join("HEAD"), "nothing");
        let manifest = serde_json::to_string(&capture(&off)?.0)?;
        put(&off.join(MANIFEST), &manifest);
        assert_eq!(level(&off, &digest(manifest.as_bytes())), Level::Fail);

        // One from before repositories, with the first form of the manifest too.
        let src = snapshot(root.join("bare"), "one", false);
        let (off, pin) = back_up(&src, root.join("bare-off"));
        assert!(!fs::read_to_string(off.join(MANIFEST))?.contains("directories"));
        assert_eq!(level(&off, &pin), Level::Ok);
        let first = serde_json::to_string(&capture(&off)?.0.files)?;
        put(&off.join(MANIFEST), &first);
        assert_eq!(level(&off, &digest(first.as_bytes())), Level::Ok);
        Ok(())
    }

    #[test]
    fn pruning_keeps_the_newest_backups_and_whatever_is_no_backup() -> Result<()> {
        let tmp = OwnedDir::new("prune")?;
        let root = tmp.path();
        let src = snapshot(root.join("source"), "one", false);
        let all = private(root.join("all"));
        let day = |n: u32| all.join(format!("202612{n:02}T000000Z"));
        for n in 1..=4 {
            back_up(&src, day(n));
        }
        // One that was cut off, one under another name and a link.
        put(&private(day(5)).join("forge.zip"), "half");
        back_up(&src, all.join("by-hand"));
        symlink(day(4), day(6))?;
        // No such time.
        back_up(&src, all.join("20261332T250000Z"));
        let held = || -> BTreeSet<PathBuf> {
            let entries = all.read_dir().unwrap();
            entries.map(|e| e.unwrap().path()).collect()
        };
        let before = held();
        assert!(prune(&all, 0).is_err());
        prune(&all, 4)?;
        assert_eq!(held(), before);
        // One that is not whole takes no place of one that is: 4, 2 and 1 are three.
        put(&day(3).join("forge.zip"), "lost");
        prune(&all, 3)?;
        assert_eq!(held(), before);
        put(&day(3).join("forge.zip"), "one");
        // What is no backup, or holds more than one, stays as it is.
        let manifest = fs::read_to_string(day(1).join(MANIFEST))?;
        put(&day(1).join(MANIFEST), "{bad");
        put(&day(2).join("notes"), "mine");
        let trees = [tree(&day(1)), tree(&day(2))];
        prune(&all, 1)?;
        assert!(trees == [tree(&day(1)), tree(&day(2))]);
        let mut left = before.clone();
        left.remove(&day(3));
        assert_eq!(held(), left);
        put(&day(1).join(MANIFEST), &manifest);
        fs::remove_file(day(2).join("notes"))?;
        // So does one with something that its manifest cannot name.
        let notes = private(day(2).join("store/notes/empty"));
        put(&day(1).join("store/nats.pid"), "1");
        prune(&all, 1)?;
        assert_eq!(held(), left);
        assert!(notes.is_dir());
        fs::remove_dir_all(day(2).join("store/notes"))?;
        fs::remove_file(day(1).join("store/nats.pid"))?;
        // One that is being read stays.
        let lock = files::DirectoryLock::acquire(File::open(day(1))?)?;
        prune(&all, 2)?;
        assert_eq!(held(), left);
        drop(lock);
        prune(&all, 2)?;
        left.remove(&day(1));
        assert_eq!(held(), left);
        Ok(())
    }

    #[test]
    fn backup_copies_forge_dump_and_hub_store_off_host_and_verifies_restore() -> Result<()> {
        let root = hgl_ai_kit::testing::hub_process::OwnedDir::new("cold")?;
        let dir = |name: &str| -> Result<_> {
            let p = root.path().join(name);
            files::directory(&p, true)?;
            Ok(p)
        };
        let src = dir("source")?;
        let off = dir("mounted")?;
        let restored = dir("restored")?;
        let store = dir("source/store")?;
        let streams = store.join("jetstream/HUB/streams");
        for name in store::required_streams(None)? {
            let d = streams.join(name);
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&d)?;
            for meta in ["meta.inf", "meta.sum"] {
                fs::write(d.join(meta), "header")?;
                fs::set_permissions(d.join(meta), fs::Permissions::from_mode(0o600))?;
            }
        }
        let dump = src.join("forge.zip");
        fs::write(&dump, "dump")?;
        fs::set_permissions(&dump, fs::Permissions::from_mode(0o600))?;
        assert!(transfer(&src, &off, None).is_err());
        let records = streams.join("KV_doc_state/msgs");
        files::directory(&records, true)?;
        fs::write(records.join("1.blk"), "records")?;
        fs::set_permissions(records.join("1.blk"), fs::Permissions::from_mode(0o600))?;
        // An interrupted or concurrent writer cannot bless a partial image.
        let lock = files::DirectoryLock::acquire(File::open(&src)?)?;
        assert!(transfer(&src, &off, None).is_err());
        drop(lock);
        let partial = dir("partial")?;
        fs::write(partial.join("forge.zip"), "unfinished")?;
        assert!(transfer(&src, &partial, None).is_err());
        assert!(!partial.join(MANIFEST).exists());
        let link = records.join("other.blk");
        std::os::unix::fs::symlink(&dump, &link)?;
        assert!(transfer(&src, &off, None).is_err());
        fs::remove_file(&link)?;
        fs::hard_link(&dump, &link)?;
        assert!(transfer(&src, &off, None).is_err());
        fs::remove_file(link)?;
        assert!(off.read_dir()?.next().is_none());
        transfer(&src, &off, None)?;
        let sha = sha256_file(&off.join("manifest.json"))?;
        let stamp = dump.metadata()?.mtime();
        let check = |age| doctor_check(&off, &sha, stamp + age, MAX_AGE_SECS);
        assert_eq!(check(7199).level, hgl_ai_kit::Level::Ok);
        assert_eq!(check(7201).level, hgl_ai_kit::Level::Fail);
        assert_eq!(check(-301).level, hgl_ai_kit::Level::Fail);
        transfer(&off, &restored, Some(&sha))?;
        crate::managed::Managed::new(&restored, restored.metadata()?.uid())
            .check_store(&restored)?;
        assert_eq!(fs::read(restored.join("forge.zip"))?, b"dump");
        let legacy = dir("legacy")?;
        let old_manifest = serde_json::to_vec(&capture(&restored)?.0.files)?;
        fs::write(restored.join(MANIFEST), &old_manifest)?;
        let old_pin = digest(&old_manifest);
        transfer(&restored, &legacy, Some(&old_pin))?;
        assert_eq!(fs::read(legacy.join("forge.zip"))?, b"dump");
        assert_eq!(
            doctor_check(&legacy, &old_pin, stamp, MAX_AGE_SECS).level,
            hgl_ai_kit::Level::Fail
        );

        // A hub from before a new identity: it is asked only for its own
        // buckets, before and after a restore, and for every one of those.
        let older = dir("older")?;
        transfer(&restored, &older, Some(&old_pin))?;
        fs::remove_file(older.join(MANIFEST))?;
        fs::remove_dir_all(older.join("store/jetstream/HUB/streams/KV_doc_receiver"))?;
        let whole = |to: &Path, pin| transfer(&older, to, pin).map_err(|e| e.to_string());
        let (kept, back) = (dir("kept")?, dir("back")?);
        assert!(whole(&kept, None).unwrap_err().contains("incomplete"));
        let record = older.join(crate::plan::BUCKETS);
        for bad in ["", "admin\n", "admin\n../x", "admin\nstate\nreceiver"] {
            fs::write(&record, bad)?;
            fs::set_permissions(&record, fs::Permissions::from_mode(0o600))?;
            assert!(whole(&kept, None).is_err(), "{bad:?}");
        }
        fs::write(&record, "admin\nstate\nusage")?;
        whole(&kept, None).unwrap();
        let pin = sha256_file(&kept.join(MANIFEST))?;
        transfer(&kept, &back, Some(&pin))?;
        assert_eq!(fs::read(back.join("buckets"))?, b"admin\nstate\nusage");

        fs::write(off.join("forge.zip"), "lost")?;
        let bad = dir("bad")?;
        assert!(transfer(&off, &bad, Some(&sha)).is_err());
        assert!(fs::read_dir(&bad)?.next().is_none());
        Ok(())
    }
}
