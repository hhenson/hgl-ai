use super::*;

const INI: &str = include_str!("forge.ini");
const UNIT: &str =
    "[Service]\nUser=forgejo\nExecStart=/x web --config /var/lib/forgejo/custom/conf/app.ini\n";

fn check(root: &Path, ini: &str, unit: &str, expected: bool) -> String {
    let profile = format!(
        r#"
url = "https://forge.example"
binary = "/x"
app_ini_sha256 = "{:x}"
unit_sha256 = "{:x}"
[server]
listen = "127.0.0.1:3000"
run_user = "forgejo"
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
