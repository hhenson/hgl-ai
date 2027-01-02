//! The answer to `req.lander.check-rules` (contracts/README.md, "Checking landing rules"):
//! what an edit of the rules would break or mend, by this lander's own defaults and the
//! recipes that have landed. It only reads: it takes no lease, writes no document and moves
//! no ref.
use super::*;
use crate::{
    compile_plan::{self, Fault, Faults, Plans},
    flow::landing_row,
    journal::platforms,
    settings::GroupProof,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Mode {
    Ahead,
    Proof,
}

/// What a mode needs. A fault is the same on both sides where mode and need are.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Need {
    Train,
    Flow,
    Plan(String, String),
    /// The steps that the built-in checks are there.
    Checks(String, String),
    /// Each plan of the repository, where none could be read.
    Plans,
}

enum Finding {
    Fault(String),
    /// It is not known: the mode in words, and why.
    Unread(String, String),
}

/// One repository under one of the two documents, with the service's defaults below it.
struct Side {
    train: bool,
    /// Compiling ahead is on. `true`: by the service's entry.
    ahead: Option<bool>,
    /// It asks for the built-in checks too.
    checks: bool,
    /// The group proof is `compile`. `true`: by the service's entry.
    compile: Option<bool>,
    /// The id of a flow row that can land a change there.
    land: Option<String>,
}

impl Side {
    fn of(rules: &Value, host: &Settings, repo: &str) -> Self {
        let rule = |key: &str| rules["lander"][key].get(repo);
        let train = rule("train_repositories").and_then(Value::as_bool);
        let inherited = host.compile_ahead.get(repo);
        Self {
            train: train.unwrap_or_else(|| host.train_repositories.contains(repo)),
            ahead: match rule("compile_ahead") {
                Some(entry) => (entry != "off").then_some(false),
                None => inherited.map(|_| true),
            },
            checks: match rule("compile_ahead") {
                Some(entry) => entry["checks"] == true,
                None => inherited.is_some_and(|entry| entry.checks),
            },
            compile: match rule("group_proof") {
                Some(proof) => (proof == "compile").then_some(false),
                None => (host.group_proof.get(repo) == Some(&GroupProof::Compile)).then_some(true),
            },
            land: landing_row(rules, repo)
                .map(|row| row["id"].as_str().unwrap_or_default().to_owned()),
        }
    }

    /// Compiling ahead for a group that the compilation proves follows that one's plan.
    fn keeps(&self) -> bool {
        self.ahead.is_some() && self.compile.is_none()
    }

    fn reads_plans(&self) -> bool {
        self.keeps() || self.compile.is_some()
    }

    fn findings(&self, plans: &Result<Plans, String>) -> BTreeMap<(Mode, Need), Finding> {
        let mut found = BTreeMap::new();
        let inherited = |by_service: bool, upper: bool| match (by_service, upper) {
            (false, _) => "",
            (true, true) => "Inherited ",
            (true, false) => "inherited ",
        };
        let modes = [
            (Mode::Ahead, self.ahead, "compile_ahead", self.keeps()),
            (Mode::Proof, self.compile, "group_proof compile", true),
        ];
        for (mode, on, name, planned) in modes {
            let Some(by_service) = on else { continue };
            let start = format!("{}{name}", inherited(by_service, true));
            let mut fault = |need, why: String| {
                found.insert((mode, need), Finding::Fault(format!("{start} {why}")));
            };
            if !self.train {
                fault(Need::Train, "requires train membership".into());
            }
            if mode == Mode::Proof
                && let Some(row) = &self.land
            {
                let why = format!("conflicts with land in flow row {row}");
                fault(Need::Flow, why);
            }
            if !planned {
                continue;
            }
            let what = match mode {
                Mode::Ahead => "compile_ahead entry",
                Mode::Proof => name,
            };
            let what = format!("{}{what}", inherited(by_service, false));
            let plans = match plans {
                Ok(plans) => plans,
                Err(why) => {
                    let unread = Finding::Unread(what, why.clone());
                    found.insert((mode, Need::Plans), unread);
                    continue;
                }
            };
            for ((unit, platform), faults) in plans {
                let (why, of) = match mode {
                    Mode::Ahead => (&faults.kept, "with full proof "),
                    Mode::Proof => (&faults.group, ""),
                };
                // The only one needs no name.
                let named = match (plans.len(), platform.as_str()) {
                    (1, _) => String::new(),
                    (_, "") => format!(" ({unit})"),
                    _ => format!(" ({unit} on {platform})"),
                };
                let need = |of: fn(String, String) -> Need| of(unit.clone(), platform.clone());
                let mut needs = vec![(need(Need::Plan), why)];
                // What makes the whole plan unknown is told once.
                let unknown = matches!(why, Some(Fault::Unread(_)))
                    && matches!(faults.checks, Some(Fault::Unread(_)));
                if mode == Mode::Ahead && self.checks && !unknown {
                    needs.push((need(Need::Checks), &faults.checks));
                }
                for (need, why) in needs {
                    let why = match why {
                        None => continue,
                        Some(Fault::Unread(why)) => {
                            let unread = Finding::Unread(format!("{what}{named}"), why.clone());
                            found.insert((mode, need), unread);
                            continue;
                        }
                        Some(Fault::NoSuites) => {
                            format!("{of}needs a test executable producer in the landed plan")
                        }
                        Some(Fault::NoChecks(names)) => {
                            format!("with checks needs the steps {names} in the landed recipe")
                        }
                        Some(Fault::Invalid(why)) => {
                            format!("{of}needs a valid compile plan in the landed recipe: {why}")
                        }
                    };
                    let why = format!("{start} {why}{named}");
                    found.insert((mode, need), Finding::Fault(why));
                }
            }
        }
        found
    }
}

/// One edit of the rules, over the defaults of this service.
struct Edit<'a> {
    current: &'a Value,
    proposed: &'a Value,
    host: &'a Settings,
}

impl Edit<'_> {
    fn sides(&self, repo: &str) -> [Side; 2] {
        [self.current, self.proposed].map(|rules| Side::of(rules, self.host, repo))
    }

    /// The names of each repository that the two documents set by this key.
    fn named(&self, key: &str) -> BTreeSet<&str> {
        let rules = [self.current, self.proposed];
        let maps = rules
            .into_iter()
            .filter_map(|r| r["lander"][key].as_object());
        maps.flat_map(|map| map.keys().map(String::as_str))
            .collect()
    }

    /// Each repository that the edit can affect, whatever its plans say.
    fn scope(&self) -> Result<BTreeSet<String>> {
        let mut scope = BTreeSet::new();
        for key in ["train_repositories", "compile_ahead", "group_proof"] {
            let of = |rules: &Value, repo: &str| rules["lander"][key].get(repo).cloned();
            for repo in self.named(key) {
                ensure!(
                    hub::is_repo(repo),
                    "invalid repository name in lander.{key}"
                );
                if of(self.current, repo) != of(self.proposed, repo) {
                    scope.insert(repo.to_owned());
                }
            }
        }
        if self.current.get("flow") != self.proposed.get("flow") {
            let mut all = self.named("group_proof");
            all.extend(self.host.group_proof.keys().map(String::as_str));
            let compiles = |repo: &&str| self.sides(repo).iter().any(|s| s.compile.is_some());
            scope.extend(all.into_iter().filter(compiles).map(String::from));
        }
        Ok(scope)
    }

    /// The row of one repository in the answer.
    fn compare(&self, repo: &str, plans: &Result<Plans, String>) -> Value {
        let [current, proposed] = self.sides(repo).map(|side| side.findings(plans));
        let (mut existing, mut introduced) = (Vec::new(), Vec::new());
        let (mut resolved, mut unavailable) = (Vec::new(), Vec::new());
        let unread =
            |what: String, why: &str| format!("Cannot read the landed plan for {what}: {why}");
        for (key, finding) in &proposed {
            match finding {
                Finding::Unread(what, why) => {
                    let the = if key.0 == Mode::Ahead { "the " } else { "" };
                    unavailable.push(unread(format!("{the}{what}"), why));
                }
                Finding::Fault(why) if current.contains_key(key) => existing.push(why),
                Finding::Fault(why) => introduced.push(why),
            }
        }
        for (key, finding) in &current {
            match finding {
                _ if proposed.contains_key(key) => {}
                Finding::Unread(what, why) => {
                    unavailable.push(unread(format!("the current {what}"), why));
                }
                Finding::Fault(why) => resolved.push(why),
            }
        }
        json!({
            "repo": repo,
            "existing": existing,
            "introduced": introduced,
            "resolved": resolved,
            "unavailable": unavailable,
        })
    }
}

impl Lander {
    pub(super) async fn check_rules(&self, msg: &Message) -> Reply {
        match self.compare_rules(msg).await {
            Ok(value) => Reply::value(value),
            Err(e) => Reply::refused(redact(&format!("{e:#}"))),
        }
    }

    async fn compare_rules(&self, msg: &Message) -> Result<Value> {
        ensure!(
            msg.env.sender == "rules",
            "only rules may ask for a check of landing rules"
        );
        ensure!(
            schema::accepts("req.lander.check-rules.v1", &msg.body),
            "invalid request to check landing rules"
        );
        ensure!(
            !self.stopping.load(Ordering::Relaxed),
            "this lander is stopping"
        );
        // Read once, so that the whole answer stands on the same settings.
        let (host, settings) = self.settings.captured();
        let file = landing_file(&host)?;
        let edit = Edit {
            current: &msg.body["current"],
            proposed: &msg.body["proposed"],
            host: &host,
        };
        let scope = edit.scope()?;
        // The answer has to leave before its asker stops waiting.
        let now = self.now();
        let by = msg.env.until.map(|until| now + (until - now) * 3 / 4);
        let rows = scope.iter().map(|repo| {
            let (edit, file, host, settings) = (&edit, &file, &host, &settings);
            async move {
                let needed = edit.sides(repo).iter().any(Side::reads_plans);
                let plans = if needed {
                    let judge = host.judge_repository.as_deref() == Some(repo.as_str());
                    let plans = self.landed_plans(settings, file, repo, judge, by).await;
                    plans.map_err(|e| redact(&format!("{e:#}")))
                } else {
                    Ok(Plans::new())
                };
                edit.compare(repo, &plans)
            }
        });
        let repositories = join_all(rows).await;
        Ok(json!({"scope": scope, "repositories": repositories}))
    }

    /// The plans of one main, by the targets of the landing settings.
    async fn landed_plans(
        &self,
        settings: &Settings,
        file: &Value,
        repo: &str,
        judge: bool,
        by: Option<Time>,
    ) -> Result<Plans> {
        let (targets, unknown) = targets(file, repo)?;
        if targets.is_empty() {
            return Ok(unknown);
        }
        let read = async {
            // A workspace of its own: the loop's goes on meanwhile.
            let remotes = self.own_remotes(repo, settings, None).await?;
            let main = remotes
                .ws
                .fetch_ref_files(&remotes.forge, MAIN, "refs/hgl/main")
                .await?
                .context("main is absent")?;
            compile_plan::read(&remotes.ws, &main, repo, &targets, judge).await
        };
        let late = async {
            match by {
                Some(by) => self.hub.clock().until(by).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            plans = read => plans.map(|plans| unknown.into_iter().chain(plans).collect()),
            () = late => anyhow::bail!("main was not read in time"),
        }
    }
}

type Targets = Vec<(String, Vec<String>)>;

/// The targets of the landing settings with their platforms, and apart from them each one
/// whose platforms are not all known. It hides no fault of another, nor of the platforms
/// that its row does list.
fn targets(file: &Value, repo: &str) -> Result<(Targets, Plans)> {
    let rows = plan::rows(file, repo).as_object();
    let rows = rows
        .filter(|rows| !rows.is_empty())
        .context("the landing settings name no gate target")?;
    let (mut targets, mut unknown) = (Targets::new(), Plans::new());
    for unit in rows.keys() {
        match platforms(file, repo, unit) {
            Ok(platforms) => targets.push((unit.clone(), platforms)),
            Err(e) => {
                let why = redact(&format!("{e:#}"));
                let faults = Faults::default().unread(&why);
                unknown.insert((unit.clone(), String::new()), faults);
                let listed = serde_json::from_value::<Vec<String>>(rows[unit]["verdicts"].clone());
                let listed = listed.ok().filter(|listed| !listed.is_empty());
                targets.extend(listed.map(|listed| (unit.clone(), listed)));
            }
        }
    }
    Ok((targets, unknown))
}

#[cfg(test)]
mod tests;
