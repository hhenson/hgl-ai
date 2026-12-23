//! The v3 workers' own user on the forge (#3560): the login file that Git of
//! the v3 user reads, and what doctor says of that user's rights.
use crate::{
    access::{self, Api},
    client::{Host, Settings, keep_secret},
    managed::Managed,
    sys::{Cmd, System},
};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use hgl_ai_kit::Check;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

/// What `install landing` made. Doctor compares the forge with it.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Worker {
    pub user: String,
    /// The login file, which Git's own settings include.
    pub file: PathBuf,
    pub api: String,
    pub main: String,
    /// `owner/name` of each repository where it pushes branches.
    pub writes: Vec<String>,
    /// Those that the builds only read.
    pub reads: Vec<String>,
}

/// Root's question about the login file, or a new login for it.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Login {
    pub api: String,
    pub user: String,
    pub token: Option<String>,
}

/// Git's HTTP login. It takes a token only as a password.
pub fn basic(user: &str, token: &str) -> String {
    format!("Basic {}", STANDARD.encode(format!("{user}:{token}")))
}

fn section(api: &str) -> Result<String> {
    let site = access::site(api)?;
    ensure!(
        !site.contains(|c: char| c.is_control() || c == '"' || c == '\\'),
        "invalid api_base"
    );
    Ok(format!("[http \"{site}/\"]"))
}

fn render(api: &str, user: &str, token: &str) -> Result<String> {
    Ok(format!(
        "# Written by hgl-ai install landing: the login of v3's workers on the forge.\n\
         {}\n\textraHeader = Authorization: {}\n",
        section(api)?,
        basic(user, token)
    ))
}

/// The user and the token of a login file for this forge, and of no other file.
fn read(text: &str, api: &str) -> Result<(String, String)> {
    let lines = text.lines().map(str::trim);
    let lines: Vec<_> = lines
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    let login = match lines[..] {
        [head, line] if head == section(api)? => line
            .split_once('=')
            .filter(|(key, _)| key.trim().eq_ignore_ascii_case("extraHeader"))
            .and_then(|(_, value)| value.trim().strip_prefix("Authorization: Basic ")),
        _ => None,
    };
    let login = login.and_then(|l| String::from_utf8(STANDARD.decode(l).ok()?).ok());
    let login = login.as_deref().and_then(|l| l.split_once(':'));
    let (user, token) = login.context("no login file of Git for the forge")?;
    Ok((user.into(), access::token(token)?.into()))
}

/// The token in the login file of `user`.
pub fn token(home: &Path, path: &Path, api: &str, user: &str) -> Result<String> {
    let text = crate::client::secret(home, path)?;
    let (own, token) = read(&text, api)?;
    ensure!(own == user, "{} is the login of {own}", path.display());
    Ok(token)
}

/// The files from which Git takes a login for the forge, each as often as it
/// gives one. With two, Git sends both and the forge refuses them.
fn sources(sys: &dyn System, api: &str) -> Result<Vec<PathBuf>> {
    let out = sys.run(
        &Cmd::new("git")
            .args(["config", "--global", "--includes", "--show-origin", "-z"])
            .args(["--get-regexp", r"^http\.(.*\.)?extraheader$"])
            .bounded_output(1 << 16),
    )?;
    // 1: it has none.
    ensure!(
        matches!(out.code, Some(0 | 1)) && !out.stdout_invalid,
        "Git does not show its own settings"
    );
    let site = format!("{}/", access::site(api)?);
    let mut parts = out.stdout.split_terminator('\0');
    let mut found = Vec::new();
    while let (Some(origin), Some(entry)) = (parts.next(), parts.next()) {
        let (key, value) = entry.split_once('\n').unwrap_or((entry, ""));
        let name = &key["http.".len()..];
        let url = name.strip_suffix(".extraheader").unwrap_or_default();
        let login = value.trim_start().to_ascii_lowercase();
        if login.starts_with("authorization:") && site.starts_with(url) {
            let file = origin.strip_prefix("file:").context("unknown Git origin")?;
            found.push(file.into());
        }
    }
    Ok(found)
}

fn alone(sys: &dyn System, path: &Path, api: &str) -> Result<bool> {
    let found = sources(sys, api)?;
    if let Some(other) = found.iter().find(|f| *f != path) {
        bail!(
            "Git of the v3 user has another login for the forge, in {}. Take it out",
            other.display()
        );
    }
    ensure!(found.len() <= 1, "{} is included twice", path.display());
    Ok(!found.is_empty())
}

/// Whose login the file holds, if it is there. It changes nothing.
pub fn holds(sys: &dyn System, home: &Path, path: &Path, login: &Login) -> Result<Option<String>> {
    alone(sys, path, &login.api)?;
    ensure!(path.starts_with(home), "a secret belongs under this home");
    let managed = Managed::new(home, unsafe { libc::geteuid() });
    // Before the first run its directory can be missing too.
    if !path.try_exists()? {
        return Ok(None);
    }
    let text = managed.read(path)?.context("the login file is gone")?;
    let (user, _) = read(&text, &login.api).with_context(|| {
        format!(
            "{} is not replaced. Move it away, or name another worker_file",
            path.display()
        )
    })?;
    Ok(Some(user))
}

/// Keep a new login, if there is one, and see that Git reads the file.
pub fn keep(sys: &dyn System, home: &Path, path: &Path, login: &Login) -> Result<()> {
    let old = holds(sys, home, path, login)?;
    if let Some(token) = &login.token {
        let text = render(&login.api, &login.user, access::token(token)?)?;
        keep_secret(home, path, &text, true)?;
        report!("{} has the login of {}", path.display(), login.user);
        if let Some(old) = old.filter(|old| *old != login.user) {
            report!("that of {old} is gone from it");
        }
    }
    if !alone(sys, path, &login.api)? {
        let name = path.to_str().context("a path is not UTF-8")?;
        let add = ["config", "--global", "--add", "include.path", name];
        ensure!(
            sys.run(&Cmd::new("git").args(add))?.ok() && alone(sys, path, &login.api)?,
            "Git of the v3 user does not read {name}"
        );
        report!("Git of the v3 user reads it");
    }
    Ok(())
}

pub fn checks(sys: &dyn System, host: &Host, s: &Settings) -> Vec<Check> {
    const LOGIN: &str = "worker login";
    let again = "run install landing FILE again, as root";
    let Some(worker) = &s.worker else {
        return vec![Check::warn(
            LOGIN,
            "the workers have no forge user that this command made (#3560)",
            again,
        )];
    };
    let token = alone(sys, &worker.file, &worker.api).and_then(|reads| {
        ensure!(reads, "Git does not read {}", worker.file.display());
        token(&host.home, &worker.file, &worker.api, &worker.user)
    });
    match token {
        Ok(token) => rights(sys, worker, &token),
        Err(e) => vec![Check::fail(LOGIN, format!("{e:#}"), again)],
    }
}

/// What the workers' user may do, as the forge answers its own token.
fn rights(sys: &dyn System, worker: &Worker, token: &str) -> Vec<Check> {
    let user = &worker.user;
    let unknown = |name: String, e: anyhow::Error| {
        Check::warn(
            name,
            format!("the rights of {user} are not known: {e:#}"),
            "check the forge, then run doctor again",
        )
    };
    let api = Api::of(sys, &worker.api, token);
    let mut all = match api.visible() {
        Ok(Some(all)) => all,
        Ok(None) => {
            return vec![Check::fail(
                "worker login",
                format!("the forge does not take the token of {user}"),
                "run install landing FILE again, as root: it makes a new one",
            )];
        }
        Err(e) => return vec![unknown("worker login".into(), e)],
    };
    let mut out = vec![Check::ok("worker login", format!("Git signs in as {user}"))];
    let wrong = "correct the collaborators and the rule of main on the forge";
    for repo in &worker.writes {
        let name = format!("worker {repo}");
        let may = all.remove(&repo.to_lowercase()).unwrap_or_default();
        if may.admin || !may.push {
            let what = if may.admin {
                "administers it"
            } else {
                "may not push branches"
            };
            out.push(Check::fail(name, format!("{user} {what}"), wrong));
            continue;
        }
        let main = &worker.main;
        out.push(match api.may_move(repo, main) {
            Ok(false) => Check::ok(name, format!("{user} may push branches, not {main}")),
            Ok(true) => Check::fail(name, format!("{user} may push or merge {main}"), wrong),
            Err(e) => unknown(name, e),
        });
    }
    for repo in &worker.reads {
        let name = format!("worker {repo}");
        out.push(match all.remove(&repo.to_lowercase()) {
            Some(may) if may.push || may.admin => Check::fail(
                name,
                format!("{user} may write, and builds only read"),
                wrong,
            ),
            Some(_) => Check::ok(name, format!("{user} may read")),
            None => Check::fail(name, format!("{user} may not read, as builds must"), wrong),
        });
    }
    out.push(if all.is_empty() {
        Check::ok(
            "worker elsewhere",
            format!("{user} sees no other repository"),
        )
    } else {
        let names: Vec<_> = all.into_keys().collect();
        Check::fail(
            "worker elsewhere",
            format!("{user} also has rights in {}", names.join(", ")),
            "take the user off there, or name the repository in the landing file",
        )
    });
    out
}

/// What a user may do in a repository.
#[derive(Clone, Copy, Default)]
pub struct May {
    pub push: bool,
    pub admin: bool,
}
/// By the lower-case `owner/name`.
pub type Visible = BTreeMap<String, May>;
