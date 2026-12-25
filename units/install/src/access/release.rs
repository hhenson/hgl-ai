//! What the unit release needs on the forge (hgl-ai#4347): a user of its own, which may
//! push the release tags and the `main` of the repositories that change on GitHub first,
//! and a protection of those tags, so that nobody but it and the owner makes one.
use super::*;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Step {
    /// Make this run's temporary administrator.
    Open,
    /// Look only.
    Check,
    /// The user, its rights in each repository and the protection of the tags.
    Grant,
    /// Delete this run's temporary administrator, and its token with it.
    Close,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub step: Step,
    pub door: Door,
    pub main: String,
    /// The unit's own user. It writes where it pushes a tag or `main`.
    pub user: User,
    /// The owner's user, who may make a release tag too.
    pub owner: String,
    /// What a release tag begins with before its number, for each released repository.
    pub tags: BTreeMap<String, String>,
    /// Where the unit's user may push `main`.
    pub mains: Vec<String>,
}

/// The names that the forge protects: each that begins as a version does, with the prefix of
/// the repository's own tags, or with the `v` of earlier ones. The forge takes a name between
/// two slashes as a regular expression.
pub fn pattern(prefix: &str) -> String {
    let own = regex::escape(prefix);
    match prefix {
        "" | "v" => "/^v?[0-9]/".into(),
        _ => format!("/^({own}|v)?[0-9]/"),
    }
}

/// Whether no release tag can have a name of the protection `other`. Only a plain beginning
/// says so: what a pattern of another form covers is not worked out here.
fn elsewhere(other: &str, prefix: &str) -> bool {
    let Some(first) = other.chars().next() else {
        return false;
    };
    first.is_ascii_alphabetic() && first != 'v' && !prefix.starts_with(first)
}

pub(super) struct Rule {
    id: u64,
    pub(super) pattern: String,
    pub(super) users: Vec<String>,
    teams: Vec<String>,
}

impl Api<'_> {
    /// Who may make which tags of `repo`. An answer that does not say it is an error, and
    /// never no rule: rights are given by what is not in here.
    pub(super) fn tag_rules(&self, repo: &str) -> Result<Vec<Rule>> {
        let rules = self.get(&format!("/repos/{repo}/tag_protections"))?;
        let rules = rules.with_context(|| {
            format!("the forge has no {repo}, or it is too old to protect tags by its API")
        })?;
        let read = |rule: &Value| {
            let names = |key: &str| -> Option<Vec<String>> {
                let all = rule[key].as_array()?.iter();
                all.map(|n| n.as_str().map(str::to_owned)).collect()
            };
            Some(Rule {
                id: rule["id"].as_u64()?,
                pattern: rule["name_pattern"].as_str()?.into(),
                users: names("whitelist_usernames")?,
                teams: names("whitelist_teams")?,
            })
        };
        let rules = rules.as_array().map(|all| all.iter().map(read).collect());
        rules.flatten().with_context(|| {
            format!("the forge shows the tag protections of {repo} in an unknown form")
        })
    }
}

impl Request {
    fn may_tag(&self, name: &str) -> bool {
        same(name, &self.owner) || same(name, &self.user.name)
    }

    /// The protection of the release tags of `repo`, if it is there. The forge lets a user
    /// push a tag that one of several matching rules allows it, so any other rule that could
    /// cover a release tag may name no further user.
    fn tag_rule(&self, api: &Api, repo: &str, prefix: &str) -> Result<Option<Rule>> {
        let mut own = None;
        for rule in api.tag_rules(repo)? {
            if rule.pattern == pattern(prefix) {
                // One that matches is enough for the forge, so the other could let in more.
                ensure!(
                    own.is_none(),
                    "{repo} has two tag protections {:?}, and either one alone lets its users \
                     make release tags. Remove one of them on the forge",
                    rule.pattern
                );
                own = Some(rule);
                continue;
            }
            let further: Vec<_> = rule
                .users
                .iter()
                .filter(|n| !self.may_tag(n))
                .chain(&rule.teams)
                .map(String::as_str)
                .collect();
            ensure!(
                further.is_empty() || elsewhere(&rule.pattern, prefix),
                "the tag protection {:?} of {repo} lets {} make tags, and it may cover a \
                 release tag. Take them off it, or give it a pattern that begins with another \
                 letter",
                rule.pattern,
                further.join(", ")
            );
        }
        Ok(own)
    }

    fn is_exact(&self, rule: &Rule) -> bool {
        rule.teams.is_empty() && rule.users.len() == 2 && rule.users.iter().all(|n| self.may_tag(n))
    }

    /// Refuse where the user could move a `main` that is not its to move.
    fn mains_are_safe(&self, api: &Api, repo: &str) -> Result<Value> {
        let (_, rule) = api.rule(repo, &self.main)?;
        if !self.mains.contains(&repo.to_owned()) {
            kept_out(repo, &self.main, &rule, &[&self.user.name])?;
        }
        Ok(rule)
    }

    /// Where the user may write and the list does not say so, such as after a change of it.
    fn too_much(&self, api: &Api) -> Result<Vec<String>> {
        let all = api.visible_to(Some(&self.user.name))?;
        let all = all.context("the forge does not say what its user may see")?;
        let listed = |repo: &str| self.user.writes.iter().any(|r| same(r, repo));
        Ok(all
            .into_iter()
            .filter(|(repo, may)| (may.push || may.admin) && !listed(repo))
            .map(|(repo, _)| repo)
            .collect())
    }

    fn check(&self, api: &Api) -> Result<()> {
        let name = &self.user.name;
        ensure!(
            !same(name, &self.owner),
            "the unit release and the owner need two users"
        );
        let owner = api.get(&format!("/users/{}", self.owner))?;
        owner.with_context(|| format!("the forge has no user {}", self.owner))?;
        let there = api.made(&self.user, Role::Release, false)?;
        report!(
            "forge user {name}: {}",
            match (there, self.user.has_token) {
                (true, true) => "is there with its token",
                (true, false) => "is there and gets a token",
                _ => "will be made with a token",
            }
        );
        for repo in &self.user.writes {
            let rule = self.mains_are_safe(api, repo)?;
            if self.mains.contains(repo) {
                let users = names(&rule);
                let state = match users.iter().any(|n| same(n, name)) {
                    true => "already may push it",
                    false => "will be added",
                };
                let main = &self.main;
                report!(
                    "{main} of {repo}: {} may push it, {name} {state}",
                    users.join(", ")
                );
            }
        }
        for (repo, prefix) in &self.tags {
            let state = match self.tag_rule(api, repo, prefix)? {
                None => "will be protected".into(),
                Some(rule) if self.is_exact(&rule) => "are protected".into(),
                Some(rule) => format!("are protected for {}, which changes", shown(&rule)),
            };
            report!("release tags of {repo}, {}: {state}", pattern(prefix));
        }
        for repo in &self.user.repositories {
            let there = api.get(&format!("/repos/{repo}"))?;
            there.with_context(|| format!("the forge has no {repo}, which the list names"))?;
        }
        if there {
            for repo in self.too_much(api)? {
                report!("{name} may write in {repo}, which the list does not say. That goes");
            }
        }
        Ok(())
    }

    /// Protect the release tags of `repo`, and read the rule back.
    fn protect(&self, api: &Api, repo: &str, prefix: &str) -> Result<()> {
        let path = format!("/repos/{repo}/tag_protections");
        let pattern = pattern(prefix);
        let rule = self.tag_rule(api, repo, prefix)?;
        if rule.as_ref().is_some_and(|rule| self.is_exact(rule)) {
            return Ok(());
        }
        let body = json!({
            "name_pattern": pattern,
            "whitelist_usernames": [self.owner, self.user.name],
            "whitelist_teams": [],
        });
        match &rule {
            Some(rule) => api.send("PATCH", &format!("{path}/{}", rule.id), &body)?,
            None => api.send("POST", &path, &body)?,
        }
        let now = self.tag_rule(api, repo, prefix)?;
        ensure!(
            now.is_some_and(|rule| self.is_exact(&rule)),
            "the forge did not store who may make the release tags of {repo}"
        );
        let before = rule.map_or("everyone who may write".into(), |rule| shown(&rule));
        report!(
            "only {} and {} may make tags {pattern} of {repo}. Before: {before}",
            self.owner,
            self.user.name
        );
        Ok(())
    }

    /// Let the user push `main` of `repo`. Nobody else changes.
    fn allow_main(&self, api: &Api, repo: &str) -> Result<()> {
        let (path, rule) = api.rule(repo, &self.main)?;
        let (old, name) = (names(&rule), &self.user.name);
        if old.iter().any(|n| same(n, name)) {
            return Ok(());
        }
        let mut new = old.clone();
        new.push(name.clone());
        api.send("PATCH", &path, &json!({ "push_whitelist_usernames": new }))?;
        let mut now = names(&api.rule(repo, &self.main)?.1);
        now.sort();
        new.sort();
        let main = &self.main;
        ensure!(
            now == new,
            "the forge did not store who may push {main} of {repo}"
        );
        report!(
            "{name} may now push {main} of {repo}. Before: {}",
            old.join(", ")
        );
        Ok(())
    }

    /// Ask the forge as the user itself what it may do with `main`.
    fn moves_main(&self, api: &Api, repo: &str) -> Result<[bool; 2]> {
        let path = format!("/repos/{repo}/branches/{}", self.main);
        let branch = api
            .get_as(Some(&self.user.name), &path)?
            .unwrap_or_default();
        match (&branch["user_can_push"], &branch["user_can_merge"]) {
            (Value::Bool(push), Value::Bool(merge)) if branch["protected"] == true => {
                Ok([*push, *merge])
            }
            _ => bail!(
                "the forge does not say who may push {} of {repo}",
                self.main
            ),
        }
    }

    fn grant(&self, sys: &dyn System, api: &Api) -> Result<()> {
        let name = &self.user.name;
        if !api.made(&self.user, Role::Release, false)? {
            self.door.make(sys, name, Role::Release)?;
        }
        for repo in self.too_much(api)? {
            api.permission(&repo, name, "read")?;
        }
        for repo in &self.user.repositories {
            if !self.user.writes.contains(repo) {
                api.permission(repo, name, "read")?;
                continue;
            }
            // Read again, right before the right to write.
            self.mains_are_safe(api, repo)?;
            api.permission(repo, name, "write")?;
            let done = (|| {
                // The forge names in a protection only those who can read the repository.
                if let Some(prefix) = self.tags.get(repo) {
                    self.protect(api, repo, prefix)?;
                }
                let own = self.mains.contains(repo);
                if own {
                    self.allow_main(api, repo)?;
                }
                let [push, merge] = self.moves_main(api, repo)?;
                let main = &self.main;
                ensure!(
                    push || !own,
                    "the forge does not let {name} push {main} of {repo}"
                );
                ensure!(
                    own || !(push || merge),
                    "the forge lets {name} move {main} of {repo}, which its protection does \
                     not say"
                );
                Ok(())
            })();
            if let Err(e) = done {
                return Err(match api.permission(repo, name, "read") {
                    Ok(()) => anyhow!("{e:#}. {name} may not write in {repo} now"),
                    Err(left) => anyhow!("{e:#}. {name} MAY STILL WRITE in {repo}: {left:#}"),
                });
            }
        }
        Ok(())
    }

    pub fn run(&self, sys: &dyn System) -> Result<()> {
        match self.step {
            Step::Open => self.door.open(sys, false),
            Step::Close => self.door.close(sys),
            Step::Check => self.check(&self.door.api(sys)?),
            Step::Grant => self.grant(sys, &self.door.api(sys)?),
        }
    }
}

fn shown(rule: &Rule) -> String {
    let all: Vec<_> = rule.users.iter().chain(&rule.teams).cloned().collect();
    match all.is_empty() {
        true => "nobody".into(),
        false => all.join(", "),
    }
}

#[cfg(test)]
mod tests {
    use super::{super::tests::door, *};
    use crate::sys::{Input, Output};
    use hgl_ai_kit::testing::hub_process::OwnedDir;
    use std::cell::{Cell, RefCell};

    /// Forgejo's API as this step uses it, played: users, members, the protections of main
    /// and of the tags. It tells a user what it may do with main as Forgejo works it out.
    struct Forge {
        users: RefCell<BTreeMap<String, Value>>,
        members: RefCell<BTreeMap<(String, String), String>>,
        mains: RefCell<BTreeMap<String, Value>>,
        tags: RefCell<BTreeMap<String, Vec<Value>>>,
        /// Each change, in order.
        writes: RefCell<Vec<String>>,
        /// What it answers with an error.
        refuse: Cell<&'static str>,
        /// It says that everyone may push main, whatever the protection names.
        open: Cell<bool>,
        admins: RefCell<Vec<String>>,
    }

    fn main_rule(users: &[&str]) -> Value {
        json!({
            "enable_push": true, "enable_push_whitelist": true,
            "push_whitelist_usernames": users,
            "enable_merge_whitelist": true, "merge_whitelist_usernames": ["owner"],
        })
    }

    impl Forge {
        fn new() -> Self {
            let repos = ["o/one", "o/two", "o/tap", "o/spec"];
            Self {
                users: RefCell::new([("owner".into(), json!({"login": "owner"}))].into()),
                members: Default::default(),
                mains: RefCell::new(repos.map(|r| (r.into(), main_rule(&["owner"]))).into()),
                tags: RefCell::new(repos.map(|r| (r.into(), vec![])).into()),
                writes: Default::default(),
                refuse: Default::default(),
                open: Default::default(),
                admins: Default::default(),
            }
        }

        fn may(&self, repo: &str, user: &str) -> String {
            let key = (repo.to_owned(), user.to_owned());
            self.members.borrow().get(&key).cloned().unwrap_or_default()
        }

        /// Whether the forge takes a tag of this user, as its pre-receive hook decides it.
        fn takes_tag(&self, repo: &str, user: &str, tag: &str) -> bool {
            let rules = &self.tags.borrow()[repo];
            let mut allowed = true;
            for rule in rules {
                let pattern = rule["name_pattern"].as_str().unwrap();
                let pattern = pattern.trim_matches('/');
                if regex::Regex::new(pattern).unwrap().is_match(tag) {
                    allowed = listed(rule, "whitelist_usernames")
                        .iter()
                        .any(|u| u == user);
                    if allowed {
                        break;
                    }
                }
            }
            allowed
        }

        fn answer(&self, who: Option<&str>, method: &str, path: &str, body: Value) -> (u16, Value) {
            let gone = (404, Value::Null);
            let refused = self.refuse.get();
            if !refused.is_empty() && format!("{method} {path}").contains(refused) {
                return (500, Value::Null);
            }
            if method != "GET" {
                self.writes.borrow_mut().push(format!("{method} {path}"));
            }
            let (path, query) = path.split_once('?').unwrap_or((path, ""));
            if path == "/user" {
                let there = !self.admins.borrow().is_empty();
                return (if there { 200 } else { 401 }, json!({"is_admin": there}));
            }
            if let Some(name) = path.strip_prefix("/users/") {
                return self
                    .users
                    .borrow()
                    .get(name)
                    .map_or(gone, |u| (200, u.clone()));
            }
            if path == "/repos/search" {
                let who = who.expect("asked as the user");
                let members = self.members.borrow();
                let rows = members.iter().filter(|((_, user), _)| user == who);
                let rows: Vec<_> = rows
                    .map(|((repo, _), may)| {
                        json!({"full_name": repo, "permissions": {"push": may == "write"}})
                    })
                    .collect();
                let first = query.ends_with("page=1");
                return (200, json!({"data": if first { rows } else { vec![] }}));
            }
            let words: Vec<_> = path.trim_start_matches("/repos/").split('/').collect();
            let repo = words[..2].join("/");
            if !self.mains.borrow().contains_key(&repo) {
                return gone;
            }
            match (method, &words[2..]) {
                ("GET", []) => (200, json!({})),
                ("GET", ["collaborators", user, "permission"]) => {
                    (200, json!({"permission": self.may(&repo, user)}))
                }
                ("GET", ["collaborators", user]) => {
                    let there = !self.may(&repo, user).is_empty();
                    (if there { 204 } else { 404 }, Value::Null)
                }
                ("PUT", ["collaborators", user]) => {
                    let may = body["permission"].as_str().unwrap();
                    let key = (repo, user.to_string());
                    self.members.borrow_mut().insert(key, may.into());
                    (204, Value::Null)
                }
                ("GET", ["branches", "main"]) => {
                    let user = who.expect("asked as the user");
                    let rule = &self.mains.borrow()[&repo];
                    let on = |key: &str| listed(rule, key).iter().any(|u| u == user);
                    let push = self.open.get() || on("push_whitelist_usernames");
                    let merge = on("merge_whitelist_usernames");
                    let say = json!({"protected": true, "user_can_push": push,
                        "user_can_merge": merge});
                    (200, say)
                }
                (_, ["branch_protections", "main"]) => {
                    let mut mains = self.mains.borrow_mut();
                    let rule = mains.get_mut(&repo).unwrap();
                    if rule.is_null() {
                        return gone;
                    }
                    for (key, value) in body.as_object().into_iter().flatten() {
                        rule[key] = value.clone();
                    }
                    (200, rule.clone())
                }
                (method, ["tag_protections", rest @ ..]) => {
                    let mut tags = self.tags.borrow_mut();
                    let rules = tags.get_mut(&repo).unwrap();
                    match (method, rest) {
                        ("GET", []) => {
                            // It names only those who can read the repository.
                            let mut shown = rules.clone();
                            let whole = |r: &&mut Value| r["whitelist_usernames"].is_array();
                            for rule in shown.iter_mut().filter(whole) {
                                let mut users = listed(rule, "whitelist_usernames");
                                users.retain(|u| u == "owner" || !self.may(&repo, u).is_empty());
                                rule["whitelist_usernames"] = json!(users);
                            }
                            (200, json!(shown))
                        }
                        ("POST", []) => {
                            for user in listed(&body, "whitelist_usernames") {
                                if !self.users.borrow().contains_key(&user) {
                                    return (422, Value::Null);
                                }
                            }
                            let mut rule = body;
                            rule["id"] = (rules.len() + 1).into();
                            rules.push(rule);
                            (201, Value::Null)
                        }
                        ("PATCH", [id]) => {
                            let id: usize = id.parse().unwrap();
                            for (key, value) in body.as_object().unwrap() {
                                rules[id - 1][key] = value.clone();
                            }
                            (200, Value::Null)
                        }
                        _ => gone,
                    }
                }
                _ => gone,
            }
        }
    }

    impl System for Forge {
        fn run(&self, cmd: &Cmd) -> std::io::Result<Output> {
            let line = cmd.line();
            assert!(!line.contains("admintoken"));
            if cmd.program != "curl" {
                let at = cmd.args.iter().position(|a| a == "--username");
                let name = at.map(|at| cmd.args[at + 1].clone());
                let out = if line.ends_with(" user list --admin") {
                    let rows = self.admins.borrow();
                    let rows = rows.iter().map(|n| format!("4 {n} {n}@v3.invalid true\n"));
                    format!("ID Username Email IsActive\n{}", rows.collect::<String>())
                } else if line.contains(" user delete ") {
                    self.admins.borrow_mut().clear();
                    String::new()
                } else if line.contains(" generate-access-token ") {
                    "admintoken\n".into()
                } else if line.contains(" --admin ") {
                    self.admins.borrow_mut().push(name.unwrap());
                    String::new()
                } else {
                    assert!(line.contains(" --restricted"), "{line}");
                    let name = name.unwrap();
                    let at = cmd.args.iter().position(|a| a == "--email").unwrap();
                    let user = json!({"email": cmd.args[at + 1],
                        "is_admin": false, "restricted": true});
                    self.users.borrow_mut().insert(name, user);
                    String::new()
                };
                return Ok(Output::success(out));
            }
            let Input::Secret(text) = &cmd.input else {
                panic!("no request")
            };
            let text = std::str::from_utf8(text).unwrap();
            assert!(text.contains("Authorization: token admintoken"));
            let get = |key: &str| {
                let line = text.lines().find_map(|l| l.strip_prefix(key));
                line.map(|l| serde_json::from_str::<String>(l.trim_start_matches(" = ")).unwrap())
            };
            let sudo = text
                .lines()
                .find_map(|l| l.strip_prefix("header = \"Sudo: "));
            let url = get("url").unwrap();
            let body = get("data-raw").map(|b| serde_json::from_str(&b).unwrap());
            let (status, value) = self.answer(
                sudo.map(|s| s.trim_end_matches('"')),
                &get("request").unwrap(),
                url.strip_prefix("http://f/api/v1").unwrap(),
                body.unwrap_or_default(),
            );
            Ok(Output::success(format!("{value}\n{status}")))
        }
    }

    fn setup() -> (OwnedDir, Forge, Request) {
        let dir = OwnedDir::new("release-access").unwrap();
        let text = |all: &[&str]| all.iter().map(|r| r.to_string()).collect::<Vec<_>>();
        let request = Request {
            step: Step::Open,
            door: door(dir.path().join("admin.token")),
            main: "main".into(),
            user: User {
                name: "v3-release".into(),
                repositories: text(&["o/one", "o/two", "o/tap", "o/spec"]),
                writes: text(&["o/one", "o/two", "o/tap"]),
                scopes: "read:user,write:repository".into(),
                has_token: false,
            },
            owner: "owner".into(),
            tags: [("o/one", ""), ("o/two", "rel-")]
                .map(|(r, p)| (r.to_owned(), p.to_owned()))
                .into(),
            mains: text(&["o/tap"]),
        };
        let forge = Forge::new();
        request.run(&forge).unwrap();
        (dir, forge, request)
    }

    fn step(forge: &Forge, r: &Request, step: Step) -> std::result::Result<(), String> {
        let r = Request { step, ..r.clone() };
        r.run(forge).map_err(|e| format!("{e:#}"))
    }

    #[test]
    fn only_the_unit_and_the_owner_make_a_release_tag_and_no_further_main_moves() {
        let (_dir, forge, r) = setup();
        step(&forge, &r, Step::Check).unwrap();
        assert!(forge.writes.borrow().is_empty());
        step(&forge, &r, Step::Grant).unwrap();
        // An agent's user, which may write there, makes other tags alone.
        for (repo, tag, open) in [
            ("o/one", "2026.12.11", false),
            ("o/one", "v0.18.2", false),
            ("o/one", "0.9.42", false),
            ("o/one", "spike/404", true),
            ("o/two", "rel-1.2", false),
            ("o/two", "1.2", false),
            ("o/two", "rel-notes", true),
        ] {
            assert_eq!(forge.takes_tag(repo, "agent", tag), open, "{repo} {tag}");
            for user in ["owner", "v3-release"] {
                assert!(forge.takes_tag(repo, user, tag), "{user} {tag}");
            }
        }
        let mains = forge.mains.borrow();
        assert_eq!(names(&mains["o/tap"]), ["owner", "v3-release"]);
        for repo in ["o/one", "o/two", "o/spec"] {
            assert_eq!(names(&mains[repo]), ["owner"]);
        }
        assert!(forge.tags.borrow()["o/tap"].is_empty());
        assert_eq!(forge.may("o/spec", "v3-release"), "read");
        assert_eq!(forge.may("o/two", "v3-release"), "write");
        drop(mains);
        // A second run finds everything as it is to be.
        forge.writes.borrow_mut().clear();
        step(&forge, &r, Step::Check).unwrap();
        step(&forge, &r, Step::Grant).unwrap();
        assert!(forge.writes.borrow().is_empty(), "{:?}", forge.writes);
        step(&forge, &r, Step::Close).unwrap();
        assert!(forge.admins.borrow().is_empty() && !r.door.admin_token.exists());
    }

    /// The credentials of the workers would push release tags and the tap (hgl-ai#4646).
    #[test]
    fn a_user_of_the_workers_gets_and_loses_nothing() {
        for (mail, why) in [
            ("v3-worker@worker.v3.invalid", "is v3's worker, so"),
            ("v3-worker@lander.v3.invalid", "is v3's lander, so"),
            // An earlier version marked all alike.
            ("v3-worker@v3.invalid", "does not say what it was made for"),
        ] {
            let (_dir, forge, mut r) = setup();
            r.user.name = "v3-worker".into();
            let user = json!({"email": mail, "is_admin": false, "restricted": true});
            forge.users.borrow_mut().insert("v3-worker".into(), user);
            let own = [(("o/work".into(), "v3-worker".into()), "write".into())];
            forge.members.replace(own.clone().into());
            for at in [Step::Check, Step::Grant] {
                let said = step(&forge, &r, at).unwrap_err();
                assert!(said.contains(why), "{said}");
                assert!(forge.writes.borrow().is_empty(), "{said}");
            }
            assert_eq!(*forge.members.borrow(), own.into());
        }
        // Once it says that it is the release's, the run goes on.
        let (_dir, forge, r) = setup();
        let user = json!({"email": "v3-release@release.v3.invalid", "restricted": true});
        forge.users.borrow_mut().insert("v3-release".into(), user);
        step(&forge, &r, Step::Check).unwrap();
        step(&forge, &r, Step::Grant).unwrap();
    }

    #[test]
    fn a_run_that_stops_after_any_change_is_ended_by_the_next() {
        for stop in [
            "PUT /repos/o/one/",
            "POST /repos/o/one/tag",
            "POST /repos/o/two/tag",
            "PATCH /repos/o/tap/",
            "PUT /repos/o/spec/",
        ] {
            let (_dir, forge, r) = setup();
            forge.refuse.set(stop);
            step(&forge, &r, Step::Grant).unwrap_err();
            forge.refuse.set("");
            step(&forge, &r, Step::Grant).unwrap();
            assert!(!forge.takes_tag("o/two", "agent", "rel-1"), "{stop}");
            assert_eq!(
                names(&forge.mains.borrow()["o/tap"]),
                ["owner", "v3-release"]
            );
        }
    }

    #[test]
    fn a_rule_that_lets_others_make_a_release_tag_is_named_before_any_change() {
        let rule = |pattern: &str, users: &[&str], teams: &[&str]| {
            json!({"id": 1, "name_pattern": pattern, "whitelist_usernames": users,
                "whitelist_teams": teams})
        };
        for (pattern, users, teams, fits) in [
            ("*", &["owner", "agent"][..], &[][..], false),
            ("/^20/", &["agent"], &[], false),
            ("[0-9]*", &["owner"], &["bots"], false),
            ("v*", &["agent"], &[], false),
            // It only takes rights away, or no release tag begins so.
            ("*", &["owner"], &[], true),
            ("spike/*", &["agent"], &["bots"], true),
        ] {
            let (_dir, forge, r) = setup();
            forge
                .members
                .borrow_mut()
                .insert(("o/one".into(), "agent".into()), "write".into());
            forge
                .tags
                .borrow_mut()
                .insert("o/one".into(), vec![rule(pattern, users, teams)]);
            let said = step(&forge, &r, Step::Check);
            assert_eq!(said.is_ok(), fits, "{pattern}: {said:?}");
            if let Err(why) = said {
                assert!(why.contains("may cover a release tag"), "{why}");
                step(&forge, &r, Step::Grant).unwrap_err();
                assert!(forge.tags.borrow()["o/one"].len() == 1, "{pattern}");
                // Refused after the right to write, so that is gone again.
                assert_ne!(forge.may("o/one", "v3-release"), "write");
            }
        }
        // Either one of two with the own pattern lets its users make the tags, in any order.
        let own = |id: u64, users: &[&str]| {
            json!({"id": id, "name_pattern": pattern(""), "whitelist_usernames": users,
                "whitelist_teams": []})
        };
        let exact = ["owner", "v3-release"];
        for users in [[&["agent"][..], &exact], [&exact, &["agent"]]] {
            let (_dir, forge, r) = setup();
            let rules = vec![own(1, users[0]), own(2, users[1])];
            forge.tags.borrow_mut().insert("o/one".into(), rules);
            let why = step(&forge, &r, Step::Check).unwrap_err();
            assert!(why.contains("two tag protections"), "{why}");
            assert!(forge.writes.borrow().is_empty());
        }
        // `rel-` is the beginning of the second one's tags.
        assert!(elsewhere("rel*", "") && !elsewhere("rel*", "rel-") && !elsewhere("", ""));
    }

    #[test]
    fn a_rule_that_the_forge_does_not_show_whole_is_no_rule_of_nobody() {
        let whole = json!({"id": 1, "name_pattern": "v*", "whitelist_usernames": [],
            "whitelist_teams": []});
        for key in [
            "id",
            "name_pattern",
            "whitelist_usernames",
            "whitelist_teams",
        ] {
            let (_dir, forge, r) = setup();
            let mut rule = whole.clone();
            rule[key] = json!({});
            forge.tags.borrow_mut().insert("o/tap".into(), vec![rule]);
            let mut r = r.clone();
            r.tags.insert("o/tap".into(), "".into());
            let why = step(&forge, &r, Step::Check).unwrap_err();
            assert!(why.contains("of o/tap in an unknown form"), "{key}: {why}");
            assert!(forge.writes.borrow().is_empty());
        }
    }

    #[test]
    fn the_rule_of_the_release_tags_names_nobody_else_afterwards() {
        let (_dir, forge, r) = setup();
        forge
            .members
            .borrow_mut()
            .insert(("o/one".into(), "agent".into()), "write".into());
        let rule = json!({"id": 1, "name_pattern": pattern(""), "whitelist_teams": ["bots"],
            "whitelist_usernames": ["owner", "agent"]});
        forge.tags.borrow_mut().insert("o/one".into(), vec![rule]);
        assert!(forge.takes_tag("o/one", "agent", "1.0"));
        step(&forge, &r, Step::Check).unwrap();
        step(&forge, &r, Step::Grant).unwrap();
        assert!(!forge.takes_tag("o/one", "agent", "1.0"));
        let tags = forge.tags.borrow();
        assert_eq!(tags["o/one"].len(), 1);
        assert_eq!(tags["o/one"][0]["whitelist_teams"], json!([]));
    }

    #[test]
    fn a_main_that_the_user_could_move_stops_the_run_and_takes_its_right_away() {
        let refused = |change: &dyn Fn(&Forge, &mut Request), why: &str| {
            let (_dir, forge, mut r) = setup();
            change(&forge, &mut r);
            let said = step(&forge, &r, Step::Check).unwrap_err();
            assert!(said.contains(why), "{said}");
            assert!(forge.writes.borrow().is_empty(), "{why}");
        };
        let main = |repo: &'static str, key: &'static str, value: Value| {
            move |forge: &Forge, _: &mut Request| {
                forge.mains.borrow_mut().get_mut(repo).unwrap()[key] = value.clone();
            }
        };
        let ours = json!(["owner", "V3-Release"]);
        refused(
            &main("o/one", "push_whitelist_usernames", ours.clone()),
            "must not push it",
        );
        refused(
            &main("o/two", "merge_whitelist_usernames", ours),
            "must not merge",
        );
        refused(
            &main("o/one", "enable_merge_whitelist", false.into()),
            "no merge whitelist",
        );
        refused(
            &main("o/tap", "enable_push_whitelist", false.into()),
            "names no users",
        );
        refused(
            &|forge, _| {
                forge.mains.borrow_mut().insert("o/tap".into(), Value::Null);
            },
            "not protected",
        );
        refused(&|_, r| r.owner = "nobody".into(), "no user nobody");
        refused(&|_, r| r.owner = "V3-release".into(), "two users");
        refused(
            &|_, r| r.user.repositories.push("o/none".into()),
            "has no o/none",
        );
        refused(&|_, r| r.user.has_token = true, "no such user");
        refused(
            &|forge, _| {
                let user = json!({"email": "person@example.com", "restricted": true});
                forge.users.borrow_mut().insert("v3-release".into(), user);
            },
            "not made by this command",
        );
        // What the forge says of the user itself counts, and not the rule alone.
        let (_dir, forge, r) = setup();
        forge.open.set(true);
        let said = step(&forge, &r, Step::Grant).unwrap_err();
        assert!(said.contains("may not write in o/one now"), "{said}");
        assert_eq!(forge.may("o/one", "v3-release"), "read");
        assert_eq!(forge.may("o/two", "v3-release"), "");
    }

    #[test]
    fn a_repository_that_left_the_list_is_only_read() {
        let (_dir, forge, mut r) = setup();
        step(&forge, &r, Step::Grant).unwrap();
        r.user.writes.retain(|repo| repo != "o/two");
        r.user.repositories.retain(|repo| repo != "o/two");
        r.tags.remove("o/two");
        step(&forge, &r, Step::Check).unwrap();
        assert_eq!(forge.may("o/two", "v3-release"), "write");
        step(&forge, &r, Step::Grant).unwrap();
        assert_eq!(forge.may("o/two", "v3-release"), "read");
        // Its release tags stay protected.
        assert!(!forge.takes_tag("o/two", "agent", "rel-1"));
    }
}
