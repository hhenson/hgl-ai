//! Decode a mark by its version. A train has one set of hub bounds and a
//! separate source, visit and Forge digest for each link in the Git chain.
use super::{Attempt, Land, Update, attempt, git, hub::Bound, parents};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, path::Path};

mod compile;
pub(super) use compile::Compile;
mod plan;
pub(super) mod scope;
mod work;

pub(super) struct Mark {
    pub receiver: String,
    pub land: Option<Landing>,
    pub tasks: Option<super::hub::Tasks>,
}

#[derive(Serialize, Deserialize)]
pub(super) enum Landing {
    Single(Land),
    Train(Train),
    Units(Train, Vec<Pass>),
}

#[derive(Serialize, Deserialize)]
pub(super) struct Pass {
    unit: String,
    platform: String,
    build: u64,
    verdict: u64,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Train {
    base: String,
    tip: String,
    tree: String,
    members: Vec<Member>,
    evidence: Bounds,
}

#[derive(Serialize, Deserialize)]
struct Member {
    pr: u64,
    issue: Option<u64>,
    head: String,
    visit: String,
    merge: String,
    issues: Vec<u64>,
    facts: String,
}

#[derive(Serialize, Deserialize)]
struct Bounds {
    settings: String,
    hub: Vec<Bound>,
}

/// The same check under the source lock for every version.
pub(super) struct Input<'a> {
    pub pr: u64,
    pub head: &'a str,
    pub visit: &'a str,
    pub issues: &'a [u64],
    pub facts: Option<&'a str>,
}

impl Mark {
    pub fn read(message: &str, named: impl FnOnce(&str, bool)) -> Result<Self> {
        let mut body = attempt::stated(message, named)?;
        let version = body["v"].as_u64();
        // A v7 waiver needs the v3 verifier and a receiver grant for the
        // decision document. Neither is available, even for a valid mark.
        if version == Some(7) && body["land"]["mode"] == "waiver" {
            anyhow::bail!("waiver verification is unavailable");
        }
        let (schema, mut minimum) = match version {
            Some(5) => ("landing-attempt.v5", 1),
            Some(6) => ("landing-attempt.v6", 1),
            Some(7) => ("landing-attempt.v7", 1),
            Some(8) => ("landing-attempt.v8", 1),
            Some(9) => ("landing-attempt.v9", 1),
            Some(2) => ("landing-attempt.v2", 2),
            Some(4) => ("landing-attempt.v4", 1),
            _ => {
                let single = Attempt::from_body(body)?;
                return Ok(Self {
                    receiver: single.receiver,
                    tasks: None,
                    land: single.land.map(Landing::Single),
                });
            }
        };
        if version == Some(5) {
            super::flow::known_names(&body["land"])?;
        }
        ensure!(
            crate::schema::accepts(schema, &body),
            "the mark states no valid attempt"
        );
        let mut tasks = None;
        let mut units = version == Some(4);
        if version == Some(5) {
            let land = &body["land"];
            let mut scope = super::hub::Tasks::read(land, false)?;
            scope.flow = Some(land.clone());
            tasks = Some(scope);
            units = land.get("gate").is_some();
        }
        if matches!(version, Some(6..=9)) {
            let land = &body["land"];
            let mut scope = super::hub::Tasks::read(land, version == Some(6))?;
            scope.group_of_one = version == Some(9);
            if version == Some(6) {
                ensure!(
                    ["mode", "gate", "waiver", "members"]
                        .iter()
                        .all(|k| land.get(*k).is_none()),
                    "mixed single and train"
                );
                let land: Land = serde_json::from_value(land.clone())?;
                scope.check(&land.evidence.as_ref().context("missing evidence")?.hub)?;
                return Ok(Self {
                    receiver: serde_json::from_value(body["receiver"].clone())?,
                    land: Some(Landing::Single(land)),
                    tasks: Some(scope),
                });
            }
            ensure!(
                land.get("pr").is_none() && land.get("issue").is_none(),
                "ambiguous train scope"
            );
            if version == Some(8) {
                scope.compile = Some(serde_json::from_value(land.clone())?);
                if land["mode"] == "repository" {
                    minimum = 2;
                }
            } else {
                match land["mode"].as_str() {
                    Some("units") => units = true,
                    Some("repository") => {
                        ensure!(
                            land.get("gate").is_none() && land.get("waiver").is_none(),
                            "mixed repository gate"
                        );
                        if scope.group_of_one {
                            ensure!(
                                scope.members.len() == 1,
                                "a repository group of one needs exactly one pull request"
                            );
                        } else {
                            minimum = 2;
                        }
                    }
                    _ => anyhow::bail!("unknown train mode"),
                }
            }
            tasks = Some(scope);
        }
        // Older marks may carry an extension of any type named issue.
        if tasks.is_none() {
            for member in body["land"]["members"]
                .as_array_mut()
                .context("missing members")?
            {
                member
                    .as_object_mut()
                    .context("invalid member")?
                    .remove("issue");
            }
        }
        // An extension named gate in v2 cannot change the version.
        let gate = units
            .then(|| serde_json::from_value::<Vec<Pass>>(body["land"]["gate"].take()))
            .transpose()?;
        #[derive(Deserialize)]
        struct Stated {
            receiver: String,
            land: Train,
        }
        let Stated { receiver, land } = serde_json::from_value(body)?;
        let mut prs = BTreeSet::new();
        ensure!(
            land.members.len() >= minimum && land.members.iter().all(|m| prs.insert(m.pr)),
            "a train needs at least {minimum} pull requests and no repeats"
        );
        ensure!(
            land.members.last().is_some_and(|m| m.merge == land.tip),
            "the last merge is not the train tip"
        );
        if let Some(scope) = &tasks {
            if scope.flow.is_some() {
                scope.check_flow(&land.evidence.hub)?
            } else {
                scope.check(&land.evidence.hub)?
            }
        } else {
            super::hub::train_bounds(&land.evidence.hub)?;
        }
        let landing = if let Some(gate) = gate {
            check_gate(&gate, &land.evidence.hub)?;
            Landing::Units(land, gate)
        } else {
            Landing::Train(land)
        };
        Ok(Self {
            receiver,
            land: Some(landing),
            tasks,
        })
    }
}

/// Check only what the mark proves by itself. Earlier reads of the same
/// subject remain bounds too and are all checked under the locks.
fn check_gate(gate: &[Pass], bounds: &[Bound]) -> Result<()> {
    let mut events = bounds
        .iter()
        .filter(|b| b.stream == hgl_ai_kit::hub::EVENTS);
    let created = events.next().context("missing event stream")?.created;
    ensure!(
        events.all(|b| b.created == created),
        "different event streams"
    );
    let through = |subject: &str| {
        bounds
            .iter()
            .filter(|b| b.stream == hgl_ai_kit::hub::EVENTS && b.subject == subject)
            .map(|b| b.after)
            .max()
            .unwrap_or(0)
    };
    let builds = through("evt.builder.built");
    let verdicts = through("evt.tester.verdict");
    let mut pairs = BTreeSet::new();
    let mut places = BTreeSet::new();
    for pass in gate {
        ensure!(
            pairs.insert((&pass.unit, &pass.platform)),
            "repeated gate target"
        );
        ensure!(
            pass.build < pass.verdict && places.insert(pass.build) && places.insert(pass.verdict),
            "repeated or unordered gate evidence"
        );
        ensure!(
            pass.build <= builds && pass.verdict <= verdicts,
            "unbound gate evidence"
        );
    }
    Ok(())
}

impl super::hub::Tasks {
    /// Verify what the mark claims of its destination, and keep what the
    /// members rest on for the last check of the hub.
    pub(super) fn destination(
        &mut self,
        dir: &Path,
        cfg: &super::Config,
        main: &Update,
        land: &Landing,
    ) -> Result<()> {
        ensure!(
            scope::destination(dir)?.eq_ignore_ascii_case(&self.repo),
            "wrong landing repository"
        );
        ensure!(
            !self.group_of_one || cfg.repository_train(&self.repo),
            "repository train admission is not enabled"
        );
        let repository = scope::Gate::scoped(dir, cfg, main, land, self)?;
        let owner = dir
            .parent()
            .and_then(Path::file_name)
            .and_then(|s| s.to_str())
            .context("missing repository owner")?;
        let tree = match land {
            Landing::Single(_) => git(&[
                "--no-replace-objects",
                "show",
                "--no-patch",
                "--format=%T",
                &main.new,
                "--",
            ])?
            .trim()
            .to_owned(),
            Landing::Train(t) | Landing::Units(t, _) => t.tree.clone(),
        };
        let (related, compile_events, compile_docs) =
            work::scoped::verify(cfg, self, owner, dir, land, &tree, repository.as_ref())?;
        self.related = related;
        self.compile_events = compile_events;
        self.compile_docs = compile_docs;
        Ok(())
    }
}

impl Landing {
    pub fn inputs(&self) -> Vec<Input<'_>> {
        match self {
            Self::Single(l) => vec![Input {
                pr: l.pr,
                head: &l.head,
                visit: &l.visit,
                issues: l.issues(),
                facts: l.evidence.as_ref().map(|e| e.facts.as_str()),
            }],
            Self::Train(t) | Self::Units(t, _) => t
                .members
                .iter()
                .map(|m| Input {
                    pr: m.pr,
                    head: &m.head,
                    visit: &m.visit,
                    issues: &m.issues,
                    facts: Some(&m.facts),
                })
                .collect(),
        }
    }

    pub fn evidence(&self) -> Option<(&str, &[Bound])> {
        match self {
            Self::Single(l) => l
                .evidence
                .as_ref()
                .map(|e| (e.settings.as_str(), e.hub.as_slice())),
            Self::Train(t) | Self::Units(t, _) => Some((&t.evidence.settings, &t.evidence.hub)),
        }
    }

    /// A fence moves only the mark. An individual override still needs its
    /// own head, visit and merge, but carries no rules evidence.
    pub(super) fn version(&self, dir: &Path, cfg: &super::Config) -> Result<()> {
        if matches!(self, Self::Single(l) if l.by == attempt::By::Override) {
            return Ok(());
        }
        Self::mode(dir, cfg, matches!(self, Self::Units(..)))
    }

    fn mode(dir: &Path, cfg: &super::Config, units: bool) -> Result<()> {
        let enabled = if cfg.unit_train_repositories.is_empty() {
            false
        } else {
            let name = scope::destination(dir)?;
            cfg.unit_train_repositories
                .iter()
                .any(|repo| repo.eq_ignore_ascii_case(name))
        };
        if units {
            ensure!(enabled, "unit train admission is not enabled");
        } else {
            ensure!(!enabled, "unit train evidence is required");
        }
        Ok(())
    }

    pub fn verify_for(
        &self,
        main: &Update,
        dir: &Path,
        cfg: &super::Config,
        tasks: Option<&super::hub::Tasks>,
    ) -> Result<()> {
        if let Some(proof) = tasks.and_then(|t| t.compile.as_ref()) {
            Self::mode(dir, cfg, proof.units())?;
            let Self::Train(t) = self else {
                anyhow::bail!("mixed compile and full proof");
            };
            ensure!(main.old == t.base, "main is not at the attempt's base");
            return t.chain(main, &scope::Objects(cfg));
        }
        if tasks.is_some_and(|t| !t.tested()) {
            let Self::Train(t) = self else {
                anyhow::bail!("unexpected gate without tested")
            };
            ensure!(main.old == t.base, "main is not at the attempt's base");
            return t.chain(main, &scope::Objects(cfg));
        }
        self.verify(main, dir, cfg)
    }

    pub fn verify(&self, main: &Update, dir: &Path, cfg: &super::Config) -> Result<()> {
        self.verify_with(main, dir, cfg, &scope::Objects(cfg), work::verify)
    }

    fn verify_with(
        &self,
        main: &Update,
        dir: &Path,
        cfg: &super::Config,
        src: &impl scope::Source,
        check_work: impl FnOnce(&super::Config, &str, &Train, &[Pass], &plan::Plans) -> Result<()>,
    ) -> Result<()> {
        self.version(dir, cfg)?;
        let base = match self {
            Self::Single(l) => &l.base,
            Self::Train(t) | Self::Units(t, _) => &t.base,
        };
        ensure!(main.old == *base, "main is not at the attempt's base");
        match self {
            Self::Single(l) => {
                ensure!(
                    parents(&main.new)? == [l.base.as_str(), l.head.as_str()],
                    "the merge does not join the attempt's base and head"
                );
            }
            Self::Train(t) | Self::Units(t, _) => {
                ensure!(main.new == t.tip, "main must move to the train tip");
                let scope = if let Self::Units(_, gate) = self {
                    let file = cfg
                        .landing_settings
                        .as_deref()
                        .context("unit trains require local landing settings")?;
                    Some((scope::Gate::read(dir, file, &t.evidence.settings)?, gate))
                } else {
                    None
                };
                t.chain(main, src)?;
                if let Some(((repo, scope), gate)) = scope {
                    let root = scope.verify(t, gate, src)?;
                    let judge = cfg
                        .judge_repository
                        .as_deref()
                        .context("missing judge repository")?;
                    ensure!(
                        judge == repo || !judge.eq_ignore_ascii_case(&repo),
                        "ambiguous judge repository"
                    );
                    let plans = plan::Plans::read(src, &repo, t, gate, root, judge == repo)?;
                    check_work(cfg, &repo, t, gate, &plans)?;
                }
            }
        }
        Ok(())
    }
}

impl Member {
    /// Reproduce the clean tree with the first parent's attributes, as checks
    /// does for a batch. Keep the hook's object quarantine visible.
    fn verify(&self, previous: &str) -> Result<String> {
        let commit = git(&[
            "--no-replace-objects",
            "show",
            "--no-patch",
            "--no-notes",
            "--format=%H%x00%P%x00%T%x00%s",
            &self.merge,
            "--",
        ])?;
        let mut fields = commit
            .strip_suffix('\n')
            .context("unreadable merge")?
            .splitn(4, '\0');
        let parents = format!("{previous} {}", self.head);
        ensure!(
            fields.next() == Some(self.merge.as_str()) && fields.next() == Some(&parents),
            "wrong merge parents"
        );
        let tree = fields.next().context("missing tree")?;
        let subject = format!("Batch: merge #{} at {}", self.pr, self.head);
        ensure!(fields.next() == Some(&subject), "wrong merge subject");
        let clean = git(&[
            "--no-replace-objects",
            &format!("--attr-source={previous}"),
            "merge-tree",
            "--write-tree",
            "--no-messages",
            previous,
            &self.head,
        ])
        .context("cannot prove a clean merge")?;
        ensure!(clean.trim_end() == tree, "not the clean merge tree");
        Ok(tree.to_owned())
    }
}

impl Train {
    fn chain(&self, main: &Update, src: &impl scope::Source) -> Result<()> {
        ensure!(main.new == self.tip, "main must move to the train tip");
        let mut previous = self.base.as_str();
        for m in &self.members {
            let tree = src
                .merge(m, previous)
                .with_context(|| format!("merge of #{}", m.pr))?;
            if m.merge == self.tip {
                ensure!(tree == self.tree, "the tip differs from the gated tree");
            }
            previous = &m.merge;
        }

        Ok(())
    }
}
