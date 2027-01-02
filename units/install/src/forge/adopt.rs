//! Read-only checks from v2 forge/adopt.rs, render.rs and config/forge_install.rs.
//! Check a frozen pair of reviewed files. Never resolve a path from either.

use super::{ini::Ini, service::Sandbox, storage};
use std::{
    collections::BTreeSet,
    fs::File,
    path::{Path, PathBuf},
};

use crate::{client::digest, files};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForgeInstall {
    url: String,
    binary: String,
    #[serde(default)]
    public_url: String,
    app_ini_sha256: String,
    unit_sha256: String,
    server: ForgeServer,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ForgeServer {
    listen: String,
    run_user: String,
    data_dir: String,
    #[serde(default)]
    database: ForgeDatabase,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "lowercase")]
enum ForgeDatabase {
    #[default]
    Sqlite3,
    Postgres,
}

pub(super) fn name_ok(s: &str) -> bool {
    s != "root"
        && s.bytes().any(|b| b != b'0')
        && s.len() <= 40
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.'))
        && !s.starts_with(['-', '.'])
        && !s.ends_with('.')
}

fn plain_url(u: &str) -> bool {
    let Some(rest) = u
        .strip_prefix("https://")
        .or_else(|| u.strip_prefix("http://"))
    else {
        return false;
    };
    let host = rest.split('/').next().unwrap_or_default();
    !host.is_empty()
        && !host.contains(['@', '%'])
        && !host.ends_with(':')
        && super::valid_escapes(rest)
        && url::Url::parse(u).is_ok_and(|url| url.has_host() && url.port() != Some(0))
        && !rest.contains(['?', '#', ' ', '\\'])
        && rest.bytes().all(|b| b.is_ascii_graphic())
}

impl ForgeInstall {
    fn service_url(&self) -> &str {
        if self.public_url.is_empty() {
            &self.url
        } else {
            &self.public_url
        }
    }

    fn validate(&self) -> Result<()> {
        let s = &self.server;
        ensure!(
            plain_url(&self.url) && plain_url(self.service_url()),
            "invalid Forgejo URL"
        );
        ensure!(
            self.binary.starts_with('/') && !self.binary.ends_with('/') && listable(&self.binary),
            "invalid binary"
        );
        ensure!(name_ok(&s.run_user), "invalid run_user");
        ensure!(
            s.data_dir.starts_with('/') && listable(&s.data_dir),
            "invalid data_dir"
        );
        ensure!(split_listen(&s.listen).is_some(), "invalid listen address");
        Ok(())
    }
}

fn split_listen(listen: &str) -> Option<(&str, u16)> {
    let (host, port) = listen.rsplit_once(':')?;
    let port = port.parse::<std::num::NonZeroU16>().ok()?.get();
    if let Some(ip) = host.strip_prefix('[').and_then(|v| v.strip_suffix(']')) {
        ip.parse::<std::net::Ipv6Addr>().ok()?;
        return Some((ip, port));
    }
    (!host.is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-')))
    .then_some((host, port))
}

fn ini_path(s: &ForgeServer) -> String {
    format!("{}/custom/conf/app.ini", s.data_dir.trim_end_matches('/'))
}

fn pinned(dir: &File, root: &Path, name: &str, pin: &str) -> Result<String> {
    let bytes = files::read_at(dir, &root.join(name), 1 << 20);
    let bytes = bytes.with_context(|| format!("missing or unsafe {name}"))?;
    ensure!(digest(&bytes) == pin, "{name} digest mismatch");
    ensure!(!bytes.contains(&0), "invalid {name}");
    String::from_utf8(bytes).map_err(|_| anyhow::anyhow!("invalid {name}"))
}

pub fn check(root: &Path, f: ForgeInstall) -> Result<()> {
    f.validate()?;
    // A trailing slash or /. makes the symlink an intermediate component
    // on some platforms. Open the same final name with O_NOFOLLOW in all cases.
    let root: PathBuf = root.components().collect();
    let dir = files::DirectoryLock::acquire(files::directory(&root, false)?)?;
    let text = pinned(&dir, &root, "app.ini", &f.app_ini_sha256)?;
    let unit = pinned(&dir, &root, "forge.service", &f.unit_sha256)?;
    let sandbox = super::service::reviewed_sandbox(
        &unit,
        &f.binary,
        &f.server.run_user,
        &f.server.data_dir,
        &ini_path(&f.server),
    )
    .context(
        "cannot confirm service User, WorkingDirectory, filesystem mapping and ExecStart for reviewed profile, review static identity and mount settings manually",
    )?;
    let ini = Ini::parse(&text)?;
    let drift = problems(&ini, &f);
    ensure!(drift.is_empty(), "app.ini drift: {}", drift.join(", "));
    if matches!(f.server.database, ForgeDatabase::Sqlite3)
        && let Some(path) = ini.get("database", "PATH").filter(|v| !v.is_empty())
    {
        ensure!(
            sandbox.sqlite_writable(&f.server.data_dir, path),
            "cannot confirm SQLite writes for [database] PATH and journals, review mount settings manually"
        );
    }
    let blocked = blocked(&ini, &f.server, &sandbox);
    ensure!(
        blocked.is_empty(),
        "cannot confirm service access for {}, review mount settings manually",
        blocked.join(", ")
    );
    report!(
        "offline Forgejo settings and ExecStart config path match, distinct external directories in explicit absolute v2 and storage PATH settings to review: {}",
        external_paths(&ini, &f.server).len()
    );
    Ok(())
}

const PATH_KEYS: [(&str, &str, bool); 10] = [
    ("database", "PATH", true),
    ("repository", "ROOT", false),
    ("server", "APP_DATA_PATH", false),
    ("log", "ROOT_PATH", false),
    ("lfs", "PATH", false),
    ("attachment", "PATH", false),
    ("indexer", "ISSUE_INDEXER_PATH", false),
    ("indexer", "REPO_INDEXER_PATH", false),
    ("picture", "AVATAR_UPLOAD_PATH", false),
    ("picture", "REPOSITORY_AVATAR_UPLOAD_PATH", false),
];

// Inventory only explicit settings. Avoid including operator-supplied
// storage section names in diagnostics.
fn paths<'a>(
    ini: &'a Ini<'_>,
) -> impl Iterator<Item = (&'static str, &'static str, bool, &'a str)> {
    let known = PATH_KEYS
        .into_iter()
        .filter_map(move |(section, key, file)| {
            if file && ini.get("database", "DB_TYPE") != Some("sqlite3") {
                return None;
            }
            if section == "lfs"
                && ini.get(section, key).is_none_or(str::is_empty)
                && ini.boolean("server", "LFS_START_SERVER") == Some(true)
            {
                let legacy = "LFS_CONTENT_PATH";
                return Some(("server", legacy, false, ini.get("server", legacy)?));
            }
            Some((section, key, file, ini.get(section, key)?))
        });
    known.chain(
        ini.storage_sections()
            .filter_map(|name| Some(("storage", "PATH", false, ini.get(name, "PATH")?))),
    )
}

fn external_paths(ini: &Ini, s: &ForgeServer) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for (section, key, file, value) in paths(ini) {
        let mut path: PathBuf = Path::new(value).components().collect();
        if !path.is_absolute() {
            continue;
        }
        if file {
            path.pop();
        }
        if !path.starts_with(&s.data_dir) && seen.insert(path.clone()) {
            out.push((format!("[{section}] {key}"), path.display().to_string()));
        }
    }
    out
}

/// The settings whose secret file the service cannot read, or whose explicit directory below
/// `data_dir` it cannot write. Only names of settings, as in `problems`.
fn blocked(ini: &Ini, s: &ForgeServer, sandbox: &Sandbox) -> Vec<String> {
    let mut out = Vec::new();
    for (section, key, used) in secrets(ini) {
        if used
            && let Some(path) = ini.secret_file(section, key)
            && !path.is_ok_and(|path| sandbox.file_readable(path))
        {
            out.push(format!("[{section}] {key}_URI"));
        }
    }
    // Forgejo resolves these against its work path, and storage in its own way.
    let work = Path::new(&s.data_dir);
    // Only a `bleve` indexer, the default, opens its path.
    let bleve = |key| matches!(ini.get("indexer", key), None | Some("" | "bleve"));
    let used = |key| match key {
        "ISSUE_INDEXER_PATH" => bleve("ISSUE_INDEXER_TYPE"),
        "REPO_INDEXER_PATH" => {
            ini.boolean("indexer", "REPO_INDEXER_ENABLED") == Some(true)
                && bleve("REPO_INDEXER_TYPE")
        }
        _ => true,
    };
    let fixed = PATH_KEYS
        .into_iter()
        .filter(|(section, ..)| matches!(*section, "repository" | "server" | "log" | "indexer"))
        .filter(|(_, key, _)| used(*key))
        .filter_map(|(section, key, _)| {
            let value = ini.get(section, key).filter(|v| !v.is_empty())?;
            Some((
                format!("[{section}] {key}"),
                storage::plain(work.join(value)),
            ))
        });
    let storages = storage::directories(ini, &s.data_dir)
        .into_iter()
        .filter_map(|d| Some((d.setting?, d.path)));
    for (setting, path) in fixed.chain(storages) {
        let writable =
            path.is_some_and(|path| !path.starts_with(work) || sandbox.directory_writable(&path));
        if !writable && !out.contains(&setting) {
            out.push(setting);
        }
    }
    out
}

/// Each secret, and whether Forgejo uses it with these settings.
fn secrets(ini: &Ini) -> [(&'static str, &'static str, bool); 4] {
    let lfs = ini.boolean("server", "LFS_START_SERVER") == Some(true);
    [
        ("security", "SECRET_KEY", true),
        ("security", "INTERNAL_TOKEN", true),
        ("oauth2", "JWT_SECRET", true),
        ("server", "LFS_JWT_SECRET", lfs),
    ]
}

/// A path the unit can list in `ReadWritePaths`, which separates by whitespace.
fn listable(p: &str) -> bool {
    !p.trim_end_matches('/').is_empty()
        && !p.split('/').any(|part| matches!(part, "." | ".."))
        && !p.contains(char::is_control)
        && !p.contains(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '\\' | '%' | '$'))
}

/// Only report field names. Even unexpected fields can contain credentials.
fn problems(ini: &Ini, f: &ForgeInstall) -> Vec<String> {
    let s = &f.server;
    let mut p = Vec::new();
    let mut want = |what: &str, got: Option<&str>, expected: &str| {
        let matches = match what {
            "ROOT_URL" | "WORK_PATH" => {
                got.map(|g| g.trim_end_matches('/')) == Some(expected.trim_end_matches('/'))
            }
            _ => got == Some(expected),
        };
        if !matches {
            p.push(what.to_owned());
        }
    };
    want("RUN_USER", ini.get("", "RUN_USER"), &s.run_user);
    want("WORK_PATH", ini.get("", "WORK_PATH"), &s.data_dir);
    want("ROOT_URL", ini.get("server", "ROOT_URL"), f.service_url());
    if let Some((host, port)) = split_listen(&s.listen) {
        want("HTTP_ADDR", ini.get("server", "HTTP_ADDR"), host);
        want(
            "HTTP_PORT",
            ini.get("server", "HTTP_PORT"),
            &port.to_string(),
        );
    }
    let db = match s.database {
        ForgeDatabase::Sqlite3 => "sqlite3",
        ForgeDatabase::Postgres => "postgres",
    };
    want("DB_TYPE", ini.get("database", "DB_TYPE"), db);
    if !matches!(
        ini.get("server", "PROTOCOL"),
        None | Some("http" | "https" | "fcgi")
    ) {
        p.push("[server] PROTOCOL must use TCP".into());
    }
    for (section, key, _, v) in paths(ini) {
        if v.split('/').any(|part| part == "..") {
            p.push(format!("[{section}] {key} contains traversal"));
        }
    }
    for (what, path) in external_paths(ini, s) {
        if !listable(&path) {
            p.push(format!("{what} cannot be listed in ReadWritePaths"));
        }
    }
    for (section, key, required) in secrets(ini) {
        if required && !ini.valid_secret_source(section, key) {
            p.push(format!(
                "[{section}] expected {key} or a valid {key}_URI, exactly one"
            ));
        }
    }
    // Forgejo falls back to its default for a value that it cannot read.
    for (section, key) in [
        ("server", "LFS_START_SERVER"),
        ("openid", "ENABLE_OPENID_SIGNUP"),
    ] {
        if ini.get(section, key).is_some_and(|v| !v.is_empty())
            && ini.boolean(section, key).is_none()
        {
            p.push(format!("[{section}] {key} is not a recognized boolean"));
        }
    }
    // With DISABLE_REGISTRATION true the default is false, but an explicit
    // OpenID signup setting overrides it regardless of the sign-in option.
    if ini.boolean("openid", "ENABLE_OPENID_SIGNUP") == Some(true) {
        p.push("[openid] ENABLE_OPENID_SIGNUP is true".into());
    }
    for (section, key) in [
        ("security", "INSTALL_LOCK"),
        ("service", "DISABLE_REGISTRATION"),
        ("service", "REQUIRE_SIGNIN_VIEW"),
    ] {
        if ini.boolean(section, key) != Some(true) {
            p.push(format!("[{section}] {key} is not true"));
        }
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_file_of_the_forge_keeps_its_cause() {
        use crate::refusal::tests::{file, place, why};
        let (_dir, root, _) = place();
        file(&root.join("app.ini"), "x", 0o644);
        let dir = File::open(&root).unwrap();
        let said = why(pinned(&dir, &root, "app.ini", ""));
        assert!(
            said.starts_with("missing or unsafe app.ini: ")
                && said.ends_with("app.ini: its mode is 0644, not 0600"),
            "{said}"
        );
        // So does what the command prints, in both forms.
        let e = pinned(&dir, &root, "app.ini", "").unwrap_err();
        assert_eq!(crate::failure(&e, false), format!("Error: {said}"));
        let json: serde_json::Value = serde_json::from_str(&crate::failure(&e, true)).unwrap();
        assert_eq!(json, serde_json::json!({"ok": false, "error": said}));
        let said = why(pinned(&dir, &root, "none", ""));
        assert!(said.contains("os error 2"), "{said}");
    }

    fn forge() -> ForgeInstall {
        toml::from_str(
            r#"
url = "https://forge.example"
binary = "/x"
app_ini_sha256 = "fixture"
unit_sha256 = "fixture"
[server]
listen = "127.0.0.1:3000"
run_user = "forgejo"
data_dir = "/var/lib/forgejo"
"#,
        )
        .unwrap()
    }

    fn rendered() -> &'static str {
        include_str!("../../integration/live/forge.ini")
    }

    fn writable_paths(text: &str, s: &ForgeServer) -> Vec<String> {
        external_paths(&Ini::parse(text).unwrap(), s)
            .into_iter()
            .map(|(_, path)| path)
            .collect()
    }

    fn drift(text: &str, f: &ForgeInstall) -> Vec<String> {
        problems(&Ini::parse(text).unwrap(), f)
    }

    #[test]
    fn a_file_the_profile_wrote_is_adoptable() {
        let f = forge();
        assert_eq!(drift(rendered(), &f), Vec::<String>::new());
    }

    #[test]
    fn paths_outside_the_data_directory_are_the_units_to_make_writable() {
        let f = forge();
        let s = &f.server;
        assert!(writable_paths(rendered(), s).is_empty());
        let text = rendered()
            .replace(
                "PATH = /var/lib/forgejo/data/forge.db",
                "PATH = /srv/db/forge.db",
            )
            .replace("ROOT = /var/lib/forgejo/repos", "ROOT = /srv/git");
        assert_eq!(
            writable_paths(&text, s),
            vec!["/srv/db".to_string(), "/srv/git".to_string()]
        );
    }

    #[test]
    fn a_custom_database_root_and_secret_file_references_are_adoptable() {
        let f = forge();
        let text = rendered()
            .replace(
                "PATH = /var/lib/forgejo/data/forge.db",
                "PATH = /srv/db/forge.db",
            )
            .replace("ROOT = /var/lib/forgejo/repos", "ROOT = /srv/git")
            .replace(
                "SECRET_KEY = a",
                "SECRET_KEY_URI = file:/etc/forgejo/secret",
            );
        assert!(drift(&text, &f).is_empty());
    }

    #[test]
    fn a_file_that_the_configuration_does_not_describe_is_refused_before_anything_is_written() {
        let f = forge();
        for (from, to, needle) in [
            ("RUN_USER = forgejo", "RUN_USER = git", "RUN_USER"),
            (
                "WORK_PATH = /var/lib/forgejo",
                "WORK_PATH = /srv/forgejo",
                "WORK_PATH",
            ),
            ("HTTP_PORT = 3000", "HTTP_PORT = 8080", "HTTP_PORT"),
            ("DB_TYPE = sqlite3", "DB_TYPE = mysql", "DB_TYPE"),
            (
                "INSTALL_LOCK = true",
                "INSTALL_LOCK = false",
                "INSTALL_LOCK",
            ),
            (
                "DISABLE_REGISTRATION = true",
                "DISABLE_REGISTRATION = false",
                "DISABLE_REGISTRATION",
            ),
            ("INTERNAL_TOKEN = b", "INTERNAL_TOKEN =", "INTERNAL_TOKEN"),
            ("JWT_SECRET = c", "", "JWT_SECRET"),
        ] {
            let text = rendered().replace(from, to);
            let p = drift(&text, &f);
            assert!(p.iter().any(|l| l.contains(needle)), "{needle}: {p:?}");
        }
    }

    #[test]
    fn last_assignment_wins_and_names_are_case_sensitive() {
        let ini = Ini::parse("; c\n# c\nA=x\n[DEFAULT] ; top\nA='y' # note\n[Server]\nroot_url = \"https://h/\"\n[server]\nHTTP_PORT=1\n[server]\nHTTP_PORT: '2'; comment\nhttp_port=3").unwrap();
        assert_eq!(ini.get("", "A"), Some("y"));
        assert_eq!(ini.get("Server", "root_url"), Some("https://h/"));
        assert_eq!(ini.get("server", "ROOT_URL"), None);
        assert_eq!(ini.get("server", "HTTP_PORT"), Some("2"));
        let f = forge();
        for (from, to) in [
            ("[security]", "[Security]"),
            ("INSTALL_LOCK", "install_lock"),
            (
                "INSTALL_LOCK = true",
                "INSTALL_LOCK = true\nINSTALL_LOCK = false",
            ),
            (
                "REQUIRE_SIGNIN_VIEW = true",
                "REQUIRE_SIGNIN_VIEW = true\n[service]\nREQUIRE_SIGNIN_VIEW = no",
            ),
        ] {
            assert!(!drift(&rendered().replace(from, to), &f).is_empty());
        }
    }

    #[test]
    fn closed_registration_and_lfs_follow_go_ini_booleans() {
        let f = forge();
        let ini = rendered()
            .replace("INSTALL_LOCK = true", "INSTALL_LOCK = yes")
            .replace("LFS_START_SERVER = false", "LFS_START_SERVER = off")
            .replace("LFS_JWT_SECRET = d", "");
        assert!(drift(&ini, &f).is_empty());
        assert!(!drift(&ini.replace("yes", "tRuE"), &f).is_empty());
        assert!(!drift(&ini.replace("off", "On"), &f).is_empty());
        for enabled in ["y", "Yes", "ON", "TRUE", "1", "t"] {
            let text = format!("{ini}\n[openid]\nENABLE_OPENID_SIGNUP={enabled}");
            assert!(drift(&text, &f)[0].contains("ENABLE_OPENID_SIGNUP"));
            assert!(drift(&format!("{text}\nENABLE_OPENID_SIGNUP=no"), &f).is_empty());
        }
    }

    #[test]
    fn a_set_boolean_that_forgejo_cannot_read_is_drift() {
        let f = forge();
        let base = rendered().replace("LFS_START_SERVER = false\n", "");
        for (section, key) in [
            ("server", "LFS_START_SERVER"),
            ("openid", "ENABLE_OPENID_SIGNUP"),
        ] {
            let with = |v: &str| format!("{base}\n[{section}]\n{key} = {v}");
            for bad in ["tRuE", "OnN", "oN", "2", "enabled", "nO", "private-marker"] {
                let named = format!("[{section}] {key} is not a recognized boolean");
                assert_eq!(drift(&with(bad), &f), [named], "{bad}");
            }
            for unset in ["", "''", "# tRuE", "no", "False"] {
                assert_eq!(drift(&with(unset), &f), Vec::<String>::new(), "{unset}");
            }
        }
        assert!(drift(&base, &f).is_empty());
    }

    #[test]
    fn comments_secrets_and_tcp_listener() {
        let f = forge();
        for empty in ["# comment", "; nothing", "''", "\"\" ; comment", "``"] {
            let text = rendered().replace("SECRET_KEY = a", &format!("SECRET_KEY = {empty}"));
            assert!(drift(&text, &f)[0].contains("SECRET_KEY"));
        }
        let ini = rendered()
            .replace("HTTP_PORT = 3000", "HTTP_PORT = '3000' # comment")
            .replace("SECRET_KEY = a", "SECRET_KEY = `#;` ; comment");
        assert!(drift(&ini, &f).is_empty());
        for scheme in ["unix", "http+unix", "fcgi+unix", "invalid"] {
            assert!(
                drift(
                    &ini.replace("PROTOCOL = http", &format!("PROTOCOL = {scheme}")),
                    &f
                )[0]
                .contains("PROTOCOL")
            );
        }
    }

    #[test]
    fn explicit_directories_are_resolved_and_counted_once() {
        let f = forge();
        let text = format!(
            "BASE=/srv\n{}\n[storage.attachments]\nPATH=%(BASE)s/uploads/\n[storage.lfs]\nPREFIX=%(BASE)s\nPATH=%(PREFIX)s//uploads",
            rendered()
                .replace("/var/lib/forgejo/data/forge.db", "%(BASE)s/repos/forge.db")
                .replace("/var/lib/forgejo/repos", "/srv//repos/./")
        );
        assert_eq!(
            writable_paths(&text, &f.server),
            ["/srv/repos", "/srv/uploads"]
        );
        assert!(drift(&text, &f).is_empty());
        for bad in ["X=%(Y)s", "X=%(Y)s\nY=%(X)s", "X=%(X)s", "X=%(bad"] {
            assert!(Ini::parse(bad).is_err());
        }
    }

    #[test]
    fn secret_sources_are_exclusive_and_local() {
        let f = forge();
        let text = rendered().replace("LFS_START_SERVER = false", "LFS_START_SERVER = true");
        for (key, literal) in [
            ("SECRET_KEY", "a"),
            ("INTERNAL_TOKEN", "b"),
            ("JWT_SECRET", "c"),
            ("LFS_JWT_SECRET", "d"),
        ] {
            let setting = format!("{key} = {literal}");
            for uri in ["file:/unread", "file:///unread", "file:/example/one%20two"] {
                let reference = format!("{key}_URI = {uri}");
                assert!(drift(&text.replace(&setting, &reference), &f).is_empty());
                let conflict = text.replace(&setting, &format!("{setting}\n{reference}"));
                assert!(drift(&conflict, &f)[0].contains(key));
            }
            for bad in [
                "https://example.org/private-marker",
                "file:",
                "file:/",
                "file:relative",
                "file://other/path",
                "file:/path/",
                "file:/path%2",
                "file:/path?query",
                "file:/../name",
            ] {
                let mismatch = text.replace(&setting, &format!("{key}_URI = {bad}"));
                let report = drift(&mismatch, &f);
                assert_eq!(report.len(), 1);
                assert!(report[0].contains(key) && !report[0].contains(bad));
            }
        }
    }

    /// What `blocked` reports for `ini` under a hardened unit with `extra` settings.
    fn denied(ini: &str, extra: &str) -> Vec<String> {
        let f = forge();
        assert!(drift(ini, &f).is_empty());
        let unit = format!(
            "[Service]\nUser=forgejo\nWorkingDirectory=/var/lib/forgejo\nExecStart=/x web -c={}\nPrivateTmp=true\nProtectSystem=strict\nProtectHome=true\nReadWritePaths=/var/lib/forgejo\n{extra}",
            ini_path(&f.server)
        );
        let sandbox = super::super::service::reviewed_sandbox(
            &unit,
            &f.binary,
            &f.server.run_user,
            &f.server.data_dir,
            &ini_path(&f.server),
        )
        .unwrap();
        blocked(&Ini::parse(ini).unwrap(), &f.server, &sandbox)
    }

    #[test]
    fn the_service_must_be_able_to_read_each_secret_file() {
        let text = rendered().replace("LFS_START_SERVER = false", "LFS_START_SERVER = true");
        for (section, key, literal) in [
            ("security", "SECRET_KEY", "a"),
            ("security", "INTERNAL_TOKEN", "b"),
            ("oauth2", "JWT_SECRET", "c"),
            ("server", "LFS_JWT_SECRET", "d"),
        ] {
            let with = |uri: &str| {
                text.replace(&format!("{key} = {literal}"), &format!("{key}_URI = {uri}"))
            };
            let named = [format!("[{section}] {key}_URI")];
            for uri in ["file:/etc/keys/one%20two", "FILE:///etc/keys/one%20two"] {
                let ini = with(uri);
                // Forgejo opens the escaped spelling, not `one two`.
                let others = "InaccessiblePaths=/etc/keys/one /etc/key \"/etc/keys/one two\"";
                assert!(denied(&ini, others).is_empty());
                for mount in ["/etc", "/etc/keys/"] {
                    assert_eq!(denied(&ini, &format!("InaccessiblePaths={mount}")), named);
                }
            }
            assert_eq!(denied(&with("file:/home/svc/key"), ""), named);
            assert_eq!(denied(&with("file:/tmp/key"), ""), named);
            assert!(denied(&with("file:/home/svc/key"), "ProtectHome=read-only").is_empty());
            assert!(denied(&with("file:/etc/%2e%2e/k%00"), "").is_empty());
            // Go would escape these, so Forgejo would open another name.
            for other in [
                "/etc/k\u{e9}y",
                "/etc/<key>",
                "/etc/k^",
                "/etc/{key}",
                "/etc/k|",
            ] {
                assert_eq!(denied(&with(&format!("file:{other}")), ""), named);
            }
        }
        // Forgejo does not read the LFS secret while LFS is off.
        let off = rendered().replace("LFS_JWT_SECRET = d", "LFS_JWT_SECRET_URI = file:/tmp/key");
        assert!(denied(&off, "").is_empty());
    }

    #[test]
    fn explicit_directories_below_the_data_directory_must_be_writable() {
        let root = "/var/lib/forgejo";
        let text = rendered().replace("LFS_START_SERVER = false", "LFS_START_SERVER = true");
        let text = format!("{text}\n[indexer]\nREPO_INDEXER_ENABLED = true");
        // Forgejo resolves a storage path against APP_DATA_PATH, others against the work path.
        for (section, key, base) in [
            ("repository", "ROOT", root),
            ("server", "APP_DATA_PATH", root),
            ("log", "ROOT_PATH", root),
            ("indexer", "ISSUE_INDEXER_PATH", root),
            ("indexer", "REPO_INDEXER_PATH", root),
            ("lfs", "PATH", "/var/lib/forgejo/data"),
            ("server", "LFS_CONTENT_PATH", "/var/lib/forgejo/data"),
            ("attachment", "PATH", "/var/lib/forgejo/data"),
            ("packages", "PATH", "/var/lib/forgejo/data"),
            ("picture", "AVATAR_UPLOAD_PATH", "/var/lib/forgejo/data"),
            (
                "picture",
                "REPOSITORY_AVATAR_UPLOAD_PATH",
                "/var/lib/forgejo/data",
            ),
            ("storage.packages", "PATH", "/var/lib/forgejo/data"),
        ] {
            let name = section.split('.').next().unwrap();
            let named = [format!("[{name}] {key}")];
            for (value, base) in [
                (format!("{root}/area/one"), root),
                ("area/one".into(), base),
                ("./area//one/".into(), base),
            ] {
                let ini = format!("{text}\n[{section}]\n{key} = {value}");
                let other = if base == root { "data/area" } else { "area" };
                for unrelated in [format!("{base}/area/on"), format!("{root}/{other}")] {
                    assert!(denied(&ini, &format!("ReadOnlyPaths={unrelated}")).is_empty());
                }
                for (deny, path) in [
                    ("ReadOnlyPaths", "area"),
                    ("ReadOnlyPaths", "area/one"),
                    ("InaccessiblePaths", "area/one"),
                ] {
                    let deny = format!("{deny}={base}/{path}");
                    assert_eq!(denied(&ini, &deny), named, "{value} {deny}");
                }
                let reopened = format!("ReadOnlyPaths={base}/area\nReadWritePaths={base}/area/one");
                assert!(denied(&ini, &reopened).is_empty());
            }
            // The report counts a directory elsewhere for a manual review.
            let elsewhere = format!("{text}\n[{section}]\n{key} = /srv/one");
            assert!(denied(&elsewhere, "").is_empty());
        }
        // An indexer that is off or keeps its index elsewhere leaves its path alone.
        for (key, others, named) in [
            ("REPO_INDEXER_PATH", "", false),
            ("REPO_INDEXER_PATH", "REPO_INDEXER_TYPE = bleve", false),
            (
                "REPO_INDEXER_PATH",
                "REPO_INDEXER_ENABLED = true\nREPO_INDEXER_TYPE = elasticsearch",
                false,
            ),
            (
                "REPO_INDEXER_PATH",
                "REPO_INDEXER_ENABLED = true\nREPO_INDEXER_TYPE = bleve",
                true,
            ),
            ("ISSUE_INDEXER_PATH", "ISSUE_INDEXER_TYPE = db", false),
            ("ISSUE_INDEXER_PATH", "ISSUE_INDEXER_TYPE = bleve", true),
        ] {
            let ini = format!("{}\n[indexer]\n{others}\n{key} = area", rendered());
            let found = denied(&ini, &format!("ReadOnlyPaths={root}/area"));
            assert_eq!(!found.is_empty(), named, "{key} {others}");
        }
        // One setting can place several storages. Traversal needs a manual review.
        let shared = format!("{text}\n[storage]\nPATH = all");
        let deny = format!("ReadOnlyPaths={root}/data/all");
        assert_eq!(denied(&shared, &deny), ["[storage] PATH"]);
        let up = format!("{text}\n[avatar]\nPATH = ../up");
        assert_eq!(denied(&up, ""), ["[avatar] PATH"]);
    }

    #[test]
    fn profile_paths_require_complete_percent_escapes() {
        for suffix in ["%", "%a", "%2z", "%%20", "%20/x%xx"] {
            let mut f = forge();
            f.public_url = format!("https://forge.example/{suffix}");
            assert!(f.validate().is_err());
            f.url = std::mem::take(&mut f.public_url);
            assert!(f.validate().is_err());
        }
        assert!(plain_url("https://forge.example/a%20b/%2F%aa"));
    }

    #[test]
    fn reject_invalid_authorities_even_if_ini_matches() {
        for bad in [
            "https://bad:abc",
            "http://[bad]",
            "https://[::1",
            "http://example:65536",
            "http://example:",
            "https://user@host",
        ] {
            let mut f = forge();
            f.url = bad.into();
            assert!(f.validate().is_err());
        }
        assert!(plain_url("https://[::1]:3000/base"));
    }

    #[test]
    fn an_external_path_the_unit_cannot_list_is_refused_not_dropped() {
        let f = forge();
        let s = &f.server;
        let text = rendered().replace("ROOT = /var/lib/forgejo/repos", "ROOT = /srv/my git");
        let p = drift(&text, &f);
        assert!(
            p.iter()
                .any(|l| l.contains("[repository] ROOT") && l.contains("ReadWritePaths")),
            "{p:?}"
        );
        assert_eq!(writable_paths(&text, s), ["/srv/my git"]);
    }
    #[test]
    fn listen_addresses_split() {
        assert_eq!(split_listen("127.0.0.1:3000"), Some(("127.0.0.1", 3000)));
        assert_eq!(split_listen("[::1]:3000"), Some(("::1", 3000)));
        assert_eq!(split_listen("host"), None);
        assert_eq!(split_listen("host:x"), None);
    }

    #[test]
    fn public_base_postgres_and_lfs_are_checked() {
        let mut f = forge();
        f.public_url = "https://public.example/base".into();
        f.server.database = ForgeDatabase::Postgres;
        assert_eq!(drift(rendered(), &f), ["ROOT_URL", "DB_TYPE"]);
        let text = rendered()
            .replace("https://forge.example", &f.public_url)
            .replace("sqlite3", "postgres")
            .replace("LFS_START_SERVER = false", "LFS_START_SERVER = true")
            .replace("LFS_JWT_SECRET = d", "LFS_JWT_SECRET_URI = file:/unread");
        assert!(drift(&text, &f).is_empty());
        assert_eq!(drift(&text.replace("file:/unread", ""), &f).len(), 1);
    }

    #[test]
    fn malformed_input_cannot_skip_comparisons() {
        for address in ["", ":3000", "host:0", "[::1:80", "host:65536"] {
            let mut f = forge();
            f.server.listen = address.into();
            assert!(f.validate().is_err());
        }
        for path in ["/", "/srv/../forge", "relative"] {
            let mut f = forge();
            f.server.data_dir = path.into();
            assert!(f.validate().is_err());
        }
        for invalid in ["[server", "[x] = y", "KEY = `multiline", "= value"] {
            assert!(Ini::parse(invalid).is_err());
        }
        assert!(!drift(&rendered().replace("/repos", "/../repos"), &forge()).is_empty());
    }
}
