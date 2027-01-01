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
    /// See to it that the administrator of an earlier run is gone.
    Retire,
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
    /// The two landers' users. Each needs the right to write besides its place in the rule.
    pub landers: Vec<String>,
    /// Commits that a stack has judged, which show who writes its statuses.
    pub status_heads: Vec<String>,
    pub change: Option<Change>,
    /// The administrator that `Retire` is for.
    pub earlier: Option<String>,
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
    /// Those of the landers that may write in the repository.
    pub may_write: Vec<String>,
    /// The newest writer of each status, for each of `status_heads`.
    pub statuses: BTreeMap<String, BTreeMap<String, String>>,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mark {
    pub at: String,
    /// The repository's receiver that it was made for.
    pub receiver: String,
    /// It came with a landing. Else it moved alone, as a fence.
    pub lands: bool,
}

/// Before the rule as a look or the first read after a write has it, and before why the rest
/// of that did not go well.
const RULE: &str = "rule: ";
const FAILED: &str = "failed: ";

/// What `Look` and `Write` said: the rule as they read it first, if they came to that, and
/// all that they saw.
pub fn heard(said: &[String]) -> (Option<Value>, Result<Seen>) {
    let rule = said.iter().find_map(|line| line.strip_prefix(RULE));
    let rule = rule.and_then(|rule| serde_json::from_str(rule).ok());
    let seen = || -> Result<Seen> {
        let last = said.last().context("the forge's part said nothing")?;
        if let Some(why) = last.strip_prefix(FAILED) {
            bail!("{why}");
        }
        serde_json::from_str(last).context("the forge's part gave no answer")
    };
    (rule, seen())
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

    fn rule(&self, api: &Api) -> Result<Value> {
        let (repo, main) = (&self.repo, &self.main);
        let rule = api.get(&self.rule_path())?;
        let mut rule = rule.with_context(|| format!("{main} of {repo} is not protected"))?;
        let fields = rule.as_object_mut();
        fields
            .with_context(|| format!("the forge shows the rule of {main} in an unknown form"))?
            .remove("updated_at");
        Ok(rule)
    }

    /// A look that says the rule as soon as it has it, in a line of its own ([`RULE`]). What
    /// goes wrong after that takes nothing from it.
    fn told(&self, api: &Api) -> Result<Seen> {
        let rule = self.rule(api)?;
        report!("{RULE}{rule}");
        self.look(api, rule)
    }

    /// All that goes with this rule.
    fn look(&self, api: &Api, rule: Value) -> Result<Seen> {
        let (repo, main) = (&self.repo, &self.main);
        // The mark first: what it fences is in this `main`, or never will be.
        let mark = self.mark(api)?;
        let branch = api.get(&format!("/repos/{repo}/branches/{main}"))?;
        let at = commit(&branch.unwrap_or_default()["commit"]["id"], main)?;
        let mut may_write = Vec::new();
        for lander in &self.landers {
            let path = format!("/repos/{repo}/collaborators/{lander}/permission");
            let may = api.get(&path)?.unwrap_or_default();
            let may = may["permission"].as_str().unwrap_or_default();
            if ["write", "admin", "owner"].contains(&may) {
                may_write.push(lander.clone());
            }
        }
        let mut statuses = BTreeMap::new();
        for head in &self.status_heads {
            statuses.insert(head.clone(), self.statuses(api, head)?);
        }
        ensure!(self.mark(api)? == mark, "v3's mark moves right now");
        Ok(Seen {
            rule,
            main: at,
            mark,
            may_write,
            statuses,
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
            .filter(|s| {
                let known = [
                    "landing-attempt.v1",
                    "landing-attempt.v2",
                    "landing-attempt.v4",
                    "landing-attempt.v5",
                    "landing-attempt.v6",
                    "landing-attempt.v7",
                    "landing-attempt.v8",
                    "landing-attempt.v9",
                ];
                known.iter().any(|id| {
                    // The schema of v9 leaves it to its reader to count the one member.
                    let one = || {
                        s["land"]["members"]
                            .as_array()
                            .is_some_and(|m| m.len() == 1)
                    };
                    crate::reader::accepts(id, s) && (*id != "landing-attempt.v9" || one())
                })
            })
            .context("v3's mark states no attempt that this version knows")?;
        Ok(Some(Mark {
            at,
            receiver: stated["receiver"].as_str().unwrap_or_default().into(),
            lands: stated.get("land").is_some(),
        }))
    }

    fn statuses(&self, api: &Api, head: &str) -> Result<BTreeMap<String, String>> {
        let mut out = BTreeMap::new();
        for page in 1.. {
            let path = format!(
                "/repos/{}/commits/{head}/statuses?sort=recentupdate&limit=50&page={page}",
                self.repo
            );
            let all = api.get(&path)?.context("the forge has no status_head")?;
            let all = all.as_array().context("the forge lists no statuses")?;
            for status in all {
                let name = status["context"].as_str().context("a status has no name")?;
                let by = status["creator"]["login"].as_str();
                let by = by.with_context(|| format!("the forge does not say who wrote {name}"))?;
                out.entry(name.to_owned()).or_insert_with(|| by.to_owned());
            }
            if all.is_empty() {
                break;
            }
        }
        Ok(out)
    }

    /// Send the change, and say what the forge has then. Its first line says what is known of
    /// the request itself: `unsent: WHY`, or `answered`. With neither it can still be on its
    /// way, whatever the forge shows.
    fn write(&self, sys: &dyn System) -> Result<Option<Seen>> {
        let ready = || -> Result<_> {
            let change = self.change.as_ref().context("no change")?;
            let api = self.door.api(sys)?;
            // A part of a run that was killed would find the next one's administrator here.
            ensure!(
                api.admin.name == self.door.administrator,
                "another run has its administrator here by now. Nothing was written"
            );
            let now = self.look(&api, self.rule(&api)?)?;
            ensure!(
                now == change.seen,
                "the rule of {}, {0} itself, v3's mark, a right to write or a status changed \
                 after they were checked. Nothing was written",
                self.main
            );
            Ok((change, api, now))
        };
        let (change, api, now) = match ready() {
            Ok(ready) => ready,
            Err(e) => {
                report!("unsent: {e:#}");
                return Ok(None);
            }
        };
        // The forge takes no condition with a write, so what holds others off is the lock of
        // root's commands and that both stacks are stopped, their repairs too.
        let sent = api.call("PATCH", &self.rule_path(), Some(&change.fields));
        if matches!(sent, Ok((200..=499, _))) {
            report!("answered");
        }
        let after = self.told(&api)?;
        if !holds(&after.rule, &change.fields) {
            return match sent? {
                (200..=499, _) => Ok(Some(after)),
                (status, _) => bail!("the forge answered {status} to the change of the rule"),
            };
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
            "more of the rule of {} changed than this command asked for. Nothing else was sent, \
             so see on the forge who changed it",
            self.main
        );
        Ok(Some(after))
    }

    pub fn run(&self, sys: &dyn System) -> Result<()> {
        let seen = match self.step {
            Step::Open => return self.door.open(sys, false),
            Step::Close => return self.door.close(sys),
            Step::Retire => {
                let name = self.earlier.as_deref().context("no administrator")?;
                return self.door.retire(sys, name);
            }
            Step::Look => self.door.api(sys).and_then(|api| self.told(&api)).map(Some),
            Step::Write => self.write(sys),
        };
        // An error of this program would take the lines before it along.
        match seen {
            Ok(Some(seen)) => {
                let said = serde_json::to_string(&seen)?;
                report!("{said}");
            }
            Ok(None) => (),
            Err(e) => report!("{FAILED}{e:#}"),
        }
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
        may: Cell<&'static str>,
        gate: Cell<&'static str>,
        asked: RefCell<Vec<String>>,
        /// Whether the last step said that its write had an answer.
        answered: Cell<bool>,
        /// The rule that it said before all the rest.
        first: RefCell<Option<Value>>,
    }

    fn sha(c: char) -> String {
        c.to_string().repeat(40)
    }

    impl Forge {
        fn answer(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
            let at = |sha: &str| json!({"commit": {"id": sha}});
            self.asked.borrow_mut().push(path.to_owned());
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
                    (200, json!({"permission": self.may.get()}))
                }
                ("GET", "collaborators/v2-bot/permission") => (404, Value::Null),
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
                // The one that counts is behind a full page of others.
                ("GET", p) if p.starts_with(&format!("commits/{}/statuses", sha('b'))) => {
                    let of =
                        |name: String, by: &str| json!({"context": name, "creator": {"login": by}});
                    let page = p.rsplit('=').next().unwrap();
                    let rows = match page {
                        "1" => (0..50).map(|n| of(format!("other{n}"), "x")).collect(),
                        "2" => vec![
                            of("gate".into(), self.gate.get()),
                            of("gate".into(), "earlier"),
                        ],
                        _ => vec![],
                    };
                    (200, json!(rows))
                }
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
            mark: RefCell::new(json!({"v": 1, "receiver": "d".repeat(32), "nonce": "n"})),
            lose: Cell::new(false),
            drop: Cell::new(false),
            meddles: Cell::new(false),
            writes: Cell::new(0),
            may: Cell::new("write"),
            gate: Cell::new("v2-bot"),
            asked: Default::default(),
            answered: Default::default(),
            first: Default::default(),
        };
        let request = Request {
            step: Step::Look,
            door: door(admin_token),
            repo: "o/one".into(),
            main: "main".into(),
            landers: vec!["v2-bot".into(), "v3-lander".into()],
            status_heads: vec![sha('b')],
            change: None,
            earlier: None,
        };
        (dir, forge, request)
    }

    fn step(forge: &Forge, r: &Request) -> std::result::Result<Seen, String> {
        crate::MESSAGES.set(Some(vec![]));
        let done = r.run(forge);
        let said = crate::MESSAGES.take().unwrap();
        done.map_err(|e| format!("{e:#}"))?;
        assert!(!said.concat().contains("admintoken"));
        let (rule, seen) = heard(&said);
        forge.first.replace(rule);
        forge.answered.set(said[0] == "answered");
        if said[0].starts_with("unsent: ") {
            return Err(said[0].clone());
        }
        seen.map_err(|e| format!("{e:#}"))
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
    fn a_look_reads_the_mark_before_main_and_every_page_of_the_statuses() {
        let (_dir, forge, r) = setup();
        let seen = step(&forge, &r).unwrap();
        assert_eq!(seen.main, sha('c'));
        assert_eq!(seen.may_write, ["v3-lander"]);
        let asked = forge.asked.borrow().clone();
        let first = |what: &str| asked.iter().position(|p| p.contains(what)).unwrap();
        assert!(first("lander/mark") < first("branches/main"));
        assert_eq!(seen.statuses[&sha('b')]["gate"], "v2-bot");
        let fence = seen.mark.unwrap();
        assert_eq!((fence.at, fence.lands), (sha('e'), false));
        assert_eq!(fence.receiver, "d".repeat(32));
        // JSON constants compare numbers by value, as in the kit.
        forge.mark.borrow_mut()["v"] = json!(1.0);
        assert!(!step(&forge, &r).unwrap().mark.unwrap().lands);
        forge.mark.borrow_mut()["land"] = json!({
            "pr": 1, "base": sha('a'), "head": sha('b'), "visit": "f".repeat(64),
            "by": "override",
        });
        assert!(step(&forge, &r).unwrap().mark.unwrap().lands);
        // A train is a landing too.
        let train =
            include_str!("../../../../contracts/lander/landing-attempt.v2.examples/ok/train.json");
        let train: Value = serde_json::from_str(train).unwrap();
        forge.mark.replace(train.clone());
        let mark = step(&forge, &r).unwrap().mark.unwrap();
        assert!(mark.lands);
        assert_eq!(mark.receiver, train["receiver"].as_str().unwrap());
        forge.mark.borrow_mut()["v"] = json!(2.0);
        let mark = step(&forge, &r).unwrap().mark.unwrap();
        assert!(mark.lands);
        assert_eq!(mark.receiver, "454349e422f05297191ead13e21d3db5");
        // One that says nothing is not taken for a fence.
        let mut later = train.clone();
        later["v"] = 3.into();
        let mut float = train.clone();
        float["v"] = json!(3.0);
        let mut empty = train;
        empty.as_object_mut().unwrap().remove("land");
        for unknown in [later, float, empty, json!({"v": 2, "nonce": "n"})] {
            forge.mark.replace(unknown);
            assert!(step(&forge, &r).unwrap_err().contains("states no attempt"));
        }
        forge.mark.replace(Value::Null);
        assert_eq!(step(&forge, &r).unwrap().mark, None);
    }

    #[test]
    fn a_unit_train_is_a_landing_and_needs_its_gate() {
        let (_dir, forge, r) = setup();
        for text in [
            include_str!(
                "../../../../contracts/lander/landing-attempt.v4.examples/ok/one-member.json"
            ),
            include_str!("../../../../contracts/lander/landing-attempt.v4.examples/ok/units.json"),
        ] {
            let train: Value = serde_json::from_str(text).unwrap();
            forge.mark.replace(train.clone());
            let mark = step(&forge, &r).unwrap().mark.unwrap();
            assert!(mark.lands);
            assert_eq!(mark.receiver, train["receiver"].as_str().unwrap());

            // JSON constants compare numbers by value, as in the kit.
            forge.mark.borrow_mut()["v"] = json!(4.0);
            assert!(step(&forge, &r).unwrap().mark.unwrap().lands);
            forge.mark.borrow_mut()["land"]["gate"][0]["verdict"] = Value::Null;
            assert!(step(&forge, &r).unwrap_err().contains("states no attempt"));
        }
    }

    #[test]
    fn scoped_marks_are_landings() {
        let (_dir, forge, r) = setup();
        for text in [
            include_str!(
                "../../../../contracts/lander/landing-attempt.v5.examples/ok/flow-with-waiver.json"
            ),
            include_str!(
                "../../../../contracts/lander/landing-attempt.v5.examples/ok/train-tested-waiver.json"
            ),
            include_str!(
                "../../../../contracts/lander/landing-attempt.v5.examples/ok/units-gate.json"
            ),
            include_str!("../../../../contracts/lander/landing-attempt.v6.examples/ok/rules.json"),
            include_str!("../../../../contracts/lander/landing-attempt.v7.examples/ok/train.json"),
            include_str!("../../../../contracts/lander/landing-attempt.v7.examples/ok/units.json"),
            include_str!(
                "../../../../contracts/lander/landing-attempt.v7.examples/ok/one-member.json"
            ),
            include_str!(
                "../../../../contracts/lander/landing-attempt.v7.examples/ok/waive-gate.json"
            ),
            include_str!(
                "../../../../contracts/lander/landing-attempt.v8.examples/ok/build-only.json"
            ),
            include_str!(
                "../../../../contracts/lander/landing-attempt.v8.examples/ok/later-rules.json"
            ),
            include_str!(
                "../../../../contracts/lander/landing-attempt.v9.examples/ok/one-member.json"
            ),
        ] {
            let attempt: Value = serde_json::from_str(text).unwrap();
            forge.mark.replace(attempt.clone());
            let mark = step(&forge, &r).unwrap().mark.unwrap();
            assert_eq!(mark.at, sha('e'));
            assert_eq!(mark.receiver, attempt["receiver"].as_str().unwrap());
            assert!(mark.lands);

            forge.mark.borrow_mut()["v"] = json!(10);
            assert!(step(&forge, &r).unwrap_err().contains("states no attempt"));
            forge.mark.replace(attempt);
            forge.mark.borrow_mut()["land"]
                .as_object_mut()
                .unwrap()
                .remove("repo");
            assert!(step(&forge, &r).unwrap_err().contains("states no attempt"));
        }
    }

    #[test]
    fn a_scoped_group_of_one_has_one_member_and_no_other_proof() {
        let (_dir, forge, r) = setup();
        let good = include_str!(
            "../../../../contracts/lander/landing-attempt.v9.examples/ok/one-member.json"
        );
        let good: Value = serde_json::from_str(good).unwrap();
        // JSON constants compare numbers by value, as in the kit.
        let mut float = good.clone();
        float["v"] = json!(9.0);
        forge.mark.replace(float);
        assert!(step(&forge, &r).unwrap().mark.unwrap().lands);

        let mut unknown = good;
        unknown["v"] = json!(10);
        let mut refused = vec![unknown];
        for text in [
            include_str!(
                "../../../../contracts/lander/landing-attempt.v9.examples/bad/compile-proof.json"
            ),
            include_str!(
                "../../../../contracts/lander/landing-attempt.v9.examples/bad/empty-members.json"
            ),
            include_str!(
                "../../../../contracts/lander/landing-attempt.v9.examples/bad/explicit-gate.json"
            ),
            include_str!(
                "../../../../contracts/lander/landing-attempt.v9.examples/bad/no-task.json"
            ),
            include_str!(
                "../../../../contracts/lander/landing-attempt.v9.examples/bad/unit-mode.json"
            ),
            include_str!(
                "../../../../contracts/lander/landing-attempt.v9.examples/reader-bad/two-members.json"
            ),
        ] {
            refused.push(serde_json::from_str(text).unwrap());
        }
        for mark in refused {
            forge.mark.replace(mark);
            assert!(step(&forge, &r).unwrap_err().contains("states no attempt"));
        }
    }

    #[test]
    fn a_change_since_the_check_writes_nothing() {
        let changes: [&dyn Fn(&Forge); 5] = [
            &|f| _ = f.main.replace(sha('d')),
            &|f| f.rule.borrow_mut()["required_approvals"] = 0.into(),
            &|f| _ = f.mark.replace(Value::Null),
            &|f| f.may.set("read"),
            &|f| f.gate.set("stranger"),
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
    fn a_part_of_an_earlier_run_does_not_write_as_the_next_ones_administrator() {
        let (_dir, forge, r) = setup();
        let mut late = change(&r, step(&forge, &r).unwrap());
        late.door.administrator = "hgl-v3-tmp-0".into();
        let why = step(&forge, &late).unwrap_err();
        assert!(why.starts_with("unsent: another run"), "{why}");
        assert_eq!(forge.writes.get(), 0);
    }

    #[test]
    fn an_administrator_of_an_earlier_run_is_gone_wherever_its_token_was() {
        /// The forge's own list. `keeps`: it does not delete.
        struct Users(RefCell<Vec<&'static str>>, bool);
        impl System for Users {
            fn run(&self, cmd: &Cmd) -> std::io::Result<Output> {
                let line = cmd.line();
                if line.contains(" user delete ") {
                    let keeps = |n: &&str| self.1 || !line.ends_with(n);
                    self.0.borrow_mut().retain(keeps);
                    return Ok(Output::success(""));
                }
                assert!(line.ends_with(" user list --admin"), "{line}");
                let mut out = String::from("ID Username Email IsActive\n");
                for name in self.0.borrow().iter() {
                    out += &format!("4 {name} {name}@v3.invalid true\n");
                }
                Ok(Output::success(out))
            }
        }
        let (_dir, _, r) = setup();
        let retire = |users: &Users, name: &str| {
            let r = Request {
                step: Step::Retire,
                earlier: Some(name.into()),
                ..r.clone()
            };
            r.run(users).map_err(|e| e.to_string())
        };
        let users = Users(RefCell::new(vec!["root1", "hgl-v3-tmp-0"]), false);
        retire(&users, "hgl-v3-tmp-0").unwrap();
        assert_eq!(*users.0.borrow(), ["root1"]);
        // It was gone before.
        retire(&users, "hgl-v3-tmp-0").unwrap();
        retire(&users, "root1").unwrap_err();
        let users = Users(RefCell::new(vec!["hgl-v3-tmp-0"]), true);
        let why = retire(&users, "hgl-v3-tmp-0").unwrap_err();
        assert!(why.contains("did not delete"), "{why}");
    }

    #[test]
    fn a_lost_answer_is_settled_by_what_the_forge_has() {
        let (_dir, forge, r) = setup();
        forge.lose.set(true);
        let seen = step(&forge, &r).unwrap();
        let after = step(&forge, &change(&r, seen.clone())).unwrap();
        // That the forge shows it does not say that the request is over.
        assert!(!forge.answered.get());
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
        // An answer without an effect is an end. The caller sees the rule as it was.
        let after = step(&forge, &change(&r, seen.clone())).unwrap();
        assert_eq!(after, seen);
        assert!(forge.answered.get());
        forge.lose.set(true);
        let why = step(&forge, &change(&r, seen.clone())).unwrap_err();
        assert!(why.contains("answered 502"), "{why}");
        // The rule that was there is said all the same, here and where the read ends badly.
        let first = || {
            let rule = forge.first.take().unwrap();
            listed(&rule, "push_whitelist_usernames")
        };
        assert_eq!(
            first(),
            listed(&forge.rule.borrow(), "push_whitelist_usernames")
        );
        forge.drop.set(false);
        forge.meddles.set(true);
        let why = step(&forge, &change(&r, seen)).unwrap_err();
        assert!(why.contains("more of the rule of main changed"), "{why}");
        assert_eq!(first(), ["v3-lander"]);
        // Nor does a look that fails after it keep the rule back.
        forge.mark.replace(json!({"v": 3}));
        let why = step(&forge, &r).unwrap_err();
        assert!(why.contains("states no attempt"), "{why}");
        assert_eq!(first(), ["v3-lander"]);
    }
}
