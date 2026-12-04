//! Adopting a forge that already runs: its `app.ini` is the owner's and is never rewritten.
//! The install checks that the configuration describes what the file says (user, work path,
//! address, database, a locked and closed service, every secret present) and stops before it
//! writes anything when it does not. A custom database, repository root or secret file
//! reference is kept because the file is kept.

use std::collections::BTreeMap;

use hgl_ai_config::{ForgeDatabase, ForgeInstall, ForgeServer};

use super::render::split_listen;

/// `[section]` → key → value, as the forge reads them: the first of a repeated key wins,
/// `;` and `#` start a comment line, one pair of quotes around a value is removed.
pub struct Ini(BTreeMap<(String, String), String>);

impl Ini {
    pub fn parse(text: &str) -> Ini {
        let mut map = BTreeMap::new();
        let mut section = String::new();
        for line in text.lines() {
            let l = line.trim();
            if l.is_empty() || l.starts_with([';', '#']) {
                continue;
            }
            if let Some(name) = l.strip_prefix('[').and_then(|r| r.strip_suffix(']')) {
                section = name.trim().to_ascii_lowercase();
                continue;
            }
            if let Some((k, v)) = l.split_once('=') {
                let v = v.trim();
                let v = v
                    .strip_prefix('"')
                    .and_then(|x| x.strip_suffix('"'))
                    .or_else(|| v.strip_prefix('`').and_then(|x| x.strip_suffix('`')))
                    .unwrap_or(v);
                map.entry((section.clone(), k.trim().to_ascii_uppercase()))
                    .or_insert_with(|| v.to_string());
            }
        }
        Ini(map)
    }

    pub fn get(&self, section: &str, key: &str) -> Option<&str> {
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
        self.get(section, key).is_some_and(|v| !v.is_empty())
            || self
                .get(section, &format!("{key}_URI"))
                .is_some_and(|v| !v.is_empty())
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
    !p.is_empty()
        && !p.contains(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '\\' | '%' | '$'))
}

/// Directories outside `data_dir` that the file has the service write to (a custom database,
/// repository root, log or index path): the unit must let it write them.
pub fn writable_paths(text: &str, s: &ForgeServer) -> Vec<String> {
    external_paths(&Ini::parse(text), s)
        .into_iter()
        .map(|(_, p)| p)
        .filter(|p| listable(p))
        .collect()
}

/// What differs between the file and the configuration: empty when the file may be adopted.
pub fn problems(text: &str, f: &ForgeInstall, s: &ForgeServer) -> Vec<String> {
    let ini = Ini::parse(text);
    let mut p = Vec::new();
    let mut want = |what: &str, got: Option<&str>, expected: &str| {
        if got.map(|g| g.trim_end_matches('/')) != Some(expected.trim_end_matches('/')) {
            p.push(format!(
                "{what} is {:?}, the configuration says {expected:?}",
                got.unwrap_or("unset")
            ));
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
    for (what, path) in external_paths(&ini, s) {
        if !listable(&path) {
            p.push(format!(
                "{what} is {path:?}: a path with whitespace or quoting cannot be listed in the unit's ReadWritePaths, so the service could not write it; move it"
            ));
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
    if ini.truthy("server", "LFS_START_SERVER") && !ini.has_secret("server", "LFS_JWT_SECRET") {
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
    use crate::forge::render::{Secrets, app_ini};

    pub(crate) fn forge() -> ForgeInstall {
        toml::from_str(
            r#"
product = "forgejo"
lts_line = "15"
version = "15.0.12"
url = "https://forge.example"
owner = "fleet"
repos = ["one"]
binary = "/usr/local/bin/forgejo"
[server]
listen = "127.0.0.1:3000"
run_user = "forgejo"
data_dir = "/var/lib/forgejo"
download_base = "https://dl.example/dl"
releases_url = "https://dl.example/releases"
admin_token_file = "/var/lib/forgejo/admin.token"
"#,
        )
        .unwrap()
    }

    fn rendered() -> String {
        let f = forge();
        app_ini(
            &f,
            f.server.as_ref().unwrap(),
            &Secrets {
                secret_key: "a".into(),
                internal_token: "b".into(),
                jwt_secret: "c".into(),
                lfs_jwt_secret: "d".into(),
            },
        )
        .unwrap()
    }

    #[test]
    fn a_file_the_profile_wrote_is_adoptable() {
        let f = forge();
        assert_eq!(
            problems(&rendered(), &f, f.server.as_ref().unwrap()),
            Vec::<String>::new()
        );
    }

    #[test]
    fn paths_outside_the_data_directory_are_the_units_to_make_writable() {
        let f = forge();
        let s = f.server.as_ref().unwrap();
        assert!(writable_paths(&rendered(), s).is_empty());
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
        assert!(problems(&text, &f, f.server.as_ref().unwrap()).is_empty());
    }

    #[test]
    fn a_file_that_the_configuration_does_not_describe_is_refused_before_anything_is_written() {
        let f = forge();
        let s = f.server.as_ref().unwrap();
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
            let p = problems(&text, &f, s);
            assert!(p.iter().any(|l| l.contains(needle)), "{needle}: {p:?}");
        }
    }

    #[test]
    fn comments_quotes_and_the_first_repeat_are_read_as_the_forge_reads_them() {
        let ini = Ini::parse(
            "; c\n# c\nA = x\n[Server]\nroot_url = \"https://h/\"\nHTTP_PORT = 1\nHTTP_PORT = 2\n",
        );
        assert_eq!(ini.get("", "A"), Some("x"));
        assert_eq!(ini.get("server", "ROOT_URL"), Some("https://h/"));
        assert_eq!(ini.get("server", "HTTP_PORT"), Some("1"));
    }

    #[test]
    fn an_external_path_the_unit_cannot_list_is_refused_not_dropped() {
        let f = forge();
        let s = f.server.as_ref().unwrap();
        let text = rendered().replace("ROOT = /var/lib/forgejo/repos", "ROOT = /srv/my git");
        let p = problems(&text, &f, s);
        assert!(
            p.iter()
                .any(|l| l.contains("[repository] ROOT") && l.contains("ReadWritePaths")),
            "{p:?}"
        );
        assert!(writable_paths(&text, s).iter().all(|d| !d.contains(' ')));
    }
}
