//! Delivering a forge token to the identity that uses it (FORGE-19). `hgl-ai forge credential
//! install`, run on the consuming host as the bridge's own user, takes the token the hub
//! issued (from a file or standard input: never an argument), checks that it is that user's
//! and has its row's rights and no others, and only then places it where `[forge_install.
//! credential]` says (mode 0600, the bridge user's) and makes Git use it through a credential
//! helper that reads the file, so the token is in no Git configuration and no process
//! argument. A confined turn has neither the file nor the configuration.

use std::path::{Path, PathBuf};

use hgl_ai_config::ForgeInstall;

use super::api::Http;
use super::verify::verify_token;
use crate::sys::{Cmd, System};
use crate::{Result, io_at, other};

/// The Git configuration file beside the token file.
pub fn include_path(token_file: &Path) -> PathBuf {
    let mut name = token_file.as_os_str().to_os_string();
    name.push(".gitconfig");
    PathBuf::from(name)
}

/// What the include says: for the forge's URL, this user, and the token read from its file.
pub fn include_text(url: &str, user: &str, token_file: &Path) -> Result<String> {
    let file = token_file.display().to_string();
    if !file.starts_with('/') || file.contains(['"', '\\', '\n', '\'', '$', '`']) {
        return Err(other(format!(
            "the credential file {file:?} must be an absolute path without quotes or shell characters"
        )));
    }
    Ok(format!(
        "; Written by `hgl-ai forge credential install`; holds no token.\n\
         [credential \"{url}\"]\n\
         \tusername = {user}\n\
         \thelper = \"!f() {{ test \\\"$1\\\" = get && echo \\\"password=$(cat '{file}')\\\"; }}; f\"\n",
        url = url.trim_end_matches('/'),
    ))
}

/// Place `token` for this host's `[forge_install.credential]`. Nothing is written when the
/// token is not that user's or has rights outside its row.
pub async fn install_credential(
    sys: &dyn System,
    f: &ForgeInstall,
    http: &dyn Http,
    token: &str,
) -> Result<Vec<String>> {
    let c = f
        .credential
        .as_ref()
        .ok_or_else(|| other("no [forge_install.credential] on this host"))?;
    let token = token.trim();
    if token.is_empty() || token.len() > 256 || !token.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(other("that is not a token: expected one plain word"));
    }
    let detail = verify_token(http, f, &c.user, c.role, token)
        .await
        .map_err(|e| other(format!("not installed: {e}")))?;
    let file = sys.env().expand(&c.file);
    if let Some(dir) = file.parent() {
        sys.mkdir(dir).map_err(io_at(dir))?;
        sys.chmod(dir, 0o700).map_err(io_at(dir))?;
    }
    let mut out = Vec::new();
    sys.write(&file, format!("{token}\n").as_bytes(), 0o600)
        .map_err(io_at(&file))?;
    out.push(format!(
        "token for {} placed in {} (mode 0600): {detail}",
        c.user,
        file.display()
    ));
    let include = include_path(&file);
    sys.write(
        &include,
        include_text(&f.url, &c.user, &file)?.as_bytes(),
        0o644,
    )
    .map_err(io_at(&include))?;
    let listed = sys
        .query(&Cmd::new("git").args(["config", "--global", "--get-all", "include.path"]))
        .ok()
        .map(|o| o.stdout)
        .unwrap_or_default();
    let want = include.display().to_string();
    if listed.lines().any(|l| l.trim() == want) {
        out.push(format!("git: {want} already included"));
    } else {
        crate::run_ok(
            sys,
            &Cmd::new("git").args(["config", "--global", "--add", "include.path", &want]),
        )?;
        out.push(format!("git: {want} included in the global configuration"));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forge::api::Target;
    use crate::forge::api::fake::{Scripted, reply};
    use crate::forge::rights::{PROBES, row};
    use crate::sys::Output;
    use crate::sys::fake::Fake;
    use hgl_ai_config::ForgeRole;

    fn forge(dir: &Path) -> ForgeInstall {
        toml::from_str(&format!(
            r#"
product = "forgejo"
lts_line = "15"
version = "15.0.12"
url = "https://forge.example/forge"
owner = "fleet"
repos = ["one"]
binary = "/usr/local/bin/forgejo"
[credential]
user = "bridge-a"
role = "bridge"
file = "{d}/cred/forge.token"
"#,
            d = dir.display()
        ))
        .unwrap()
    }

    /// A forge that knows `bridge-a`'s token, granting `role`'s row except where `extra` is
    /// a scope it also grants.
    fn forge_of(role: ForgeRole, extra: &'static str, login: &'static str) -> Scripted {
        Scripted::new(move |r| {
            let Target::Api(path) = &r.target else {
                unreachable!()
            };
            if path == "/user" {
                return reply(200, &format!(r#"{{"login":"{login}","is_admin":false}}"#));
            }
            let p = PROBES
                .iter()
                .find(|p| p.method == r.method && p.path_for("fleet", "one") == *path)
                .unwrap();
            if row(role).grants(p.scope) || p.scope == extra {
                reply(p.allowed[0], "{}")
            } else {
                reply(403, "{}")
            }
        })
    }

    #[tokio::test]
    async fn a_token_is_checked_then_placed_with_a_helper_and_no_token_in_git() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let sys = Fake::new(dir.path(), crate::Os::Linux);
        sys.on(|_| Output::success(""));
        let out = install_credential(
            &sys,
            &f,
            &forge_of(ForgeRole::Bridge, "", "bridge-a"),
            "tok123\n",
        )
        .await
        .unwrap();
        let file = dir.path().join("cred/forge.token");
        assert_eq!(sys.read_to_string(&file).unwrap(), "tok123\n");
        assert_eq!(sys.mode(&file).unwrap(), 0o600);
        let inc = sys.read_to_string(&include_path(&file)).unwrap();
        assert!(
            inc.contains("[credential \"https://forge.example/forge\"]"),
            "{inc}"
        );
        assert!(
            inc.contains("username = bridge-a") && inc.contains("cat '"),
            "{inc}"
        );
        assert!(!inc.contains("tok123"), "the include holds no token");
        assert!(
            sys.runs()
                .iter()
                .any(|r| r.starts_with("git config --global --add include.path")),
            "{:?}",
            sys.runs()
        );
        assert!(!out.join("\n").contains("tok123"));
        assert!(
            sys.runs().iter().all(|r| !r.contains("tok123")),
            "no process argument carries the token"
        );
    }

    #[tokio::test]
    async fn a_second_delivery_does_not_include_the_file_twice() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let sys = Fake::new(dir.path(), crate::Os::Linux);
        let inc = include_path(&dir.path().join("cred/forge.token"));
        let listed = format!("{}\n", inc.display());
        sys.on(move |c| {
            if c.line().contains("--get-all") {
                Output::success(listed.clone())
            } else {
                Output::success("")
            }
        });
        install_credential(
            &sys,
            &f,
            &forge_of(ForgeRole::Bridge, "", "bridge-a"),
            "tok",
        )
        .await
        .unwrap();
        assert!(
            sys.runs().iter().all(|r| !r.contains("--add")),
            "{:?}",
            sys.runs()
        );
    }

    #[tokio::test]
    async fn a_token_that_is_another_users_or_has_too_much_is_not_placed() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let sys = Fake::new(dir.path(), crate::Os::Linux);
        sys.on(|_| Output::success(""));
        let file = dir.path().join("cred/forge.token");
        let e = install_credential(&sys, &f, &forge_of(ForgeRole::Bridge, "", "lander"), "tok")
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("belongs to \"lander\""), "{e}");
        let e = install_credential(
            &sys,
            &f,
            &forge_of(ForgeRole::Bridge, "write:organization", "bridge-a"),
            "tok",
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            e.contains("outside its row") && e.contains("write:organization"),
            "{e}"
        );
        assert!(!file.exists() && sys.runs().is_empty());
        let e = install_credential(
            &sys,
            &f,
            &forge_of(ForgeRole::Bridge, "", "bridge-a"),
            "two words",
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(e.contains("not a token"), "{e}");
    }

    #[test]
    fn a_credential_path_that_could_break_the_helper_is_refused() {
        for bad in ["/a/b\"c", "/a/b'c", "/a/$b", "rel/path", "/a/`x`"] {
            assert!(
                include_text("https://h", "u", Path::new(bad)).is_err(),
                "{bad}"
            );
        }
        assert!(include_text("https://h/", "u", Path::new("/home/u/.config/forge.token")).is_ok());
    }
}
