//! `hgl-ai release plan REPO`: what a release of the repository is, by the list alone, in
//! the steps of `doc.release.run.v1`. v2's `release plan` (`Entry::summary`) showed the
//! declaration in the same way. What the commits say (the next version, the cut, what the
//! needs name, the pins) is read when a run is prepared: see `prepare`.

use std::fmt::Write as _;

use serde::Serialize;
use serde_json::{Value, json};

use crate::list::{
    AdapterTargetKind, Cut, Entry, From, How, List, Names, Next, Prepare, Rehearsal, Sync, Target,
};

/// One step of a run, by its name in `doc.release.run.v1`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Step {
    pub name: String,
    pub what: String,
}

fn step(name: impl Into<String>, what: impl Into<String>) -> Step {
    Step {
        name: name.into(),
        what: what.into(),
    }
}

/// `a`, `a and b`, `a, b and c`.
fn all(items: &[impl AsRef<str>]) -> String {
    match items {
        [] => String::new(),
        [one] => one.as_ref().to_owned(),
        [most @ .., last] => {
            let most: Vec<&str> = most.iter().map(AsRef::as_ref).collect();
            format!("{} and {}", most.join(", "), last.as_ref())
        }
    }
}

/// The steps before publishing: they publish nothing.
pub fn before(r: &Entry) -> Vec<Step> {
    let mut steps = vec![
        step("version", version(r)),
        step("needs", needs(r)),
        step("proof", proof(r)),
        step(
            "reviews",
            "every landing since the last release has its review",
        ),
        step(
            "blockers",
            "no open P1 bug or issue with the label release-blocker",
        ),
        step("sync", "GitHub's main is brought up to the cut"),
    ];
    if r.rehearsal == Rehearsal::Branch {
        let what = format!(
            "{} on GitHub's branch release/{{version}}, which publishes nothing",
            all(&r.how.workflows())
        );
        steps.push(step("rehearsal", what));
    }
    steps.push(step(
        "recheck",
        "the cut is on main, the proofs and reviews are in force, no open P1 bug or \
         release-blocker, the version is free; with approval none and nothing missing, \
         publishing starts here",
    ));
    steps.push(step(
        "question",
        "asked of the owner once, for this version and this commit, only where approval is owner \
         or override publish goes with something missing",
    ));
    steps
}

/// The steps from the tag to the end of the workflows, each with what it is. The run takes them in
/// this order too.
pub fn on_tag(r: &Entry) -> Vec<(&'static str, String)> {
    let workflows = r.how.workflows();
    let mut steps = vec![("tag", format!("{} on GitHub, on the cut", r.how.tag()))];
    if r.rehearsal == Rehearsal::Tag {
        let what = format!("{} on the tag, which publishes nothing", all(&workflows));
        steps.push(("rehearsal", what));
    }
    if r.github_release {
        steps.push(("github-release", "made on GitHub, with the note".into()));
    }
    if !workflows.is_empty() {
        let what = format!("{} ends well for this tag and commit", all(&workflows));
        steps.push(("workflow", what));
    }
    steps
}

/// The steps that publish, once every proof holds (and after the owner's yes where asked),
/// with no further question.
pub fn after(r: &Entry) -> Vec<Step> {
    let mut steps = vec![step(
        "recheck",
        "checked again before the tag: the cut is on main, the proofs and reviews are in \
         force, no open P1 bug or release-blocker, the version is free",
    )];
    let on_tag = on_tag(r).into_iter();
    steps.extend(on_tag.map(|(name, what)| step(name, what)));
    let (taps, others): (Vec<_>, Vec<_>) = targets(r).into_iter().partition(|t| t.tap.is_some());
    steps.extend(others.into_iter().map(Published::check));
    if !r.pypi.is_empty() {
        let what = format!("{} on PyPI at the version", all(&r.pypi));
        steps.push(step("check-pypi", what));
    }
    if !taps.is_empty() {
        let what = "its pull request changes only the listed formulae, with the checksums of the published files; then it is merged, and the forge gets it";
        steps.push(step("tap", what));
        steps.extend(taps.into_iter().map(Published::check));
    }
    steps.push(step(
        "forge-tag",
        "the same tag on the forge, on the same commit: it means published",
    ));
    steps.push(step("event", "evt.release.published"));
    steps
}

fn version(r: &Entry) -> String {
    match r.how.next() {
        Next::Tag => "the next number after the last tag; the unit writes the note".into(),
        Next::File => {
            let files = r.how.files();
            let files = match files.is_empty() {
                true => "its version file".to_owned(),
                false => all(&files),
            };
            match &r.note {
                Some(note) => format!("an author lands it in {files}, with the note {note}"),
                None => format!("an author lands it in {files}; the unit writes the note"),
            }
        }
    }
}

fn needs(r: &Entry) -> String {
    let mut parts: Vec<String> = r
        .needs
        .iter()
        .map(|need| {
            let file = match &need.key {
                Some(key) => format!("{key} of {}", need.path),
                None => need.path.clone(),
            };
            match need.names {
                Names::Release => format!("the release of {} in {file} is published", need.repo),
                Names::Commit => {
                    format!("the commit of {} in {file} is on GitHub's main", need.repo)
                }
            }
        })
        .collect();
    parts.push("each submodule pin is on GitHub's main".into());
    parts.join("; ")
}

fn proof(r: &Entry) -> String {
    let mut parts = vec!["each platform of its gate".to_owned()];
    parts.extend(r.proof.iter().map(|p| match &p.status {
        Some(status) => format!("{} by the commit status {status}", p.platform),
        None => p.platform.clone(),
    }));
    format!(
        "a release build and its whole tests at the cut on {}",
        all(&parts)
    )
}

/// A `target` row, as what is checked of it after publication.
struct Published<'a> {
    name: &'a str,
    /// The tap's repository, for a formula.
    tap: Option<&'a str>,
    what: String,
}

impl Published<'_> {
    fn check(self) -> Step {
        step(format!("check-{}", self.name), self.what)
    }
}

fn targets(r: &Entry) -> Vec<Published<'_>> {
    match &r.how {
        How::Sources(release) => release.targets.iter().map(target).collect(),
        How::Adapter(release) => release
            .target
            .iter()
            .map(|t| {
                let input = |key: &str| t.inputs.get(key).and_then(toml::Value::as_str);
                let tap = (t.kind == AdapterTargetKind::HomebrewTap)
                    .then(|| input("repo").unwrap_or("its repository"));
                let what = match t.kind {
                    AdapterTargetKind::GithubRelease => {
                        let assets = t.inputs.get("assets").and_then(toml::Value::as_array);
                        let assets = assets.into_iter().flatten();
                        let assets: Vec<_> = assets.filter_map(toml::Value::as_str).collect();
                        match assets.is_empty() {
                            true => "the files of the GitHub release".into(),
                            false => format!("on the GitHub release: {}", assets.join(", ")),
                        }
                    }
                    AdapterTargetKind::HomebrewTap => {
                        format!(
                            "the formula {} has the version",
                            input("formula").unwrap_or(&t.name)
                        )
                    }
                    AdapterTargetKind::JetbrainsMarketplace => {
                        "the Marketplace has the version".into()
                    }
                    AdapterTargetKind::Script => "by its script".into(),
                };
                Published {
                    name: &t.name,
                    tap,
                    what,
                }
            })
            .collect(),
    }
}

fn target(target: &Target) -> Published<'_> {
    let name = target.name();
    match target {
        Target::GithubRelease {
            assets,
            companions,
            targets,
            ..
        } => {
            let mut files = Vec::new();
            for asset in assets {
                match asset.contains("{target}") {
                    true => files.extend(targets.iter().map(|t| asset.replace("{target}", t))),
                    false => files.push(asset.clone()),
                }
            }
            let mut beside = vec!["its checksum".to_owned()];
            beside.extend(companions.iter().map(|c| format!("its .{c}")));
            let what = format!(
                "on the GitHub release, each with {}: {}",
                all(&beside),
                files.join(", ")
            );
            Published {
                name,
                tap: None,
                what,
            }
        }
        Target::HomebrewTap { repo, formula, .. } => Published {
            name,
            tap: Some(repo),
            what: format!("the formula {formula} in {repo} has the version"),
        },
    }
}

fn cut(r: &Entry) -> &'static str {
    match r.cut {
        Cut::Main => "the forge's main when the preparation starts",
        Cut::VersionLanding if r.note.is_some() => "the landing that sets the version and the note",
        Cut::VersionLanding => "the landing that sets the version",
        Cut::BeforeVersionLanding => "the commit just before the landing that sets the version",
    }
}

fn prepared(prepare: Option<&Prepare>) -> String {
    match prepare {
        Some(Prepare::EveryDays(1)) => "every day".into(),
        Some(Prepare::EveryDays(days)) => format!("every {days} days"),
        Some(Prepare::After(repo)) => format!("after each release of {repo}"),
        None => "only when asked".into(),
    }
}

/// The plan of one release, as JSON and as text.
pub fn of(r: &Entry) -> (Value, String) {
    let (before, after) = (before(r), after(r));
    let scheme = r.how.scheme();
    let mut text = format!("{}: released\n", r.repo);
    for (what, value) in [
        ("prepared", prepared(r.prepare.as_ref())),
        ("cut", cut(r).to_owned()),
        (
            "tag",
            format!("{} ({})", r.how.tag(), scheme.as_str().unwrap_or("")),
        ),
    ] {
        writeln!(text, "  {what}: {value}").unwrap();
    }
    for (title, steps) in [
        ("before publishing; nothing is published", &before),
        ("publishing", &after),
    ] {
        writeln!(text, "  {title}:").unwrap();
        for step in steps {
            writeln!(text, "    {}: {}", step.name, step.what).unwrap();
        }
    }
    let value = json!({
        "repo": r.repo,
        "released": true,
        "prepare": r.prepare,
        "cut": r.cut,
        "version": { "next": r.how.next(), "scheme": scheme, "tag": r.how.tag(), "files": r.how.files() },
        "note": r.note,
        "needs": r.needs,
        "proof": r.proof,
        "rehearsal": r.rehearsal,
        "before": before,
        "after": after,
    });
    (value, text)
}

/// The plan of a repository that is only synced.
pub fn of_sync(s: &Sync) -> (Value, String) {
    let how = match s.from {
        From::Forge => "GitHub's main is brought up to the forge's",
        From::Github => "the forge's main is fast-forwarded to GitHub's",
    };
    let value = json!({ "repo": s.repo, "released": false, "from": s.from });
    (value, format!("{}: only synced, {how}\n", s.repo))
}

/// `None`: the list does not have it.
pub fn plan(list: &List, repo: &str) -> Option<(Value, String)> {
    list.release(repo)
        .map(of)
        .or_else(|| list.synced(repo).map(of_sync))
}
