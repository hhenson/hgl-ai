//! v2 forge_backup.rs with a frozen staging directory in place of a
//! scheduled capture. Never open a configured service or run a migration.
use super::*;
use hgl_ai_kit::testing::{
    hub_process::HubOptions,
    layout::{Layout, render_conf},
};

fn private(path: &Path) {
    fs::DirBuilder::new().mode(0o700).create(path).unwrap();
}

fn sqlite(root: &Path, db: &str, query: &str) -> String {
    let out = Command::new("sqlite3")
        .current_dir(root)
        .env_clear()
        .env("HOME", root)
        .env("TMPDIR", root)
        .args(["-init", "/dev/null", "-batch", db, query])
        .output()
        .unwrap();
    ok(&out);
    String::from_utf8(out.stdout).unwrap()
}

fn git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(repo)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(["-c", "user.name=x", "-c", "user.email=x@example.com"])
        .args(args)
        .output()
        .unwrap();
    ok(&out);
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

#[tokio::test]
async fn forge_backup_restores_database_and_hub_and_rejects_incomplete_capture()
-> anyhow::Result<()> {
    let tmp = OwnedDir::new("cold-restore")?;
    let root = tmp.path().canonicalize()?;
    let src = root.join("source");
    let off = root.join("mounted");
    let dest = root.join("restore");
    for path in [&src, &off, &dest, &src.join("store")] {
        private(path);
    }
    sqlite(
        &root,
        "fixture.db",
        "CREATE TABLE repository(owner_name TEXT, lower_name TEXT, is_archived INTEGER);
         INSERT INTO repository VALUES ('example','active',0),('example','archived',1);",
    );
    sqlite(&root, "fixture.db", ".backup source/forge.db");
    fs::set_permissions(src.join("forge.db"), fs::Permissions::from_mode(0o600))?;
    for name in ["active", "archived"] {
        let repo = src.join(format!("repos/example/{name}.git"));
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&repo)?;
        git(&repo, &["init", "--quiet", "--bare", "--template="]);
        let tree = git(&repo, &["hash-object", "-w", "-t", "tree", "/dev/null"]);
        let commit = git(&repo, &["commit-tree", &tree, "-m", name]);
        git(&repo, &["update-ref", "refs/heads/main", &commit]);
    }
    owner_only(&src.join("repos"));
    let ini = "[database]\nDB_TYPE = sqlite3\nPATH = forge.db\n";
    write(&src.join("app.ini"), ini);

    let layout = Layout::read(Path::new("../../contracts")).unwrap();
    let admin = Credential::generate("admin")?;
    let accounts = layout.render_accounts(&[admin.public_key()], &[]).unwrap();
    let start = |path: &Path| {
        HubOptions::conf(render_conf("127.0.0.1", 0, &path.join("store"), &accounts))
            .dir(root.join("server"))
            .start()
    };
    let connect = |url: String| {
        async_nats::ConnectOptions::new()
            .max_reconnects(0)
            .nkey(admin.keypair().seed().unwrap())
            .connect(url)
    };
    // A fresh hub has its buckets and no record (#3603).
    let fresh = root.join("fresh");
    let kept = root.join("kept");
    for path in [&fresh, &kept, &fresh.join("store")] {
        private(path);
    }
    fs::copy(src.join("forge.db"), fresh.join("forge.db"))?;
    let mut server = start(&fresh);
    {
        let js = async_nats::jetstream::new(connect(server.url().to_owned()).await?);
        layout.apply(&js, |_| {}).await.unwrap();
    }
    server.stop_graceful();
    let (from, to) = (fresh.to_str().unwrap(), kept.to_str().unwrap());
    ok(&run(&root, &["install", "backup", from, to, "--json"], ""));

    let mut server = start(&src);
    let records = [
        ("doc_state", "decision"),
        ("doc_builder", "recipe"),
        ("doc_tester", "verdict"),
    ];
    {
        let js = async_nats::jetstream::new(connect(server.url().to_owned()).await?);
        layout.apply(&js, |_| {}).await.unwrap();
        for (bucket, body) in records {
            js.get_key_value(bucket)
                .await?
                .put("fixture", body.into())
                .await?;
        }
        js.publish("_req.bridge.one.ask.health", "waiting".into())
            .await?
            .await?;
    }
    server.stop_graceful();
    write(&src.join("store/nats.pid"), "stale");
    let from = src.to_str().unwrap();
    let mounted = off.to_str().unwrap();
    let target = dest.to_str().unwrap();
    let backup = || run(&root, &["install", "backup", from, mounted, "--json"], "");
    let meta = src.join("store/jetstream/HUB/streams/KV_doc_state/meta.sum");
    let metadata = fs::read(&meta)?;
    fs::remove_file(&meta)?;
    assert!(!backup().status.success());
    fs::write(&meta, metadata)?;
    fs::set_permissions(&meta, fs::Permissions::from_mode(0o600))?;
    // Cut: the buckets' indexes count records whose blocks are gone.
    let mut blocks = vec![];
    for stream in src.join("store/jetstream/HUB/streams").read_dir()? {
        let stream = stream?;
        if stream.file_name().to_string_lossy().starts_with("KV_") {
            for file in stream.path().join("msgs").read_dir()? {
                let path = file?.path();
                if path.extension().is_some_and(|e| e == "blk") {
                    blocks.push((fs::read(&path)?, path.clone()));
                    fs::write(path, "")?;
                }
            }
        }
    }
    assert!(blocks.iter().any(|(bytes, _)| !bytes.is_empty()));
    let out = backup();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("empty or incomplete"));
    for (bytes, path) in blocks {
        fs::write(path, bytes)?;
    }
    let db = src.join("forge.db");
    let data = fs::read(&db)?;
    write(&db, "corrupt");
    assert!(!backup().status.success());
    fs::write(&db, &data)?;
    let wal = src.join("forge.db-wal");
    write(&wal, "not a frozen dump");
    assert!(!backup().status.success());
    fs::remove_file(wal)?;
    assert!(off.read_dir()?.next().is_none());

    let out = backup();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let manifest = off.join("manifest.json");
    let bytes = fs::read(&manifest)?;
    let pin = format!("{:x}", Sha256::digest(&bytes));
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout)?["messages"][0],
        format!("verified manifest {pin}")
    );
    assert!(!off.join("store/nats.pid").exists());
    let doctor = || run(&root, &["doctor", "backup", mounted, &pin, "--json"], "");
    let restore = |expected: &str| {
        run(
            &root,
            &["install", "restore", mounted, target, expected, "--json"],
            "",
        )
    };
    let out = doctor();
    ok(&out);
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout)?[0]["level"],
        "ok"
    );
    assert!(!restore(&"0".repeat(64)).status.success());
    fs::remove_file(&manifest)?;
    assert!(!doctor().status.success());
    write(&manifest, "{bad");
    assert!(!doctor().status.success());
    fs::write(&manifest, &bytes)?;
    for file in [
        "forge.db",
        "app.ini",
        "store/jetstream/HUB/streams/KV_doc_builder/meta.inf",
        "repos/example/active.git/HEAD",
    ] {
        let path = off.join(file);
        let original = fs::read(&path)?;
        let mut tampered = original.clone();
        tampered[0] ^= 1;
        fs::write(&path, tampered)?;
        assert!(!doctor().status.success(), "{file}");
        assert!(!restore(&pin).status.success(), "{file}");
        assert!(dest.read_dir()?.next().is_none());
        fs::write(path, original)?;
    }
    let within = root.to_str().unwrap();
    let practise = [
        "doctor",
        "backup",
        mounted,
        &pin,
        "--verify-restore",
        within,
    ];
    let practised = run(&root, &[&practise[..], &["--json"]].concat(), "");
    ok(&practised);
    let checks: Value = serde_json::from_slice(&practised.stdout)?;
    assert_eq!(checks[1]["level"], "ok");
    // Restore using the mounted copy alone. Reapplying the layout could
    // conceal a missing stream, so do not provision the replacement hub.
    fs::remove_dir_all(&src)?;
    ok(&restore(&pin));
    assert!(!restore(&pin).status.success());
    for file in ["forge.db", "app.ini", "manifest.json"] {
        assert_eq!(dest.join(file).metadata()?.mode() & 0o777, 0o600);
    }
    assert_eq!(fs::read(dest.join("manifest.json"))?, bytes);
    assert_eq!(fs::read_to_string(dest.join("app.ini"))?, ini);
    assert_eq!(
        sqlite(
            &dest,
            "forge.db",
            "PRAGMA integrity_check; SELECT lower_name,is_archived FROM repository ORDER BY lower_name;"
        ),
        "ok\nactive|0\narchived|1\n"
    );
    for name in ["active", "archived"] {
        let repo = dest.join(format!("repos/example/{name}.git"));
        assert_eq!(git(&repo, &["log", "--format=%s", "main"]), name);
    }
    let mut restored = start(&dest);
    let js = async_nats::jetstream::new(connect(restored.url().to_owned()).await?);
    for (bucket, body) in records {
        assert_eq!(
            js.get_key_value(bucket).await?.get("fixture").await?,
            Some(body.into())
        );
    }
    let req = js.get_stream("REQ").await?;
    assert_eq!(req.cached_info().state.messages, 1);
    let msg = req
        .get_raw_message(req.cached_info().state.first_sequence)
        .await?;
    assert_eq!(msg.subject.as_str(), "_req.bridge.one.ask.health");
    assert_eq!(&msg.payload[..], b"waiting");
    restored.stop_graceful();
    ok(&doctor());
    Ok(())
}
