//! The protection of a `main` that v2 and v3 share, and what the forge shows beside it
//! (hgl-ai#2674). One write, and that only on what was judged.
use super::*;
use crate::window::holds;

/// The lander's mark, without `refs/`.
const MARK: &str = "lander/mark";

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Step {
    /// Make this run's temporary administrator.
    Open,
    /// Say what the forge has.
    Look,
    /// Change the rule of `main`, and say what the forge has then.
    Write,
    /// Delete this run's temporary administrator, and its token with it.
    Close,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub step: Step,
    pub door: Door,
    pub repo: String,
    pub main: String,
    /// v3's lander, which has to be able to move its mark.
    pub lander: String,
    pub change: Option<Change>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Change {
    /// What the change was judged on.
    pub seen: Seen,
    pub fields: Value,
}

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Seen {
    /// The whole rule of `main`, but for when it was changed.
    pub rule: Value,
    pub main: String,
    pub mark: Option<Mark>,
    /// Whether v3's lander may write in the repository.
    pub may_write: bool,
    /// The newest writer of each status at the head that landed last.
    pub statuses: BTreeMap<String, String>,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mark {
    pub at: String,
    /// It came with a landing (`landing-attempt.v1`). Else it moved alone, as a fence.
    pub lands: bool,
}

fn commit(value: &Value, what: &str) -> Result<String> {
    let sha = value.as_str().unwrap_or_default();
    let full = sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit());
    ensure!(full, "the forge does not say where {what} is");
    Ok(sha.to_owned())
}

impl Request {
    fn rule_path(&self) -> String {
        format!("/repos/{}/branch_protections/{}", self.repo, self.main)
    }

    fn look(&self, api: &Api) -> Result<Seen> {
        let (repo, main) = (&self.repo, &self.main);
        let rule = api.get(&self.rule_path())?;
        let mut rule = rule.with_context(|| format!("{main} of {repo} is not protected"))?;
        let fields = rule.as_object_mut();
        fields
            .with_context(|| format!("the forge shows the rule of {main} in an unknown form"))?
            .remove("updated_at");
        let branch = api.get(&format!("/repos/{repo}/branches/{main}"))?;
        let at = commit(&branch.unwrap_or_default()["commit"]["id"], main)?;
        let path = format!("/repos/{repo}/collaborators/{}/permission", self.lander);
        let may = api.get(&path)?.unwrap_or_default();
        let may = may["permission"].as_str().unwrap_or_default();
        Ok(Seen {
            rule,
            mark: self.mark(api)?,
            may_write: ["write", "admin", "owner"].contains(&may),
            statuses: self.statuses(api, &at)?,
            main: at,
        })
    }

    /// A mark that cannot be read is an error, and never none.
    fn mark(&self, api: &Api) -> Result<Option<Mark>> {
        let repo = &self.repo;
        let Some(found) = api.get(&format!("/repos/{repo}/git/refs/{MARK}"))? else {
            return Ok(None);
        };
        // The forge gives one alone as it is, and several that begin so as a list.
        let one = [found.clone()];
        let refs = found.as_array().map_or(&one[..], Vec::as_slice);
        let name = format!("refs/{MARK}");
        let Some(own) = refs.iter().find(|r| r["ref"] == name.as_str()) else {
            return Ok(None);
        };
        let at = commit(&own["object"]["sha"], "v3's mark")?;
        let made = api.get(&format!("/repos/{repo}/git/commits/{at}"))?;
        let made = made.unwrap_or_default();
        let text = made["commit"]["message"].as_str().unwrap_or_default();
        let stated = text.strip_prefix("lander mark\n\n");
        let stated = stated.and_then(|t| serde_json::from_str::<Value>(t.trim()).ok());
        let stated = stated
            .filter(|s| s["v"] == 1 && s["nonce"].is_string())
            .context("v3's mark states no attempt that this version knows")?;
        Ok(Some(Mark {
            at,
            lands: stated.get("land").is_some(),
        }))
    }

    fn statuses(&self, api: &Api, main: &str) -> Result<BTreeMap<String, String>> {
        let repo = &self.repo;
        let landed = api.get(&format!("/repos/{repo}/git/commits/{main}"))?;
        let landed = landed.context("the forge does not show the commit of main")?;
        let parents = landed["parents"].as_array().map_or(&[][..], Vec::as_slice);
        // A status is of the head that was judged, and not of its merge.
        let head = match parents {
            [_, .., head] => commit(&head["sha"], "the head that landed last")?,
            _ => main.to_owned(),
        };
        let path = format!("/repos/{repo}/commits/{head}/statuses?sort=recentupdate&limit=50");
        let all = api.get(&path)?.unwrap_or_default();
        let mut out = BTreeMap::new();
        for status in all.as_array().into_iter().flatten() {
            let Some(name) = status["context"].as_str() else {
                continue;
            };
            let by = status["creator"]["login"].as_str().unwrap_or("nobody");
            out.entry(name.to_owned()).or_insert_with(|| by.to_owned());
        }
        Ok(out)
    }

    fn write(&self, api: &Api) -> Result<Seen> {
        let change = self.change.as_ref().context("no change")?;
        let (old, now) = (&change.seen, self.look(api)?);
        ensure!(
            now.rule == old.rule && now.main == old.main && now.mark == old.mark,
            "the rule of {}, {0} itself or v3's mark changed after they were checked. Nothing \
             was written",
            self.main
        );
        // An answer can be lost, so only what the forge has afterwards counts.
        let sent = api.send("PATCH", &self.rule_path(), &change.fields);
        let after = self.look(api)?;
        if !holds(&after.rule, &change.fields) {
            sent?;
            bail!("the forge did not store the rule of {}", self.main);
        }
        let own = |key: &String| change.fields.get(key).is_some();
        let rest = |rule: &Value| -> BTreeMap<String, Value> {
            let all = rule.as_object().into_iter().flatten();
            all.filter(|(key, _)| !own(key))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect()
        };
        ensure!(
            rest(&now.rule) == rest(&after.rule),
            "the forge changed more of the rule of {} than it was asked to. See its approvals, \
             signing and file patterns there",
            self.main
        );
        Ok(after)
    }

    pub fn run(&self, sys: &dyn System) -> Result<()> {
        let seen = match self.step {
            Step::Open => return self.door.open(sys, false),
            Step::Close => return self.door.close(sys),
            Step::Look => self.look(&self.door.api(sys)?)?,
            Step::Write => self.write(&self.door.api(sys)?)?,
        };
        let said = serde_json::to_string(&seen)?;
        report!("{said}");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::door;
    use super::*;
    use crate::sys::{Input, Output};
    use hgl_ai_kit::testing::hub_process::OwnedDir;
    use std::{
        cell::{Cell, RefCell},
        os::unix::fs::PermissionsExt,
    };

    /// A forge of one repository. `lose` keeps the answer to a write back, and `drop` the
    /// write itself.
    struct Forge {
        rule: RefCell<Value>,
        main: RefCell<String>,
        mark: RefCell<Value>,
        lose: Cell<bool>,
        drop: Cell<bool>,
        meddles: Cell<bool>,
        writes: Cell<u32>,
    }

    fn sha(c: char) -> String {
        c.to_string().repeat(40)
    }

    impl Forge {
        fn answer(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
            let at = |sha: &str| json!({"commit": {"id": sha}});
            let path = path.strip_prefix("/repos/o/one/").unwrap_or(path);
            match (method, path) {
                ("GET", "/user") => (200, json!({"is_admin": true})),
                ("GET", "branch_protections/main") => {
                    let mut rule = self.rule.borrow().clone();
                    // The forge says when, and nothing rests on it.
                    rule["updated_at"] = self.writes.get().into();
                    (200, rule)
                }
                ("PATCH", "branch_protections/main") => {
                    self.writes.set(self.writes.get() + 1);
                    if !self.drop.get() {
                        let mut rule = self.rule.borrow_mut();
                        for (key, value) in body.unwrap().as_object().unwrap() {
                            rule[key] = value.clone();
                        }
                        if self.meddles.get() {
                            rule["require_signed_commits"] = false.into();
                        }
                    }
                    (if self.lose.get() { 502 } else { 200 }, Value::Null)
                }
                ("GET", "branches/main") => (200, at(&self.main.borrow())),
                ("GET", "collaborators/v3-lander/permission") => {
                    (200, json!({"permission": "write"}))
                }
                ("GET", "git/refs/lander/mark") => match self.mark.borrow().is_null() {
                    true => (404, Value::Null),
                    false => (
                        200,
                        json!([
                            {"ref": "refs/lander/mark2", "object": {"sha": sha('0')}},
                            {"ref": "refs/lander/mark", "object": {"sha": sha('e')}},
                        ]),
                    ),
                },
                ("GET", p) if p == format!("git/commits/{}", sha('e')) => (
                    200,
                    json!({"commit": {"message": format!("lander mark\n\n{}\n", self.mark.borrow())}}),
                ),
                ("GET", p) if p.starts_with("git/commits/") => (
                    200,
                    json!({"parents": [{"sha": sha('a')}, {"sha": sha('b')}]}),
                ),
                ("GET", p) if p.starts_with(&format!("commits/{}/statuses", sha('b'))) => (
                    200,
                    json!([
                        {"context": "gate", "creator": {"login": "v2-bot"}},
                        {"context": "gate", "creator": {"login": "earlier"}},
                    ]),
                ),
                other => panic!("{other:?}"),
            }
        }
    }

    impl System for Forge {
        fn run(&self, cmd: &Cmd) -> std::io::Result<Output> {
            assert_eq!(cmd.program, "curl");
            let Input::Secret(text) = &cmd.input else {
                panic!("no request")
            };
            let text = std::str::from_utf8(text).unwrap();
            let get = |key: &str| {
                let line = text.lines().find_map(|l| l.strip_prefix(key));
                line.map(|l| serde_json::from_str::<String>(l.trim_start_matches(" = ")).unwrap())
            };
            let url = get("url").unwrap();
            let body = get("data-raw").map(|b| serde_json::from_str(&b).unwrap());
            let path = url.strip_prefix("http://f/api/v1").unwrap();
            let (status, value) = self.answer(&get("request").unwrap(), path, body);
            Ok(Output::success(format!("{value}\n{status}")))
        }
    }

    fn setup() -> (OwnedDir, Forge, Request) {
        let dir = OwnedDir::new("window-access").unwrap();
        let admin_token = dir.path().join("admin.token");
        std::fs::write(&admin_token, "hgl-v3-tmp-1\nadmintoken\n").unwrap();
        std::fs::set_permissions(&admin_token, std::fs::Permissions::from_mode(0o600)).unwrap();
        let forge = Forge {
            rule: RefCell::new(json!({
                "push_whitelist_usernames": ["v2-bot"], "required_approvals": 2,
                "require_signed_commits": true, "status_check_contexts": ["gate"],
            })),
            main: RefCell::new(sha('c')),
            mark: RefCell::new(json!({"v": 1, "receiver": "r", "nonce": "n"})),
            lose: Cell::new(false),
            drop: Cell::new(false),
            meddles: Cell::new(false),
            writes: Cell::new(0),
        };
        let request = Request {
            step: Step::Look,
            door: door(admin_token),
            repo: "o/one".into(),
            main: "main".into(),
            lander: "v3-lander".into(),
            change: None,
        };
        (dir, forge, request)
    }

    fn step(forge: &Forge, r: &Request) -> std::result::Result<Seen, String> {
        crate::MESSAGES.set(Some(vec![]));
        let done = r.run(forge);
        let said = crate::MESSAGES.take().unwrap();
        done.map_err(|e| format!("{e:#}"))?;
        assert!(!said[0].contains("admintoken"));
        Ok(serde_json::from_str(&said[0]).unwrap())
    }

    fn change(r: &Request, seen: Seen) -> Request {
        Request {
            step: Step::Write,
            change: Some(Change {
                seen,
                fields: json!({"push_whitelist_usernames": ["v3-lander"]}),
            }),
            ..r.clone()
        }
    }

    #[test]
    fn a_look_has_the_mark_and_who_wrote_the_statuses_of_the_landed_head() {
        let (_dir, forge, r) = setup();
        let seen = step(&forge, &r).unwrap();
        assert_eq!((seen.main, seen.may_write), (sha('c'), true));
        assert_eq!(seen.statuses["gate"], "v2-bot");
        let fence = seen.mark.unwrap();
        assert_eq!((fence.at, fence.lands), (sha('e'), false));
        forge.mark.borrow_mut()["land"] = json!({"pr": 1});
        assert!(step(&forge, &r).unwrap().mark.unwrap().lands);
        // One that says nothing is not taken for a fence.
        forge.mark.replace(json!({"v": 2, "nonce": "n"}));
        assert!(step(&forge, &r).unwrap_err().contains("states no attempt"));
        forge.mark.replace(Value::Null);
        assert_eq!(step(&forge, &r).unwrap().mark, None);
    }

    #[test]
    fn a_change_since_the_check_writes_nothing() {
        let changes: [&dyn Fn(&Forge); 3] = [
            &|f| _ = f.main.replace(sha('d')),
            &|f| f.rule.borrow_mut()["required_approvals"] = 0.into(),
            &|f| _ = f.mark.replace(Value::Null),
        ];
        for meanwhile in changes {
            let (_dir, forge, r) = setup();
            let seen = step(&forge, &r).unwrap();
            meanwhile(&forge);
            let why = step(&forge, &change(&r, seen)).unwrap_err();
            assert!(why.contains("Nothing was written"), "{why}");
            assert_eq!(forge.writes.get(), 0);
        }
    }

    #[test]
    fn a_lost_answer_is_settled_by_what_the_forge_has() {
        let (_dir, forge, r) = setup();
        forge.lose.set(true);
        let seen = step(&forge, &r).unwrap();
        let after = step(&forge, &change(&r, seen.clone())).unwrap();
        assert_eq!(
            listed(&after.rule, "push_whitelist_usernames"),
            ["v3-lander"]
        );
        // What is not this command's stays.
        for key in [
            "required_approvals",
            "require_signed_commits",
            "status_check_contexts",
        ] {
            assert_eq!(after.rule[key], seen.rule[key], "{key}");
        }

        let (_dir, forge, r) = setup();
        let seen = step(&forge, &r).unwrap();
        forge.drop.set(true);
        let why = step(&forge, &change(&r, seen.clone())).unwrap_err();
        assert!(why.contains("did not store"), "{why}");
        forge.lose.set(true);
        let why = step(&forge, &change(&r, seen.clone())).unwrap_err();
        assert!(why.contains("answered 502"), "{why}");
        forge.drop.set(false);
        forge.meddles.set(true);
        let why = step(&forge, &change(&r, seen)).unwrap_err();
        assert!(why.contains("changed more of the rule"), "{why}");
    }
}
