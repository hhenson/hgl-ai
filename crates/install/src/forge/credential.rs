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
    name.push(".git-include");
    PathBuf::from(name)
}

/// The first line of every include this command writes.
const INCLUDE_HEADER: &str = "; Written by `hgl-ai forge credential install`";

/// The credential section for one origin.
fn section_for(origin: &str) -> String {
    format!("[credential \"{}\"]", origin.trim_end_matches('/'))
}

/// What the include says: for each of the forge's origins, this user, and the token read from
/// its file.
pub fn include_text(origins: &[String], user: &str, token_file: &Path) -> Result<String> {
    let file = token_file.display().to_string();
    if !file.starts_with('/') || file.contains(['"', '\\', '\n', '\'', '$', '`']) {
        return Err(other(format!(
            "the credential file {file:?} must be an absolute path without quotes or shell characters"
        )));
    }
    let mut text = format!("{INCLUDE_HEADER}; holds no token.\n");
    for origin in origins {
        text.push_str(&format!(
            "{}\n\
             \tusername = {user}\n\
             \thelper = \"!f() {{ test \\\"$1\\\" = get && echo \\\"password=$(cat '{file}')\\\"; }}; f\"\n",
            section_for(origin),
        ));
    }
    Ok(text)
}

/// Place `token` for this host's `[forge_install.credential]`. Nothing is written when the
/// token is not that user's or has rights outside its row.
pub async fn install_credential(
    sys: &dyn System,
    f: &ForgeInstall,
    http: &dyn Http,
    token: &str,
    attestation: &str,
) -> Result<Vec<String>> {
    let c = f
        .credential
        .as_ref()
        .ok_or_else(|| other("no [forge_install.credential] on this host"))?;
    let token = token.trim();
    if token.is_empty() || token.len() > 256 || !token.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(other("that is not a token: expected one plain word"));
    }
    // The token's whole scope list, from the forge's own record at issuance and bound to this
    // token: without it the token is not placed, however well the probes did.
    let issuer = super::attest::issuer_public_key(sys, f)
        .map_err(|e| other(format!("not installed: {e}")))?;
    let scopes = super::attest::verify(attestation, token, &c.user, c.role, &issuer)
        .map_err(|e| other(format!("not installed: {e}")))?;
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
    let attest = super::attest::beside(&file);
    sys.write(&attest, attestation.as_bytes(), 0o644)
        .map_err(io_at(&attest))?;
    out.push(format!(
        "token for {} placed in {} (mode 0600), scopes attested [{}]: {detail}",
        c.user,
        file.display(),
        scopes.join(",")
    ));
    let include = include_path(&file);
    sys.write(
        &include,
        include_text(&f.git_origins(), &c.user, &file)?.as_bytes(),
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
    // An include this command wrote earlier stays active beside the new one: an earlier version
    // named it differently, or the token moved to another path while the forge's URL stayed. Git
    // asks every helper of a URL, so an old one could still answer. Once the new include is in
    // place, each other listed include this command wrote that reads this token file or is for
    // one of these origins is unlisted and removed; a listed file this command did not write, and
    // one of its own for another token and origin that merely shares a name prefix, stay.
    let reads = format!("cat '{}'", file.display());
    let sections: Vec<String> = f.git_origins().iter().map(|o| section_for(o)).collect();
    for prior in listed.lines().map(str::trim) {
        let path = Path::new(prior);
        let ours = sys
            .read_to_string(path)
            .ok()
            .filter(|t| t.starts_with(INCLUDE_HEADER));
        let Some(text) = ours else { continue };
        if prior == want
            || !(text.contains(&reads) || sections.iter().any(|s| text.contains(s.as_str())))
        {
            continue;
        }
        crate::run_ok(
            sys,
            &Cmd::new("git").args([
                "config",
                "--global",
                "--fixed-value",
                "--unset-all",
                "include.path",
                prior,
            ]),
        )?;
        sys.remove_file(path).map_err(io_at(path))?;
        out.push(format!("git: {prior} replaced by {want} and removed"));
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
        let mut f: ForgeInstall = toml::from_str(&format!(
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
        .unwrap();
        f.attestation_key = Some(crate::forge::attest::test_key().public_key());
        f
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

    /// The attestation `forge provision` writes for a bridge token.
    fn att(token: &str) -> String {
        let scopes: Vec<String> = row(ForgeRole::Bridge)
            .scopes
            .iter()
            .map(|s| s.to_string())
            .collect();
        crate::forge::attest::render(
            token,
            "bridge-a",
            ForgeRole::Bridge,
            &scopes,
            &crate::forge::attest::test_key(),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn a_token_without_an_attestation_that_names_it_is_not_placed_however_the_probes_did() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let sys = Fake::new(dir.path(), crate::Os::Linux);
        sys.on(|_| Output::success(""));
        let http = forge_of(ForgeRole::Bridge, "", "bridge-a");
        let file = dir.path().join("cred/forge.token");
        // The probes would pass this token. The scopes the probes cannot see are in the
        // attestation, and these are not the token's, not its user's, or reach beyond the row.
        // Signed, with a scope the row lacks; and the real one edited after it was signed.
        let over = crate::forge::attest::render(
            "tok",
            "bridge-a",
            ForgeRole::Bridge,
            &["read:user".to_string(), "read:misc".to_string()],
            &crate::forge::attest::test_key(),
        )
        .unwrap();
        let edited = att("tok").replace("scopes=", "scopes=read:misc,");
        for (why, bad) in [
            ("another token", att("someone-elses-token")),
            ("no attestation at all", String::new()),
            ("an unreadable one", "garbage".to_string()),
            ("a scope the row lacks", over),
            ("scopes edited after signing", edited),
        ] {
            let e = install_credential(&sys, &f, &http, "tok", &bad)
                .await
                .unwrap_err()
                .to_string();
            assert!(e.contains("not installed"), "{why}: {e}");
            assert!(!file.exists() && sys.runs().is_empty(), "{why}");
        }
        assert!(
            http.seen.lock().unwrap().is_empty(),
            "the forge is not even asked before the attestation holds"
        );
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
            &att("tok123"),
        )
        .await
        .unwrap();
        let file = dir.path().join("cred/forge.token");
        assert_eq!(sys.read_to_string(&file).unwrap(), "tok123\n");
        assert!(
            crate::forge::attest::verify(
                &sys.read_to_string(&crate::forge::attest::beside(&file))
                    .unwrap(),
                "tok123",
                "bridge-a",
                ForgeRole::Bridge,
                &crate::forge::attest::test_key().public_key()
            )
            .is_ok(),
            "the attestation is kept beside the token for doctor"
        );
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
    async fn an_include_an_earlier_version_wrote_is_unlisted_and_removed_after_the_new_one() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let file = dir.path().join("cred/forge.token");
        let prior = dir.path().join("cred/forge.token.old-include");
        let sys = Fake::new(dir.path(), crate::Os::Linux);
        std::fs::create_dir_all(dir.path().join("cred")).unwrap();
        std::fs::write(
            &prior,
            format!(
                "{INCLUDE_HEADER}; holds no token.\n[credential \"https://old.example\"]\n\thelper = \"!f() {{ cat '{}'; }}; f\"\n",
                file.display()
            ),
        )
        .unwrap();
        let listed = format!("{}\n", prior.display());
        sys.on(move |c| {
            if c.line().contains("--get-all") {
                Output::success(listed.clone())
            } else {
                Output::success("")
            }
        });
        let out = install_credential(
            &sys,
            &f,
            &forge_of(ForgeRole::Bridge, "", "bridge-a"),
            "tok",
            &att("tok"),
        )
        .await
        .unwrap();
        let runs = sys.runs();
        let add = runs.iter().position(|r| r.contains("--add")).unwrap();
        let unset = runs.iter().position(|r| r.contains("--unset-all")).unwrap();
        assert!(
            add < unset,
            "the new include is in place before the old goes: {runs:?}"
        );
        assert!(
            runs[unset].contains("--fixed-value")
                && runs[unset].ends_with(&prior.display().to_string())
        );
        assert!(!prior.exists(), "{out:?}");
        assert!(include_path(&file).exists());
        // An include for the same origin beside another token path goes too, and one for
        // another origin beside another token stays.
        let moved = dir.path().join("elsewhere.include");
        let other = dir.path().join("another.include");
        std::fs::write(
            &moved,
            format!(
                "{INCLUDE_HEADER}; holds no token.\n[credential \"https://forge.example/forge\"]\n"
            ),
        )
        .unwrap();
        std::fs::write(
            &other,
            format!(
                "{INCLUDE_HEADER}; holds no token.\n[credential \"https://elsewhere.example\"]\n"
            ),
        )
        .unwrap();
        let listed = format!("{}\n{}\n", moved.display(), other.display());
        let sys2 = Fake::new(dir.path(), crate::Os::Linux);
        sys2.on(move |c| {
            if c.line().contains("--get-all") {
                Output::success(listed.clone())
            } else {
                Output::success("")
            }
        });
        install_credential(
            &sys2,
            &f,
            &forge_of(ForgeRole::Bridge, "", "bridge-a"),
            "tok",
            &att("tok"),
        )
        .await
        .unwrap();
        assert!(!moved.exists() && other.exists(), "{:?}", sys2.runs());
        assert_eq!(
            sys2.runs()
                .iter()
                .filter(|r| r.contains("--unset-all"))
                .count(),
            1
        );
        // A listed file this command did not write is left alone, and so is its listing.
        std::fs::write(&prior, "[user]\n\tname = x\n").unwrap();
        let before = sys.runs().len();
        install_credential(
            &sys,
            &f,
            &forge_of(ForgeRole::Bridge, "", "bridge-a"),
            "tok",
            &att("tok"),
        )
        .await
        .unwrap();
        assert!(prior.exists());
        assert!(
            sys.runs()[before..]
                .iter()
                .all(|r| !r.contains("--unset-all")),
            "{:?}",
            sys.runs()
        );
    }

    #[test]
    fn the_helper_is_scoped_to_the_origin_of_each_repository() {
        let text = include_text(
            &[
                "https://git.example/g".to_string(),
                "https://git2.example".to_string(),
            ],
            "u",
            Path::new("/home/u/.config/forge.token"),
        )
        .unwrap();
        assert_eq!(text.matches("[credential ").count(), 2, "{text}");
        assert!(
            text.contains("[credential \"https://git.example/g\"]"),
            "{text}"
        );
        assert!(
            text.contains("[credential \"https://git2.example\"]"),
            "{text}"
        );
        assert_eq!(text.matches("cat '/home/u/.config/forge.token'").count(), 2);
    }

    #[tokio::test]
    async fn an_independent_include_that_shares_a_filename_prefix_is_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let file = dir.path().join("cred/forge.token");
        std::fs::create_dir_all(dir.path().join("cred")).unwrap();
        // This command's include for another token (its name starts with this token's) at
        // another origin: not this install's to retire.
        let independent = dir.path().join("cred/forge.token-other.git-include");
        std::fs::write(
            &independent,
            format!(
                "{INCLUDE_HEADER}; holds no token.\n[credential \"https://elsewhere.example\"]\n\thelper = \"!f() {{ cat '{}-other'; }}; f\"\n",
                file.display()
            ),
        )
        .unwrap();
        // And the include of this very token under an older name is still retired.
        let older = dir.path().join("cred/forge.token.older");
        std::fs::write(
            &older,
            format!(
                "{INCLUDE_HEADER}; holds no token.\n[credential \"https://old.example\"]\n\thelper = \"!f() {{ cat '{}'; }}; f\"\n",
                file.display()
            ),
        )
        .unwrap();
        let listed = format!("{}\n{}\n", independent.display(), older.display());
        let sys = Fake::new(dir.path(), crate::Os::Linux);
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
            &att("tok"),
        )
        .await
        .unwrap();
        assert!(independent.exists(), "{:?}", sys.runs());
        assert!(!older.exists());
        assert_eq!(
            sys.runs()
                .iter()
                .filter(|r| r.contains("--unset-all"))
                .count(),
            1,
            "{:?}",
            sys.runs()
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
            &att("tok"),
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
        let e = install_credential(
            &sys,
            &f,
            &forge_of(ForgeRole::Bridge, "", "lander"),
            "tok",
            &att("tok"),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(e.contains("belongs to \"lander\""), "{e}");
        let e = install_credential(
            &sys,
            &f,
            &forge_of(ForgeRole::Bridge, "write:organization", "bridge-a"),
            "tok",
            &att("tok"),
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
            &att("two words"),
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
                include_text(&["https://h".to_string()], "u", Path::new(bad)).is_err(),
                "{bad}"
            );
        }
        assert!(
            include_text(
                &["https://h/".to_string()],
                "u",
                Path::new("/home/u/.config/forge.token")
            )
            .is_ok()
        );
    }
}
