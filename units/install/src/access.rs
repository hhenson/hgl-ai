//! What v3 needs on the forge itself (#3266): the lander's, the adaptor's and the
//! workers' (#3560) own users with their tokens, a webhook, and the lander's right to push
//! main. It runs as the forge's user, which owns the forge's admin command.
//! Secrets go through pipes alone: never a command line, a message or a log.
use crate::{
    forge::rights::PROBES,
    limits::Limits,
    sys::{Cmd, System},
    worker::{May, Visible},
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};

pub mod release;
pub mod window;

/// Marks the users that this command made. It never takes over another one.
const MAIL: &str = "v3.invalid";

/// What a forge user of v3 is for. The domain of its address says so, `ROLE.v3.invalid`, so
/// that no command gives the rights of one role to the user, and so the tokens, of another
/// (hgl-ai#4646). One made before that has the bare domain.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Role {
    Lander,
    Adaptor,
    Worker,
    Release,
}

impl Role {
    const ALL: [Role; 4] = [Role::Lander, Role::Adaptor, Role::Worker, Role::Release];

    fn name(self) -> &'static str {
        match self {
            Role::Lander => "lander",
            Role::Adaptor => "adaptor",
            Role::Worker => "worker",
            Role::Release => "release",
        }
    }

    fn mail(self, user: &str) -> String {
        format!("{user}@{}.{MAIL}", self.name())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Step {
    /// Make this run's temporary administrator.
    Open,
    /// Say where main of each repository is. It says nothing else.
    Mains,
    /// Look only.
    Check,
    /// Wait until the forge answers, then see that it still takes the pushes
    /// of those who may push main.
    Pushes,
    /// The users and what they may do in each repository, not yet with main.
    Users,
    /// Whose activity the adaptor's user cannot see. It changes nothing. It asks the forge
    /// as that user and, for its settings, as each account that may write or has missing
    /// rows, the owner's own included.
    Feed,
    /// The webhook that feeds the adaptor.
    Hook,
    /// Remove the workers' earlier tokens, once Git has their own user's login.
    Retire,
    /// Let the lander push main. Only once the receiver guards it.
    Allow,
    /// Take the lander's right to write away again.
    Undo,
    /// Delete this run's temporary administrator, and its token with it.
    Close,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub step: Step,
    pub door: Door,
    /// Seconds that the forge has to answer after a restart.
    pub wait: u64,
    pub main: String,
    pub lander: User,
    pub adaptor: User,
    /// The v3 workers', whose turns push the task branches.
    pub worker: User,
    /// The forge's own, which alone lists the tokens of every user.
    pub database: PathBuf,
    /// So many of the newest rows of an activity feed are compared.
    pub feed_rows: u32,
    /// Whether this run removes the workers' earlier tokens, which takes a password.
    pub retires: bool,
    pub hook: Hook,
}

/// How a run gets into the forge: its admin command, its API and a temporary administrator.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Door {
    /// The forge's program, settings file and working directory.
    pub forge: PathBuf,
    pub config: PathBuf,
    pub work: PathBuf,
    /// Where this run keeps its administrator's name and token: a file that
    /// only the forge's user can read. A killed run leaves it to the next.
    pub admin_token: PathBuf,
    /// The temporary administrator, a name of this run alone.
    pub administrator: String,
    pub api: String,
    #[serde(default)]
    pub limits: Limits,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct User {
    pub name: String,
    /// `owner/name` of each repository that this user can see.
    pub repositories: Vec<String>,
    /// Those of them where it may write.
    pub writes: Vec<String>,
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

/// Before each account whose activity the adaptor's user cannot see.
pub const WARNING: &str = "WARNING: ";

/// Marks the temporary administrators, the only users that this command deletes.
pub const TEMPORARY: &str = "hgl-v3-tmp-";

/// The first go-live gave the workers a token of v2's user, with this name and a
/// date (#2426). Those are the only tokens that this command removes.
const EARLIER: &str = "hgl-v3-worker-";

/// One of them.
struct Old {
    id: u64,
    user: String,
    name: String,
}

/// The token file: the temporary administrator, then its token. The forge takes
/// another user's token away only for a password, so a run that has some to
/// remove keeps that too.
struct Admin {
    name: String,
    token: String,
    password: String,
}

pub struct Api<'a> {
    sys: &'a dyn System,
    base: &'a str,
    admin: Admin,
    limits: Limits,
}

impl<'a> Api<'a> {
    /// As the user of `token`.
    pub fn of(sys: &'a dyn System, base: &'a str, token: &str, limits: Limits) -> Self {
        let admin = Admin {
            name: String::new(),
            token: token.to_owned(),
            password: String::new(),
        };
        Self {
            sys,
            base,
            admin,
            limits,
        }
    }

    /// Every repository that this user sees and what it may do there, or `None`
    /// if the forge does not take the token.
    pub fn visible(&self) -> Result<Option<Visible>> {
        self.visible_to(None)
    }

    /// The same of `user`, asked by an administrator.
    fn visible_to(&self, user: Option<&str>) -> Result<Option<Visible>> {
        let mut all = Visible::new();
        for page in 1.. {
            let path = format!("/repos/search?limit=50&page={page}");
            let (status, found) = self.call_as(user, "GET", &path, None)?;
            if status == 401 {
                return Ok(None);
            }
            ensure!(status == 200, "the forge answered {status} to GET {path}");
            let found = found["data"]
                .as_array()
                .context("no list of repositories")?;
            for repo in found {
                let name = repo["full_name"].as_str().context("no repository name")?;
                let may = |what: &str| repo["permissions"][what] == true;
                let may = May {
                    push: may("push"),
                    admin: may("admin"),
                };
                all.insert(name.to_lowercase(), may);
            }
            if found.is_empty() {
                break;
            }
        }
        Ok(Some(all))
    }

    /// Whether this user may push `main` of `repo` or merge into it.
    pub fn may_move(&self, repo: &str, main: &str) -> Result<bool> {
        let branch = self.get(&format!("/repos/{repo}/branches/{main}"))?;
        let branch = branch.with_context(|| format!("the forge shows no {main} of {repo}"))?;
        match (&branch["user_can_push"], &branch["user_can_merge"]) {
            (Value::Bool(push), Value::Bool(merge)) => {
                Ok(*push || *merge || branch["protected"] != true)
            }
            _ => bail!("the forge does not say who may push {main} of {repo}"),
        }
    }

    /// True if the user is there. It must be one that this program made for `role`. Where a
    /// run only takes rights away, one that sees too much is no reason to stop.
    fn made(&self, user: &User, role: Role, only_less: bool) -> Result<bool> {
        let name = &user.name;
        let Some(found) = self.get(&format!("/users/{name}"))? else {
            ensure!(
                !user.has_token,
                "a token file for {name} is there, but the forge has no such user"
            );
            return Ok(false);
        };
        let mail = found["email"].as_str().unwrap_or_default();
        let of = Role::ALL.into_iter().find(|of| mail == of.mail(name));
        let earlier = mail == format!("{name}@{MAIL}");
        ensure!(
            (of.is_some() || earlier) && found["is_admin"] != true,
            "the forge user {name} was not made by this command. v3 needs users of its own"
        );
        if let Some(of) = of {
            ensure!(
                of == role,
                "the forge user {name} is v3's {}, so it cannot be its {} too: whoever has a \
                 token of the one would get the rights of the other. Name another user",
                of.name(),
                role.name()
            );
        }
        ensure!(
            only_less || found["restricted"] == true,
            "the forge user {name} is not restricted any more, so it sees more than it is \
             given. Restrict it again on the forge"
        );
        if earlier && role == Role::Release {
            // Nothing on the forge tells it from the workers', whose tokens agents have.
            bail!(
                "the forge user {name} is of an earlier version, and the forge does not say \
                 what it was made for. Name another user. Only if it was made by install \
                 release and no other v3 service has a token of it, set its email address on \
                 the forge to {} instead",
                role.mail(name)
            );
        }
        if earlier && !only_less {
            self.makes_no_tags(name)?;
        }
        Ok(true)
    }

    /// Refuse `name` where a protection lets it make tags: that is the right of the unit
    /// release, whose user an earlier version did not mark.
    fn makes_no_tags(&self, name: &str) -> Result<()> {
        let all = self.visible_to(Some(name))?;
        let all = all.context("the forge does not say what its user may see")?;
        for repo in all.keys() {
            let rules = self.tag_rules(repo).with_context(|| {
                format!("whether {name} is the user of the unit release cannot be told")
            })?;
            for rule in rules {
                ensure!(
                    !rule.users.iter().any(|n| same(n, name)),
                    "the tag protection {:?} of {repo} names {name}, as it does the user of the \
                     unit release. If {name} is that user, name another one here. Else take it \
                     off that protection",
                    rule.pattern
                );
            }
        }
        Ok(())
    }

    /// The protection of `main`, and its path.
    fn rule(&self, repo: &str, main: &str) -> Result<(String, Value)> {
        let path = format!("/repos/{repo}/branch_protections/{main}");
        let rule = self.get(&path)?.with_context(|| {
            format!("{main} of {repo} is not protected on the forge, or {repo} is not there")
        })?;
        ensure!(
            rule["enable_push"] == true && rule["enable_push_whitelist"] == true,
            "the protection of {main} in {repo} names no users who may push it"
        );
        Ok((path, rule))
    }

    /// What `user` may do in `repo`, set only where it differs.
    fn permission(&self, repo: &str, user: &str, wanted: &str) -> Result<()> {
        let path = format!("/repos/{repo}/collaborators/{user}");
        let now = self.get(&format!("{path}/permission"))?;
        // The forge may show a public repository's readers without a row.
        let member = self.call("GET", &path, None)?.0 == 204;
        if member && now.is_some_and(|v| v["permission"] == wanted) {
            return Ok(());
        }
        self.send("PUT", &path, &json!({ "permission": wanted }))?;
        report!("{user} may {wanted} in {repo}");
        Ok(())
    }

    fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<(u16, Value)> {
        self.call_as(None, method, path, body)
    }

    /// With `user`, the administrator asks as this user: the forge answers what
    /// that user may see.
    fn call_as(
        &self,
        user: Option<&str>,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<(u16, Value)> {
        ensure!(
            user.is_none() || method == "GET",
            "as another user this command only reads"
        );
        let mut text = line("url", &format!("{}{path}", self.base.trim_end_matches('/')))?;
        text += &line("request", method)?;
        text += &line(
            "header",
            &format!("Authorization: token {}", self.admin.token),
        )?;
        text += &line("header", "Accept: application/json")?;
        if let Some(user) = user {
            text += &line("header", &format!("Sudo: {user}"))?;
        }
        if let Some(body) = body {
            text += &line("header", "Content-Type: application/json")?;
            text += &line("data-raw", &body.to_string())?;
        }
        self.ask(text)
    }

    /// Take a token of another user away.
    fn revoke(&self, old: &Old) -> Result<()> {
        let path = format!("/users/{}/tokens/{}", old.user, old.id);
        let login = format!("{}:{}", self.admin.name, self.admin.password);
        let text = line("url", &format!("{}{path}", self.base.trim_end_matches('/')))?
            + &line("request", "DELETE")?
            + &line("user", &login)?;
        let (status, _) = self.ask(text)?;
        ensure!(
            status == 204,
            "the forge answered {status} to DELETE {path}"
        );
        Ok(())
    }

    fn ask(&self, text: String) -> Result<(u16, Value)> {
        let cmd = Cmd::new("curl")
            .args(["-q", "-sS", "--noproxy", "*", "--max-time"])
            .arg(self.limits.call_seconds.to_string())
            .args(["--write-out", "\\n%{http_code}", "--config", "-"])
            .bounded_output(self.limits.answer())
            .time_limit(Some(self.limits.call()))
            .secret(text);
        let out = self
            .sys
            .run(&cmd)
            .with_context(|| format!("no answer of the forge at {}", self.base))?;
        // curl's own words for its limit.
        ensure!(
            out.code != Some(28) && !out.timed_out,
            "the forge at {} did not answer within {} s (call_seconds)",
            self.base,
            self.limits.call_seconds
        );
        ensure!(out.ok(), "cannot reach the forge at {}", self.base);
        let (body, status) = out.stdout.rsplit_once('\n').context("no forge answer")?;
        let value = serde_json::from_str(body).unwrap_or(Value::Null);
        Ok((status.trim().parse()?, value))
    }

    /// The answer, or `None` where the forge has no such thing.
    fn get(&self, path: &str) -> Result<Option<Value>> {
        self.get_as(None, path)
    }

    fn get_as(&self, user: Option<&str>, path: &str) -> Result<Option<Value>> {
        match self.call_as(user, "GET", path, None)? {
            (200, value) => Ok(Some(value)),
            (404, _) => Ok(None),
            (status, _) => bail!("the forge answered {status} to GET {path}"),
        }
    }

    pub fn send(&self, method: &str, path: &str, body: &Value) -> Result<()> {
        let (status, _) = self.call(method, path, Some(body))?;
        ensure!(
            (200..300).contains(&status),
            "the forge answered {status} to {method} {path}"
        );
        Ok(())
    }
}

fn names(rule: &Value) -> Vec<String> {
    listed(rule, "push_whitelist_usernames")
}

pub(crate) fn listed(rule: &Value, key: &str) -> Vec<String> {
    let all = rule[key].as_array();
    let all = all.into_iter().flatten().filter_map(Value::as_str);
    all.map(str::to_owned).collect()
}

/// Refuse if one of `users`, who may write in `repo`, may move `main` there. The forge lets
/// everyone who may write merge a pull request, unless the rule names those who may (#3689).
fn kept_out(repo: &str, main: &str, rule: &Value, users: &[&str]) -> Result<()> {
    ensure!(
        rule["enable_merge_whitelist"] == true,
        "the protection of {main} in {repo} has no merge whitelist, so {} could merge \
         there. Switch it on, with those who may merge",
        users[0]
    );
    for (key, teams, list, may) in [
        (
            "merge_whitelist_usernames",
            "merge_whitelist_teams",
            "merge whitelist",
            "merge",
        ),
        (
            "push_whitelist_usernames",
            "push_whitelist_teams",
            "push whitelist",
            "push it",
        ),
    ] {
        // Who is in a team is not asked, and can change later.
        let teams = listed(rule, teams);
        ensure!(
            teams.is_empty(),
            "the {list} of {main} in {repo} names the teams {}. A user of v3 in one could {may}. \
             Name users in place of teams",
            teams.join(", ")
        );
        let listed = listed(rule, key);
        for user in users {
            ensure!(
                !listed.iter().any(|n| same(n, user)),
                "the {list} of {main} in {repo} names {user}, which must not {may}. Take it off"
            );
        }
    }
    Ok(())
}

/// The forge's own address, from that of its API.
pub fn site(api: &str) -> Result<&str> {
    let api = api.trim_end_matches('/');
    api.strip_suffix("/api/v1").context("unknown api_base")
}

pub(crate) fn same(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

fn sys_ok(sys: &dyn System, cmd: &Cmd) -> Result<bool> {
    Ok(sys.run(cmd)?.ok())
}

/// Whether the user of the token `text` may merge into `main` of `repo`, or
/// `None` where nothing protects it. The forge shows the rule itself only to who
/// administers the repository, and this to every reader.
pub fn may_merge(
    sys: &dyn System,
    base: &str,
    text: &str,
    repo: &str,
    main: &str,
    limits: Limits,
) -> Result<Option<bool>> {
    let api = Api::of(sys, base, token(text)?, limits);
    let branch = api
        .get(&format!("/repos/{repo}/branches/{main}"))?
        .with_context(|| format!("the forge shows no {main} of {repo}"))?;
    match (&branch["protected"], &branch["user_can_merge"]) {
        (Value::Bool(false), _) => Ok(None),
        (Value::Bool(true), Value::Bool(may)) => Ok(Some(*may)),
        _ => bail!("the forge does not say who may merge into {main} of {repo}"),
    }
}

impl Door {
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
        use std::{io::ErrorKind::NotFound, os::unix::fs::MetadataExt};
        let m = match self.admin_token.symlink_metadata() {
            Err(e) if e.kind() == NotFound => return Ok(None),
            m => m?,
        };
        // Of a run that ended before it wrote a name, so the forge has no administrator of it.
        let own = m.is_file() && m.uid() == unsafe { libc::geteuid() };
        if own && m.mode() & 0o777 == 0o600 && m.len() == 0 {
            std::fs::remove_file(&self.admin_token)?;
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
            token: next(),
            password: next(),
        }))
    }

    /// Whether the forge has this administrator. It must be a temporary one.
    fn is_there(&self, sys: &dyn System, name: &str) -> Result<bool> {
        let out = sys.run(&self.admin(&["list", "--admin"])?)?;
        ensure!(out.ok(), "the forge does not list its administrators");
        let mut lines = out.stdout.lines().map(|l| l.split_whitespace());
        let head: Vec<_> = lines.next().into_iter().flatten().collect();
        ensure!(
            head[..] == ["ID", "Username", "Email", "IsActive"],
            "the forge lists its administrators in an unknown form"
        );
        for line in lines {
            let words: Vec<_> = line.collect();
            if words.get(1) == Some(&name) {
                ensure!(
                    name.starts_with(TEMPORARY) && words[2] == format!("{name}@{MAIL}"),
                    "the administrator {name} is not this command's"
                );
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// See to it that the administrator of an earlier run is gone, wherever that run kept its
    /// token. The forge deletes the tokens with it, and takes nothing more of what is left.
    pub fn retire(&self, sys: &dyn System, name: &str) -> Result<()> {
        ensure!(
            name.starts_with(TEMPORARY),
            "{name} is no temporary administrator"
        );
        if self.is_there(sys, name)? {
            // The answer counts for nothing. The list does.
            let _ = sys.run(&self.admin(&["delete", "--username", name])?);
            ensure!(
                !self.is_there(sys, name)?,
                "the forge did not delete the administrator {name}"
            );
        }
        Ok(())
    }

    /// The name goes to the file before the forge makes the user, so that a
    /// run that is killed here leaves no unknown administrator.
    /// `keep_password` for what the forge takes a password alone.
    pub fn open(&self, sys: &dyn System, keep_password: bool) -> Result<()> {
        use std::{io::Write, os::unix::fs::OpenOptionsExt};
        if self.token_file()?.is_some() {
            report!("an earlier run was stopped before its end");
            self.close(sys)?;
        }
        let name = &self.administrator;
        ensure!(
            name.starts_with(TEMPORARY) && !self.is_there(sys, name)?,
            "{name} is no new name for a temporary administrator"
        );
        let mut file = std::fs::File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&self.admin_token)
            .with_context(|| format!("cannot make {}", self.admin_token.display()))?;
        writeln!(file, "{name}")?;
        file.sync_all()?;
        // This output holds the password.
        let out = sys.run(&self.admin(&[
            "create",
            "--admin",
            "--username",
            name,
            "--email",
            &format!("{name}@{MAIL}"),
            "--random-password",
            "--must-change-password=false",
        ])?)?;
        ensure!(out.ok(), "the forge did not make the administrator {name}");
        let token = self.generate(sys, name, "run", ADMIN_SCOPES)?;
        writeln!(file, "{token}")?;
        if keep_password {
            let mut lines = out.stdout.lines();
            let password = lines
                .find_map(|l| l.strip_prefix("generated random password is '"))
                .and_then(|l| l.strip_suffix('\''))
                .context("the forge gave its administrator no password")?;
            writeln!(file, "{password}")?;
        }
        file.sync_all()?;
        report!("made the temporary administrator {name} for this run ({ADMIN_SCOPES})");
        Ok(())
    }

    /// Make a user. Restricted: it sees no repository that it is not given. Nobody
    /// learns the password, which this output holds.
    fn make(&self, sys: &dyn System, name: &str, role: Role) -> Result<()> {
        let out = sys.run(&self.admin(&[
            "create",
            "--username",
            name,
            "--email",
            &role.mail(name),
            "--random-password",
            "--must-change-password=false",
            "--restricted",
        ])?)?;
        ensure!(out.ok(), "the forge did not make the user {name}");
        report!("made the forge user {name}");
        Ok(())
    }

    /// The forge deletes a user's tokens with the user.
    pub fn close(&self, sys: &dyn System) -> Result<()> {
        // One that is not ours is never read, deleted or removed.
        let Some(admin) = self.token_file()? else {
            return Ok(());
        };
        let name = &admin.name;
        ensure!(
            name.starts_with(TEMPORARY),
            "{} is not this command's",
            self.admin_token.display()
        );
        if self.is_there(sys, name)? {
            // The answer counts for nothing. The list and the token do.
            let _ = sys.run(&self.admin(&["delete", "--username", name])?);
            ensure!(
                !self.is_there(sys, name)?,
                "the forge did not delete the administrator {name}"
            );
        }
        // With no answer the forge is down, and it has no such user any more.
        if !admin.token.is_empty() {
            let api = Api {
                sys,
                base: &self.api,
                admin,
                limits: self.limits,
            };
            if let Ok((status, _)) = api.call("GET", "/user", None) {
                ensure!(
                    status == 401 || status >= 500,
                    "the token of the deleted administrator {} still works",
                    api.admin.name
                );
            }
        }
        std::fs::remove_file(&self.admin_token)?;
        report!("The temporary administrator and its token are gone from the forge.");
        Ok(())
    }

    pub fn api<'a>(&'a self, sys: &'a dyn System) -> Result<Api<'a>> {
        let admin = self
            .token_file()?
            .context("this run has no administrator")?;
        token(&admin.token)?;
        let api = Api {
            sys,
            base: &self.api,
            admin,
            limits: self.limits,
        };
        let me = api.get("/user")?.context("no forge user")?;
        ensure!(
            me["is_admin"] == true,
            "{} is no administrator of the forge",
            api.admin.name
        );
        Ok(api)
    }

    /// The scopes that the stored token `text` of `user` lacks. Only the forge
    /// knows them. It is asked once the user has its rights in the repositories,
    /// so that a refusal is the token's. A request for a write has an empty
    /// body, which no route takes, so nothing changes.
    pub fn lacks<'a>(&self, sys: &dyn System, user: &'a User, text: &str) -> Result<Vec<&'a str>> {
        let again = "Remove the file, then run the same command again";
        let token = token(text)
            .map_err(|_| anyhow!("the file of {} holds no token. {again}", user.name))?;
        let api = Api::of(sys, &self.api, token, self.limits);
        let scopes: Vec<_> = user.scopes.split(',').collect();
        let (own, found) = api.call("GET", "/user", None)?;
        match own {
            // The forge knows this token no longer.
            401 => return Ok(scopes),
            200 => ensure!(
                found["login"].as_str().is_some_and(|n| same(n, &user.name)),
                "the file of {} holds another user's token. {again}",
                user.name
            ),
            403 => (),
            status => bail!("the forge answered {status} to GET /user"),
        }
        let mut lacks = Vec::new();
        for scope in scopes {
            let status = if scope == "read:user" {
                own
            } else {
                let probe = PROBES.iter().find(|p| p.scope == scope);
                let probe = probe.with_context(|| format!("no request shows {scope}"))?;
                let all = if probe.is_write() {
                    &user.writes
                } else {
                    &user.repositories
                };
                let repo = all.first().and_then(|r| r.split_once('/'));
                let (owner, repo) = repo.context("no repository to ask about")?;
                let body = probe.is_write().then(|| json!({}));
                let path = probe.path_for(owner, repo);
                let (status, _) = api.call(probe.method, &path, body.as_ref())?;
                ensure!(
                    status == 403 || probe.allowed.contains(&status),
                    "the forge answered {status} to {}",
                    probe.line()
                );
                status
            };
            if status == 403 {
                lacks.push(scope);
            }
        }
        // A token that may not read users still shows its owner's own right, and to nobody
        // but an administrator that of another.
        if own == 403
            && lacks.is_empty()
            && let Some(repo) = user.repositories.first()
        {
            let path = format!("/repos/{repo}/collaborators/{}/permission", user.name);
            let (status, _) = api.call("GET", &path, None)?;
            ensure!(
                status == 200,
                "the file of {} holds another user's token. {again}",
                user.name
            );
        }
        Ok(lacks)
    }

    pub fn generate(
        &self,
        sys: &dyn System,
        name: &str,
        label: &str,
        scopes: &str,
    ) -> Result<String> {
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

impl Request {
    fn all_users(&self) -> [&User; 3] {
        [&self.lander, &self.adaptor, &self.worker]
    }

    fn all_roles(&self) -> [(&User, Role); 3] {
        [
            (&self.lander, Role::Lander),
            (&self.adaptor, Role::Adaptor),
            (&self.worker, Role::Worker),
        ]
    }

    fn sql(&self, sys: &dyn System, query: &str) -> Result<Vec<Vec<String>>> {
        crate::receiver::sql(sys, &self.database, query, self.door.limits.answer())
    }

    /// The workers' tokens of another user than their own.
    fn earlier(&self, sys: &dyn System) -> Result<Vec<Old>> {
        let query = format!(
            "select t.id, u.name, t.name from access_token t join user u on u.id = t.uid \
             where t.name glob '{EARLIER}*' and u.lower_name <> '{}' order by t.id",
            self.worker.name.to_lowercase()
        );
        let rows = self.sql(sys, &query)?;
        rows.into_iter()
            .map(|row| match &row[..] {
                [id, user, name] => Ok(Old {
                    id: id.parse()?,
                    user: user.clone(),
                    name: name.clone(),
                }),
                _ => bail!("the forge lists its tokens in an unknown form"),
            })
            .collect()
    }

    fn retire(&self, api: &Api) -> Result<()> {
        for old in self.earlier(api.sys)? {
            ensure!(
                !api.admin.password.is_empty(),
                "the token {} of {} came during this run",
                old.name,
                old.user
            );
            api.revoke(&old)?;
            report!(
                "removed the token {} of {} from the forge. The workers push as {}",
                old.name,
                old.user,
                self.worker.name
            );
        }
        ensure!(
            self.earlier(api.sys)?.is_empty(),
            "the forge still has an earlier token of the workers"
        );
        self.forget_password(&api.admin)?;
        self.unused(api.sys)
    }

    /// Nothing needs the administrator's password any more.
    fn forget_password(&self, admin: &Admin) -> Result<()> {
        if admin.password.is_empty() {
            return Ok(());
        }
        use std::io::Write;
        // In place, so that no moment has no file: the name comes first, and stays.
        let mut file = std::fs::File::options()
            .write(true)
            .open(&self.door.admin_token)?;
        let kept = format!("{}\n{}\n", admin.name, admin.token);
        file.write_all(kept.as_bytes())?;
        file.set_len(kept.len() as u64)?;
        Ok(file.sync_all()?)
    }

    /// The forge takes every token of the workers' user, and its login uses one. Which one,
    /// this step cannot tell, so it removes none.
    fn unused(&self, sys: &dyn System) -> Result<()> {
        let query = format!(
            "select t.name from access_token t join user u on u.id = t.uid \
             where u.lower_name = '{}' order by t.id",
            self.worker.name.to_lowercase()
        );
        let rows = self.sql(sys, &query)?;
        let names: Vec<_> = rows.into_iter().flatten().collect();
        if names.len() > 1 {
            report!(
                "{WARNING}the forge takes {} tokens of {} ({}), and its login uses one. To have one \
                 alone, remove them all there and run this command again",
                names.len(),
                self.worker.name,
                names.join(", ")
            );
        }
        Ok(())
    }

    /// One line for each repository, for a comparison.
    fn mains(&self, api: &Api) -> Result<()> {
        for repo in &self.adaptor.repositories {
            let path = format!("/repos/{repo}/branches/{}", self.main);
            let branch = api.get(&path)?.unwrap_or_default();
            let at = branch["commit"]["id"].as_str().unwrap_or("absent");
            report!("{} of {repo} is at {at}", self.main);
        }
        Ok(())
    }

    fn answers(&self, sys: &dyn System) -> Result<()> {
        let (wait, limits) = (self.wait.to_string(), self.door.limits);
        let [between, call] = [limits.retry_seconds, limits.call_seconds].map(|n| n.to_string());
        // Without a login, also where the forge asks for one to read.
        let url = format!("{}/api/healthz", site(&self.door.api)?);
        let cmd = Cmd::new("curl")
            .args(["-q", "-sS", "--fail", "--noproxy", "*"])
            .args(["--retry", &wait, "--retry-delay", &between])
            .args(["--retry-connrefused", "--retry-max-time", &wait])
            .args(["--max-time", &call, "--output", "/dev/null", "--url", &url])
            // The last try may start at the end of the wait.
            .time_limit(Some(Duration::from_secs(self.wait) + limits.call()));
        ensure!(
            sys.run(&cmd)?.ok(),
            "the forge does not answer at {}",
            self.door.api
        );
        report!("the forge answers");
        Ok(())
    }

    /// Those who may push main today: each may still write, and the forge
    /// takes a push at all. It pushes nothing.
    fn pushes(&self, api: &Api) -> Result<()> {
        use base64::Engine;
        for repo in &self.lander.repositories {
            let (_, rule) = api.rule(repo, &self.main)?;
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
            let base = site(&self.door.api)?;
            let url = format!("{base}/{repo}.git/info/refs?service=git-receive-pack");
            let login = format!("{}:{}", api.admin.name, api.admin.token);
            let login = base64::engine::general_purpose::STANDARD.encode(login);
            let text =
                line("url", &url)? + &line("header", &format!("Authorization: Basic {login}"))?;
            let cmd = Cmd::new("curl")
                .args(["-q", "-sS", "--fail", "--noproxy", "*", "--max-time"])
                .arg(self.door.limits.call_seconds.to_string())
                .args(["--output", "/dev/null", "--config", "-"])
                .time_limit(Some(self.door.limits.call()))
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

    /// The adaptor's user and the workers' may write, and neither may move main.
    fn merges(&self, repo: &str, rule: &Value) -> Result<()> {
        let users = [&self.adaptor.name, &self.worker.name].map(String::as_str);
        kept_out(repo, &self.main, rule, &users)
    }

    /// Who may write may approve too, unless the rule names those who may.
    fn approvals(&self, repo: &str, rule: &Value) {
        if rule["required_approvals"].as_u64().unwrap_or_default() == 0 {
            return;
        }
        let named = listed(rule, "approvals_whitelist_username");
        let open = rule["enable_approvals_whitelist"] != true;
        let all = [&self.adaptor.name, &self.worker.name];
        let may: Vec<_> = all
            .into_iter()
            .filter(|user| open || named.iter().any(|n| same(n, user)))
            .map(String::as_str)
            .collect();
        if !may.is_empty() {
            report!(
                "{WARNING}an approval by {} would count for {} of {repo}. Name those who may \
                 approve in its protection, without them",
                may.join(" or "),
                self.main
            );
        }
    }

    /// The webhooks for v3's adaptor, the newest last.
    fn hooks(&self, api: &Api, repo: &str) -> Result<Vec<u64>> {
        let mut found = Vec::new();
        for page in 1.. {
            let path = format!("/repos/{repo}/hooks?limit=50&page={page}");
            let all = api.get(&path)?.context("the forge lists no webhooks")?;
            let all = all.as_array().context("the forge lists no webhooks")?;
            for hook in all {
                if hook["config"]["url"] == self.hook.url {
                    found.push(hook["id"].as_u64().context("a webhook has no id")?);
                }
            }
            if all.is_empty() {
                break;
            }
        }
        found.sort();
        Ok(found)
    }

    /// Who may push main besides the rest that is there. Nobody else changes.
    fn allow(&self, api: &Api, repo: &str, on: bool) -> Result<()> {
        let (path, rule) = api.rule(repo, &self.main)?;
        let (main, lander) = (&self.main, &self.lander.name);
        let old = names(&rule);
        if old.iter().any(|n| same(n, lander)) == on {
            return Ok(());
        }
        let mut new = old.clone();
        new.retain(|n| !same(n, lander));
        if on {
            self.merges(repo, &rule)?;
            new.push(lander.clone());
        }
        api.send("PATCH", &path, &json!({ "push_whitelist_usernames": new }))?;
        let (_, rule) = api.rule(repo, &self.main)?;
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
        let [a, b, c] = self.all_users().map(|u| &u.name);
        ensure!(
            !same(a, b) && !same(b, c) && !same(c, a),
            "the lander, the adaptor and the workers need three users"
        );
        for (user, role) in self.all_roles() {
            let there = api.made(user, role, false)?;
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
            let (_, rule) = api.rule(repo, &self.main)?;
            self.merges(repo, &rule)?;
            self.approvals(repo, &rule);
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
        // The adaptor and the workers may write where v3 does not land yet.
        for repo in &self.worker.writes {
            if !self.lander.repositories.contains(repo) {
                let (_, rule) = api.rule(repo, &self.main)?;
                self.merges(repo, &rule)?;
                self.approvals(repo, &rule);
            }
        }
        for repo in &self.worker.repositories {
            if !self.worker.writes.contains(repo) {
                let there = api.get(&format!("/repos/{repo}"))?;
                there.with_context(|| format!("the forge has no {repo}, which builds read"))?;
            }
        }
        for old in self.earlier(api.sys)? {
            report!(
                "the token {} of {} will be removed, once Git signs in as {}",
                old.name,
                old.user,
                self.worker.name
            );
        }
        for repo in &self.adaptor.repositories {
            let there = !self.hooks(api, repo)?.is_empty();
            let state = if there { "is there" } else { "will be made" };
            report!("webhook of {repo} for v3's adaptor: {state}");
        }
        Ok(())
    }

    fn users(&self, sys: &dyn System, api: &Api) -> Result<()> {
        // Whose each is, before any of them gets a right.
        let mut missing = vec![];
        for (user, role) in self.all_roles() {
            if !api.made(user, role, false)? {
                missing.push((&user.name, role));
            }
        }
        for (name, role) in missing {
            self.door.make(sys, name, role)?;
        }
        for user in self.all_users() {
            let name = &user.name;
            for repo in &user.repositories {
                let writes = user.writes.contains(repo);
                api.permission(repo, name, if writes { "write" } else { "read" })?;
            }
        }
        Ok(())
    }

    /// The newest rows of the activity feed as `user` sees it, by row and account, and
    /// the last row read. It reads `feed_rows` rows, or down to the row `until`.
    fn feed(
        &self,
        api: &Api,
        repo: &str,
        user: Option<&str>,
        until: Option<u64>,
    ) -> Result<(BTreeMap<u64, String>, u64)> {
        let (mut found, mut read, mut last) = (BTreeMap::new(), 0, 0);
        for page in 1.. {
            let path = format!("/repos/{repo}/activities/feeds?limit=50&page={page}");
            let rows = api.get_as(user, &path)?;
            let rows = rows.as_ref().and_then(Value::as_array);
            let rows = rows.with_context(|| format!("the forge shows no activity of {repo}"))?;
            for row in rows {
                last = row["id"].as_u64().context("a row of activity has no id")?;
                // The rows of a deleted account count for nothing.
                let account = &row["act_user"];
                if account["id"].as_u64().is_some() {
                    let name = account["login"].as_str().context("a row of nobody")?;
                    found.insert(last, name.to_owned());
                }
            }
            read += rows.len();
            let done = match until {
                Some(row) => last <= row,
                None => read >= self.feed_rows as usize,
            };
            if rows.is_empty() || done {
                break;
            }
        }
        Ok((found, last))
    }

    /// Why the forge keeps the activity of `name` from others, with the repair, and what
    /// it does not say. Only the account itself is told whether it hides its activity.
    fn hidden(&self, api: &Api, name: &str) -> Result<(Vec<&'static str>, Option<String>)> {
        let user = api.get(&format!("/users/{name}"))?.unwrap_or_default();
        let (status, settings) = api.call_as(Some(name), "GET", "/user/settings", None)?;
        let mut why = Vec::new();
        if user["visibility"] == "private" {
            why.push("its visibility is private, set it to `limited`");
        }
        if settings["hide_activity"] == true {
            why.push("it hides its activity, switch that off in its own settings");
        }
        // One that must change its password first, for example, is refused.
        let unknown = (status != 200).then(|| {
            format!("the forge does not show whether it hides its activity (it answered {status})")
        });
        Ok((why, unknown))
    }

    /// The adaptor proves the opening of a pull request from the branch's pushes and the
    /// opening itself in the activity feed. The forge leaves out those of an account whose
    /// activity the reader may not see, without an error (#3657). So compare what both see,
    /// and ask about each account that may write and has nothing there. It asks the forge
    /// as the adaptor's user, and as each account that it has to ask about.
    fn unseen(&self, api: &Api) -> Result<()> {
        let reader = &self.adaptor.name;
        if self.adaptor.writes.is_empty() {
            return Ok(());
        }
        // Without the header both reads would be the administrator's, and equal.
        let me = api.get_as(Some(reader), "/user")?.unwrap_or_default();
        let me = me["login"].as_str().unwrap_or("nobody");
        ensure!(
            same(me, reader),
            "the forge answers as {me} where it is asked as {reader}"
        );
        for repo in &self.adaptor.writes {
            // One that cannot be read hides no other.
            if let Err(e) = self.unseen_in(api, repo) {
                report!(
                    "{WARNING}whether {reader} sees all activity of {repo} is not known: {e:#}"
                );
            }
        }
        Ok(())
    }

    fn unseen_in(&self, api: &Api, repo: &str) -> Result<()> {
        let reader = &self.adaptor.name;
        let (all, last) = self.feed(api, repo, None, None)?;
        // Read second and as far down, so that a new row is not missing here.
        let (seen, _) = self.feed(api, repo, Some(reader), Some(last))?;
        let mut accounts = BTreeMap::<&str, usize>::new();
        for (row, name) in &all {
            *accounts.entry(name).or_default() += usize::from(!seen.contains_key(row));
        }
        let mut found = false;
        let mut warn = |line: String| {
            found = true;
            report!("{WARNING}{line}");
        };
        let pending = "A Ready for a branch that it pushed, or a pull request that it opened, \
                       would stay pending";
        let hidden = |name: &str| {
            self.hidden(api, name)
                .unwrap_or_else(|e| (vec![], Some(format!("{e:#}"))))
        };
        let mut asked = Vec::new();
        for (name, missing) in accounts.iter().filter(|(_, missing)| **missing > 0) {
            let (mut why, unknown) = hidden(name);
            asked.push(*name);
            why.extend(unknown.as_deref());
            if why.is_empty() {
                why.push("the forge does not say why");
            }
            warn(format!(
                "{reader} cannot see all activity of {name} in {repo}: {missing} rows are \
                 missing in its feed; {}. {pending}",
                why.join(", and ")
            ));
        }
        let writers = api.get(&format!("/repos/{repo}/assignees"))?;
        let writers = writers.as_ref().and_then(Value::as_array);
        let writers = writers.with_context(|| format!("the forge names no writer of {repo}"))?;
        for name in writers.iter().filter_map(|user| user["login"].as_str()) {
            let own = same(name, reader) || same(name, &self.lander.name);
            if own || accounts.contains_key(name) {
                continue;
            }
            let (why, unknown) = hidden(name);
            asked.push(name);
            if !why.is_empty() {
                warn(format!(
                    "{reader} cannot see the activity of {name} in {repo}: {}. {pending}",
                    why.join(", and ")
                ));
            } else if let Some(unknown) = unknown {
                warn(format!(
                    "whether {reader} can see the activity of {name} in {repo} is not known: \
                     {unknown}. If it cannot: {pending}"
                ));
            }
        }
        if !asked.is_empty() {
            report!(
                "asked the forge as {} for the settings of each, for {repo}",
                asked.join(", ")
            );
        }
        if !found {
            report!(
                "{reader} sees all of the newest {} rows of the activity feed of {repo}",
                self.feed_rows
            );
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
            // Forgejo answers 200 to a new secret for a webhook that is there, and keeps the
            // old one. So one with another secret gives way, after the new one is made.
            let mut old = self.hooks(api, repo)?;
            let mut good = None;
            for id in &old {
                let query = format!("select secret from webhook where id = {id}");
                if self.sql(api.sys, &query)? == [[secret.as_str()]] {
                    good = Some(*id);
                }
            }
            if let Some(id) = good {
                api.send("PATCH", &format!("{path}/{id}"), &body)?;
                report!("webhook of {repo} for v3's adaptor is there");
            } else {
                body["type"] = "forgejo".into();
                api.send("POST", &path, &body)?;
                report!("made the webhook of {repo} for v3's adaptor");
            }
            old.retain(|id| Some(*id) != good);
            for id in old {
                let path = format!("{path}/{id}");
                let (status, _) = api.call("DELETE", &path, None)?;
                ensure!(
                    status == 204,
                    "the forge answered {status} to DELETE {path}"
                );
                report!("removed its earlier webhook with another secret");
            }
        }
        Ok(())
    }

    pub fn run(&self, sys: &dyn System) -> Result<()> {
        match self.step {
            Step::Open => {
                // Only `Retire` needs the password.
                let old = self.retires && !self.earlier(sys)?.is_empty();
                return self.door.open(sys, old);
            }
            Step::Close => return self.door.close(sys),
            Step::Pushes => self.answers(sys)?,
            _ => (),
        }
        let api = self.door.api(sys)?;
        match self.step {
            Step::Open | Step::Close => Ok(()),
            Step::Check => {
                self.check(&api)?;
                self.pushes(&api)
            }
            Step::Pushes => self.pushes(&api),
            Step::Mains => self.mains(&api),
            Step::Users => self.users(sys, &api),
            Step::Feed => self.unseen(&api),
            Step::Hook => self.hook(&api),
            Step::Retire => self.retire(&api),
            Step::Allow => {
                for repo in &self.lander.repositories {
                    self.allow(&api, repo, true)?;
                }
                Ok(())
            }
            Step::Undo => {
                for repo in &self.lander.repositories {
                    self.allow(&api, repo, false)?;
                    if api.made(&self.lander, Role::Lander, true)? {
                        api.permission(repo, &self.lander.name, "read")?;
                    }
                }
                Ok(())
            }
        }
    }

    /// A new token of `name`, for the caller's pipe alone.
    pub fn issue(&self, sys: &dyn System, name: &str, label: &str) -> Result<String> {
        let user = self
            .all_users()
            .into_iter()
            .find(|u| u.name == name)
            .context("unknown user")?;
        self.door.generate(sys, name, label, &user.scopes)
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
    use std::cell::RefCell;

    /// The forge's API and admin command, played.
    struct Forge {
        users: RefCell<BTreeMap<String, Value>>,
        members: RefCell<BTreeMap<String, String>>,
        rule: RefCell<Value>,
        hooks: RefCell<Vec<Value>>,
        writes: RefCell<Vec<String>>,
        /// The administrators' names, and what the forge refuses.
        admins: RefCell<Vec<String>>,
        refuse: std::cell::Cell<&'static str>,
        /// The tokens with the name of the go-live's: number, user and name.
        tokens: RefCell<Vec<(u64, &'static str, &'static str)>>,
        /// The names of those of the workers' own user.
        own: RefCell<Vec<&'static str>>,
        /// The answer on the tag protections.
        tags: RefCell<(u16, Value)>,
    }

    const TEMP: &str = "hgl-v3-tmp-1";

    impl Forge {
        fn answer(&self, method: &str, path: &str, body: Value) -> (u16, Value) {
            if method != "GET" {
                self.writes.borrow_mut().push(format!("{method} {path}"));
            }
            let (path, query) = path.split_once('?').unwrap_or((path, ""));
            let gone = (404, Value::Null);
            if path == "/user" {
                return match self.admins.borrow().iter().any(|a| a == TEMP) {
                    true => (200, json!({"is_admin": true})),
                    false if self.refuse.get() == "forget" => (200, Value::Null),
                    false => (401, Value::Null),
                };
            }
            if path == "/repos/search" {
                let all = json!([{"full_name": "o/one", "permissions": {}}]);
                let first = query.ends_with("page=1");
                return (200, json!({"data": if first { all } else { json!([]) }}));
            }
            if path == "/repos/o/one/tag_protections" {
                return self.tags.borrow().clone();
            }
            if path == "/repos/o/one/branches/main" {
                return (200, json!({"commit": {"id": "c1"}}));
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
            let id = |hook: &Value| hook["id"].as_u64().unwrap();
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
                    hook["id"] = hooks
                        .iter()
                        .map(id)
                        .max()
                        .map_or(5, |n| n.max(4) + 1)
                        .into();
                    // The newest first: nothing rests on their order.
                    hooks.insert(0, hook);
                    (201, Value::Null)
                }
                (_, path) => {
                    let known = |h: &Value| path == format!("hooks/{}", id(h));
                    if !hooks.iter().any(known) {
                        return gone;
                    }
                    match method {
                        "DELETE" => {
                            hooks.retain(|h| !known(h));
                            (204, Value::Null)
                        }
                        // Forgejo says so also to a new secret, and keeps the old one.
                        "PATCH" => (200, Value::Null),
                        _ => gone,
                    }
                }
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
            let refused = self.refuse.get();
            if cmd.program != "curl" && !refused.is_empty() && line.contains(refused) {
                return Ok(Output::failure(1, ""));
            }
            if line.ends_with(" user list --admin") {
                let mut out = String::from("ID   Username Email       IsActive\n");
                for name in self.admins.borrow().iter() {
                    out += &format!("4    {name} {name}@v3.invalid true\n");
                }
                return Ok(Output::success(out));
            }
            if cmd.program == "sqlite3" && line.contains(" from webhook ") {
                let hooks = self.hooks.borrow();
                let known = |h: &&Value| line.ends_with(&format!(" where id = {}", h["id"]));
                let secret = &hooks.iter().find(known).unwrap()["config"]["secret"];
                return Ok(Output::success(format!("{}\n", secret.as_str().unwrap())));
            }
            if cmd.program == "sqlite3" && line.contains("u.lower_name = 'v3-worker'") {
                return Ok(Output::success(self.own.borrow().join("\n")));
            }
            if cmd.program == "sqlite3" {
                assert!(line.contains("glob 'hgl-v3-worker-*'") && line.contains("<> 'v3-worker'"));
                let tokens = self.tokens.borrow();
                let rows = tokens.iter().map(|(id, u, n)| format!("{id}\t{u}\t{n}\n"));
                return Ok(Output::success(rows.collect::<String>()));
            }
            if cmd.program != "curl" {
                let word = |key: &str| {
                    let at = cmd.args.iter().position(|a| a == key).unwrap();
                    cmd.args[at + 1].clone()
                };
                if line.contains(" user delete ") {
                    let name = word("--username");
                    self.admins.borrow_mut().retain(|a| *a != name);
                    return Ok(Output::success(""));
                }
                if line.contains(" --admin ") {
                    self.admins.borrow_mut().push(word("--username"));
                    return Ok(Output::success("generated random password is 'pw'\n"));
                }
                if line.contains(" generate-access-token ") {
                    if word("--username") != TEMP {
                        return Ok(Output::success("abc123\n"));
                    }
                    assert_eq!(word("--scopes"), "read:user,write:repository");
                    return Ok(Output::success("admintoken\n"));
                }
                assert!(line.contains(" --restricted") && !line.contains(" --admin"));
                let user = json!({"email": word("--email"), "is_admin": false,
                    "restricted": true});
                self.users.borrow_mut().insert(word("--username"), user);
                return Ok(Output::success("generated random password is 'pw'\n"));
            }
            let Input::Secret(text) = &cmd.input else {
                panic!("no request")
            };
            let text = std::str::from_utf8(text).unwrap();
            if text.contains("request = \"DELETE\"") && text.contains("/tokens/") {
                // The forge takes no token here.
                assert!(text.contains("user = \"hgl-v3-tmp-1:pw\"") && !text.contains("token adm"));
                let mut tokens = self.tokens.borrow_mut();
                let path = |t: &(u64, &str, &str)| format!("/users/{}/tokens/{}\"", t.1, t.0);
                let before = tokens.len();
                tokens.retain(|t| refused == "revoke" || !text.contains(&path(t)));
                let gone = tokens.len() < before;
                return Ok(Output::success(if gone { "\n204" } else { "{}\n404" }));
            }
            if text.contains("git-receive-pack") {
                let url = "http://f/o/one.git/info/refs?service=git-receive-pack";
                assert!(
                    text.contains(url) && text.contains("Basic aGdsLXYzLXRtcC0xOmFkbWludG9rZW4=")
                );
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

    pub(super) fn door(admin_token: PathBuf) -> Door {
        Door {
            forge: "/f/bin".into(),
            config: "/f/app.ini".into(),
            work: "/f".into(),
            admin_token,
            administrator: TEMP.into(),
            api: "http://f/api/v1/".into(),
            limits: Limits::default(),
        }
    }

    fn setup() -> (hgl_ai_kit::testing::hub_process::OwnedDir, Forge, Request) {
        let dir = hgl_ai_kit::testing::hub_process::OwnedDir::new("access").unwrap();
        let admin_token = dir.path().join("admin.token");
        let database = dir.path().join("forge.db");
        std::fs::write(&database, "").unwrap();
        let forge = Forge {
            users: Default::default(),
            members: RefCell::new([("v2".into(), "write".into())].into()),
            admins: RefCell::new(vec!["root1".into()]),
            refuse: Default::default(),
            tokens: Default::default(),
            own: Default::default(),
            tags: RefCell::new((200, json!([]))),
            rule: RefCell::new(json!({
                "enable_push": true, "enable_push_whitelist": true,
                "push_whitelist_usernames": ["v2"], "required_approvals": 1,
                "enable_merge_whitelist": true, "merge_whitelist_usernames": ["v2"],
            })),
            hooks: RefCell::new(vec![json!({"id": 1, "config": {"url": "http://v2/hook"}})]),
            writes: Default::default(),
        };
        let user = |name: &str| User {
            name: name.into(),
            repositories: vec!["o/one".into()],
            writes: vec![],
            scopes: "read:repository".into(),
            has_token: false,
        };
        let request = Request {
            step: Step::Check,
            door: door(admin_token),
            wait: 7,
            main: "main".into(),
            lander: User {
                writes: vec!["o/one".into()],
                ..user("v3-lander")
            },
            adaptor: user("v3-forge"),
            worker: User {
                writes: vec!["o/one".into()],
                ..user("v3-worker")
            },
            database,
            feed_rows: 100,
            retires: true,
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
            "PUT /repos/o/one/collaborators/v3-worker",
        ];
        assert_eq!(go(Step::Users), members);
        assert_eq!(forge.members.borrow()["v3-lander"], "write");
        assert_eq!(forge.members.borrow()["v3-forge"], "read");
        assert_eq!(forge.members.borrow()["v3-worker"], "write");
        assert_eq!(go(Step::Users), Vec::<String>::new());
        assert_eq!(go(Step::Hook), ["POST /repos/o/one/hooks"]);
        assert_eq!(go(Step::Hook), ["PATCH /repos/o/one/hooks/5"]);
        assert_eq!(forge.hooks.borrow().len(), 2);
        // Another secret takes a new webhook, and the earlier ones go after it is there.
        forge.hooks.borrow_mut()[0]["config"]["secret"] = "other".into();
        let new = ["POST /repos/o/one/hooks", "DELETE /repos/o/one/hooks/5"];
        assert_eq!(go(Step::Hook), new);
        // As a run leaves it that ends between the two.
        let left = json!({"id": 4, "config": {"url": "http://127.0.0.1:9/h", "secret": "other"}});
        forge.hooks.borrow_mut().push(left);
        let new = ["PATCH /repos/o/one/hooks/6", "DELETE /repos/o/one/hooks/4"];
        assert_eq!(go(Step::Hook), new);
        let left: Vec<_> = forge
            .hooks
            .borrow()
            .iter()
            .map(|h| h["id"].clone())
            .collect();
        assert_eq!(left, [6, 1]);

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

    /// Whoever has a token of the one would get the rights of the other (hgl-ai#4646).
    #[test]
    fn a_user_of_another_role_is_refused_before_any_change() {
        let user = |mail: String| json!({"email": mail, "is_admin": false, "restricted": true});
        let names = ["v3-lander", "v3-forge", "v3-worker"];
        for (at, name) in names.into_iter().enumerate() {
            for of in Role::ALL {
                let (_dir, forge, r) = setup();
                let there = user(of.mail(name));
                forge.users.borrow_mut().insert(name.into(), there);
                for step in [Step::Check, Step::Users] {
                    let said = Request { step, ..r.clone() }.run(&forge);
                    if of == r.all_roles()[at].1 {
                        said.unwrap();
                        continue;
                    }
                    let why = format!("{:#}", said.unwrap_err());
                    let is = format!("{name} is v3's {}, so it cannot", of.name());
                    assert!(why.contains(&is), "{why}");
                    assert!(forge.writes.borrow().is_empty(), "{why}");
                    assert_eq!(forge.users.borrow().len(), 1, "{why}");
                }
            }
        }
    }

    #[test]
    fn users_of_an_earlier_version_stay_unless_one_makes_release_tags() {
        let (_dir, forge, r) = setup();
        let at = |step: Step| Request { step, ..r.clone() }.run(&forge);
        for name in ["v3-lander", "v3-forge", "v3-worker"] {
            let there = json!({"email": format!("{name}@{MAIL}"), "restricted": true});
            forge.users.borrow_mut().insert(name.into(), there);
        }
        let rule = |users: Value| {
            json!([{"id": 1, "name_pattern": "/^v?[0-9]/", "whitelist_usernames": users,
                "whitelist_teams": []}])
        };
        let unknown = "in an unknown form";
        for (status, answer, why) in [
            (200, rule(json!(["owner", "V3-Worker"])), "names v3-worker"),
            // What the forge does not show is never taken for no rule.
            (404, Value::Null, "too old to protect tags"),
            (500, Value::Null, "answered 500"),
            (200, Value::Null, unknown),
            (200, json!({}), unknown),
            (200, json!(["x"]), unknown),
            (200, rule(Value::Null), unknown),
            (200, rule(json!("v3-worker")), unknown),
            (200, rule(json!([{"login": "v3-worker"}])), unknown),
        ] {
            forge.tags.replace((status, answer));
            for step in [Step::Check, Step::Users] {
                let said = format!("{:#}", at(step).unwrap_err());
                assert!(said.contains(why), "{why}: {said}");
                assert!(forge.writes.borrow().is_empty(), "{said}");
            }
        }
        for users in [json!([]), json!(["owner", "v3-release"])] {
            forge.tags.replace((200, rule(users)));
            at(Step::Check).unwrap();
        }
        forge.tags.replace((200, json!([])));
        at(Step::Check).unwrap();
        at(Step::Users).unwrap();
        at(Step::Allow).unwrap();
        // An undo only takes away, so it asks for less.
        forge.tags.replace((404, Value::Null));
        at(Step::Undo).unwrap();
        assert_eq!(forge.members.borrow()["v3-lander"], "read");
    }

    #[test]
    fn a_rule_that_lets_the_adaptor_merge_is_refused_but_never_stops_an_undo() {
        let (_dir, forge, r) = setup();
        let at = |r: &Request, step: Step| Request { step, ..r.clone() }.run(&forge);
        at(&r, Step::Users).unwrap();
        at(&r, Step::Allow).unwrap();
        let mut elsewhere = r.clone();
        elsewhere.lander.repositories.clear();
        elsewhere.worker.repositories.clear();
        elsewhere.worker.writes.clear();
        at(&elsewhere, Step::Check).unwrap();
        elsewhere.worker = r.worker.clone();
        let on = "enable_merge_whitelist";
        for (key, value, why) in [
            (on, json!(false), "has no merge whitelist"),
            (on, Value::Null, "has no merge whitelist"),
            (
                "merge_whitelist_usernames",
                json!(["v2", "V3-Forge"]),
                "names v3-forge",
            ),
            (
                "merge_whitelist_usernames",
                json!(["v2", "V3-Worker"]),
                "names v3-worker, which must not merge",
            ),
            (
                "push_whitelist_usernames",
                json!(["v2", "V3-Worker"]),
                "names v3-worker, which must not push it",
            ),
            (
                "merge_whitelist_teams",
                json!(["owners", "bots"]),
                "names the teams owners, bots",
            ),
            (
                "push_whitelist_teams",
                json!(["bots"]),
                "names the teams bots",
            ),
        ] {
            let whole = forge.rule.borrow().clone();
            forge.rule.borrow_mut()[key] = value;
            forge.writes.take();
            for r in [&r, &elsewhere] {
                let e = at(r, Step::Check).unwrap_err().to_string();
                assert!(e.contains(why) && e.contains("main in o/one"), "{e}");
            }
            // The right to push main is not given either, and is always taken.
            at(&r, Step::Undo).unwrap();
            forge.writes.take();
            assert!(at(&r, Step::Allow).unwrap_err().to_string().contains(why));
            assert_eq!(forge.writes.take(), Vec::<String>::new());
            forge.rule.replace(whole);
        }
        at(&elsewhere, Step::Check).unwrap();
    }

    #[test]
    fn the_earlier_tokens_of_the_workers_go_and_no_other() {
        let (_dir, forge, r) = setup();
        let at = |step: Step| {
            crate::MESSAGES.set(Some(vec![]));
            let done = Request { step, ..r.clone() }.run(&forge);
            let said = crate::MESSAGES.take().unwrap().join("\n");
            assert!(!said.contains("'pw'"), "{said}");
            done.map(|()| said).map_err(|e| format!("{e:#}"))
        };
        let file = || std::fs::read_to_string(&r.door.admin_token).unwrap();
        // With none to remove, the administrator's password is not kept.
        assert_eq!(file(), "hgl-v3-tmp-1\nadmintoken\n");
        assert_eq!(at(Step::Retire).unwrap(), "");
        let old = [
            (4, "hgl-bot", "hgl-v3-worker-20261223"),
            (9, "hgl-bot", "hgl-v3-worker-20261224"),
        ];
        forge.tokens.borrow_mut().extend(old);
        let why = at(Step::Retire).unwrap_err();
        assert!(why.contains("came during this run"), "{why}");
        at(Step::Close).unwrap();
        at(Step::Open).unwrap();
        assert_eq!(file(), "hgl-v3-tmp-1\nadmintoken\npw\n");
        let said = at(Step::Check).unwrap();
        assert!(said.contains("hgl-v3-worker-20261223 of hgl-bot will be removed"));
        assert_eq!(forge.tokens.borrow().len(), 2);
        forge.refuse.set("revoke");
        assert!(at(Step::Retire).unwrap_err().contains("answered 404"));
        forge.refuse.set("");
        let said = at(Step::Retire).unwrap();
        for (_, user, name) in old {
            assert!(said.contains(&format!("removed the token {name} of {user}")));
        }
        assert!(forge.tokens.borrow().is_empty());
        // Nothing needs the password after that.
        assert_eq!(file(), "hgl-v3-tmp-1\nadmintoken\n");
        assert_eq!(at(Step::Retire).unwrap(), "");
        // One token of the workers' own user is the one in use. More are named.
        forge.own.borrow_mut().push("hgl-v3-1");
        assert_eq!(at(Step::Retire).unwrap(), "");
        forge.own.borrow_mut().push("hgl-v3-2");
        let said = at(Step::Retire).unwrap();
        assert!(said.contains("takes 2 tokens of v3-worker (hgl-v3-1, hgl-v3-2)"));
        at(Step::Close).unwrap();
        assert!(!r.door.admin_token.exists());

        // An undo removes none, so it keeps no password.
        forge.tokens.borrow_mut().extend(old);
        let (step, retires) = (Step::Open, false);
        let undo = Request {
            step,
            retires,
            ..r.clone()
        };
        undo.run(&forge).unwrap();
        assert_eq!(file(), "hgl-v3-tmp-1\nadmintoken\n");
    }

    #[test]
    fn the_adaptors_own_token_shows_whether_it_may_merge() {
        struct Branch(Value, u16);
        impl System for Branch {
            fn run(&self, cmd: &Cmd) -> std::io::Result<Output> {
                assert!(!cmd.line().contains("tok9"), "a secret on a command line");
                let Input::Secret(text) = &cmd.input else {
                    panic!("no request")
                };
                let text = std::str::from_utf8(text).unwrap();
                assert!(text.contains("http://f/api/v1/repos/o/one/branches/main\""));
                assert!(text.contains("request = \"GET\"") && text.contains("token tok9"));
                Ok(Output::success(format!("{}\n{}", self.0, self.1)))
            }
        }
        let ask = |value: Value, status| {
            let forge = Branch(value, status);
            let limits = Limits::default();
            may_merge(&forge, "http://f/api/v1", "tok9\n", "o/one", "main", limits)
        };
        let says = |may: bool| json!({"protected": true, "user_can_merge": may});
        assert_eq!(ask(says(true), 200).unwrap(), Some(true));
        assert_eq!(ask(says(false), 200).unwrap(), Some(false));
        let open = json!({"protected": false, "user_can_merge": true});
        assert_eq!(ask(open, 200).unwrap(), None);
        assert!(ask(json!({"protected": true}), 200).is_err());
        assert!(ask(Value::Null, 404).is_err());
        assert!(ask(Value::Null, 401).is_err());
    }

    #[test]
    fn an_approval_by_v3s_own_users_that_counts_is_named() {
        let (_dir, forge, r) = setup();
        let said = || {
            crate::MESSAGES.set(Some(vec![]));
            r.run(&forge).unwrap();
            let said = crate::MESSAGES.take().unwrap();
            said.into_iter().find(|l| l.contains("an approval by"))
        };
        let all = said().unwrap();
        assert!(all.contains("by v3-forge or v3-worker would count for main of o/one"));
        let set = |key: &str, value: Value| forge.rule.borrow_mut()[key] = value;
        set("enable_approvals_whitelist", true.into());
        set("approvals_whitelist_username", json!(["v2", "V3-Worker"]));
        assert!(said().unwrap().contains("by v3-worker would count"));
        set("approvals_whitelist_username", json!(["v2"]));
        assert_eq!(said(), None);
        set("enable_approvals_whitelist", false.into());
        set("required_approvals", 0.into());
        assert_eq!(said(), None);
    }

    #[test]
    fn a_call_has_the_figures_of_the_landing_file() {
        type Asked = (String, (Option<Duration>, u64));
        struct Slow(RefCell<Vec<Asked>>);
        impl System for Slow {
            fn run(&self, cmd: &Cmd) -> std::io::Result<Output> {
                self.0.borrow_mut().push((cmd.line(), cmd.limits()));
                // curl's own end of a call that takes too long.
                Ok(Output::failure(28, ""))
            }
        }
        let (_dir, _forge, mut r) = setup();
        r.door.limits = Limits {
            call_seconds: 5,
            retry_seconds: 2,
            answer_mib: 1,
            ..Limits::default()
        };
        let slow = Slow(Default::default());
        let why = Api::of(&slow, "http://f/api/v1", "tok9", r.door.limits);
        let why = why.get("/user").unwrap_err().to_string();
        assert!(why.contains("within 5 s (call_seconds)"), "{why}");
        r.answers(&slow).unwrap_err();
        let asked = slow.0.take();
        assert!(asked[0].0.contains(" --max-time 5 "), "{asked:?}");
        assert_eq!(asked[0].1, (Some(Duration::from_secs(10)), 1 << 20));
        assert!(asked[1].0.contains(" --retry-delay 2 "), "{asked:?}");
        assert!(asked[1].0.contains(" --max-time 5 "), "{asked:?}");
        assert_eq!(asked[1].1.0, Some(Duration::from_secs(7 + 10)));
    }

    #[test]
    fn the_adaptor_writes_only_where_a_ready_row_says() {
        let (_dir, forge, mut r) = setup();
        r.step = Step::Users;
        for (writes, may) in [(vec![], "read"), (vec!["o/one".into()], "write")] {
            r.adaptor.writes = writes;
            r.run(&forge).unwrap();
            assert_eq!(forge.members.borrow()["v3-forge"], may);
            assert_eq!(forge.members.borrow()["v3-lander"], "write");
        }
    }

    /// The forge's answers to one token: `method path` and the status.
    struct Token(BTreeMap<&'static str, u16>, &'static str);
    impl System for Token {
        fn run(&self, cmd: &Cmd) -> std::io::Result<Output> {
            assert!(!cmd.line().contains("tok9"), "a secret on a command line");
            let Input::Secret(text) = &cmd.input else {
                panic!("no request")
            };
            let text = std::str::from_utf8(text).unwrap();
            assert!(text.contains("Authorization: token tok9"));
            let get = |key: &str| {
                let line = text.lines().find_map(|l| l.strip_prefix(key)).unwrap();
                line.trim_start_matches(" = \"")
                    .trim_end_matches('"')
                    .to_owned()
            };
            let path = get("url")
                .strip_prefix("http://f/api/v1")
                .unwrap()
                .to_owned();
            let asked = format!("{} {path}", get("request"));
            // A write that the forge could take would be one.
            assert!(asked.starts_with("GET ") || get("data-raw") == "{}");
            let status = self.0.get(asked.as_str()).unwrap_or(&500);
            let body = json!({"login": self.1});
            Ok(Output::success(format!("{body}\n{status}")))
        }
    }

    #[test]
    fn the_forge_says_what_a_stored_token_lacks() {
        let (_dir, _forge, mut r) = setup();
        r.adaptor.repositories = vec!["o/none".into(), "o/one".into()];
        r.adaptor.writes = vec!["o/one".into()];
        r.adaptor.scopes = "read:user,write:issue,write:repository".into();
        let (issue, branch) = ("POST /repos/o/one/issues", "POST /repos/o/one/branches");
        let lacks = |r: &Request, own: u16, issue_: u16, branch_: u16| {
            let says = [("GET /user", own), (issue, issue_), (branch, branch_)];
            let forge = Token(says.into(), "V3-Forge");
            let said = r.door.lacks(&forge, &r.adaptor, "tok9\n");
            said.map(|l| l.join(",")).map_err(|e| format!("{e:#}"))
        };
        assert_eq!(lacks(&r, 200, 422, 422).unwrap(), "");
        assert_eq!(lacks(&r, 200, 403, 422).unwrap(), "write:issue");
        assert_eq!(lacks(&r, 403, 403, 403).unwrap(), r.adaptor.scopes);
        // One that the forge no longer knows.
        assert_eq!(lacks(&r, 401, 500, 500).unwrap(), r.adaptor.scopes);
        // An answer that says nothing of the token replaces none.
        for (own, issue_) in [(500, 422), (200, 404), (200, 201), (200, 500)] {
            let why = lacks(&r, own, issue_, 422).unwrap_err();
            assert!(why.contains("the forge answered"), "{why}");
        }
        let other = Token([("GET /user", 200)].into(), "v3-lander");
        let why = r
            .door
            .lacks(&other, &r.adaptor, "tok9")
            .unwrap_err()
            .to_string();
        assert!(why.contains("another user's token"), "{why}");
        let why = r
            .door
            .lacks(&other, &r.adaptor, "no token\n")
            .unwrap_err()
            .to_string();
        assert!(why.contains("holds no token"), "{why}");

        r.adaptor.scopes = "read:user,read:issue,read:repository".into();
        r.adaptor.writes.clear();
        let reads = [
            ("GET /user", 200),
            ("GET /repos/o/none/issues?limit=1", 200),
            ("GET /repos/o/none", 403),
        ];
        let said = Token(reads.into(), "v3-forge");
        assert_eq!(
            r.door.lacks(&said, &r.adaptor, "tok9").unwrap(),
            ["read:repository"]
        );

        // The workers' token may not even ask who it is. Its owner's own right shows it.
        r.worker.scopes = "write:repository".into();
        let owner = "GET /repos/o/one/collaborators/v3-worker/permission";
        let says = [("GET /user", 403), (branch, 422), (owner, 403)];
        let why = r.door.lacks(&Token(says.into(), ""), &r.worker, "tok9");
        let why = why.unwrap_err().to_string();
        assert!(
            why.contains("v3-worker holds another user's token"),
            "{why}"
        );
        for (own, branch_, wants) in [
            (403, 422, &[][..]),
            (403, 403, &["write:repository"]),
            (401, 500, &["write:repository"]),
        ] {
            let says = [("GET /user", own), (branch, branch_), (owner, 200)];
            let says = Token(says.into(), "");
            assert_eq!(
                r.door.lacks(&says, &r.worker, "tok9").unwrap(),
                wants,
                "{own}"
            );
        }
    }

    /// The activity of one repository, newest first: row, kind and account. The
    /// adaptor's user gets none of an account that is private or hides it.
    struct Activity {
        rows: Vec<(u64, &'static str, &'static str)>,
        private: Vec<&'static str>,
        hides: Vec<&'static str>,
        /// The forge refuses to answer for it.
        locked: Vec<&'static str>,
        /// The header with the user does not reach the forge.
        deaf: bool,
        asked: RefCell<Vec<String>>,
    }
    impl System for Activity {
        fn run(&self, cmd: &Cmd) -> std::io::Result<Output> {
            let Input::Secret(text) = &cmd.input else {
                panic!("no request")
            };
            let text = std::str::from_utf8(text).unwrap();
            assert!(text.contains("request = \"GET\""), "it changes nothing");
            let user = text.split("Sudo: ").nth(1);
            let user = user.map(|rest| rest.split('"').next().unwrap());
            let asked_as = user.is_some();
            let user = user.filter(|_| !self.deaf);
            let path = text.split("http://f/api/v1").nth(1).unwrap();
            let path = path.split('"').next().unwrap();
            self.asked.borrow_mut().push(path.to_owned());
            let (mut status, mut value) = (200, json!({"is_admin": true}));
            if let Some(page) = path.strip_prefix("/repos/o/one/activities/feeds?limit=50&page=") {
                let hidden = |name| self.private.contains(&name) || self.hides.contains(&name);
                let rows = self.rows.iter().filter(|r| user.is_none() || !hidden(r.2));
                let rows = rows.map(|(id, kind, name)| {
                    let number = if *name == "Ghost" { -1 } else { 7 };
                    json!({"id": id, "op_type": kind, "act_user": {"id": number, "login": name}})
                });
                let rows: Vec<_> = rows.collect();
                let page = page.parse::<usize>().unwrap() - 1;
                value = json!(rows.chunks(2).nth(page).unwrap_or_default());
            } else if path == "/repos/o/one/assignees" {
                let all = ["v3-forge", "v3-lander", "ann", "bob", "cid", "dan", "eve"];
                value = all.map(|name| json!({"login": name})).into();
            } else if let Some(name) = path.strip_prefix("/users/") {
                let private = self.private.contains(&name);
                value = json!({"visibility": if private { "private" } else { "limited" }});
                if name == "bad" {
                    status = 500;
                }
            } else if path == "/user" && asked_as {
                value = json!({"login": user.unwrap_or(TEMP)});
            } else if path == "/user/settings" {
                let user = user.unwrap();
                value = json!({"hide_activity": self.hides.contains(&user)});
                if self.locked.contains(&user) {
                    status = 403;
                }
            }
            Ok(Output::success(format!("{value}\n{status}")))
        }
    }

    #[test]
    fn an_account_whose_activity_the_adaptor_cannot_see_is_named() {
        let (_dir, _forge, mut r) = setup();
        r.step = Step::Feed;
        let go = |r: &Request, forge: &Activity| {
            crate::MESSAGES.set(Some(vec![]));
            forge.asked.take();
            let done = r.run(forge);
            let said = crate::MESSAGES.take().unwrap();
            done.map(|()| said).map_err(|e| e.to_string())
        };
        let warned = |said: &[String], wanted: &[&str]| {
            let lines = said.iter().filter_map(|l| l.strip_prefix(WARNING));
            let lines: Vec<_> = lines.collect();
            assert_eq!(lines.len(), wanted.len(), "{said:#?}");
            for (line, start) in lines.iter().zip(wanted) {
                assert!(line.starts_with(start), "{line}");
            }
        };
        let (push, opened) = ("commit_repo", "create_pull_request");
        let mut forge = Activity {
            rows: vec![
                (9, push, "ann"),
                (8, push, "bob"),
                (7, "create_issue", "cid"),
                (6, push, "bob"),
                (5, push, "Ghost"),
                (4, push, "v3-forge"),
                (3, opened, "fay"),
            ],
            private: vec![],
            hides: vec![],
            locked: vec![],
            deaf: false,
            asked: Default::default(),
        };
        // Only where the adaptor opens pull requests does it need the activity.
        assert_eq!(go(&r, &forge).unwrap(), Vec::<String>::new());
        r.adaptor.writes = vec!["o/one".into()];
        // Whom it asks as is said: here those who may write and have no row.
        let asked = "asked the forge as dan, eve for the settings of each, for o/one";
        let all = "v3-forge sees all of the newest 100 rows of the activity feed of o/one";
        assert_eq!(go(&r, &forge).unwrap(), [asked, all]);
        // Both reads would be the administrator's.
        forge.deaf = true;
        let why = go(&r, &forge).unwrap_err();
        assert!(
            why.contains("answers as hgl-v3-tmp-1 where it is asked as v3-forge"),
            "{why}"
        );
        forge.deaf = false;

        // `fay` may not write, and opens pull requests for what others push.
        forge.private = vec!["bob", "Ghost"];
        forge.hides = vec!["bob", "cid", "fay"];
        forge.locked = vec!["dan"];
        let named = [
            "v3-forge cannot see all activity of bob in o/one: 2 rows are missing in its feed; \
             its visibility is private, set it to `limited`, and it hides",
            "v3-forge cannot see all activity of cid in o/one: 1 rows are missing in its feed; \
             it hides its activity, switch that off in its own settings",
            "v3-forge cannot see all activity of fay in o/one: 1 rows",
            "whether v3-forge can see the activity of dan in o/one is not known: the forge does \
             not show whether it hides its activity (it answered 403). If it cannot: A Ready",
        ];
        warned(&go(&r, &forge).unwrap(), &named);
        // A repository or an account that cannot be asked about hides no other.
        r.adaptor.writes.insert(0, "o/two".into());
        let mut both = vec!["whether v3-forge sees all activity of o/two is not known: the forge"];
        both.extend(named);
        warned(&go(&r, &forge).unwrap(), &both);
        r.adaptor.writes.remove(0);
        forge.rows.push((2, push, "bad"));
        forge.hides.push("bad");
        let mut both = vec![
            "v3-forge cannot see all activity of bad in o/one: 1 rows are missing in its feed; \
             the forge answered 500",
        ];
        both.extend(named);
        warned(&go(&r, &forge).unwrap(), &both);

        // Nothing yet: only the accounts themselves can tell.
        forge.rows = vec![(1, "create_repo", "ann")];
        let none = "v3-forge cannot see the activity of";
        let named = [
            &format!("{none} bob"),
            &format!("{none} cid"),
            "whether v3-forge can see the activity of dan",
        ];
        warned(&go(&r, &forge).unwrap(), &named);
        // It reads no further than the figure says, and as far for both.
        forge.rows = (1..=9).rev().map(|id| (id, push, "ann")).collect();
        r.feed_rows = 3;
        go(&r, &forge).unwrap();
        let pages = |n| format!("/repos/o/one/activities/feeds?limit=50&page={n}");
        assert_eq!(forge.asked.borrow()[2..6], [1, 2, 1, 2].map(pages));
    }

    #[test]
    fn as_another_user_it_only_reads() {
        let (_dir, forge, r) = setup();
        let api = r.door.api(&forge).unwrap();
        let path = "/repos/o/one/hooks";
        for method in ["POST", "PATCH", "PUT", "DELETE"] {
            let why = api.call_as(Some("ann"), method, path, None).unwrap_err();
            assert!(why.to_string().contains("only reads"), "{why}");
        }
        assert_eq!(forge.writes.take(), Vec::<String>::new());
    }

    #[test]
    fn the_temporary_administrator_goes_with_its_token_however_a_run_ended() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let (_dir, forge, r) = setup();
        let go = |step: Step| {
            crate::MESSAGES.set(Some(vec![]));
            let done = Request { step, ..r.clone() }.run(&forge);
            let said = crate::MESSAGES.take().unwrap().join("\n");
            assert!(
                !said.contains("admintoken") && !said.contains("pw"),
                "{said}"
            );
            done.map(|()| said).map_err(|e| format!("{e:#}"))
        };
        let admins = || forge.admins.borrow().clone();
        let file = &r.door.admin_token;
        let read = || std::fs::read_to_string(file).unwrap();
        let mode = std::fs::metadata(file).unwrap().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(read(), "hgl-v3-tmp-1\nadmintoken\n");
        assert_eq!(go(Step::Mains).unwrap(), "main of o/one is at c1");

        // It stays in the file until the forge has deleted it.
        for refuse in ["user delete", "user list"] {
            forge.refuse.set(refuse);
            assert!(go(Step::Close).is_err());
            assert_eq!((admins().len(), file.exists()), (2, true));
        }
        forge.refuse.set("forget");
        assert!(go(Step::Close).unwrap_err().contains("still works"));
        assert!(file.exists());
        forge.refuse.set("");
        assert!(go(Step::Close).unwrap().contains("are gone"));
        assert_eq!((admins(), file.exists()), (vec!["root1".into()], false));
        assert_eq!(go(Step::Close).unwrap(), "");

        // Killed before the user, before its token, or later: the next run
        // deletes what is there and goes on.
        for (left, there) in [("", false), ("", true), ("admintoken\n", true)] {
            std::fs::write(file, format!("hgl-v3-tmp-0\n{left}")).unwrap();
            std::fs::set_permissions(file, PermissionsExt::from_mode(0o600)).unwrap();
            if there {
                forge.admins.borrow_mut().push("hgl-v3-tmp-0".into());
            }
            assert!(go(Step::Open).unwrap().contains("earlier run"));
            assert_eq!(admins(), ["root1", TEMP]);
            go(Step::Close).unwrap();
        }
        // Killed before it wrote the name: the forge has no administrator of this run.
        for step in [Step::Close, Step::Open] {
            std::fs::write(file, "").unwrap();
            std::fs::set_permissions(file, PermissionsExt::from_mode(0o600)).unwrap();
            go(step).unwrap();
            assert_eq!(file.exists(), step == Step::Open);
        }
        go(Step::Close).unwrap();
        // The forge makes the user or the token not: nothing stays either.
        for refuse in ["user create", "generate-access-token"] {
            forge.refuse.set(refuse);
            assert!(go(Step::Open).is_err());
            assert!(go(Step::Close).unwrap().contains("are gone"));
            assert_eq!((admins().len(), file.exists()), (1, false));
        }
        forge.refuse.set("");

        // No other user is ever deleted, and no other file read or removed.
        std::fs::write(file, "root1\nadmintoken\n").unwrap();
        for mode in [0o600, 0o644] {
            std::fs::set_permissions(file, PermissionsExt::from_mode(mode)).unwrap();
            for step in [Step::Open, Step::Close] {
                assert!(go(step).unwrap_err().contains("not this command's"));
            }
            assert_eq!((admins().len(), file.exists()), (1, true));
        }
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
        // One that somebody gave the sight of every repository. An undo still works.
        let mail = "v3-lander@v3.invalid";
        let open = json!({"email": mail, "is_admin": false, "restricted": false});
        forge.users.borrow_mut().insert("v3-lander".into(), open);
        assert!(refused(&r).contains("v3-lander is not restricted any more"));
        let step = Step::Undo;
        Request { step, ..r.clone() }.run(&forge).unwrap();
        forge.writes.take();
        forge.users.borrow_mut().clear();
        let mut one = r.clone();
        one.adaptor.name = "V3-Lander".into();
        assert!(refused(&one).contains("three users"));
        let mut one = r.clone();
        one.worker.name = "V3-Forge".into();
        assert!(refused(&one).contains("three users"));
        let mut reads = r.clone();
        reads.worker.repositories.push("o/none".into());
        assert!(refused(&reads).contains("has no o/none, which builds read"));
        forge.rule.borrow_mut()["enable_push_whitelist"] = false.into();
        assert!(refused(&r).contains("names no users"));
        forge.rule.replace(Value::Null);
        assert!(refused(&r).contains("not protected"));
        let none = Request {
            door: Door {
                admin_token: "/none/admin.token".into(),
                ..r.door.clone()
            },
            ..r.clone()
        };
        assert!(refused(&none).contains("no administrator"));
        // One of those who push main today could not: named before any change.
        forge.rule.replace(json!({
            "enable_push": true, "enable_push_whitelist": true,
            "push_whitelist_usernames": ["v2", "other"],
            "enable_merge_whitelist": true, "merge_whitelist_usernames": ["v2"],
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
