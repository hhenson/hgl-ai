//! Delivering a forge token to the identity that uses it (FORGE-19). `hgl-ai forge credential
//! install`, run on the consuming host as the bridge's own user, takes the token the hub
//! issued (from a file or standard input: never an argument), checks that it is that user's
//! and has its row's rights and no others, and only then places it where `[forge_install.
//! credential]` says (mode 0600, the bridge user's) and makes Git use it through a credential
//! helper that reads the file, so the token is in no Git configuration and no process
//! argument. A confined turn has neither the file nor the configuration.

use std::path::{Path, PathBuf};

use hgl_ai_config::ForgeInstall;

use super::api::Client;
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

/// What becomes of an earlier include this command wrote.
enum Retire {
    /// Every section of it is replaced: unlist it and remove the file.
    Whole,
    /// Some are: the file is rewritten with the rest (the text, and how many went).
    Sections(String, usize),
}

/// `[credential "<subsection>"]`, the one section form this command writes: the subsection
/// has no quote or backslash.
fn is_credential_header(t: &str) -> bool {
    t.strip_prefix("[credential \"")
        .and_then(|r| r.strip_suffix("\"]"))
        .is_some_and(|inner| !inner.contains(['"', '\\']))
}

/// An include this command wrote, as its first line and its sections. Git takes any line that
/// starts (after white space) with `[` as a section, indented or not, so that is how sections
/// are split here: a `[credential "..."]` header and the `name = value` lines under it. `None`
/// when anything else is in it (another section, a continued line, a comment, a line that is no
/// setting): it cannot be split without guessing.
fn split_include(text: &str) -> Option<(&str, Vec<String>)> {
    let mut lines = text.lines();
    let head = lines.next()?;
    let mut sections: Vec<String> = Vec::new();
    for l in lines {
        let t = l.trim();
        if t.is_empty() {
            continue;
        }
        if t.starts_with('[') {
            if !is_credential_header(t) {
                return None;
            }
            sections.push(format!("{t}\n"));
        } else if l.starts_with([' ', '\t'])
            && t.starts_with(|c: char| c.is_ascii_alphabetic())
            && t.contains('=')
            && !t.ends_with('\\')
            && let Some(last) = sections.last_mut()
        {
            last.push_str(l);
            last.push('\n');
        } else {
            return None;
        }
    }
    sections
        .iter()
        .all(|s| helper_values(s).is_some())
        .then_some((head, sections))
}

/// The value of a Git configuration line's right-hand side, read as Git reads it: quotes group,
/// `\\`, `\"`, `\n`, `\t` and `\b` escape inside them, and an unquoted `;` or `#` starts a
/// comment. `None` for a value this does not understand (another escape, an open quote).
fn git_value(raw: &str) -> Option<String> {
    let mut out = String::new();
    let mut quoted = false;
    let mut chars = raw.trim_start().chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => quoted = !quoted,
            '\\' => out.push(match chars.next()? {
                '\\' => '\\',
                '"' => '"',
                'n' => '\n',
                't' => '\t',
                'b' => '\u{8}',
                _ => return None,
            }),
            ';' | '#' if !quoted => break,
            c => out.push(c),
        }
    }
    (!quoted).then(|| out.trim_end().to_string())
}

/// The `helper` values of a section, parsed. `None` when one cannot be.
fn helper_values(section: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    for l in section.lines().skip(1) {
        if let Some((k, v)) = l.split_once('=')
            && k.trim().eq_ignore_ascii_case("helper")
        {
            out.push(git_value(v)?);
        }
    }
    Some(out)
}

/// Whether the new include replaces `section`: it is for one of this install's origins, or a
/// `helper` of it, as Git reads the value (a comment on another line or key does not count),
/// reads this token file. A helper this cannot parse is no match, and is refused by the caller.
fn replaced_by_new(section: &str, ours: &[String], reads: &str) -> bool {
    let first = section.lines().next().unwrap_or_default().trim();
    ours.iter().any(|o| o == first)
        || helper_values(section).is_some_and(|hs| hs.iter().any(|h| h.contains(reads)))
}

/// Decide, for each listed include this command wrote earlier, which of its sections the new
/// include replaces: one for one of this install's origins, or whose helper reads this token
/// file (an older name, or the token's path reused). Sections for other origins that read other
/// tokens are preserved, and a file with any such section is rewritten, not removed. A listed
/// file this command did not write is left alone; one it wrote that cannot be split safely
/// refuses the install, before anything is written.
fn plan_retirement(
    sys: &dyn System,
    f: &ForgeInstall,
    file: &Path,
    listed: &[Listed],
    want: &str,
) -> Result<Vec<(String, PathBuf, Retire)>> {
    let reads = format!("cat '{}'", file.display());
    let ours: Vec<String> = f.git_origins().iter().map(|o| section_for(o)).collect();
    let mut plan = Vec::new();
    for entry in listed {
        let prior = entry.value.as_str();
        if prior.is_empty() || prior == want {
            continue;
        }
        let path = entry.path(sys)?;
        // The destination, however it is spelled, is kept: a path that follows it through its
        // atomic replacement. A separate hard link to it is the same file today and not after the
        // replacement, so it is an earlier include like any other and is retired as one.
        if sys.same_entry(&path, Path::new(want)).unwrap_or(false) {
            continue;
        }
        let text = match sys.read_to_string(&path) {
            Ok(t) => t,
            // Git skips an include that is not there.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(other(format!(
                    "not installed: cannot read {prior}, which the global Git configuration \
                     includes ({}); fix or unlist it, then run this again",
                    e.kind()
                )));
            }
        };
        if !text.starts_with(INCLUDE_HEADER) {
            continue;
        }
        let Some((head, sections)) = split_include(&text) else {
            return Err(other(format!(
                "not installed: {prior} was written by this command but holds lines it cannot split \
                 safely; remove it and its include.path entry, then run this again"
            )));
        };
        let replaced = |s: &String| replaced_by_new(s, &ours, &reads);
        let gone = sections.iter().filter(|s| replaced(s)).count();
        if gone == 0 {
            continue;
        }
        if gone == sections.len() {
            plan.push((prior.to_string(), path, Retire::Whole));
        } else {
            let mut kept = format!("{head}\n");
            for s in sections.iter().filter(|s| !replaced(s)) {
                kept.push_str(s);
            }
            plan.push((prior.to_string(), path, Retire::Sections(kept, gone)));
        }
    }
    Ok(plan)
}

/// The sections already at the include's own pathname that the new include does not replace.
/// The new include is written over it, so they must be carried across: a file there that this
/// command did not write, or one it wrote that cannot be split, refuses the install.
fn destination_keeps(
    sys: &dyn System,
    f: &ForgeInstall,
    file: &Path,
    include: &Path,
) -> Result<Vec<String>> {
    let text = match sys.read_to_string(include) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(io_at(include)(e)),
    };
    let refuse = |why: &str| {
        other(format!(
            "not installed: {} {why}; move or remove it, then run this again",
            include.display()
        ))
    };
    if !text.starts_with(INCLUDE_HEADER) {
        return Err(refuse("exists and this command did not write it"));
    }
    let (_, sections) = split_include(&text).ok_or_else(|| {
        refuse("was written by this command but holds lines it cannot split safely")
    })?;
    let reads = format!("cat '{}'", file.display());
    let ours: Vec<String> = f.git_origins().iter().map(|o| section_for(o)).collect();
    Ok(sections
        .into_iter()
        .filter(|s| !replaced_by_new(s, &ours, &reads))
        .collect())
}

/// One `include.path` value as Git has it, with the directory of the configuration file that
/// holds the directive: Git resolves a relative path against that file, not the working
/// directory.
struct Listed {
    value: String,
    base: Option<PathBuf>,
}

impl Listed {
    /// The file Git reads for this value: `~/` is the home directory, an absolute path is itself,
    /// and a relative one is under the containing file's directory. A relative path whose
    /// configuration file is not known, or `~user/`, cannot be resolved: the install stops.
    fn path(&self, sys: &dyn System) -> Result<PathBuf> {
        let unresolved = || {
            other(format!(
                "not installed: cannot tell which file the global Git configuration's include.path \
                 {:?} names; use an absolute path or unlist it",
                self.value
            ))
        };
        if self.value.starts_with('~') && self.value != "~" && !self.value.starts_with("~/") {
            return Err(unresolved());
        }
        let p = sys.env().expand(&self.value);
        if p.is_absolute() {
            return Ok(p);
        }
        self.base
            .as_ref()
            .map(|b| b.join(&p))
            .ok_or_else(unresolved)
    }
}

/// The origin and value pairs of `git config --show-origin -z --get-all`: each is the origin
/// (`file:<path>`), a NUL, the value and a NUL, so a value is taken exactly as Git holds it,
/// whatever it ends or contains (a newline, trailing white space). `None` when the output is not
/// whole pairs.
fn parse_listing(stdout: &str) -> Option<Vec<Listed>> {
    if stdout.is_empty() {
        return Some(Vec::new());
    }
    let parts: Vec<&str> = stdout.strip_suffix('\0')?.split('\0').collect();
    if !parts.len().is_multiple_of(2) {
        return None;
    }
    Some(
        parts
            .chunks(2)
            .map(|pair| Listed {
                value: pair[1].to_string(),
                // A quoted origin (a path Git had to escape) is not read.
                base: pair[0]
                    .strip_prefix("file:")
                    .filter(|p| !p.starts_with('"'))
                    .and_then(|p| Path::new(p).parent())
                    .map(Path::to_path_buf),
            })
            .collect(),
    )
}

/// What `git config --global --show-origin -z --get-all include.path` lists, each value with the
/// file it is in. A key that is not set is the one ordinary failure (exit 1, nothing said); any
/// other failure, or a run that cannot happen, says nothing about what is included and stops the
/// install.
fn listed_includes(sys: &dyn System) -> Result<Vec<Listed>> {
    let cmd = Cmd::new("git").args([
        "config",
        "--global",
        "--show-origin",
        "-z",
        "--get-all",
        "include.path",
    ]);
    let cannot = |why: String| {
        other(format!(
            "not installed: cannot read the global Git configuration ({why}); fix it first"
        ))
    };
    match sys.query(&cmd) {
        Err(e) => Err(cannot(e.kind().to_string())),
        Ok(o) if o.ok() && !o.stdout_invalid => parse_listing(&o.stdout)
            .ok_or_else(|| cannot("its output is not origin and value pairs".into())),
        Ok(o)
            if o.code == Some(1)
                && !o.timed_out
                && o.stdout.trim().is_empty()
                && o.stderr.trim().is_empty() =>
        {
            Ok(Vec::new())
        }
        Ok(o) => Err(cannot(o.status_text())),
    }
}

/// Place `token` for this host's `[forge_install.credential]`. Nothing is written when the
/// token is not that user's or has rights outside its row.
pub async fn install_credential(
    sys: &dyn System,
    f: &ForgeInstall,
    http: &Client,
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
    // Everything that decides what is written is read first, and anything unsafe refuses the
    // install before a file changes: the includes this command wrote earlier (each one's
    // sections, and what the new include replaces), the include already at the destination
    // pathname, and the Git configuration that lists them.
    let listed = listed_includes(sys)?;
    let include = include_path(&file);
    let want = include.display().to_string();
    let plan = plan_retirement(sys, f, &file, &listed, &want)?;
    let carried = destination_keeps(sys, f, &file, &include)?;
    let mut include_body = include_text(&f.git_origins(), &c.user, &file)?;
    for s in &carried {
        include_body.push_str(s);
    }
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
    sys.write(&include, include_body.as_bytes(), 0o644)
        .map_err(io_at(&include))?;
    if !carried.is_empty() {
        out.push(format!(
            "git: {} section(s) of {want} for other origins carried over",
            carried.len()
        ));
    }
    if listed.iter().any(|l| {
        l.value == want
            || l.path(sys)
                .is_ok_and(|p| sys.same_entry(&p, &include).unwrap_or(false))
    }) {
        out.push(format!("git: {want} already included"));
    } else {
        crate::run_ok(
            sys,
            &Cmd::new("git").args(["config", "--global", "--add", "include.path", &want]),
        )?;
        out.push(format!("git: {want} included in the global configuration"));
    }
    // Only now, with the new include in place, are the earlier ones retired.
    for (prior, expanded, action) in plan {
        let path = expanded.as_path();
        match action {
            Retire::Whole => {
                crate::run_ok(
                    sys,
                    &Cmd::new("git").args([
                        "config",
                        "--global",
                        "--fixed-value",
                        "--unset-all",
                        "include.path",
                        &prior,
                    ]),
                )?;
                // Two listed spellings of one file: the second finds it already gone.
                match sys.remove_file(path) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                        return Err(io_at(path)(e));
                    }
                    _ => {}
                }
                out.push(format!("git: {prior} replaced by {want} and removed"));
            }
            Retire::Sections(kept, n) => {
                sys.write(path, kept.as_bytes(), 0o644)
                    .map_err(io_at(path))?;
                out.push(format!(
                    "git: {n} section(s) of {prior} replaced by {want}; its other origins stay"
                ));
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use crate::forge::api::testutil::{api_path, reply, scripted};
    use crate::forge::rights::{PROBES, row};
    use crate::sys::Output;
    use crate::sys::fake::Fake;
    use hgl_ai_config::ForgeRole;
    use hgl_ai_forge::http::scripted::Scripted;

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
    fn forge_of_with_log(
        role: ForgeRole,
        extra: &'static str,
        login: &'static str,
    ) -> (Client, Arc<Scripted>) {
        scripted(move |r| {
            let Some(path) = api_path(r.url) else {
                unreachable!()
            };
            if path == "/user" {
                return reply(200, &format!(r#"{{"login":"{login}","is_admin":false}}"#));
            }
            let p = PROBES
                .iter()
                .find(|p| p.method == r.method.as_str() && p.path_for("fleet", "one") == path)
                .unwrap();
            if row(role).grants(p.scope) || p.scope == extra {
                reply(p.allowed[0], "{}")
            } else {
                reply(403, "{}")
            }
        })
    }

    fn forge_of(role: ForgeRole, extra: &'static str, login: &'static str) -> Client {
        forge_of_with_log(role, extra, login).0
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
        let (http, transport) = forge_of_with_log(ForgeRole::Bridge, "", "bridge-a");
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
            transport.seen().is_empty(),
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
                Output::success(z(&listed))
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
                Output::success(z(&listed))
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
                Output::success(z(&listed))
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
    async fn a_multi_origin_include_keeps_the_origins_this_install_does_not_replace() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let file = dir.path().join("cred/forge.token");
        std::fs::create_dir_all(dir.path().join("cred")).unwrap();
        // An include of this command's with this install's origin and an unrelated one for
        // another token: only the first goes; the file stays, with the second.
        let mixed = dir.path().join("cred/mixed.git-include");
        let unrelated = "[credential \"https://elsewhere.example\"]\n\tusername = other\n\thelper = \"!f() { cat '/home/o/other.token'; }; f\"\n";
        std::fs::write(
            &mixed,
            format!(
                "{INCLUDE_HEADER}; holds no token.\n[credential \"https://forge.example/forge\"]\n\tusername = u\n\thelper = \"!f() {{ cat '/home/o/moved.token'; }}; f\"\n{unrelated}"
            ),
        )
        .unwrap();
        let listed = format!("{}\n", mixed.display());
        let sys = Fake::new(dir.path(), crate::Os::Linux);
        sys.on(move |c| {
            if c.line().contains("--get-all") {
                Output::success(z(&listed))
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
        let left = std::fs::read_to_string(&mixed).unwrap();
        assert!(left.starts_with(INCLUDE_HEADER), "{left}");
        assert!(left.contains("https://elsewhere.example") && left.contains("other.token"));
        assert!(!left.contains("forge.example/forge"), "{left}");
        assert!(
            sys.runs().iter().all(|r| !r.contains("--unset-all")),
            "the file is still listed: {:?}",
            sys.runs()
        );
        assert!(
            out.iter().any(|l| l.contains("other origins stay")),
            "{out:?}"
        );
        // And the file this install's own token is read from is placed as before.
        assert!(file.exists());
    }

    #[tokio::test]
    async fn an_earlier_include_that_cannot_be_split_refuses_before_anything_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let file = dir.path().join("cred/forge.token");
        std::fs::create_dir_all(dir.path().join("cred")).unwrap();
        let odd = dir.path().join("cred/odd.git-include");
        std::fs::write(
            &odd,
            format!(
                "{INCLUDE_HEADER}; holds no token.\n[credential \"https://forge.example/forge\"]\n\thelper = x\n[http]\n\tproxy = y\n"
            ),
        )
        .unwrap();
        let listed = format!("{}\n", odd.display());
        let sys = Fake::new(dir.path(), crate::Os::Linux);
        sys.on(move |c| {
            if c.line().contains("--get-all") {
                Output::success(z(&listed))
            } else {
                Output::success("")
            }
        });
        let e = install_credential(
            &sys,
            &f,
            &forge_of(ForgeRole::Bridge, "", "bridge-a"),
            "tok",
            &att("tok"),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(e.contains("cannot split"), "{e}");
        assert!(!file.exists(), "no token was placed");
        assert!(!include_path(&file).exists());
        assert!(
            sys.runs()
                .iter()
                .all(|r| !r.contains("--add") && !r.contains("--unset-all"))
        );
        assert!(odd.exists());
    }

    #[tokio::test]
    async fn an_indented_section_is_a_section_to_git_and_stays_when_it_is_not_this_installs() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        std::fs::create_dir_all(dir.path().join("cred")).unwrap();
        // Git reads an indented `[credential ...]` as a section of its own, not as a line of the
        // one above; the unrelated one stays and the one for this origin goes.
        let mixed = dir.path().join("cred/mixed.git-include");
        std::fs::write(
            &mixed,
            format!(
                "{INCLUDE_HEADER}; holds no token.\n[credential \"https://forge.example/forge\"]\n\tusername = u\n\t[credential \"https://elsewhere.example\"]\n\tusername = other\n"
            ),
        )
        .unwrap();
        let listed = format!("{}\n", mixed.display());
        let sys = Fake::new(dir.path(), crate::Os::Linux);
        sys.on(move |c| {
            if c.line().contains("--get-all") {
                Output::success(z(&listed))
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
        let left = std::fs::read_to_string(&mixed).unwrap();
        assert!(
            left.contains("elsewhere.example") && !left.contains("forge.example/forge"),
            "{left}"
        );
        // A non-credential section, a comment or a continued line cannot be split: refused.
        for odd in [
            "[http]\n\tproxy = y\n",
            "; a note\n",
            "\tusername = u\\\n",
            "[credential \"a\\\"b\"]\n",
        ] {
            let file = dir.path().join("cred2/forge.token");
            let mut g = forge(dir.path());
            g.credential.as_mut().unwrap().file = file.display().to_string();
            std::fs::create_dir_all(dir.path().join("cred2")).unwrap();
            let bad = dir.path().join("cred2/odd");
            std::fs::write(
                &bad,
                format!("{INCLUDE_HEADER}; holds no token.\n[credential \"https://forge.example/forge\"]\n{odd}"),
            )
            .unwrap();
            let listed = format!("{}\n", bad.display());
            let sys = Fake::new(dir.path(), crate::Os::Linux);
            sys.on(move |c| {
                if c.line().contains("--get-all") {
                    Output::success(z(&listed))
                } else {
                    Output::success("")
                }
            });
            let e = install_credential(
                &sys,
                &g,
                &forge_of(ForgeRole::Bridge, "", "bridge-a"),
                "tok",
                &att("tok"),
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(e.contains("cannot split"), "{odd:?}: {e}");
            assert!(!file.exists() && bad.exists(), "{odd:?}");
        }
    }

    #[tokio::test]
    async fn an_include_already_at_the_destination_is_inspected_before_it_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let file = dir.path().join("cred/forge.token");
        std::fs::create_dir_all(dir.path().join("cred")).unwrap();
        let dest = include_path(&file);
        let sys = Fake::new(dir.path(), crate::Os::Linux);
        let listed = format!("{}\n", dest.display());
        sys.on(move |c| {
            if c.line().contains("--get-all") {
                Output::success(z(&listed))
            } else {
                Output::success("")
            }
        });
        let run = |f: ForgeInstall| {
            let sys = &sys;
            async move {
                install_credential(
                    sys,
                    &f,
                    &forge_of(ForgeRole::Bridge, "", "bridge-a"),
                    "tok",
                    &att("tok"),
                )
                .await
            }
        };
        // Not this command's: refused, untouched, nothing placed.
        std::fs::write(&dest, "[user]\n\tname = x\n").unwrap();
        let e = run(f.clone()).await.unwrap_err().to_string();
        assert!(e.contains("did not write it"), "{e}");
        assert_eq!(
            std::fs::read_to_string(&dest).unwrap(),
            "[user]\n\tname = x\n"
        );
        assert!(!file.exists());
        // This command's, with an unsplittable line: refused.
        std::fs::write(&dest, format!("{INCLUDE_HEADER}\n[http]\n\tproxy = y\n")).unwrap();
        let e = run(f.clone()).await.unwrap_err().to_string();
        assert!(e.contains("cannot split"), "{e}");
        assert!(!file.exists());
        // This command's, with another origin's section: carried into the new text.
        std::fs::write(
            &dest,
            format!(
                "{INCLUDE_HEADER}; holds no token.\n[credential \"https://forge.example/forge\"]\n\tusername = old\n[credential \"https://elsewhere.example\"]\n\tusername = other\n\thelper = \"!f() {{ cat '/home/o/other.token'; }}; f\"\n"
            ),
        )
        .unwrap();
        let out = run(f.clone()).await.unwrap();
        let now = std::fs::read_to_string(&dest).unwrap();
        assert!(
            now.contains("username = bridge-a") && !now.contains("username = old"),
            "{now}"
        );
        assert!(
            now.contains("elsewhere.example") && now.contains("other.token"),
            "{now}"
        );
        assert_eq!(now.matches("[credential ").count(), 2, "{now}");
        assert!(out.iter().any(|l| l.contains("carried over")), "{out:?}");
        assert!(file.exists());
    }

    #[tokio::test]
    async fn a_git_configuration_that_cannot_be_read_stops_the_install_before_any_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let file = dir.path().join("cred/forge.token");
        // An unset key (exit 1, nothing said) is an empty list and the install goes on.
        let sys = Fake::new(dir.path(), crate::Os::Linux);
        sys.on(|c| {
            if c.line().contains("--get-all") {
                Output::failure(1, "")
            } else {
                Output::success("")
            }
        });
        let http = forge_of(ForgeRole::Bridge, "", "bridge-a");
        install_credential(&sys, &f, &http, "tok", &att("tok"))
            .await
            .unwrap();
        assert!(file.exists());
        std::fs::remove_dir_all(dir.path().join("cred")).unwrap();
        // Any other failure says nothing about what is included.
        for (code, said) in [
            (128, "fatal: unable to read config file"),
            (2, "error: invalid key"),
        ] {
            let sys = Fake::new(dir.path(), crate::Os::Linux);
            sys.on(move |c| {
                if c.line().contains("--get-all") {
                    Output::failure(code, said)
                } else {
                    Output::success("")
                }
            });
            let e = install_credential(&sys, &f, &http, "tok", &att("tok"))
                .await
                .unwrap_err()
                .to_string();
            assert!(
                e.contains("cannot read the global Git configuration"),
                "{e}"
            );
            assert!(!file.exists() && !dir.path().join("cred").exists());
            assert!(sys.runs().iter().all(|r| !r.contains("--add")));
        }
        // Exit 1 with a message is a failure too.
        let sys = Fake::new(dir.path(), crate::Os::Linux);
        sys.on(|c| {
            if c.line().contains("--get-all") {
                Output::failure(1, "warning: something is wrong")
            } else {
                Output::success("")
            }
        });
        assert!(
            install_credential(&sys, &f, &http, "tok", &att("tok"))
                .await
                .is_err()
        );
        assert!(!file.exists());
    }

    /// Git's `-z --show-origin` form of `listed`, one entry per line, each `value` or
    /// `origin<TAB>value` (an entry with no origin is from standard input).
    fn z(listed: &str) -> String {
        listed
            .lines()
            .filter(|l| !l.is_empty())
            .map(|l| {
                let (origin, value) = l.split_once('\t').unwrap_or(("standard input:", l));
                format!("{origin}\0{value}\0")
            })
            .collect()
    }

    /// A configuration that lists `listed` (one per line) as `include.path`.
    fn lists(sys: &Fake, listed: String) {
        sys.on(move |c| {
            if c.line().contains("--get-all") {
                Output::success(z(&listed))
            } else {
                Output::success("")
            }
        });
    }

    #[tokio::test]
    async fn the_destination_listed_by_another_spelling_is_kept_not_retired() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let file = dir.path().join("cred/forge.token");
        std::fs::create_dir_all(dir.path().join("cred")).unwrap();
        let dest = include_path(&file);
        // First delivery writes the destination; the second finds it listed as `dir/./name`.
        let sys = Fake::new(dir.path(), crate::Os::Linux);
        lists(&sys, String::new());
        let http = forge_of(ForgeRole::Bridge, "", "bridge-a");
        install_credential(&sys, &f, &http, "tok", &att("tok"))
            .await
            .unwrap();
        let spelled = format!(
            "{}/./forge.token.git-include",
            dir.path().join("cred").display()
        );
        assert_ne!(spelled, dest.display().to_string());
        lists(&sys, format!("{spelled}\n"));
        let before = sys.runs().len();
        let out = install_credential(&sys, &f, &http, "tok", &att("tok"))
            .await
            .unwrap();
        assert!(dest.exists(), "the destination was retired: {out:?}");
        assert!(
            sys.runs()[before..]
                .iter()
                .all(|r| !r.contains("--unset-all") && !r.contains("--add")),
            "{:?}",
            sys.runs()
        );
        assert!(
            out.iter().any(|l| l.contains("already included")),
            "{out:?}"
        );
        // Two spellings of an earlier include of ours go once and without error.
        let prior = dir.path().join("cred/older.git-include");
        std::fs::write(
            &prior,
            format!(
                "{INCLUDE_HEADER}; holds no token.\n[credential \"https://old.example\"]\n\thelper = \"!f() {{ cat '{}'; }}; f\"\n",
                file.display()
            ),
        )
        .unwrap();
        let again = format!("{}/./older.git-include", dir.path().join("cred").display());
        lists(&sys, format!("{}\n{again}\n", prior.display()));
        install_credential(&sys, &f, &http, "tok", &att("tok"))
            .await
            .unwrap();
        assert!(!prior.exists());
    }

    #[tokio::test]
    async fn a_comment_on_another_line_is_not_the_helper_that_reads_this_token() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let file = dir.path().join("cred/forge.token");
        std::fs::create_dir_all(dir.path().join("cred")).unwrap();
        let other = dir.path().join("cred/other.git-include");
        // Native Git reads the username and ignores the comment: this section is not ours.
        std::fs::write(
            &other,
            format!(
                "{INCLUDE_HEADER}; holds no token.\n[credential \"https://elsewhere.example\"]\n\tusername = x ; helper = cat '{}'\n\thelper = \"!f() {{ cat '/home/o/other.token'; }}; f\" # cat '{}'\n",
                file.display(),
                file.display()
            ),
        )
        .unwrap();
        let sys = Fake::new(dir.path(), crate::Os::Linux);
        lists(&sys, format!("{}\n", other.display()));
        install_credential(
            &sys,
            &f,
            &forge_of(ForgeRole::Bridge, "", "bridge-a"),
            "tok",
            &att("tok"),
        )
        .await
        .unwrap();
        assert!(other.exists());
        assert!(
            sys.runs().iter().all(|r| !r.contains("--unset-all")),
            "{:?}",
            sys.runs()
        );
        // The parsed values: quotes, escapes and comments as Git reads them.
        assert_eq!(
            git_value(r#" "!f() { test \"$1\" = get; }; f" ; c"#).unwrap(),
            r#"!f() { test "$1" = get; }; f"#
        );
        assert_eq!(git_value("a # b").unwrap(), "a");
        assert_eq!(git_value("\"a ; b\"").unwrap(), "a ; b");
        assert!(git_value("\"open").is_none() && git_value("a\\q").is_none());
    }

    #[tokio::test]
    async fn a_listed_include_that_cannot_be_read_stops_the_install_before_placement() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let file = dir.path().join("cred/forge.token");
        std::fs::create_dir_all(dir.path().join("cred")).unwrap();
        // Absent: Git skips it, and so does this. Not UTF-8 or a directory: it cannot be inspected.
        let absent = dir.path().join("cred/none.git-include");
        let binary = dir.path().join("cred/binary.git-include");
        std::fs::write(&binary, [0xff, 0xfe, 0x00, 0x80]).unwrap();
        let dir_include = dir.path().join("cred/dir.git-include");
        std::fs::create_dir_all(&dir_include).unwrap();
        let http = forge_of(ForgeRole::Bridge, "", "bridge-a");
        let sys = Fake::new(dir.path(), crate::Os::Linux);
        lists(&sys, format!("{}\n", absent.display()));
        install_credential(&sys, &f, &http, "tok", &att("tok"))
            .await
            .unwrap();
        assert!(file.exists());
        std::fs::remove_file(&file).unwrap();
        for bad in [&binary, &dir_include] {
            lists(&sys, format!("{}\n", bad.display()));
            let e = install_credential(&sys, &f, &http, "tok", &att("tok"))
                .await
                .unwrap_err()
                .to_string();
            assert!(e.contains("cannot read"), "{bad:?}: {e}");
            assert!(!file.exists(), "{bad:?}: a token was placed");
        }
    }

    #[tokio::test]
    async fn a_separate_hard_link_to_the_destination_is_retired_after_the_rename_replaces_it() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let file = dir.path().join("cred/forge.token");
        std::fs::create_dir_all(dir.path().join("cred")).unwrap();
        let dest = include_path(&file);
        // An earlier include of ours at the destination, and a second name for the same inode
        // that is listed too: the atomic replacement leaves that name on the old text.
        let old = format!(
            "{INCLUDE_HEADER}; holds no token.\n[credential \"https://old.example\"]\n\thelper = \"!f() {{ cat '{}'; }}; f\"\n",
            file.display()
        );
        std::fs::write(&dest, &old).unwrap();
        let linked = dir.path().join("cred/second-name.git-include");
        std::fs::hard_link(&dest, &linked).unwrap();
        let via_link = dir.path().join("cred/link.git-include");
        std::os::unix::fs::symlink(&dest, &via_link).unwrap();
        let sys = Fake::new(dir.path(), crate::Os::Linux);
        lists(
            &sys,
            format!(
                "{}\n{}\n{}\n",
                dest.display(),
                linked.display(),
                via_link.display()
            ),
        );
        let http = forge_of(ForgeRole::Bridge, "", "bridge-a");
        install_credential(&sys, &f, &http, "tok", &att("tok"))
            .await
            .unwrap();
        // The destination has the new text; the symbolic link follows it and stays listed; the
        // hard link, still the old text, is unlisted and removed.
        let now = std::fs::read_to_string(&dest).unwrap();
        assert!(
            now.contains("username = bridge-a") && !now.contains("old.example"),
            "{now}"
        );
        assert!(!linked.exists(), "the old name still answers");
        let unset: Vec<_> = sys
            .runs()
            .into_iter()
            .filter(|r| r.contains("--unset-all"))
            .collect();
        assert_eq!(unset.len(), 1, "{unset:?}");
        assert!(
            unset[0].ends_with(&linked.display().to_string()),
            "{unset:?}"
        );
        assert!(via_link.exists());
    }

    #[test]
    fn one_directory_reached_by_two_names_is_one_entry_and_a_hard_link_is_not() {
        let same = |_: &Path, _: &Path| Ok(true);
        let never = |_: &Path, _: &Path| Ok(false);
        let (a, b) = (
            Path::new("/srv/forge/cred/f.git-include"),
            Path::new("/var/lib/forgejo/cred/f.git-include"),
        );
        // A bind mount: two names for one directory, one final name.
        assert!(crate::sys::same_entry_by(a, b, &same).unwrap());
        // Not one directory: two files.
        assert!(!crate::sys::same_entry_by(a, b, &never).unwrap());
        // Another final name in the same directory is a hard link, however the parents compare.
        let linked = Path::new("/srv/forge/cred/second-name.git-include");
        assert!(!crate::sys::same_entry_by(a, linked, &same).unwrap());
        assert!(crate::sys::same_entry_by(a, a, &never).unwrap());
    }

    #[tokio::test]
    async fn the_destination_reached_through_a_bind_mounted_parent_is_kept() {
        let dir = crate::sys::fake::canonical_tempdir();
        let f = forge(dir.path());
        let file = dir.path().join("cred/forge.token");
        std::fs::create_dir_all(dir.path().join("cred")).unwrap();
        // The same directory under a second name (two real directories stand in for a bind mount
        // the System is told about).
        let mount = dir.path().join("mounted");
        std::fs::create_dir_all(&mount).unwrap();
        let named = mount.join("forge.token.git-include");
        std::fs::write(
            &named,
            format!(
                "{INCLUDE_HEADER}; holds no token.\n[credential \"https://old.example\"]\n\thelper = \"!f() {{ cat '{}'; }}; f\"\n",
                file.display()
            ),
        )
        .unwrap();
        let http = forge_of(ForgeRole::Bridge, "", "bridge-a");
        // Not the same directory: an earlier include of ours, retired.
        let sys = Fake::new(dir.path(), crate::Os::Linux);
        lists(&sys, format!("{}\n", named.display()));
        install_credential(&sys, &f, &http, "tok", &att("tok"))
            .await
            .unwrap();
        assert!(!named.exists());
        // The same directory by another name: the active include, kept and not registered twice.
        std::fs::remove_file(&file).unwrap();
        std::fs::write(&named, "x").unwrap();
        let sys = Fake::new(dir.path(), crate::Os::Linux);
        sys.same_dirs
            .borrow_mut()
            .push((dir.path().join("cred"), mount.clone()));
        lists(&sys, format!("{}\n", named.display()));
        let out = install_credential(&sys, &f, &http, "tok", &att("tok"))
            .await
            .unwrap();
        assert!(
            named.exists(),
            "the entry just written was retired: {out:?}"
        );
        assert!(
            sys.runs()
                .iter()
                .all(|r| !r.contains("--unset-all") && !r.contains("--add")),
            "{:?}",
            sys.runs()
        );
        assert!(
            out.iter().any(|l| l.contains("already included")),
            "{out:?}"
        );
    }

    #[tokio::test]
    async fn an_include_path_is_kept_exactly_through_enumeration_and_removal() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let file = dir.path().join("cred/forge.token");
        std::fs::create_dir_all(dir.path().join("cred")).unwrap();
        let cfg = dir.path().join("cred/config");
        // A relative value that ends in a newline, one that ends in a space, and one that
        // differs from a plain name only by that: three different files.
        let names = ["nl.git-include\n", "sp.git-include ", "nl.git-include"];
        for n in names {
            let text = if n == "nl.git-include" {
                // The plain one is not ours and must survive the others being retired.
                "[user]\n\tname = x\n".to_string()
            } else {
                format!(
                    "{INCLUDE_HEADER}; holds no token.\n[credential \"https://old.example\"]\n\thelper = \"!f() {{ cat '{}'; }}; f\"\n",
                    file.display()
                )
            };
            std::fs::write(dir.path().join("cred").join(n), text).unwrap();
        }
        let listing: String = names
            .iter()
            .map(|n| format!("file:{}\0{n}\0", cfg.display()))
            .collect();
        let sys = Fake::new(dir.path(), crate::Os::Linux);
        sys.on(move |c| {
            if c.line().contains("--get-all") {
                assert!(c.line().contains(" -z "), "{}", c.line());
                Output::success(listing.clone())
            } else {
                Output::success("")
            }
        });
        let http = forge_of(ForgeRole::Bridge, "", "bridge-a");
        install_credential(&sys, &f, &http, "tok", &att("tok"))
            .await
            .unwrap();
        // The two that were ours are gone; the one a trailing newline or space separates from
        // them is still there.
        assert!(!dir.path().join("cred/nl.git-include\n").exists());
        assert!(!dir.path().join("cred/sp.git-include ").exists());
        assert!(dir.path().join("cred/nl.git-include").exists());
        // Each unset names its own value, exactly.
        let runs = sys.queries();
        let unset: Vec<String> = sys
            .runs()
            .into_iter()
            .filter(|r| r.contains("--unset-all"))
            .collect();
        assert_eq!(unset.len(), 2, "{unset:?} {runs:?}");
        assert!(
            unset.iter().any(|r| r.ends_with("nl.git-include\n")),
            "{unset:?}"
        );
        assert!(
            unset.iter().any(|r| r.ends_with("sp.git-include ")),
            "{unset:?}"
        );
        // Output that is not whole pairs is not a listing.
        assert!(parse_listing("file:/x\0v\0file:/y\0").is_none());
        assert!(parse_listing("file:/x\0v").is_none());
        assert_eq!(parse_listing("").unwrap().len(), 0);
        assert_eq!(
            parse_listing("file:/a/config\0 v \n\0").unwrap()[0].value,
            " v \n"
        );
    }

    #[tokio::test]
    async fn a_relative_include_is_read_where_the_file_that_lists_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let file = dir.path().join("cred/forge.token");
        std::fs::create_dir_all(dir.path().join("cred")).unwrap();
        std::fs::create_dir_all(dir.path().join("home/cfg")).unwrap();
        let dest = include_path(&file);
        let http = forge_of(ForgeRole::Bridge, "", "bridge-a");
        let origin = |p: &Path| format!("file:{}", p.display());
        // An earlier include of ours, named relative to the configuration file that lists it.
        let prior = dir.path().join("home/cfg/older.git-include");
        std::fs::write(
            &prior,
            format!(
                "{INCLUDE_HEADER}; holds no token.\n[credential \"https://old.example\"]\n\thelper = \"!f() {{ cat '{}'; }}; f\"\n",
                file.display()
            ),
        )
        .unwrap();
        let sys = Fake::new(dir.path(), crate::Os::Linux);
        lists(
            &sys,
            format!(
                "{}\told.git-include\n",
                origin(&dir.path().join("home/cfg/config"))
            )
            .replace("old.", "older."),
        );
        install_credential(&sys, &f, &http, "tok", &att("tok"))
            .await
            .unwrap();
        assert!(!prior.exists(), "the relative earlier include was missed");
        // One that cannot be read is found there too, and stops the install.
        std::fs::create_dir_all(dir.path().join("home/cfg/dir.git-include")).unwrap();
        std::fs::remove_file(&file).unwrap();
        lists(
            &sys,
            format!(
                "{}\tdir.git-include\n",
                origin(&dir.path().join("home/cfg/config"))
            ),
        );
        let e = install_credential(&sys, &f, &http, "tok", &att("tok"))
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("cannot read"), "{e}");
        assert!(!file.exists());
        // A relative value that happens to name the destination from the working directory is
        // not the destination: it is registered as a new include.
        let elsewhere = dir.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let sys = Fake::new(dir.path(), crate::Os::Linux);
        lists(
            &sys,
            format!(
                "{}\tforge.token.git-include\n",
                origin(&elsewhere.join("config"))
            ),
        );
        let out = install_credential(&sys, &f, &http, "tok", &att("tok"))
            .await
            .unwrap();
        assert!(
            sys.runs().iter().any(|r| r.contains("--add")),
            "{out:?} {:?}",
            sys.runs()
        );
        assert!(dest.exists());
        // No known origin for a relative value: it cannot be resolved, so the install stops.
        let sys = Fake::new(dir.path(), crate::Os::Linux);
        lists(&sys, "relative.git-include\n".to_string());
        std::fs::remove_file(&file).unwrap();
        let e = install_credential(&sys, &f, &http, "tok", &att("tok"))
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("cannot tell which file"), "{e}");
        assert!(!file.exists());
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
                Output::success(z(&listed))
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
