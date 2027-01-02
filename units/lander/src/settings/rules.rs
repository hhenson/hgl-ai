use super::*;
use serde_json::{Value, from_value, to_value};
use std::collections::BTreeSet;

#[derive(Default, Deserialize)]
#[serde(default)]
struct WideRule {
    at_once: Option<u32>,
    hours: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct GateRule {
    stop_on_failure: Option<bool>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RecipeRule {
    min_others: Option<u32>,
    max_trains: Option<u32>,
}

/// The contract has whole entries alone. A field that this reader does not know is left out.
#[derive(Clone, Copy, Deserialize)]
struct CompileEntry {
    checks: bool,
    at_once: usize,
    length: usize,
    keep_seconds: u32,
    timeout_seconds: u32,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Off {
    Off,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(untagged)]
enum CompileRule {
    Off(Off),
    Entry(CompileEntry),
}

impl CompileRule {
    fn entry(self) -> Option<CompileAhead> {
        match self {
            Self::Off(Off::Off) => None,
            Self::Entry(e) => Some(CompileAhead {
                checks: e.checks,
                at_once: e.at_once,
                length: e.length,
                keep_seconds: e.keep_seconds,
                timeout_seconds: e.timeout_seconds,
            }),
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct Operating {
    figures: serde_json::Map<String, Value>,
    #[serde(skip)]
    review_search_limit: Option<usize>,
    wide: BTreeMap<String, WideRule>,
    gate: BTreeMap<String, GateRule>,
    recipe_wait: BTreeMap<String, RecipeRule>,
    hold_labels: BTreeMap<String, Vec<String>>,
    write_version_five: BTreeMap<String, bool>,
    train_repositories: BTreeMap<String, bool>,
    compile_ahead: BTreeMap<String, CompileRule>,
    write_scoped: Option<bool>,
}

impl Operating {
    pub(super) fn read(doc: Option<&Value>) -> Result<Self> {
        let mut rules = match doc.and_then(|doc| doc.get("lander")) {
            Some(lander) => {
                ensure!(crate::schema::lander_rules(lander), "invalid lander rules");
                from_value::<Self>(lander.clone())?
            }
            None => Self::default(),
        };
        if let Some(limit) = doc.and_then(|doc| doc.pointer("/coordinator/review_search_limit")) {
            rules.review_search_limit =
                Some(from_value(limit.clone()).context("invalid coordinator.review_search_limit")?);
        }
        rules
            .figures
            .retain(|key, _| crate::schema::lander_figure(key));
        ensure!(
            rules
                .repositories()
                .into_iter()
                .all(hgl_ai_kit::hub::is_repo),
            "invalid repository name in lander operating rules"
        );
        Ok(rules)
    }

    pub(super) fn figures(&self, mut host: Figures) -> Result<Figures> {
        if let Some(limit) = self.review_search_limit {
            host.review_search_limit = limit;
        }
        if self.figures.is_empty() {
            host.check()?;
            return Ok(host);
        }
        let mut figures = to_value(host)?;
        figures
            .as_object_mut()
            .expect("figures")
            .extend(self.figures.clone());
        let figures: Figures = from_value(figures)?;
        figures.check()?;
        Ok(figures)
    }

    pub(super) fn effective(&self, mut host: Settings) -> Result<Settings> {
        host.figures = self.figures(host.figures)?;
        host.write_scoped = self.write_scoped.unwrap_or(host.write_scoped);
        for repo in self.repositories() {
            if let Some(hours) = self.wide.get(repo).and_then(|row| row.hours.as_deref()) {
                ensure!(
                    parse_hours(hours).is_some(),
                    "invalid wide.hours for {repo}"
                );
            }
            let labels = self.hold_labels.get(repo).unwrap_or(&host.hold_labels);
            let v5 = self
                .write_version_five
                .get(repo)
                .copied()
                .unwrap_or(host.write_v5);
            ensure!(
                (v5 || !labels.is_empty()) && labels.iter().all(|label| !label.trim().is_empty()),
                "invalid hold_labels with effective write_version_five for {repo}"
            );
            ensure!(
                !self.compiles_ahead(&host, repo) || self.trains(&host, repo),
                "train membership is required by the compile_ahead entry for {repo}"
            );
        }
        Ok(host)
    }

    fn compiles_ahead(&self, host: &Settings, repo: &str) -> bool {
        match self.compile_ahead.get(repo) {
            Some(rule) => rule.entry().is_some(),
            None => host.compile_ahead.contains_key(repo),
        }
    }

    fn trains(&self, host: &Settings, repo: &str) -> bool {
        let rule = self.train_repositories.get(repo).copied();
        rule.unwrap_or_else(|| host.train_repositories.contains(repo))
    }

    pub(super) fn repositories(&self) -> BTreeSet<&str> {
        self.wide
            .keys()
            .chain(self.gate.keys())
            .chain(self.recipe_wait.keys())
            .chain(self.hold_labels.keys())
            .chain(self.write_version_five.keys())
            .chain(self.train_repositories.keys())
            .chain(self.compile_ahead.keys())
            .map(String::as_str)
            .collect()
    }

    pub(super) fn apply_repo(&self, settings: &mut Settings, repo: &str) {
        if let Some(wide) = self.wide.get(repo) {
            if let Some(n) = wide.at_once {
                settings.wide.at_once = n;
            }
            if let Some(hours) = &wide.hours {
                settings.wide.hours.clone_from(hours);
            }
        }
        if let Some(stop) = self.gate.get(repo).and_then(|gate| gate.stop_on_failure) {
            settings.gate.stop_on_failure = stop;
        }
        if let Some(wait) = self.recipe_wait.get(repo) {
            let local = settings
                .recipe_wait
                .entry(repo.into())
                .or_insert(RecipeWait {
                    min_others: None,
                    max_trains: None,
                });
            local.min_others = wait.min_others.or(local.min_others);
            local.max_trains = wait.max_trains.or(local.max_trains);
        }
        if let Some(labels) = self.hold_labels.get(repo) {
            settings.hold_labels.clone_from(labels);
        }
        // These choose the attempt we propose. The Forge receiver independently
        // verifies the destination, protocol and evidence before moving main.
        if let Some(&write) = self.write_version_five.get(repo) {
            settings.write_v5 = write;
        }
        match self.train_repositories.get(repo) {
            Some(true) => {
                settings.train_repositories.insert(repo.into());
            }
            Some(false) => {
                settings.train_repositories.remove(repo);
            }
            None => {}
        }
        if let Some(rule) = self.compile_ahead.get(repo) {
            match rule.entry() {
                Some(entry) => settings.compile_ahead.insert(repo.into(), entry),
                None => settings.compile_ahead.remove(repo),
            };
        }
    }
}
