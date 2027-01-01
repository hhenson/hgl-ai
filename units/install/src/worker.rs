//! The v3 workers' own user on the forge (#3560): the login file that Git of
//! the v3 user reads, and what doctor says of that user's rights.
use crate::{
    access::{self, Api},
    client::{Host, Settings, build_home, keep_secret},
    limits::Limits,
    managed::Managed,
    sys::{Cmd, System},
};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use hgl_ai_kit::Check;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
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
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub owner: String,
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

// Upstream URLs recorded by the language submodules. The destination comes
// from the forge settings of the account that fetches them.
const PINS: &str = include_str!("../submodule-pins.gitmodules");
const START: &str = "# hgl-ai install submodule redirects";
const END: &str = "# End hgl-ai install submodule redirects";

struct Redirects(Vec<(&'static str, String)>);

impl Redirects {
    fn new(template: &str) -> Self {
        Self(
            PINS.lines()
                .filter_map(|line| line.trim().strip_prefix("url = "))
                .map(|source| {
                    let repo = source.rsplit('/').next().unwrap().trim_end_matches(".git");
                    (source, template.replace("{repo}", repo))
                })
                .collect(),
        )
    }

    fn landing(api: &str, owner: &str) -> Result<Self> {
        Ok(Self::new(&format!(
            "{}/{owner}/{{repo}}.git",
            access::site(api)?
        )))
    }

    fn entries(&self) -> impl Iterator<Item = (&'static str, &str)> {
        self.0
            .iter()
            .map(|(source, target)| (*source, target.as_str()))
    }

    fn render(&self, text: &str) -> Result<String> {
        let (before, after) = without_redirects(text);
        let mut out = format!("{before}{after}");
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out += &format!("{START}\n");
        for (source, target) in self.entries() {
            ensure!(
                !target.contains(|c: char| c.is_control() || c == '"' || c == '\\'),
                "invalid submodule destination"
            );
            out += &format!("[url \"{target}\"]\n\tinsteadOf = {source}\n");
        }
        out += &format!("{END}\n");
        Ok(out)
    }

    /// Find exact pin rules in older account configuration before writing anything.
    fn obsolete(
        &self,
        sys: &dyn System,
        cmd: &Cmd,
        home: &Path,
        managed: &Path,
    ) -> Result<Obsolete> {
        let mut remove = BTreeSet::new();
        for entry in git_settings(sys, cmd, r"^url\..*\.insteadof$")? {
            if !self.entries().any(|(source, _)| source == entry.value) {
                continue;
            }
            let path = entry.file()?.canonicalize()?;
            if path == managed {
                continue;
            }
            ensure!(
                path.starts_with(home),
                "remove the existing submodule URL rewrite from {} and try again",
                path.display()
            );
            remove.insert((path, entry.key, entry.value));
        }
        Ok(Obsolete(remove))
    }

    fn check(&self, sys: &dyn System, cmd: &Cmd, host: &str, fix: &str) -> Vec<Check> {
        self.entries()
            .map(|(source, target)| {
                let name = format!("{host} submodule {source}");
                let result = sys.run(
                    &cmd.clone()
                        .args(["ls-remote", "--get-url", "--", source])
                        .bounded_output(1 << 16),
                );
                if result.is_ok_and(|out| {
                    out.ok() && !out.stdout_invalid && out.stdout.trim_end() == target
                }) {
                    Check::ok(name, "Git uses the configured forge")
                } else {
                    Check::fail(
                        name,
                        "Git does not resolve this URL to the configured forge",
                        fix,
                    )
                }
            })
            .collect()
    }
}

#[derive(Default)]
struct Obsolete(BTreeSet<(PathBuf, String, String)>);

impl Obsolete {
    /// Remove only the old values. Git preserves other values and settings.
    fn remove(self, sys: &dyn System, cmd: &Cmd) -> Result<()> {
        for (path, key, value) in self.0 {
            let file = path.to_str().context("a path is not UTF-8")?;
            ensure!(
                sys.run(&cmd.clone().args([
                    "config",
                    "--file",
                    file,
                    "--fixed-value",
                    "--unset-all",
                    &key,
                    &value,
                ]))?
                .ok(),
                "could not replace the existing submodule URL rewrite in {file}"
            );
        }
        Ok(())
    }
}

fn without_redirects(text: &str) -> (&str, &str) {
    let start = format!("{START}\n");
    let end = format!("{END}\n");
    for (at, _) in text.match_indices(&start) {
        if (at == 0 || text.as_bytes()[at - 1] == b'\n')
            && let Some((_, after)) = text[at + start.len()..].split_once(&end)
        {
            return (&text[..at], after);
        }
    }
    (text, "")
}

fn staged(host: &Host) -> Option<Redirects> {
    let template = host.tables.get("tree")?.get("clone_url")?.as_str()?;
    template
        .contains("{repo}")
        .then(|| Redirects::new(template))
}

/// Stage a separate include so rotation of the forge login keeps the redirects.
pub(crate) fn stage_redirects(sys: &dyn System, host: &Host) -> Result<()> {
    let Some(redirects) = staged(host) else {
        return Ok(());
    };
    keep_staged_redirects(sys, &remote_git(host), &host.home, &redirects)
}

fn keep_staged_redirects(
    sys: &dyn System,
    git: &Cmd,
    home: &Path,
    redirects: &Redirects,
) -> Result<()> {
    let path = home.join(".config/hgl-v3/submodule-redirects.gitconfig");
    let obsolete = redirects.obsolete(sys, git, home, &path)?;
    let old = if path.try_exists()? {
        crate::client::secret(home, &path)?
    } else {
        String::new()
    };
    let text = redirects.render(&old)?;
    let name = path.to_str().context("a path is not UTF-8")?;
    let cmd = git.clone().args(["config", "--global"]);
    let includes = sys.run(
        &cmd.clone()
            .args(["--includes", "--path", "--get-all", "include.path"])
            .bounded_output(1 << 16),
    )?;
    ensure!(
        matches!(includes.code, Some(0 | 1)) && !includes.stdout_invalid,
        "Git does not show its global includes"
    );
    if text != old {
        keep_secret(home, &path, &text, true)?;
    }
    if !includes.stdout.lines().any(|line| line == name) {
        ensure!(
            sys.run(&cmd.args(["--add", "include.path", name]))?.ok(),
            "Git could not include {name}"
        );
    }
    obsolete.remove(sys, git)
}

pub(crate) fn staged_checks(sys: &dyn System, host: &Host, s: &Settings) -> Vec<Check> {
    let fix = "stage this account again with a forge clone template";
    if let Some(redirects) = staged(host) {
        return redirects.check(sys, &remote_git(host), &s.host, fix);
    }
    if ["roles", "builder", "tester"]
        .iter()
        .any(|unit| s.program.contains_key(*unit))
    {
        return vec![routing_failure(&s.host, "no clone template in [tree]", fix)];
    }
    Vec::new()
}

fn routing_failure(host: &str, why: &str, fix: &str) -> Check {
    Check::fail(format!("{host} submodule redirects"), why, fix)
}

/// The user and the token of a login file for this forge, and of no other file.
fn read(text: &str, api: &str) -> Result<(String, String)> {
    let (before, after) = without_redirects(text);
    let lines = before.lines().chain(after.lines()).map(str::trim);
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

/// Git as the v3 user has it. A command here gets no environment of its own.
fn git(home: &Path) -> Result<Cmd> {
    let home = home.to_str().context("a path is not UTF-8")?;
    Ok(Cmd::new("git").env("HOME", home).cwd("/"))
}

fn remote_git(host: &Host) -> Cmd {
    build_home::launched(host, "git", &host.home).cwd("/")
}

struct GitSetting {
    origin: String,
    key: String,
    value: String,
}

impl GitSetting {
    fn file(&self) -> Result<&Path> {
        let file = self
            .origin
            .strip_prefix("file:")
            .context("unknown Git origin")?;
        Ok(Path::new(file))
    }
}

fn git_settings(sys: &dyn System, cmd: &Cmd, pattern: &str) -> Result<Vec<GitSetting>> {
    let out = sys.run(
        &cmd.clone()
            .args([
                "config",
                "--includes",
                "--show-origin",
                "-z",
                "--get-regexp",
                pattern,
            ])
            .bounded_output(1 << 16),
    )?;
    // 1: it has none.
    ensure!(
        matches!(out.code, Some(0 | 1)) && !out.stdout_invalid,
        "Git does not show its own settings"
    );
    let mut fields = out.stdout.split_terminator('\0');
    let mut list = Vec::new();
    while let Some(origin) = fields.next() {
        let entry = fields
            .next()
            .context("Git did not show a configuration entry")?;
        let (key, value) = entry.split_once('\n').unwrap_or((entry, ""));
        list.push(GitSetting {
            origin: origin.into(),
            key: key.into(),
            value: value.into(),
        });
    }
    Ok(list)
}

/// The files from which Git takes a login for the forge, each as often as it
/// gives one. With two, Git sends both and the forge refuses them.
fn sources(sys: &dyn System, home: &Path, api: &str) -> Result<Vec<PathBuf>> {
    let site = format!("{}/", access::site(api)?);
    let mut found = Vec::new();
    for entry in git_settings(sys, &git(home)?, r"^http\.(.*\.)?extraheader$")? {
        let name = &entry.key["http.".len()..];
        let url = name.strip_suffix(".extraheader").unwrap_or_default();
        let login = entry.value.trim_start().to_ascii_lowercase();
        if login.starts_with("authorization:") && site.starts_with(url) {
            found.push(entry.file()?.to_owned());
        }
    }
    Ok(found)
}

fn alone(sys: &dyn System, home: &Path, path: &Path, api: &str) -> Result<bool> {
    let found = sources(sys, home, api)?;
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
    alone(sys, home, path, &login.api)?;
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
    let previous = old
        .as_ref()
        .map(|_| crate::client::secret(home, path))
        .transpose()?;
    let fresh = login
        .token
        .as_deref()
        .map(|token| render(&login.api, &login.user, access::token(token)?))
        .transpose()?;
    let current = fresh
        .as_deref()
        .or(previous.as_deref())
        .context("no worker login to keep")?;
    let redirects = (!login.owner.is_empty())
        .then(|| Redirects::landing(&login.api, &login.owner))
        .transpose()?;
    let text = match &redirects {
        Some(redirects) => redirects.render(current)?,
        None => current.to_owned(),
    };
    let git = git(home)?;
    let obsolete = redirects
        .as_ref()
        .map(|redirects| redirects.obsolete(sys, &git, home, path))
        .transpose()?
        .unwrap_or_default();
    if previous.as_deref() != Some(text.as_str()) {
        keep_secret(home, path, &text, true)?;
    }
    if fresh.is_some() {
        report!("{} has the login of {}", path.display(), login.user);
        if let Some(old) = old.filter(|old| *old != login.user) {
            report!("that of {old} is gone from it");
        }
    }
    if !alone(sys, home, path, &login.api)? {
        let name = path.to_str().context("a path is not UTF-8")?;
        let add = ["config", "--global", "--add", "include.path", name];
        ensure!(
            sys.run(&git.clone().args(add))?.ok() && alone(sys, home, path, &login.api)?,
            "Git of the v3 user does not read {name}"
        );
        report!("Git of the v3 user reads it");
    }
    obsolete.remove(sys, &git)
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
    let token = alone(sys, &host.home, &worker.file, &worker.api).and_then(|reads| {
        ensure!(reads, "Git does not read {}", worker.file.display());
        token(&host.home, &worker.file, &worker.api, &worker.user)
    });
    let mut rows = match token {
        Ok(token) => {
            let limits = Limits::of_doctor(s.limits.command_seconds);
            rights(sys, worker, &token, limits)
        }
        Err(e) => vec![Check::fail(LOGIN, format!("{e:#}"), again)],
    };
    let redirects = crate::doctor::adaptor(host).and_then(|cfg| {
        let owner = cfg
            .get("owner")
            .and_then(|v| v.as_str())
            .filter(|owner| !owner.is_empty())
            .context("staged forge settings have no owner")?;
        Ok((Redirects::landing(&worker.api, owner)?, git(&host.home)?))
    });
    match redirects {
        Ok((redirects, git)) => rows.extend(redirects.check(sys, &git, &s.host, again)),
        Err(e) => rows.push(routing_failure(&s.host, &format!("{e:#}"), again)),
    }
    rows
}

/// What the workers' user may do, as the forge answers its own token.
fn rights(sys: &dyn System, worker: &Worker, token: &str, limits: Limits) -> Vec<Check> {
    let user = &worker.user;
    let unknown = |name: String, e: anyhow::Error| {
        Check::warn(
            name,
            format!("the rights of {user} are not known: {e:#}"),
            "check the forge, then run doctor again",
        )
    };
    let api = Api::of(sys, &worker.api, token, limits);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::{Input, Output};
    use hgl_ai_kit::{Level, testing::hub_process::OwnedDir};
    use std::cell::{Cell, RefCell};

    const API: &str = "https://f/forge/api/v1";

    /// Git's own settings, played: files with a login, each under its URL.
    #[derive(Default)]
    struct Git {
        logins: RefCell<Vec<(PathBuf, &'static str)>>,
        deaf: Cell<bool>,
        external: Option<PathBuf>,
    }
    impl System for Git {
        fn run(&self, cmd: &Cmd) -> std::io::Result<Output> {
            let line = cmd.line();
            assert!(!line.contains("tok"), "a secret on a command line");
            assert!(line.starts_with("git config "));
            assert!(cmd.env.iter().any(|(key, _)| key == "HOME"));
            if line.ends_with(r"^url\..*\.insteadof$") {
                return Ok(match &self.external {
                    Some(path) => Output::success(format!(
                        "file:{}\0url.https://old.invalid/pin.git.insteadof\nhttps://github.com/hhenson/hgl_core.git\0",
                        path.display()
                    )),
                    None => Output::failure(1, ""),
                });
            }
            if let Some(path) = line.split(" --add include.path ").nth(1) {
                if !self.deaf.get() {
                    let site = "http.https://f/forge/.extraheader";
                    self.logins.borrow_mut().push((path.into(), site));
                }
                return Ok(Output::success(""));
            }
            let logins = self.logins.borrow();
            if logins.is_empty() {
                return Ok(Output::failure(1, ""));
            }
            let all = logins.iter().map(|(path, key)| {
                format!("file:{}\0{key}\nAuthorization: Basic x\0", path.display())
            });
            Ok(Output::success(all.collect::<String>()))
        }
    }

    fn login(user: &str, token: Option<&str>) -> Login {
        Login {
            api: API.into(),
            owner: "mirror".into(),
            user: user.into(),
            token: token.map(str::to_owned),
        }
    }

    #[test]
    fn external_redirect_conflict_leaves_both_account_files_alone() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = OwnedDir::new("worker-conflict")?;
        let root = dir.path().canonicalize()?;
        let external = root.join("system.gitconfig");
        // The rule that the played Git reports from it.
        let rule = "[url \"https://old.invalid/pin.git\"]\n\tinsteadOf = https://github.com/hhenson/hgl_core.git\n";
        std::fs::write(&external, rule)?;
        let home = root.join("account");
        std::fs::create_dir(&home)?;
        let mode = |mode| std::fs::set_permissions(&home, PermissionsExt::from_mode(mode));
        // Whatever the umask of this run left.
        mode(0o700)?;
        let path = home.join("worker.git");
        let old = render(API, "v3-worker", "tok1")?;
        keep_secret(&home, &path, &old, false)?;
        let system = Git {
            external: Some(external.clone()),
            ..Git::default()
        };
        let redirects = Redirects::landing(API, "mirror")?;

        // A new directory has 0775 under the umask 0002 and 0755 under 0022. The first is
        // refused before the conflict is looked for, so it would hide it.
        for (made, why) in [
            (0o775, "unsafe directory"),
            (0o755, "system.gitconfig"),
            (0o700, "system.gitconfig"),
        ] {
            mode(made)?;
            let err = keep(&system, &home, &path, &login("v3-worker", Some("tok2"))).unwrap_err();
            assert!(err.to_string().contains(why), "{made:o}: {err:#}");
            assert_eq!(std::fs::read_to_string(&path)?, old);
            assert_eq!(std::fs::read_to_string(&external)?, rule);

            let err = keep_staged_redirects(&system, &git(&home)?, &home, &redirects).unwrap_err();
            assert!(err.to_string().contains("system.gitconfig"), "{err:#}");
            assert_eq!(std::fs::read_to_string(&path)?, old);
            assert_eq!(std::fs::read_to_string(&external)?, rule);
            assert!(!home.join(".config").exists());
            assert!(system.logins.borrow().is_empty());
        }
        Ok(())
    }

    #[test]
    fn git_gets_one_login_and_the_earlier_one_gives_way() {
        let dir = OwnedDir::new("worker").unwrap();
        let home = dir.path().canonicalize().unwrap();
        std::fs::set_permissions(&home, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        let path = home.join(".config/v3/worker.git");
        let git = Git::default();
        let holds = || super::holds(&git, &home, &path, &login("v3-worker", None));
        let keep = |user: &str, token| super::keep(&git, &home, &path, &login(user, token));
        assert_eq!(holds().unwrap(), None);
        keep("hgl-bot", Some("tok1")).unwrap();
        assert_eq!(holds().unwrap().as_deref(), Some("hgl-bot"));
        assert!(token(&home, &path, API, "v3-worker").is_err());

        keep("v3-worker", Some("tok2")).unwrap();
        assert_eq!(holds().unwrap().as_deref(), Some("v3-worker"));
        assert_eq!(token(&home, &path, API, "v3-worker").unwrap(), "tok2");
        assert_eq!(git.logins.borrow().len(), 1);
        let text = || std::fs::read_to_string(&path).unwrap();
        let kept = text();
        assert!(kept.contains("[http \"https://f/forge/\"]\n") && !kept.contains("tok2"));

        for (source, target) in [
            (
                "https://github.com/hhenson/hgl_spec.git",
                "https://f/forge/mirror/hgl_spec.git",
            ),
            (
                "https://github.com/hhenson/hgl_core.git",
                "https://f/forge/mirror/hgl_core.git",
            ),
        ] {
            let row = format!("[url \"{target}\"]\n\tinsteadOf = {source}\n");
            assert_eq!(kept.matches(&row).count(), 1);
        }

        // Upgrade a login from before redirects, with its existing token.
        std::fs::write(&path, render(API, "v3-worker", "tok2").unwrap()).unwrap();
        keep("v3-worker", None).unwrap();
        assert_eq!(text(), kept);
        assert_eq!(token(&home, &path, API, "v3-worker").unwrap(), "tok2");

        // Again, and when only the include is missing.
        keep("v3-worker", None).unwrap();
        assert_eq!(text(), kept);
        git.logins.take();
        git.deaf.set(true);
        let why = keep("v3-worker", None).unwrap_err().to_string();
        assert!(why.contains("does not read"), "{why}");
        git.deaf.set(false);
        keep("v3-worker", None).unwrap();
        assert_eq!((git.logins.borrow().len(), text()), (1, kept.clone()));

        // A second login for the forge is refused before anything changes, one
        // for another site is not.
        let other = |key| git.logins.borrow_mut().push((home.join(".gitconfig"), key));
        other("http.https://g/.extraheader");
        keep("v3-worker", None).unwrap();
        for key in ["http.extraheader", "http.https://f/.extraheader"] {
            other(key);
            let why = keep("v3-worker", Some("tok3")).unwrap_err().to_string();
            assert!(why.contains("another login") && text() == kept, "{why}");
            git.logins.borrow_mut().pop();
        }
        // A file of another kind is not replaced.
        for other in [
            "[user]\n\tname = x\n",
            "",
            &kept.replace("https://f/", "https://g/"),
        ] {
            std::fs::write(&path, other).unwrap();
            let why = format!("{:#}", keep("v3-worker", Some("tok3")).unwrap_err());
            assert!(why.contains("is not replaced") && text() == other, "{why}");
        }
    }

    /// The forge, as the workers' user sees it. `open` has a main that it may move.
    struct Forge(u16, &'static [(&'static str, bool, bool)]);
    impl System for Forge {
        fn run(&self, cmd: &Cmd) -> std::io::Result<Output> {
            assert!(!cmd.line().contains("tok9"), "a secret on a command line");
            let Input::Secret(text) = &cmd.input else {
                panic!("no request")
            };
            let text = std::str::from_utf8(text).unwrap();
            assert!(text.contains("token tok9") && text.contains("request = \"GET\""));
            let path = text.split(API).nth(1).unwrap().split('"').next().unwrap();
            let body = if let Some(page) = path.strip_prefix("/repos/search?limit=50&page=") {
                let page = page.parse::<usize>().unwrap() - 1;
                let rows = self.1.chunks(2).nth(page).unwrap_or_default().iter();
                let rows = rows.map(|(name, push, admin)| {
                    serde_json::json!({"full_name": name, "permissions": {"push": push, "admin": admin}})
                });
                serde_json::json!({"data": rows.collect::<Vec<_>>()})
            } else {
                let repo = path.strip_prefix("/repos/o/").unwrap();
                let repo = repo.strip_suffix("/branches/trunk").unwrap();
                serde_json::json!({
                    "protected": repo != "bare",
                    "user_can_push": repo == "open",
                    "user_can_merge": repo == "merge",
                })
            };
            Ok(Output::success(format!("{body}\n{}", self.0)))
        }
    }

    #[test]
    fn doctor_names_every_right_that_is_missing_or_too_much() {
        let worker = |writes: &[&str], reads: &[&str]| Worker {
            user: "v3-worker".into(),
            file: "/h/worker.git".into(),
            api: API.into(),
            main: "trunk".into(),
            writes: writes.iter().map(|r| r.to_string()).collect(),
            reads: reads.iter().map(|r| r.to_string()).collect(),
        };
        let rows = |forge: Forge, worker: Worker| -> Vec<(String, Level)> {
            let rows = rights(&forge, &worker, "tok9", Default::default());
            rows.into_iter().map(|c| (c.name, c.level)).collect()
        };
        let row = |name: &str, level| (name.to_owned(), level);
        let (ok, fail) = (Level::Ok, Level::Fail);
        let good: &[_] = &[("o/One", true, false), ("p/core", false, false)];
        assert_eq!(
            rows(Forge(200, good), worker(&["o/one"], &["p/core"])),
            [
                row("worker login", ok),
                row("worker o/one", ok),
                row("worker p/core", ok),
                row("worker elsewhere", ok),
            ]
        );
        let bad: &[_] = &[
            ("o/read", false, false),
            ("o/admin", true, true),
            ("o/open", true, false),
            ("o/merge", true, false),
            ("o/bare", true, false),
            ("p/core", true, false),
            ("o/other", false, false),
        ];
        let writes = ["o/read", "o/admin", "o/open", "o/merge", "o/bare", "o/none"];
        let found = rows(Forge(200, bad), worker(&writes, &["p/core", "p/none"]));
        assert_eq!(found.len(), 1 + 6 + 2 + 1);
        assert_eq!(found[0], row("worker login", ok));
        assert!(
            found[1..].iter().all(|(_, level)| *level == fail),
            "{found:?}"
        );
        let lost = rows(Forge(401, good), worker(&["o/one"], &[]));
        assert_eq!(lost, [row("worker login", fail)]);
        let down = rows(Forge(500, good), worker(&["o/one"], &[]));
        assert_eq!(down, [row("worker login", Level::Warn)]);
    }
}

crate::integration_items!("src_worker.rs");
