//! Read-only checks from v2 forge/adopt.rs, render.rs and config/forge_install.rs.
//! Check a frozen pair of reviewed files. Never resolve a path from either.

use std::{collections::BTreeMap, fs::File, path::Path};

use crate::{client::digest, files};
use anyhow::{Result, ensure};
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

fn name_ok(s: &str) -> bool {
    !s.is_empty()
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
        && !host.contains('@')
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
            self.binary.starts_with('/') && listable(&self.binary),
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

fn pinned(dir: &File, name: &str, pin: &str) -> Result<String> {
    let bytes = files::read_at(dir, name, 1 << 20)
        .map_err(|_| anyhow::anyhow!("missing or unsafe {name}"))?;
    ensure!(digest(&bytes) == pin, "{name} digest mismatch");
    ensure!(!bytes.contains(&0), "invalid {name}");
    String::from_utf8(bytes).map_err(|_| anyhow::anyhow!("invalid {name}"))
}

pub fn check(root: &Path, f: ForgeInstall) -> Result<()> {
    f.validate()?;
    let dir = files::DirectoryLock::acquire(files::directory(root, false)?)?;
    let text = pinned(&dir, "app.ini", &f.app_ini_sha256)?;
    let unit = pinned(&dir, "forge.service", &f.unit_sha256)?;
    ensure!(
        super::service::matches(&unit, &f.binary, &f.server.run_user, &ini_path(&f.server)),
        "cannot confirm service User and ExecStart for reviewed profile"
    );
    let ini = Ini::parse(&text)?;
    let drift = problems(&ini, &f);
    ensure!(drift.is_empty(), "app.ini drift: {}", drift.join(", "));
    report!(
        "offline Forgejo settings and ExecStart config path match, external writable directories to review: {}",
        external_paths(&ini, &f.server).len()
    );
    Ok(())
}

/// `[section]` → key → value, as the forge reads them: the first of a repeated key wins,
/// `;` and `#` start a comment line, one pair of quotes around a value is removed.
struct Ini(BTreeMap<(String, String), String>);

impl Ini {
    fn parse(text: &str) -> Result<Ini> {
        let mut map = BTreeMap::new();
        let mut section = String::new();
        for line in text.lines() {
            let l = line.trim();
            if l.is_empty() || l.starts_with([';', '#']) {
                continue;
            }
            if let Some(name) = l.strip_prefix('[').and_then(|r| r.strip_suffix(']')) {
                ensure!(
                    !name.trim().is_empty() && name.len() <= 256 && !name.contains(['[', ']']),
                    "unsupported app.ini section"
                );
                section = name.trim().to_ascii_lowercase();
                continue;
            }
            let Some((k, v)) = l.split_once('=') else {
                anyhow::bail!("unsupported app.ini line");
            };
            ensure!(
                !k.trim().is_empty() && !k.contains(['[', ']', ':', '"', '`']),
                "unsupported app.ini key"
            );
            ensure!(
                !v.trim_end().ends_with('\\') && !v.trim().starts_with("\"\"\""),
                "unsupported multiline app.ini value"
            );
            let v = v.trim();
            if let Some(q @ ('"' | '`')) = v.chars().next() {
                ensure!(
                    v.len() >= 2 && v.ends_with(q) && !v[1..v.len() - 1].contains(q),
                    "unsupported app.ini quoting"
                );
            }
            let v = v
                .strip_prefix('"')
                .and_then(|x| x.strip_suffix('"'))
                .or_else(|| v.strip_prefix('`').and_then(|x| x.strip_suffix('`')))
                .unwrap_or(v);
            map.entry((section.clone(), k.trim().to_ascii_uppercase()))
                .or_insert_with(|| v.to_string());
        }
        Ok(Ini(map))
    }

    fn get(&self, section: &str, key: &str) -> Option<&str> {
        self.0
            .get(&(section.to_string(), key.to_string()))
            .map(String::as_str)
    }

    fn truthy(&self, section: &str, key: &str) -> bool {
        self.get(section, key)
            .is_some_and(|v| v.eq_ignore_ascii_case("true"))
    }

    /// A secret held in the file or by a file reference (`KEY_URI`).
    fn has_secret(&self, section: &str, key: &str) -> bool {
        self.get(section, key).is_some_and(|v| !v.trim().is_empty())
            || self
                .get(section, &format!("{key}_URI"))
                .is_some_and(|v| !v.trim().is_empty())
    }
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

/// Directories the file has the service write to that are outside `data_dir`, as
/// `(section.key, directory)`.
fn external_paths(ini: &Ini, s: &ForgeServer) -> Vec<(String, String)> {
    let data = s.data_dir.trim_end_matches('/');
    let mut out: Vec<(String, String)> = Vec::new();
    for (section, key, file) in PATH_KEYS {
        let Some(v) = ini.get(section, key) else {
            continue;
        };
        let mut p = std::path::PathBuf::from(v);
        if !p.is_absolute() {
            continue;
        }
        if file {
            p.pop();
        }
        let p = p.display().to_string();
        let under_data = p == data || p.starts_with(&format!("{data}/"));
        if !under_data && !out.iter().any(|(_, q)| *q == p) {
            out.push((format!("[{section}] {key}"), p));
        }
    }
    out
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
    for (section, key, _) in PATH_KEYS {
        if ini
            .get(section, key)
            .is_some_and(|v| v.split('/').any(|part| part == ".."))
        {
            p.push(format!("[{section}] {key} contains traversal"));
        }
    }
    for (what, path) in external_paths(ini, s) {
        if !listable(&path) {
            p.push(format!("{what} cannot be listed in ReadWritePaths"));
        }
    }
    for (section, key) in [
        ("security", "SECRET_KEY"),
        ("security", "INTERNAL_TOKEN"),
        ("oauth2", "JWT_SECRET"),
    ] {
        if !ini.has_secret(section, key) {
            p.push(format!("[{section}] {key} (or {key}_URI) is missing"));
        }
    }
    if let Some(lfs) = ini.get("server", "LFS_START_SERVER")
        && !lfs.eq_ignore_ascii_case("false")
        && !ini.has_secret("server", "LFS_JWT_SECRET")
    {
        p.push("[server] LFS_JWT_SECRET (or LFS_JWT_SECRET_URI) is missing".into());
    }
    for (section, key) in [
        ("security", "INSTALL_LOCK"),
        ("service", "DISABLE_REGISTRATION"),
        ("service", "REQUIRE_SIGNIN_VIEW"),
    ] {
        if !ini.truthy(section, key) {
            p.push(format!("[{section}] {key} is not true"));
        }
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;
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
        include_str!("../../tests/integration/forge.ini")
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
    fn comments_quotes_and_the_first_repeat_are_read_as_the_forge_reads_them() {
        let ini = Ini::parse(
            "; c\n# c\nA = x\n[Server]\nroot_url = \"https://h/\"\nHTTP_PORT = 1\nHTTP_PORT = 2\n",
        )
        .unwrap();
        assert_eq!(ini.get("", "A"), Some("x"));
        assert_eq!(ini.get("server", "ROOT_URL"), Some("https://h/"));
        assert_eq!(ini.get("server", "HTTP_PORT"), Some("1"));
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
        for invalid in ["[server", "[x] = y", "KEY = trailing\\", "KEY: x"] {
            assert!(Ini::parse(invalid).is_err());
        }
        assert!(!drift(&rendered().replace("/repos", "/../repos"), &forge()).is_empty());
    }
}
