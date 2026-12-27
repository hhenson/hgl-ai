use super::*;

const INI: &str = include_str!("forge.ini");
const UNIT: &str = "[Service]\nUser=forgejo\nWorkingDirectory=/var/lib/forgejo\nExecStart=/x web --config /var/lib/forgejo/custom/conf/app.ini\n";

fn hardened_unit() -> String {
    format!(
        "{UNIT}PrivateTmp=true\nProtectSystem=strict\nProtectHome=true\nReadWritePaths=/var/lib/forgejo\n"
    )
}

fn check(root: &Path, ini: &str, unit: &str, expected: bool) -> String {
    check_url(root, ini, unit, expected, "https://forge.example")
}

fn check_url(root: &Path, ini: &str, unit: &str, expected: bool, url: &str) -> String {
    check_profile(root, ini, unit, expected, url, "forgejo")
}

fn check_profile(
    root: &Path,
    ini: &str,
    unit: &str,
    expected: bool,
    url: &str,
    user: &str,
) -> String {
    let profile = format!(
        r#"
url = "{url}"
binary = "/x"
app_ini_sha256 = "{:x}"
unit_sha256 = "{:x}"
[server]
listen = "127.0.0.1:3000"
run_user = "{user}"
data_dir = "/var/lib/forgejo"
database = "sqlite3"
"#,
        Sha256::digest(ini),
        Sha256::digest(unit)
    );
    let out = run(
        root,
        &["install", "check-forge", root.to_str().unwrap(), "--json"],
        &profile,
    );
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(out.stderr.is_empty());
    let text = result.to_string();
    assert!(!text.contains("private-marker"));
    assert_eq!(out.status.success(), expected, "{text}");
    assert_eq!(result["ok"], expected);
    text
}

#[test]
fn matching_root_identity_and_legacy_lfs_paths_are_checked() {
    let dir = OwnedDir::new("forge-identity").unwrap();
    let root = dir.path();
    fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
    let app = root.join("app.ini");
    let service = root.join("forge.service");
    for user in ["root", "0", "000"] {
        let ini = INI.replace("RUN_USER = forgejo", &format!("RUN_USER = {user}"));
        let unit = UNIT.replace("User=forgejo", &format!("User={user}"));
        write(&app, &ini);
        write(&service, &unit);
        assert!(
            check_profile(root, &ini, &unit, false, "https://forge.example", user)
                .contains("invalid run_user")
        );
    }
    write(&service, UNIT);
    let lfs = INI.replace(
        "LFS_START_SERVER = false",
        "LFS_START_SERVER = true\nLFS_CONTENT_PATH = /srv/private-marker",
    );
    for (extra, count) in [
        ("", 1),
        ("[lfs]\nPATH =", 1),
        ("[lfs]\nPATH = /var/lib/forgejo/data/lfs", 0),
        ("[lfs]\nPATH = /srv/other", 1),
        ("[storage.lfs]\nPATH = /srv/private-marker/", 1),
    ] {
        let ini = format!("{lfs}\n{extra}");
        write(&app, &ini);
        assert!(check(root, &ini, UNIT, true).contains(&format!("review: {count}")));
    }
}

#[test]
fn check_forge_is_read_only_and_pins_both_copies() {
    let dir = OwnedDir::new("forge-check").unwrap();
    let root = dir.path();
    fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
    let app = root.join("app.ini");
    let service = root.join("forge.service");
    let ini = INI
        .replace("SECRET_KEY = a", "SECRET_KEY_URI = file:/private-marker")
        .replace(
            "ROOT = /var/lib/forgejo/repos",
            "ROOT = /srv/private-marker",
        );
    write(&app, &ini);
    write(&service, UNIT);
    for _ in 0..2 {
        assert!(check(root, &ini, UNIT, true).contains("review: 1"));
    }
    assert_eq!(fs::read_to_string(&app).unwrap(), ini);
    assert_eq!(fs::read_to_string(&service).unwrap(), UNIT);
    assert_eq!(fs::read_dir(root).unwrap().count(), 2);
    assert!(check(root, INI, UNIT, false).contains("app.ini digest"));
    let override_unit =
        format!("{UNIT}\n[Service]\nExecStart =\nExecStart = /x web -c /private-marker\n");
    write(&service, &override_unit);
    assert!(check(root, &ini, UNIT, false).contains("forge.service digest"));
    assert!(check(root, &ini, &override_unit, false).contains("ExecStart"));
    write(&service, UNIT);
    let drift = ini.replace("RUN_USER = forgejo", "RUN_USER = private-marker");
    write(&app, &drift);
    assert!(check(root, &drift, UNIT, false).contains("RUN_USER"));
}

#[test]
fn check_forge_requires_private_single_link_files() {
    let dir = OwnedDir::new("forge-private").unwrap();
    let root = dir.path();
    fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
    let app = root.join("app.ini");
    let service = root.join("forge.service");
    write(&app, INI);
    assert!(check(root, INI, UNIT, false).contains("forge.service"));
    write(&service, UNIT);
    fs::set_permissions(&service, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(check(root, INI, UNIT, false).contains("forge.service"));
    write(&service, UNIT);
    let other = root.join("copy");
    fs::hard_link(&app, &other).unwrap();
    assert!(check(root, INI, UNIT, false).contains("app.ini"));
    fs::remove_file(&app).unwrap();
    symlink(&other, &app).unwrap();
    assert!(check(root, INI, UNIT, false).contains("app.ini"));
}

#[test]
fn frozen_directory_links_are_refused_with_or_without_a_trailing_slash() {
    let dir = OwnedDir::new("forge-dir").unwrap();
    let root = dir.path().join("copies");
    fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    write(&root.join("app.ini"), INI);
    write(&root.join("forge.service"), UNIT);
    check(&root, INI, UNIT, true);
    let link = dir.path().join("link");
    symlink(&root, &link).unwrap();
    for suffix in ["", "/", "/.", "//"] {
        let spelling = format!("{}{suffix}", link.display());
        check(Path::new(&spelling), INI, UNIT, false);
    }
}

#[test]
fn sqlite_uri_spellings_require_manual_review_before_mount_checks() {
    let dir = OwnedDir::new("forge-sqlite").unwrap();
    let root = dir.path();
    fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
    let hardened = hardened_unit();
    let verify = |path: &str, unit: &str, expected| {
        let ini = INI.replace("/var/lib/forgejo/data/forge.db", path);
        write(&root.join("app.ini"), &ini);
        write(&root.join("forge.service"), unit);
        let report = check(root, &ini, unit, expected);
        if !expected {
            assert!(report.contains("[database] PATH") && report.contains("manually"));
        }
    };
    let plain = "data/forge db.sqlite";
    let escaped = "data/forge%20db.sqlite";
    verify(plain, &hardened, true);
    verify("%(WORK_PATH)s/data/forge db.sqlite", &hardened, true);
    verify("%(WORK_PATH)s/data/forge%20db.sqlite", &hardened, false);
    verify(escaped, &hardened, false);
    verify("//var/lib/forgejo/data/forge.db", &hardened, false);
    for suffix in ["", "-journal", "-wal", "-shm"] {
        let unit = format!("{hardened}ReadOnlyPaths=\"/var/lib/forgejo/{plain}{suffix}\"\n");
        verify(plain, &unit, false);
        verify(escaped, &unit, false);
    }
}

#[test]
fn pinned_settings_and_late_overrides_are_checked_together() {
    let dir = OwnedDir::new("forge-override").unwrap();
    let root = dir.path();
    fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
    let app = root.join("app.ini");
    let service = root.join("forge.service");
    write(&service, UNIT);
    let ini = format!(
        "[DEFAULT]\nBASE=/srv\n{INI}\n[server]\nHTTP_PORT='3000' ; comment\n[storage.lfs]\nPATH=%(BASE)s/uploads/"
    );
    write(&app, &ini);
    assert!(check(root, &ini, UNIT, true).contains("review: 1"));
    for (extra, field) in [
        ("[server]\nHTTP_PORT=4000", "HTTP_PORT"),
        ("[security]\nINSTALL_LOCK=tRue", "INSTALL_LOCK"),
        ("[security]\nSECRET_KEY= # private-marker", "SECRET_KEY"),
        ("[openid]\nENABLE_OPENID_SIGNUP=yes", "ENABLE_OPENID_SIGNUP"),
        ("[server]\nPROTOCOL=http+unix", "PROTOCOL"),
        (
            "[security]\nSECRET_KEY_URI=file:/private-marker",
            "SECRET_KEY",
        ),
        (
            "[security]\nINTERNAL_TOKEN=\nINTERNAL_TOKEN_URI=https://forge.example/private-marker",
            "INTERNAL_TOKEN",
        ),
    ] {
        let changed = format!("{ini}\n{extra}");
        write(&app, &changed);
        assert!(check(root, &changed, UNIT, false).contains(field));
    }
    let bad_url = "https://forge.example/private-marker%0x";
    let changed = ini.replace("https://forge.example", bad_url);
    write(&app, &changed);
    assert!(check_url(root, &changed, UNIT, false, bad_url).contains("invalid Forgejo URL"));
    write(&app, &ini);
    for unit in [
        format!("{UNIT}[Install]\n\u{feff}[Service]\nWorkingDirectory=/private-marker"),
        UNIT.replace("/x web", "/x\u{a0}web"),
        format!("{UNIT}[Install]\nWantedBy=example.target \\\n[Service]\nWorkingDirectory=/other"),
        format!("{UNIT}[Service]\nDynamicUser=yes\nPrivateTmp=no"),
    ] {
        write(&service, &unit);
        check(root, &ini, &unit, false);
    }
    let hardened = hardened_unit();
    write(&service, &hardened);
    check(root, &ini, &hardened, true);
    let managed = format!("{hardened}[Service]\nReadWritePaths=\nStateDirectory=forgejo\n");
    write(&service, &managed);
    check(root, &ini, &managed, true);
    for extra in [
        "ReadWritePaths=",
        "StateDirectory=forgejo::ro",
        "StateDirectory=forgejo/data/forge.db",
        "InaccessiblePaths=/var/lib/forgejo/data",
        "ReadOnlyPaths=/var/lib/forgejo/data",
        "ReadOnlyPaths=/var/lib/forgejo/data/forge.db",
        "ReadOnlyPaths=/var/lib/forgejo/data/forge.db-wal",
        "InaccessibleDirectories=/var/lib/forgejo",
        "InaccessiblePaths=/var/lib/forgejo/custom/conf",
        "NoExecPaths=/x",
        "WorkingDirectory=/private-marker",
        "RootDirectory=/private-marker",
        "BindPaths=/private-marker:/x",
    ] {
        let unit = format!("{hardened}\n[Service]\n{extra}");
        write(&service, &unit);
        check(root, &ini, &unit, false);
    }
}

#[test]
fn secret_files_and_directories_masked_from_the_service_are_named_not_shown() {
    let dir = OwnedDir::new("forge-masked").unwrap();
    let root = dir.path();
    fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
    let ini = INI
        .replace(
            "SECRET_KEY = a",
            "SECRET_KEY_URI = file:/etc/private-marker",
        )
        .replace("/var/lib/forgejo/repos", "private-marker/repos");
    write(&root.join("app.ini"), &ini);
    for (extra, field) in [
        ("", None),
        (
            "InaccessiblePaths=/etc/private-marker",
            Some("[security] SECRET_KEY_URI"),
        ),
        (
            "ReadOnlyPaths=/var/lib/forgejo/private-marker",
            Some("[repository] ROOT"),
        ),
    ] {
        let unit = format!("{}{extra}\n", hardened_unit());
        write(&root.join("forge.service"), &unit);
        let text = check(root, &ini, &unit, field.is_none());
        assert!(field.is_none_or(|field| text.contains(field)), "{text}");
    }
}

// Compare the same syntax with systemd's offline unit parser where installed.
// Only the disposable unit search path is used. No unit is installed or run.
// `tests.toml` leaves it out: the program needs `/tmp`, which a step may not write.
#[cfg(target_os = "linux")]
#[test]
fn forge_systemd_verify_launch_syntax() {
    let dir = OwnedDir::new("forge-systemd").unwrap();
    let root = dir.path();
    let path = root.join("fixture.service");
    let good = "[Unit]\nDefaultDependencies=no\n[Service]\nExecStart=/bin/true web -c /config\n";
    let with_install = format!("{good}[Install]\n");
    // A drop-in is a separate file for systemd. The ExecStart reset makes
    // recognition of its BOM-prefixed header observable in verify's exit.
    let override_text = "\u{feff}[Service]\nWorkingDirectory=/other\nExecStart=\n";
    for (text, drop_in, valid) in [
        (good.to_string(), None, true),
        (good.replace("[Service]", "[ Service ]"), None, false),
        (good.replace("/bin/true", "::/bin/true"), None, false),
        (good.replace("/bin/true", "/bin/true/"), None, false),
        (good.replace("true web", "true\u{a0}web"), None, false),
        (with_install.clone(), None, true),
        (with_install, Some(override_text), false),
        (
            format!("{good}[Install]\nWantedBy=example.target \\\n"),
            Some("[Service]\nWorkingDirectory=/other\nExecStart=\n"),
            false,
        ),
    ] {
        write(&path, &text);
        if let Some(data) = drop_in {
            let dir = root.join("fixture.service.d");
            fs::create_dir_all(&dir).unwrap();
            write(&dir.join("override.conf"), data);
        }
        let result = Command::new("systemd-analyze")
            .env_clear()
            .env("SYSTEMD_UNIT_PATH", root)
            .env("SYSTEMD_ENVIRONMENT_GENERATOR_PATH", root.join("empty"))
            .env("TMPDIR", root)
            .args(["--man=no", "--generators=no", "verify"])
            .arg(&path)
            .output();
        if matches!(&result,Err(e) if e.kind()==std::io::ErrorKind::NotFound) {
            eprintln!("systemd-analyze unavailable, native comparison skipped");
            return;
        }
        let out = result.unwrap();
        assert_eq!(
            out.status.success(),
            valid,
            "{text}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
