//! What v3 needs on the forge itself (#3266): the lander's and the adaptor's
//! own users with their tokens, a webhook, and the lander's right to push
//! main. It runs as the forge's user, which owns the forge's admin command.
//! Secrets go through pipes alone: never a command line, a message or a log.
use crate::sys::{Cmd, System};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// Marks the users that this command made. It never takes over another one.
const MAIL: &str = "v3.invalid";

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Step {
    /// Make this run's administrator token.
    Open,
    /// Look only.
    Check,
    /// Wait until the forge answers, then see that it still takes the pushes
    /// of those who may push main.
    Pushes,
    /// The users and what they may do in each repository, not yet with main.
    Users,
    /// The webhook that feeds the adaptor.
    Hook,
    /// Let the lander push main. Only once the receiver guards it.
    Allow,
    /// Take the lander's right to write away again.
    Undo,
    /// Remove this run's token file and say what is left of the token.
    Close,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub step: Step,
    /// The forge's program, settings file and working directory.
    pub forge: PathBuf,
    pub config: PathBuf,
    pub work: PathBuf,
    /// Where this run keeps its administrator token: a file that only the
    /// forge's user can read. A run that was killed leaves it for the next.
    pub admin_token: PathBuf,
    /// The name of that token on the forge.
    pub label: String,
    /// Seconds that the forge has to answer after a restart.
    pub wait: u64,
    pub api: String,
    pub main: String,
    pub lander: User,
    pub adaptor: User,
    pub hook: Hook,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct User {
    pub name: String,
    /// `owner/name` of each repository that this user can see.
    pub repositories: Vec<String>,
    pub scopes: String,
    /// Its token file is there already.
    pub has_token: bool,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hook {
    pub url: String,
    pub events: Vec<String>,
    pub secret: Option<String>,
}

/// A line of curl's own configuration, which it reads from its standard input.
fn line(key: &str, value: &str) -> Result<String> {
    ensure!(
        !value.contains(|c: char| c.is_control()),
        "a control character in a request"
    );
    let value = value.replace('\\', "\\\\").replace('"', "\\\"");
    Ok(format!("{key} = \"{value}\"\n"))
}

pub fn token(text: &str) -> Result<&str> {
    let t = text.trim();
    ensure!(
        !t.is_empty() && t.len() <= 256 && t.bytes().all(|b| b.is_ascii_alphanumeric()),
        "the forge gave no token"
    );
    Ok(t)
}

/// What the forge's administrator token may do: read users, and change a
/// repository's collaborators, protection and webhooks.
const ADMIN_SCOPES: &str = "read:user,write:repository";

/// The token file: the administrator, the token's name, the token.
struct Admin {
    name: String,
    label: String,
    token: String,
}

struct Api<'a> {
    sys: &'a dyn System,
    base: &'a str,
    admin: Admin,
}

/// Forgejo has no command that removes a token, and takes no token as the
/// login for that.
fn left(name: &str, label: &str) -> String {
    format!(
        "NOT REMOVED: the forge has no command that removes a token. Token {label} of its \
         administrator {name} is still valid. No copy of it is kept. Remove it on the forge as \
         {name}, under Settings, Applications"
    )
}

impl Api<'_> {
    fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<(u16, Value)> {
        let mut text = line("url", &format!("{}{path}", self.base.trim_end_matches('/')))?;
        text += &line("request", method)?;
        text += &line(
            "header",
            &format!("Authorization: token {}", self.admin.token),
        )?;
        text += &line("header", "Accept: application/json")?;
        if let Some(body) = body {
            text += &line("header", "Content-Type: application/json")?;
            text += &line("data-raw", &body.to_string())?;
        }
        let cmd = Cmd::new("curl")
            .args(["-q", "-sS", "--noproxy", "*", "--max-time", "30"])
            .args(["--write-out", "\\n%{http_code}", "--config", "-"])
            .bounded_output(4 << 20)
            .secret(text);
        let out = self.sys.run(&cmd)?;
        ensure!(out.ok(), "cannot reach the forge at {}", self.base);
        let (body, status) = out.stdout.rsplit_once('\n').context("no forge answer")?;
        let value = serde_json::from_str(body).unwrap_or(Value::Null);
        Ok((status.trim().parse()?, value))
    }

    /// The answer, or `None` where the forge has no such thing.
    fn get(&self, path: &str) -> Result<Option<Value>> {
        match self.call("GET", path, None)? {
            (200, value) => Ok(Some(value)),
            (404, _) => Ok(None),
            (status, _) => bail!("the forge answered {status} to GET {path}"),
        }
    }

    fn send(&self, method: &str, path: &str, body: &Value) -> Result<()> {
        let (status, _) = self.call(method, path, Some(body))?;
        ensure!(
            (200..300).contains(&status),
            "the forge answered {status} to {method} {path}"
        );
        Ok(())
    }
}

fn names(rule: &Value) -> Vec<String> {
    let all = rule["push_whitelist_usernames"].as_array();
    let all = all.into_iter().flatten().filter_map(Value::as_str);
    all.map(str::to_owned).collect()
}

fn same(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

fn sys_ok(sys: &dyn System, cmd: &Cmd) -> Result<bool> {
    Ok(sys.run(cmd)?.ok())
}

impl Request {
    fn admin(&self, args: &[&str]) -> Result<Cmd> {
        let text = |p: &Path| p.to_str().map(str::to_owned).context("bad path");
        Ok(Cmd::new(text(&self.forge)?)
            .arg("--config")
            .arg(text(&self.config)?)
            .arg("--work-path")
            .arg(text(&self.work)?)
            .args(["admin", "user"])
            .args(args.iter().copied())
            // As its service has it. Without one it does not run.
            .env("HOME", text(&self.work)?)
            .bounded_output(1 << 16))
    }

    fn token_file(&self) -> Result<Option<Admin>> {
        use std::io::ErrorKind::NotFound;
        if matches!(self.admin_token.symlink_metadata(), Err(e) if e.kind() == NotFound) {
            return Ok(None);
        }
        let dir = std::fs::File::open(self.admin_token.parent().context("bad path")?)?;
        let name = self.admin_token.file_name().and_then(|n| n.to_str());
        let bytes = crate::files::read_at(&dir, name.context("bad path")?, 4096)
            .with_context(|| format!("{} is not this command's", self.admin_token.display()))?;
        let mut lines = std::str::from_utf8(&bytes)?.lines().map(str::to_owned);
        let mut next = || lines.next().unwrap_or_default();
        Ok(Some(Admin {
            name: next(),
            label: next(),
            token: next(),
        }))
    }

    /// The first active administrator that the forge lists.
    fn administrator(&self, sys: &dyn System) -> Result<String> {
        let out = sys.run(&self.admin(&["list", "--admin"])?)?;
        ensure!(out.ok(), "the forge does not list its administrators");
        let mut lines = out.stdout.lines();
        let head: Vec<_> = lines
            .next()
            .unwrap_or_default()
            .split_whitespace()
            .collect();
        ensure!(
            head[..] == ["ID", "Username", "Email", "IsActive"],
            "the forge lists its administrators in an unknown form"
        );
        lines
            .map(|l| l.split_whitespace().collect::<Vec<_>>())
            .find(|w| w.len() == 4 && w[3] == "true")
            .map(|w| w[1].to_owned())
            .context("the forge has no active administrator")
    }

    /// Make the token, and say first in the file whose it is.
    fn open(&self, sys: &dyn System) -> Result<()> {
        use std::{io::Write, os::unix::fs::OpenOptionsExt};
        if self.token_file()?.is_some() {
            report!("an earlier run was stopped before its end");
            self.close()?;
        }
        let name = self.administrator(sys)?;
        let mut file = std::fs::File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&self.admin_token)
            .with_context(|| format!("cannot make {}", self.admin_token.display()))?;
        writeln!(file, "{name}\n{}", self.label)?;
        file.sync_all()?;
        let token = self.generate(sys, &name, &self.label, ADMIN_SCOPES)?;
        writeln!(file, "{token}")?;
        file.sync_all()?;
        report!(
            "made token {} of the administrator {name} ({ADMIN_SCOPES}) for this run",
            self.label
        );
        Ok(())
    }

    fn close(&self) -> Result<()> {
        // Before the file goes: one that is not ours is never removed.
        let Some(admin) = self.token_file()? else {
            return Ok(());
        };
        std::fs::remove_file(&self.admin_token)?;
        if admin.token.is_empty() {
            report!(
                "The forge may have made token {} of its administrator {}, but gave no answer. \
                 If it is there, remove it on the forge as {1}, under Settings, Applications",
                admin.label,
                admin.name
            );
        } else {
            report!("{}", left(&admin.name, &admin.label));
        }
        Ok(())
    }

    fn api<'a>(&'a self, sys: &'a dyn System) -> Result<Api<'a>> {
        let admin = self
            .token_file()?
            .context("this run has no administrator token")?;
        token(&admin.token)?;
        let api = Api {
            sys,
            base: &self.api,
            admin,
        };
        let me = api.get("/user")?.context("no forge user")?;
        ensure!(
            me["is_admin"] == true,
            "{} is no administrator of the forge",
            api.admin.name
        );
        Ok(api)
    }

    fn base(&self) -> Result<&str> {
        let api = self.api.trim_end_matches('/');
        api.strip_suffix("/api/v1").context("unknown api_base")
    }

    fn answers(&self, sys: &dyn System) -> Result<()> {
        let wait = self.wait.to_string();
        // Without a login, also where the forge asks for one to read.
        let url = format!("{}/api/healthz", self.base()?);
        let cmd = Cmd::new("curl")
            .args(["-q", "-sS", "--fail", "--noproxy", "*"])
            .args(["--retry", &wait, "--retry-delay", "1"])
            .args(["--retry-connrefused", "--retry-max-time", &wait])
            .args(["--max-time", "30", "--output", "/dev/null", "--url", &url])
            .limit(std::time::Duration::from_secs(self.wait + 60));
        ensure!(
            sys.run(&cmd)?.ok(),
            "the forge does not answer at {}",
            self.api
        );
        report!("the forge answers");
        Ok(())
    }

    /// Those who may push main today: each may still write, and the forge
    /// takes a push at all. It pushes nothing.
    fn pushes(&self, api: &Api) -> Result<()> {
        use base64::Engine;
        for repo in &self.lander.repositories {
            let (_, rule) = self.rule(api, repo)?;
            let mut users = names(&rule);
            users.retain(|n| !same(n, &self.lander.name));
            for user in &users {
                let path = format!("/repos/{repo}/collaborators/{user}/permission");
                let may = api.get(&path)?.unwrap_or_default();
                ensure!(
                    ["write", "admin", "owner"]
                        .iter()
                        .any(|p| may["permission"] == *p),
                    "{user} may push {} of {repo}, but may not write there",
                    self.main
                );
            }
            let base = self.base()?;
            let url = format!("{base}/{repo}.git/info/refs?service=git-receive-pack");
            let login = format!("{}:{}", api.admin.name, api.admin.token);
            let login = base64::engine::general_purpose::STANDARD.encode(login);
            let text =
                line("url", &url)? + &line("header", &format!("Authorization: Basic {login}"))?;
            let cmd = Cmd::new("curl")
                .args(["-q", "-sS", "--fail", "--noproxy", "*", "--max-time", "30"])
                .args(["--output", "/dev/null", "--config", "-"])
                .secret(text);
            ensure!(sys_ok(api.sys, &cmd)?, "the forge takes no push to {repo}");
            report!(
                "{repo} takes pushes, {} still may push {}",
                users.join(", "),
                self.main
            );
        }
        Ok(())
    }

    /// True if the user is there. It must be one that this command made.
    fn user(&self, api: &Api, user: &User) -> Result<bool> {
        let name = &user.name;
        let Some(found) = api.get(&format!("/users/{name}"))? else {
            ensure!(
                !user.has_token,
                "a token file for {name} is there, but the forge has no such user"
            );
            return Ok(false);
        };
        ensure!(
            found["email"] == format!("{name}@{MAIL}") && found["is_admin"] != true,
            "the forge user {name} was not made by this command. v3 needs users of its own"
        );
        Ok(true)
    }

    fn rule(&self, api: &Api, repo: &str) -> Result<(String, Value)> {
        let path = format!("/repos/{repo}/branch_protections/{}", self.main);
        let rule = api.get(&path)?.with_context(|| {
            format!(
                "{} of {repo} is not protected on the forge, or {repo} is not there",
                self.main
            )
        })?;
        ensure!(
            rule["enable_push"] == true && rule["enable_push_whitelist"] == true,
            "the protection of {} in {repo} names no users who may push it",
            self.main
        );
        Ok((path, rule))
    }

    fn hooks(&self, api: &Api, repo: &str) -> Result<Option<u64>> {
        let mut found = None;
        for page in 1.. {
            let path = format!("/repos/{repo}/hooks?limit=50&page={page}");
            let all = api.get(&path)?.context("the forge lists no webhooks")?;
            let all = all.as_array().context("the forge lists no webhooks")?;
            for hook in all {
                if hook["config"]["url"] == self.hook.url {
                    ensure!(found.is_none(), "{repo} has two webhooks for v3's adaptor");
                    found = hook["id"].as_u64();
                }
            }
            if all.is_empty() {
                break;
            }
        }
        Ok(found)
    }

    fn permission(&self, api: &Api, repo: &str, user: &str, wanted: &str) -> Result<()> {
        let path = format!("/repos/{repo}/collaborators/{user}");
        let now = api.get(&format!("{path}/permission"))?;
        // The forge may show a public repository's readers without a row.
        let member = api.call("GET", &path, None)?.0 == 204;
        if member && now.is_some_and(|v| v["permission"] == wanted) {
            return Ok(());
        }
        api.send("PUT", &path, &json!({ "permission": wanted }))?;
        report!("{user} may {wanted} in {repo}");
        Ok(())
    }

    /// Who may push main besides the rest that is there. Nobody else changes.
    fn allow(&self, api: &Api, repo: &str, on: bool) -> Result<()> {
        let (path, rule) = self.rule(api, repo)?;
        let (main, lander) = (&self.main, &self.lander.name);
        let old = names(&rule);
        if old.iter().any(|n| same(n, lander)) == on {
            return Ok(());
        }
        let mut new = old.clone();
        new.retain(|n| !same(n, lander));
        if on {
            new.push(lander.clone());
        }
        api.send("PATCH", &path, &json!({ "push_whitelist_usernames": new }))?;
        let (_, rule) = self.rule(api, repo)?;
        let (mut now, mut new) = (names(&rule), new);
        now.sort();
        new.sort();
        ensure!(now == new, "the forge did not store who may push {main}");
        report!(
            "{lander} {} push {main} of {repo}. Before: {}",
            if on { "may now" } else { "may no longer" },
            old.join(", ")
        );
        Ok(())
    }

    fn check(&self, api: &Api) -> Result<()> {
        ensure!(
            !same(&self.lander.name, &self.adaptor.name),
            "the lander and the adaptor need two users"
        );
        for user in [&self.lander, &self.adaptor] {
            let there = self.user(api, user)?;
            report!(
                "forge user {}: {}",
                user.name,
                match (there, user.has_token) {
                    (true, true) => "is there with its token",
                    (true, false) => "is there and gets a token",
                    _ => "will be made with a token",
                }
            );
        }
        for repo in &self.lander.repositories {
            let (_, rule) = self.rule(api, repo)?;
            let users = names(&rule);
            if users.iter().any(|n| same(n, &self.lander.name)) {
                report!(
                    "{} already may push {} of {repo}",
                    self.lander.name,
                    self.main
                );
            } else {
                report!(
                    "{} of {repo}: {} may push it and stay, {} will be added after the hook",
                    self.main,
                    users.join(", "),
                    self.lander.name
                );
            }
        }
        for repo in &self.adaptor.repositories {
            let there = self.hooks(api, repo)?.is_some();
            let state = if there { "is there" } else { "will be made" };
            report!("webhook of {repo} for v3's adaptor: {state}");
        }
        Ok(())
    }

    fn users(&self, sys: &dyn System, api: &Api) -> Result<()> {
        for (user, may) in [(&self.lander, "write"), (&self.adaptor, "read")] {
            let name = &user.name;
            if !self.user(api, user)? {
                // Restricted: it sees no repository that it is not given. Nobody
                // learns the password, which this output holds.
                let out = sys.run(&self.admin(&[
                    "create",
                    "--username",
                    name,
                    "--email",
                    &format!("{name}@{MAIL}"),
                    "--random-password",
                    "--must-change-password=false",
                    "--restricted",
                ])?)?;
                ensure!(out.ok(), "the forge did not make the user {name}");
                report!("made the forge user {name}");
            }
            for repo in &user.repositories {
                self.permission(api, repo, name, may)?;
            }
        }
        Ok(())
    }

    fn hook(&self, api: &Api) -> Result<()> {
        let secret = self.hook.secret.as_ref().context("no webhook secret")?;
        for repo in &self.adaptor.repositories {
            let mut body = json!({
                "active": true,
                "events": self.hook.events,
                "config": {"url": self.hook.url, "content_type": "json", "secret": secret},
            });
            let path = format!("/repos/{repo}/hooks");
            // The forge does not show a hook's secret, so give it again.
            if let Some(id) = self.hooks(api, repo)? {
                api.send("PATCH", &format!("{path}/{id}"), &body)?;
                report!("webhook of {repo} for v3's adaptor is there");
            } else {
                body["type"] = "forgejo".into();
                api.send("POST", &path, &body)?;
                report!("made the webhook of {repo} for v3's adaptor");
            }
        }
        Ok(())
    }

    pub fn run(&self, sys: &dyn System) -> Result<()> {
        match self.step {
            Step::Open => return self.open(sys),
            Step::Close => return self.close(),
            Step::Pushes => self.answers(sys)?,
            _ => (),
        }
        let api = self.api(sys)?;
        match self.step {
            Step::Open | Step::Close => Ok(()),
            Step::Check => {
                self.check(&api)?;
                self.pushes(&api)
            }
            Step::Pushes => self.pushes(&api),
            Step::Users => self.users(sys, &api),
            Step::Hook => self.hook(&api),
            Step::Allow => {
                for repo in &self.lander.repositories {
                    self.allow(&api, repo, true)?;
                }
                Ok(())
            }
            Step::Undo => {
                for repo in &self.lander.repositories {
                    self.allow(&api, repo, false)?;
                    if self.user(&api, &self.lander)? {
                        self.permission(&api, repo, &self.lander.name, "read")?;
                    }
                }
                Ok(())
            }
        }
    }

    /// A new token of `name`, for the caller's pipe alone.
    pub fn issue(&self, sys: &dyn System, name: &str, label: &str) -> Result<String> {
        let user = [&self.lander, &self.adaptor]
            .into_iter()
            .find(|u| u.name == name)
            .context("unknown user")?;
        self.generate(sys, name, label, &user.scopes)
    }

    fn generate(&self, sys: &dyn System, name: &str, label: &str, scopes: &str) -> Result<String> {
        let out = sys.run(&self.admin(&[
            "generate-access-token",
            "--username",
            name,
            "--token-name",
            label,
            "--scopes",
            scopes,
            "--raw",
        ])?)?;
        ensure!(out.ok(), "the forge made no token for {name}");
        Ok(token(&out.stdout)?.to_owned())
    }
}

/// What the forge's settings say on webhooks to this host itself.
pub fn reaches_loopback(allowed: Option<&str>) -> bool {
    allowed.unwrap_or("external").split(',').any(|word| {
        matches!(
            word.trim(),
            "*" | "loopback" | "localhost" | "127.0.0.1" | "127.0.0.0/8" | "::1"
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::{Input, Output};
    use std::{cell::RefCell, collections::BTreeMap};

    /// The forge's API and admin command, played.
    struct Forge {
        users: RefCell<BTreeMap<String, Value>>,
        members: RefCell<BTreeMap<String, String>>,
        rule: RefCell<Value>,
        hooks: RefCell<Vec<Value>>,
        writes: RefCell<Vec<String>>,
        admins: RefCell<&'static str>,
    }

    const ADMINS: &str = "ID   Username Email       IsActive\n\
                          1    gone     g@x.invalid false\n\
                          2    root1    r@x.invalid true\n";

    impl Forge {
        fn answer(&self, method: &str, path: &str, body: Value) -> (u16, Value) {
            if method != "GET" {
                self.writes.borrow_mut().push(format!("{method} {path}"));
            }
            let (path, query) = path.split_once('?').unwrap_or((path, ""));
            let gone = (404, Value::Null);
            if path == "/user" {
                return (200, json!({"is_admin": true}));
            }
            if let Some(name) = path.strip_prefix("/users/") {
                return match self.users.borrow().get(name) {
                    Some(user) => (200, user.clone()),
                    None => gone,
                };
            }
            let rest = path.strip_prefix("/repos/o/one/").unwrap_or_default();
            if let Some(name) = rest.strip_prefix("collaborators/") {
                let mut members = self.members.borrow_mut();
                if let Some(name) = name.strip_suffix("/permission") {
                    let may = members.get(name).map_or("none", String::as_str);
                    return (200, json!({"permission": may}));
                }
                if method == "PUT" {
                    let may = body["permission"].as_str().unwrap();
                    members.insert(name.into(), may.into());
                }
                return (
                    if members.contains_key(name) { 204 } else { 404 },
                    Value::Null,
                );
            }
            let mut rule = self.rule.borrow_mut();
            let mut hooks = self.hooks.borrow_mut();
            match (method, rest) {
                (_, "branch_protections/main") if rule.is_null() => gone,
                ("GET", "branch_protections/main") => (200, rule.clone()),
                ("PATCH", "branch_protections/main") => {
                    for (key, value) in body.as_object().unwrap() {
                        rule[key] = value.clone();
                    }
                    (200, rule.clone())
                }
                ("GET", "hooks") if query.ends_with("page=1") => (200, json!(*hooks)),
                ("GET", "hooks") => (200, json!([])),
                ("POST", "hooks") => {
                    let mut hook = body;
                    hook["id"] = 5.into();
                    hooks.push(hook);
                    (201, Value::Null)
                }
                ("PATCH", "hooks/5") => (200, Value::Null),
                _ => gone,
            }
        }
    }

    impl System for Forge {
        fn run(&self, cmd: &Cmd) -> std::io::Result<Output> {
            let line = cmd.line();
            assert!(!line.contains("admintoken") && !line.contains("hooksecret"));
            if line.ends_with(" http://f/api/healthz") {
                assert!(line.contains(" --retry 7 ") && line.contains(" --retry-connrefused "));
                return Ok(Output::success(""));
            }
            if line.ends_with(" user list --admin") {
                return Ok(Output::success(*self.admins.borrow()));
            }
            if cmd.program != "curl" {
                let word = |key: &str| {
                    let at = cmd.args.iter().position(|a| a == key).unwrap();
                    cmd.args[at + 1].clone()
                };
                if line.contains(" generate-access-token ") {
                    if word("--username") != "root1" {
                        return Ok(Output::success("abc123\n"));
                    }
                    assert_eq!(word("--scopes"), "read:user,write:repository");
                    assert_eq!(word("--token-name"), "label1");
                    return Ok(Output::success("admintoken\n"));
                }
                assert!(line.contains(" --restricted") && !line.contains(" --admin"));
                let user = json!({"email": word("--email"), "is_admin": false});
                self.users.borrow_mut().insert(word("--username"), user);
                return Ok(Output::success("generated random password is 'pw'\n"));
            }
            let Input::Secret(text) = &cmd.input else {
                panic!("no request")
            };
            let text = std::str::from_utf8(text).unwrap();
            if text.contains("git-receive-pack") {
                let url = "http://f/o/one.git/info/refs?service=git-receive-pack";
                assert!(text.contains(url) && text.contains("Basic cm9vdDE6YWRtaW50b2tlbg=="));
                return Ok(Output::success(""));
            }
            assert!(text.contains("Authorization: token admintoken"));
            let get = |key: &str| {
                let line = text.lines().find_map(|l| l.strip_prefix(key));
                line.map(|l| serde_json::from_str::<String>(l.trim_start_matches(" = ")).unwrap())
            };
            let url = get("url").unwrap();
            let body = get("data-raw").map(|b| serde_json::from_str(&b).unwrap());
            let (status, value) = self.answer(
                &get("request").unwrap(),
                url.strip_prefix("http://f/api/v1").unwrap(),
                body.unwrap_or_default(),
            );
            Ok(Output::success(format!("{value}\n{status}")))
        }
    }

    fn setup() -> (hgl_ai_kit::testing::hub_process::OwnedDir, Forge, Request) {
        let dir = hgl_ai_kit::testing::hub_process::OwnedDir::new("access").unwrap();
        let admin_token = dir.path().join("admin.token");
        let forge = Forge {
            users: Default::default(),
            members: RefCell::new([("v2".into(), "write".into())].into()),
            admins: RefCell::new(ADMINS),
            rule: RefCell::new(json!({
                "enable_push": true, "enable_push_whitelist": true,
                "push_whitelist_usernames": ["v2"], "required_approvals": 1,
            })),
            hooks: RefCell::new(vec![json!({"id": 1, "config": {"url": "http://v2/hook"}})]),
            writes: Default::default(),
        };
        let user = |name: &str| User {
            name: name.into(),
            repositories: vec!["o/one".into()],
            scopes: "read:repository".into(),
            has_token: false,
        };
        let request = Request {
            step: Step::Check,
            forge: "/f/bin".into(),
            config: "/f/app.ini".into(),
            work: "/f".into(),
            admin_token,
            label: "label1".into(),
            wait: 7,
            api: "http://f/api/v1/".into(),
            main: "main".into(),
            lander: user("v3-lander"),
            adaptor: user("v3-forge"),
            hook: Hook {
                url: "http://127.0.0.1:9/h".into(),
                events: vec!["issues".into()],
                secret: Some("hooksecret".into()),
            },
        };
        let open = Request {
            step: Step::Open,
            ..request.clone()
        };
        open.run(&forge).unwrap();
        (dir, forge, request)
    }

    #[test]
    fn each_step_changes_only_what_is_missing() {
        let (_dir, forge, mut r) = setup();
        let mut go = |step: Step| {
            r.step = step;
            r.run(&forge).unwrap();
            forge.writes.take()
        };
        assert_eq!(go(Step::Check), Vec::<String>::new());
        assert_eq!(go(Step::Pushes), Vec::<String>::new());
        let members = [
            "PUT /repos/o/one/collaborators/v3-lander",
            "PUT /repos/o/one/collaborators/v3-forge",
        ];
        assert_eq!(go(Step::Users), members);
        assert_eq!(forge.members.borrow()["v3-lander"], "write");
        assert_eq!(forge.members.borrow()["v3-forge"], "read");
        assert_eq!(go(Step::Users), Vec::<String>::new());
        assert_eq!(go(Step::Hook), ["POST /repos/o/one/hooks"]);
        assert_eq!(go(Step::Hook), ["PATCH /repos/o/one/hooks/5"]);
        assert_eq!(forge.hooks.borrow().len(), 2);

        // The others who may push main, and the rest of its rule, stay.
        let rule = "PATCH /repos/o/one/branch_protections/main";
        let may = || forge.rule.borrow()["push_whitelist_usernames"].clone();
        assert_eq!(go(Step::Allow), [rule]);
        assert_eq!(may(), json!(["v2", "v3-lander"]));
        assert_eq!(go(Step::Allow), Vec::<String>::new());
        assert_eq!(go(Step::Undo), [rule, members[0]]);
        assert_eq!(may(), json!(["v2"]));
        assert_eq!(forge.members.borrow()["v3-lander"], "read");
        assert_eq!(go(Step::Undo), Vec::<String>::new());
        assert_eq!(forge.rule.borrow()["required_approvals"], 1);
        assert_eq!(r.issue(&forge, "v3-lander", "t").unwrap(), "abc123");
        assert!(r.issue(&forge, "v2", "t").is_err());
    }

    #[test]
    fn the_administrator_token_is_private_and_its_rest_is_named() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let (_dir, forge, r) = setup();
        let go = |step: Step| {
            crate::MESSAGES.set(Some(vec![]));
            let done = Request { step, ..r.clone() }.run(&forge);
            let said = crate::MESSAGES.take().unwrap().join("\n");
            assert!(!said.contains("admintoken"), "{said}");
            done.map(|()| said).map_err(|e| format!("{e:#}"))
        };
        let file = &r.admin_token;
        let mode = std::fs::metadata(file).unwrap().mode();
        assert_eq!(mode & 0o777, 0o600);
        let text = std::fs::read_to_string(file).unwrap();
        // The first active one that the forge itself names.
        assert_eq!(text, "root1\nlabel1\nadmintoken\n");
        // A run that was killed: the next one says what is left, and goes on.
        let said = go(Step::Open).unwrap();
        assert!(
            said.contains("NOT REMOVED") && said.contains("Token label1"),
            "{said}"
        );
        assert_eq!(std::fs::read_to_string(file).unwrap(), text);
        // Killed while the forge made it.
        std::fs::write(file, "root1\nlabel1\n").unwrap();
        assert!(go(Step::Check).is_err());
        let said = go(Step::Close).unwrap();
        assert!(
            said.contains("may have made token label1") && !file.exists(),
            "{said}"
        );
        assert_eq!(go(Step::Close).unwrap(), "");

        for bad in [
            "",
            "Name\n",
            "ID Username Email IsActive\n1 gone g@x false\n",
        ] {
            forge.admins.replace(bad);
            assert!(go(Step::Open).is_err() && !file.exists(), "{bad:?}");
        }
        // Another file is neither read nor removed.
        std::fs::write(file, "x").unwrap();
        std::fs::set_permissions(file, PermissionsExt::from_mode(0o644)).unwrap();
        for step in [Step::Open, Step::Close, Step::Check] {
            assert!(go(step).unwrap_err().contains("not this command's"));
        }
        assert_eq!(std::fs::read(file).unwrap(), b"x");
    }

    #[test]
    fn what_this_command_did_not_make_is_refused() {
        let (_dir, forge, r) = setup();
        let refused = |r: &Request| {
            let why = format!("{:#}", r.run(&forge).unwrap_err());
            assert_eq!(forge.writes.take(), Vec::<String>::new(), "{why}");
            why
        };
        let mut lost = r.clone();
        lost.lander.has_token = true;
        assert!(refused(&lost).contains("no such user"));
        let v2 = json!({"email": "v3-lander@elsewhere", "is_admin": false});
        forge.users.borrow_mut().insert("v3-lander".into(), v2);
        for step in [Step::Check, Step::Users] {
            let r = Request { step, ..r.clone() };
            assert!(refused(&r).contains("was not made by this command"));
        }
        forge.users.borrow_mut().clear();
        let mut one = r.clone();
        one.adaptor.name = "V3-Lander".into();
        assert!(refused(&one).contains("two users"));
        forge.rule.borrow_mut()["enable_push_whitelist"] = false.into();
        assert!(refused(&r).contains("names no users"));
        forge.rule.replace(Value::Null);
        assert!(refused(&r).contains("not protected"));
        let none = Request {
            admin_token: "/none/admin.token".into(),
            ..r.clone()
        };
        assert!(refused(&none).contains("no administrator token"));
        // One of those who push main today could not: named before any change.
        forge.rule.replace(json!({
            "enable_push": true, "enable_push_whitelist": true,
            "push_whitelist_usernames": ["v2", "other"],
        }));
        for step in [Step::Check, Step::Pushes] {
            let r = Request { step, ..r.clone() };
            assert!(refused(&r).contains("other may push main of o/one, but may not write"));
        }
        assert!(line("url", "a\nb").is_err());
        assert_eq!(line("k", r#"a"b\"#).unwrap(), "k = \"a\\\"b\\\\\"\n");
        assert!(!reaches_loopback(None) && !reaches_loopback(Some("external, 10.0.0.0/8")));
        assert!(reaches_loopback(Some("external, loopback")));
    }
}
