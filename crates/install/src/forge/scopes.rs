//! The forge's own record of what each token may do. A token's scopes cannot be read back with
//! the token (the API lists them only against the user's password), and no request can show
//! every scope without a risk of changing something, so on the forge's host `doctor` reads the
//! scopes where the forge keeps them: the `access_token` table of its SQLite database,
//! read-only. That is the authoritative check, and it covers every token of each provisioned
//! user wherever it is held. Another database, a missing `sqlite3` or an unreadable file means
//! the scopes cannot be established, and the check fails rather than pass without them.

use std::path::PathBuf;

use hgl_ai_config::{ForgeDatabase, ForgeInstall, ForgeRole, ForgeServer};

use super::adopt::Ini;
use super::render::ini_path;
use super::rights::row;
use crate::sys::{Cmd, System};

/// One token as the forge records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recorded {
    pub user: String,
    pub name: String,
    pub scopes: Vec<String>,
    /// The last eight characters of the token: the forge's own handle for which token this is.
    pub last_eight: String,
}

const SEP: char = '\u{1f}';

/// The SQLite database file the forge's `app.ini` names.
pub fn database_file(sys: &dyn System, s: &ForgeServer) -> Result<PathBuf, String> {
    if s.database != ForgeDatabase::Sqlite3 {
        return Err(
            "token scopes are read from SQLite only; this forge uses another database".into(),
        );
    }
    let ini = ini_path(s);
    let text = sys
        .read_to_string(std::path::Path::new(&ini))
        .map_err(|e| format!("cannot read {ini}: {}", e.kind()))?;
    let ini = Ini::parse(&text);
    let path = ini
        .get("database", "PATH")
        .ok_or("app.ini names no [database] PATH")?;
    let p = PathBuf::from(path);
    Ok(if p.is_absolute() {
        p
    } else {
        PathBuf::from(s.data_dir.trim_end_matches('/')).join(p)
    })
}

/// Every token of every user, read-only.
pub fn recorded_tokens(sys: &dyn System, s: &ForgeServer) -> Result<Vec<Recorded>, String> {
    let db = database_file(sys, s)?;
    let out = sys
        .query(
            &Cmd::new("sqlite3")
                .args(["-readonly", "-separator"])
                .arg(SEP.to_string())
                .arg(db.display().to_string())
                .arg(
                    "select u.lower_name, a.name, a.scope, a.token_last_eight from access_token a \
                     join \"user\" u on u.id = a.uid",
                ),
        )
        .map_err(|e| format!("cannot run sqlite3: {}", e.kind()))?;
    if !out.ok() {
        return Err(format!(
            "sqlite3 could not read {} ({})",
            db.display(),
            out.status_text()
        ));
    }
    let mut v = Vec::new();
    for line in out.stdout.lines().filter(|l| !l.trim().is_empty()) {
        let mut f = line.split(SEP);
        let (Some(user), Some(name), Some(scope), Some(last)) =
            (f.next(), f.next(), f.next(), f.next())
        else {
            return Err("an unreadable row in the forge's token table".into());
        };
        v.push(Recorded {
            user: user.to_string(),
            name: name.to_string(),
            scopes: scope
                .split(',')
                .map(str::trim)
                .filter(|x| !x.is_empty())
                .map(str::to_string)
                .collect(),
            last_eight: last.trim().to_string(),
        });
    }
    Ok(v)
}

/// What a recorded token holds beyond its role's row. An empty scope list is the forge's oldest
/// form of `all`.
pub fn excess(role: ForgeRole, t: &Recorded) -> Vec<String> {
    if t.scopes.is_empty() {
        return vec!["all (no scope recorded)".to_string()];
    }
    let r = row(role);
    t.scopes
        .iter()
        // A restriction to public repositories takes nothing from the row.
        .filter(|s| s.as_str() != "public-only")
        .filter(|s| !r.grants(s))
        .cloned()
        .collect()
}

/// For each configured user, every recorded token must hold its row and nothing beyond it.
/// `Ok(detail)` or `Err(what is wrong)`.
pub fn check(sys: &dyn System, f: &ForgeInstall) -> Result<String, String> {
    let s = f.server.as_ref().ok_or("no [forge_install.server]")?;
    let tokens = recorded_tokens(sys, s)?;
    let mut bad = Vec::new();
    let mut seen = 0;
    for u in &f.users {
        for t in tokens.iter().filter(|t| t.user == u.name) {
            seen += 1;
            let extra = excess(u.role, t);
            if !extra.is_empty() {
                bad.push(format!(
                    "{}'s token {:?} ({}) holds {} beyond its row",
                    u.name,
                    super::verify::short(&t.name),
                    u.role,
                    extra.join(", ")
                ));
            }
        }
    }
    if bad.is_empty() {
        Ok(format!(
            "{seen} tokens of {} users hold their rows and nothing beyond",
            f.users.len()
        ))
    } else {
        Err(bad.join("; "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::Output;
    use crate::sys::fake::Fake;

    fn rec(user: &str, scopes: &[&str]) -> Recorded {
        Recorded {
            user: user.into(),
            name: "t".into(),
            scopes: scopes.iter().map(|s| s.to_string()).collect(),
            last_eight: "abcdefgh".into(),
        }
    }

    #[test]
    fn a_token_holds_its_row_or_less_and_anything_beyond_is_named() {
        assert!(
            excess(
                ForgeRole::Bridge,
                &rec("b", &["write:repository", "write:issue", "read:user"])
            )
            .is_empty()
        );
        // Read of what the row writes is within it; a lone read scope is too.
        assert!(excess(ForgeRole::Bridge, &rec("b", &["read:repository"])).is_empty());
        assert_eq!(
            excess(
                ForgeRole::Builder,
                &rec(
                    "b",
                    &["read:repository", "write:issue", "read:admin", "write:misc"]
                )
            ),
            vec!["write:issue", "read:admin", "write:misc"]
        );
        assert_eq!(excess(ForgeRole::Builder, &rec("b", &["all"])), vec!["all"]);
        assert_eq!(excess(ForgeRole::Builder, &rec("b", &[])).len(), 1);
        assert!(
            excess(
                ForgeRole::Builder,
                &rec("b", &["read:repository", "public-only"])
            )
            .is_empty()
        );
    }

    fn forge(dir: &std::path::Path) -> ForgeInstall {
        toml::from_str(&format!(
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
data_dir = "{d}"
download_base = "https://dl.example/dl"
releases_url = "https://dl.example/releases"
admin_token_file = "{d}/admin.token"
[[user]]
name = "lander"
role = "lander"
[[user]]
name = "builder-a"
role = "builder"
"#,
            d = dir.display()
        ))
        .unwrap()
    }

    fn host(dir: &std::path::Path, rows: &'static str) -> Fake {
        let sys = Fake::new(dir, crate::Os::Linux);
        sys.write(
            &dir.join("custom/conf/app.ini"),
            b"[database]\nDB_TYPE = sqlite3\nPATH = data/forge.db\n",
            0o640,
        )
        .unwrap();
        sys.on(move |c| {
            if c.program == "sqlite3" {
                Output::success(rows)
            } else {
                Output::success("")
            }
        });
        sys
    }

    #[test]
    fn the_hub_reads_every_token_of_each_user_from_the_forges_record() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let rows = "lander\u{1f}hgl-ai-1\u{1f}read:user,write:repository,write:issue\u{1f}aaaaaaaa\n\
                    builder-a\u{1f}hgl-ai-2\u{1f}read:user,read:repository,read:issue\u{1f}bbbbbbbb\n\
                    fleet\u{1f}admin\u{1f}all\u{1f}cccccccc\n";
        let sys = host(dir.path(), rows);
        let ok = check(&sys, &f).unwrap();
        assert!(ok.contains("2 tokens of 2 users"), "{ok}");
        let q = sys.queries().join("\n");
        assert!(
            q.contains("sqlite3 -readonly")
                && q.contains(&format!("{}/data/forge.db", dir.path().display())),
            "{q}"
        );
        // An extra token with more than the row, however it came to exist, fails.
        let rows = "builder-a\u{1f}old\u{1f}read:repository,write:package\u{1f}dddddddd\n";
        let sys = host(dir.path(), rows);
        let e = check(&sys, &f).unwrap_err();
        assert!(
            e.contains("builder-a") && e.contains("write:package"),
            "{e}"
        );
    }

    #[test]
    fn scopes_that_cannot_be_established_fail_rather_than_pass() {
        let dir = tempfile::tempdir().unwrap();
        let mut f = forge(dir.path());
        let sys = Fake::new(dir.path(), crate::Os::Linux);
        // No app.ini.
        assert!(check(&sys, &f).unwrap_err().contains("cannot read"));
        // Another database.
        f.server.as_mut().unwrap().database = ForgeDatabase::Postgres;
        assert!(check(&sys, &f).unwrap_err().contains("SQLite only"));
        // sqlite3 fails (missing, or the file is unreadable).
        f.server.as_mut().unwrap().database = ForgeDatabase::Sqlite3;
        let sys = host(dir.path(), "");
        sys.on(|_| Output::failure(1, "unable to open database file"));
        assert!(check(&sys, &f).unwrap_err().contains("could not read"));
        // A row that is not a row.
        let sys = host(dir.path(), "garbage\n");
        assert!(check(&sys, &f).unwrap_err().contains("unreadable row"));
    }
}
