//! The context layers that a session starts from (page 2, context in layers), as `main` or
//! the request's version has them on the forge. Every turn that runs a model loads them. A
//! session that goes on is told what changed since the versions in its request.
//! [`crate::open`] fetches a record with the same Git.
mod skills;

use crate::{
    Env, Git, Result, TreeError, Trees, check_head,
    child::Stop,
    job::{Job, matches},
    launch::Run,
    limits::{Limits, Wait},
    lines::Place,
    redact::single_line,
    soft_limit::Control,
    turn::state_dir,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::PathBuf;

/// Where a project's layer starts. No row of the rules places it.
const PROJECT: &str = "AGENTS.md";
/// Far above the cap of any layer, which is about 30,000 tokens.
const MAX_BYTES: u64 = 1 << 20;
/// Where a scratch repository keeps the tip that it fetched.
const TIP: &str = "refs/layers/main";

/// What a session starts from, or what a session that goes on is told of it.
#[derive(Default)]
pub struct Base {
    /// Why the rules were not read. They place the core's layer and the role's.
    pub unplaced: Option<String>,
    pub layers: Vec<Layer>,
    pub skills: String,
    pub goes_on: bool,
    /// The versions that a session that goes on has. Null where the request does not say.
    pub had: Value,
}

/// One layer, for the prompt.
pub struct Layer {
    /// Its name in the request's and the result's `layers`; none for one beside the base.
    pub key: Option<&'static str>,
    pub name: String,
    pub place: Place,
    /// The commit in the request: the one that the session has, or that a new one is to read.
    pub version: Option<String>,
    /// Whether the session's version is known to be of this place. The rules can have moved
    /// the layer since, and the request has the commit alone.
    pub placed: bool,
    /// What the prompt says of it, or why it is not at hand.
    pub read: std::result::Result<Read, String>,
}

/// A layer at `commit`. `blob` names its text, which most landings leave as it is.
#[derive(Debug, PartialEq)]
pub enum Read {
    /// The session has this text.
    Same { commit: String },
    Change {
        commit: String,
        blob: String,
        diff: String,
    },
    Whole {
        commit: String,
        blob: String,
        text: String,
    },
}

impl Read {
    fn commit(&self) -> &str {
        match self {
            Self::Same { commit } | Self::Change { commit, .. } | Self::Whole { commit, .. } => {
                commit
            }
        }
    }
}

impl Place {
    pub fn file(&self) -> &str {
        self.path.as_deref().unwrap_or(PROJECT)
    }
}

impl Base {
    /// Whether nothing is known of what the session has: it began before its layers did, or
    /// the bridge does not say. Skip layer text and state, but still index skills.
    fn unknown(&self) -> bool {
        self.goes_on && !self.had.is_object()
    }

    /// The layers that the session has as they are now, once it was given the prompt. One that
    /// cannot be read is left out, so the next turn gives it whole.
    fn current(&self) -> impl Iterator<Item = (&'static str, &str, &Place)> {
        self.layers.iter().filter_map(|layer| {
            let read = layer.read.as_ref().ok()?;
            Some((layer.key?, read.commit(), &layer.place))
        })
    }

    /// Their versions, for the result.
    pub fn versions(&self) -> Value {
        let mut versions = json!({});
        for (key, commit, _) in self.current() {
            versions[key] = json!(commit);
        }
        versions
    }

    /// Keep where the session has its layers from. A turn without a task has a new session
    /// each time, so nothing is kept of it.
    fn keep(&self, env: &Env, j: &Job) {
        if j.taskless() {
            return;
        }
        let mut places = json!({});
        for (key, commit, place) in self.current() {
            places[key] = origin(commit, place);
        }
        let write = || -> anyhow::Result<()> {
            let file = kept_file(env, j)?;
            let dir = file.parent().expect("layer file has a parent");
            crate::distil::prune(env, dir);
            // Where the write fails, no older one may stand for this session.
            let _ = std::fs::remove_file(&file);
            let mut new = tempfile::NamedTempFile::new_in(dir)?;
            serde_json::to_writer(&mut new, &places)?;
            new.persist(file)?;
            Ok(())
        };
        if let Err(e) = write() {
            tracing::warn!(
                "the next turn gives the layers whole, as their places are not kept: {e:#}"
            );
        }
    }

    /// State them in the turn's result. A run that did not end well may not have taken its
    /// prompt, so a new session then has none, and one that goes on has those of before.
    pub fn state(&self, env: &Env, j: &Job, result: &mut Value, run: &Run) {
        if !run.launched || self.unknown() {
            return;
        }
        if run.error.is_none() && !run.quota {
            result["layers"] = self.versions();
            self.keep(env, j);
        } else if !self.goes_on {
            result["layers"] = json!({});
        }
    }
}

/// A layer's text as a session was given it.
fn origin(commit: &str, place: &Place) -> Value {
    json!({"commit":commit,"repo":place.repo,"path":place.file()})
}

/// What this host keeps of the session's layers. Its name has 64 hex digits, of the whole
/// binding: two seats can share a session name, and a new number is a new session.
fn kept_file(env: &Env, j: &Job) -> anyhow::Result<PathBuf> {
    let b = &j.binding;
    let session = json!([b.host, b.account, b.model, j.copy()]);
    let digest = Sha256::digest(session.to_string());
    crate::distil::record_file(&state_dir(env)?, &format!("layers-{digest:x}.json"))
}

/// Null where nothing is kept: the session then has each layer from a place not known.
fn kept(env: &Env, j: &Job) -> Value {
    let read = || -> anyhow::Result<Value> {
        let text = crate::read_regular(&kept_file(env, j)?)?;
        Ok(serde_json::from_str(&text)?)
    };
    read().unwrap_or_default()
}

/// The base of a turn that has not read the rules yet.
pub async fn start(env: &Env, j: &Job, control: &mut Control<'_>) -> Base {
    let rules = read_rules(env, j, control).await;
    load(env, j, rules, &[], control).await
}

pub async fn read_rules(
    env: &Env,
    j: &Job,
    control: &mut Control<'_>,
) -> std::result::Result<Value, String> {
    crate::groups::read(env, j, control).await;
    crate::lines::rules(control)
        .await
        .map_err(|e| e.to_string())
}

fn begin(j: &Job) -> Base {
    let goes_on = j.resume().is_some();
    Base {
        goes_on,
        had: if goes_on {
            j.layers.clone()
        } else {
            Value::Null
        },
        ..Base::default()
    }
}

/// The core, the project's and the role's, in that order, and then any `extra` layers
/// (for a `note.distil` turn, the layers named by its notes) not already among them. A
/// turn that is about no repository, or a `note.distil` turn, has no base project layer.
/// One that cannot be read holds up nothing.
pub async fn load(
    env: &Env,
    j: &Job,
    rules: std::result::Result<Value, String>,
    extra: &[(String, Place)],
    control: &mut Control<'_>,
) -> Base {
    let mut base = begin(j);
    let rules = match rules {
        Ok(rules) if rules.is_null() => Err("there is no `doc.rules`".to_owned()),
        rules => rules,
    };
    let rules = rules.unwrap_or_else(|why| {
        tracing::warn!("the core's and the role's layer have no place: {why}");
        if !base.unknown() {
            base.unplaced = Some(single_line(&why, 300));
        }
        Value::Null
    });
    // The turn runs once, so nothing was set before.
    let _ = j.figures.set(rules["roles"].clone());
    if !rules.is_null() {
        let slots = &rules["builder"]["test_slots"];
        let has = |repos: &Value| repos[j.repo()].as_u64().is_some_and(|n| n > 0);
        let mut hosts = slots.as_object().into_iter().flat_map(|all| all.values());
        let _ = j.places.set(hosts.any(has));
        let _ = j.own_places.set(has(&slots[&j.binding.host]));
    }
    if !base.unknown() {
        base.layers = wanted(j, &rules, extra);
    }
    if base.goes_on && !base.layers.is_empty() {
        let kept = kept(env, j);
        for layer in &mut base.layers {
            if let (Some(key), Some(version)) = (layer.key, &layer.version) {
                layer.placed = kept[key] == origin(version, &layer.place);
            }
        }
    }
    let limits = Limits::read(env);
    let mut index = skills::Index::new(j, &limits);
    let sources = skills::sources(j, &rules, &limits);
    let mut repos = sources.clone();
    for layer in &base.layers {
        if !repos.contains(&layer.place.repo) {
            repos.push(layer.place.repo.clone());
        }
    }
    for repo in repos {
        // Also an end that came before the first layer: the next step would forget it.
        if control.ended().is_some() {
            break;
        }
        let layers = base.layers.iter_mut();
        let mut layers: Vec<_> = layers.filter(|l| l.place.repo == repo).collect();
        let skills = sources
            .contains(&repo)
            .then_some((repo.as_str(), &mut index));
        let done = match limits.clone_url(&repo) {
            Ok(url) => {
                let step = read(
                    &url,
                    &mut layers,
                    base.goes_on,
                    control.stop.clone(),
                    skills,
                );
                control.step(step).await.map_err(|e| e.to_string())
            }
            Err(why) => Err(why),
        };
        if let Err(why) = &done
            && sources.contains(&repo)
        {
            tracing::warn!("cannot index skills in {repo}: {why}");
        }
        for layer in layers {
            if let Err(why) = &done {
                layer.read = Err(why.clone());
            }
            if let Err(why) = &mut layer.read {
                *why = single_line(why, 300);
                tracing::warn!("{} is not read: {why}", layer.name);
            }
        }
    }
    base.skills = index.text;
    base
}

fn wanted(j: &Job, rules: &Value, extra: &[(String, Place)]) -> Vec<Layer> {
    let context = &rules["context"];
    let project = (!j.has_lines())
        .then(|| j.repo())
        .filter(|s| matches(s, crate::lines::REPO))
        .map(|repo| Place {
            repo: repo.into(),
            path: None,
        });
    let base = [
        (
            "core",
            "the core layer".to_owned(),
            crate::lines::row(&context["core"]),
        ),
        ("project", "the project layer".to_owned(), project),
        (
            "role",
            format!("the layer of the role {}", j.role),
            crate::lines::row(&context["layers"][&j.role]),
        ),
    ];
    // A first review starts anew though its binding has a session. The versions are then of
    // that session, and none that this one is to read.
    let stale = j.resume().is_none() && j.binding.session.is_some();
    let version = |key: &str| {
        let version = j.layers[key].as_str().filter(|_| !stale);
        version.filter(|v| check_head(v).is_ok()).map(str::to_owned)
    };
    let unread = || Err("it was not read".to_owned());
    let mut layers: Vec<_> = base
        .into_iter()
        .filter_map(|(key, name, place)| {
            Some(Layer {
                key: Some(key),
                name,
                place: place?,
                version: version(key),
                placed: false,
                read: unread(),
            })
        })
        .collect();
    for (name, place) in extra {
        if layers.iter().all(|l| l.place != *place) {
            layers.push(Layer {
                key: None,
                name: name.clone(),
                place: place.clone(),
                version: None,
                placed: false,
                read: unread(),
            });
        }
    }
    layers
}

/// Read `layers`, all of the repository at `url`. A new session takes each at its version,
/// else at the tip of `main`, with one fetch. One that goes on takes the tip, and fetches
/// nothing where it has that commit and needs no skill index. A version from another
/// place, or from one not known, is compared with nothing: the text is given whole.
async fn read(
    url: &str,
    layers: &mut [&mut Layer],
    goes_on: bool,
    stop: Stop,
    skills: Option<(&str, &mut skills::Index<'_>)>,
) -> Result<()> {
    let scratch = Scratch::new(stop)?;
    let mut tip: Option<String> = None;
    if goes_on {
        let commit = scratch.tip(url).await?;
        if skills.is_none()
            && layers
                .iter()
                .all(|l| l.placed && l.version.as_ref() == Some(&commit))
        {
            for layer in layers.iter_mut() {
                let commit = commit.clone();
                layer.read = Ok(Read::Same { commit });
            }
            return Ok(());
        }
        tip = Some(commit);
    }
    let main = format!("+refs/heads/main:{TIP}");
    let from = |version: &Option<String>| -> String {
        let commit = tip.as_ref().or(version.as_ref());
        commit.unwrap_or(&main).clone()
    };
    let mut wants: Vec<String> = Vec::new();
    for layer in layers.iter() {
        let had = layer.version.clone().filter(|_| !goes_on || layer.placed);
        for want in [Some(from(&layer.version)), had] {
            if let Some(want) = want.filter(|want| !wants.contains(want)) {
                wants.push(want);
            }
        }
    }
    // Never take a skill from a layer version supplied by the request.
    let latest = from(&None);
    if skills.is_some() && !wants.contains(&latest) {
        wants.push(latest.clone());
    }
    let gone = scratch.fetch(url, &wants).await?;
    for layer in layers.iter_mut() {
        let want = from(&layer.version);
        layer.read = if let Some((_, why)) = gone.iter().find(|(gone, _)| *gone == want) {
            Err(why.clone())
        } else {
            let rev = if want == main { TIP } else { want.as_str() };
            let had = layer.version.as_deref().filter(|_| goes_on && layer.placed);
            let text = scratch.text(rev, layer.place.file(), had);
            text.map_err(|e| e.to_string())
        };
    }
    if let Some((repo, index)) = skills {
        let rev = tip.as_deref().unwrap_or(TIP);
        if let Some((_, why)) = gone.iter().find(|(want, _)| *want == latest) {
            tracing::warn!("cannot index skills in {repo}: {why}");
        } else if let Err(e) = index
            .add(repo, &scratch.trees.git, scratch.dir.path(), rev)
            .await
        {
            tracing::warn!("cannot index skills in {repo}: {e}");
        }
    }
    Ok(())
}

/// A repository of the turn's own with one commit of the forge's.
pub struct Fetched {
    scratch: Scratch,
    pub commit: String,
}

impl Fetched {
    /// Whether the commit has the file or the directory `path`.
    pub fn has(&self, path: &str) -> Result<bool> {
        let object = format!("{}:{path}", self.commit);
        let (git, dir) = (&self.scratch.trees.git, self.scratch.dir.path());
        Ok(git.output(dir, ["cat-file", "-e", &object])?.ok)
    }

    /// The first `most` bytes of the file `path` as text, and how many more it has. The
    /// `stop` of the fetch ends this too.
    pub async fn start(&self, path: &str, most: u64) -> Result<(String, u64)> {
        let blob = format!("{}:{path}", self.commit);
        let (git, at) = (&self.scratch.trees.git, self.scratch.dir.path());
        let size = git.stoppable_bytes(at, ["cat-file", "-s", &blob]).await?;
        let size = String::from_utf8_lossy(&size);
        let size: u64 = size
            .trim()
            .parse()
            .map_err(|_| TreeError::Invalid(format!("{path} has no size: {size}")))?;
        let text = git.stoppable_first(at, ["cat-file", "blob", &blob], Some(most));
        let text = String::from_utf8_lossy(&text.await?).into_owned();
        Ok((text, size.saturating_sub(most)))
    }
}

/// Fetch `version` of the repository at `url`, else the tip of its `main`. Each Git command has
/// `answer` for the forge. Without it only `stop` ends one.
pub async fn fetch(
    url: &str,
    version: Option<&str>,
    stop: Stop,
    answer: Option<&'static Wait>,
) -> Result<Fetched> {
    let mut scratch = Scratch::new(stop)?;
    scratch.trees.git.answer = answer;
    let commit = match version {
        Some(version) => version.to_owned(),
        None => scratch.tip(url).await?,
    };
    check_head(&commit)?;
    let want = std::slice::from_ref(&commit);
    scratch.fetch_all(url, want).await?;
    Ok(Fetched { scratch, commit })
}

/// A repository that is deleted after the read.
struct Scratch {
    dir: tempfile::TempDir,
    trees: Trees,
}

impl Scratch {
    fn new(stop: Stop) -> Result<Self> {
        let dir = tempfile::tempdir().map_err(|e| TreeError::io(&std::env::temp_dir(), e))?;
        let git = Git {
            host: stop.clone(),
            ..Git::default()
        };
        git.run(dir.path(), ["init", "--quiet"])?;
        let mut trees = Trees::new(dir.path().to_owned(), git);
        trees.git.under(stop);
        Ok(Self { dir, trees })
    }

    async fn tip(&self, url: &str) -> Result<String> {
        let main = ["ls-remote", "--", url, "refs/heads/main"];
        let listed = self.trees.git.remote(self.dir.path(), main).await?;
        let tip = listed.split_whitespace().next();
        let tip = tip.ok_or_else(|| TreeError::Invalid("the forge has no main of it".into()))?;
        check_head(tip)?;
        Ok(tip.to_owned())
    }

    /// Fetch `wants` at once. Those that the forge does not give come back with the reason:
    /// a version that is gone holds up no other.
    async fn fetch(&self, url: &str, wants: &[String]) -> Result<Vec<(String, String)>> {
        match self.fetch_all(url, wants).await {
            Ok(()) => Ok(vec![]),
            Err(TreeError::Git { code: Some(_), .. }) if wants.len() > 1 => {
                let mut gone = vec![];
                for want in wants {
                    if let Err(e) = self.fetch_all(url, std::slice::from_ref(want)).await {
                        gone.push((want.clone(), e.to_string()));
                    }
                }
                Ok(gone)
            }
            Err(e) => Err(e),
        }
    }

    async fn fetch_all(&self, url: &str, wants: &[String]) -> Result<()> {
        let mut fetch = vec!["fetch", "--quiet", "--no-tags", "--depth=1", "--", url];
        fetch.extend(wants.iter().map(String::as_str));
        self.trees.git.remote(self.dir.path(), fetch).await?;
        Ok(())
    }

    /// The file at `rev`, as a session that has it at the commit `had` is to be told of it.
    fn text(&self, rev: &str, file: &str, had: Option<&str>) -> Result<Read> {
        let (git, dir) = (&self.trees.git, self.dir.path());
        let commit = self.trees.rev(dir, rev)?;
        let at = format!("{commit}:{file}");
        // Before the read, which holds the whole file in memory.
        let size = git.run(dir, ["cat-file", "-s", &at])?;
        let size = size.trim();
        if !size.parse::<u64>().is_ok_and(|n| n <= MAX_BYTES) {
            let why = format!("{file} has {size} bytes, over {MAX_BYTES}");
            return Err(TreeError::Invalid(why));
        }
        let id = |at: &str| {
            let blob = git.run(dir, ["rev-parse", "--verify", at]);
            blob.map(|blob| blob.trim().to_owned())
        };
        // None too where the forge has that commit no more, or the layer was in another place.
        let old = had.and_then(|had| id(&format!("{had}:{file}")).ok());
        let blob = id(&at)?;
        if old.as_ref() == Some(&blob) {
            return Ok(Read::Same { commit });
        }
        let text = git.run_bytes_env(dir, ["cat-file", "blob", &blob], &[])?;
        let text = String::from_utf8_lossy(&text).into_owned();
        if let Some(old) = old {
            let diff = [
                "diff",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "--text",
                &old,
                &blob,
            ];
            let diff = git.run_bytes_env(dir, diff, &[])?;
            let diff = String::from_utf8_lossy(&diff);
            // Without the header, which names the two blobs only.
            let hunks = diff.find("\n@@").map(|at| &diff[at + 1..]);
            if let Some(hunks) = hunks.filter(|d| d.len() < text.len()) {
                let diff = hunks.to_owned();
                return Ok(Read::Change { commit, blob, diff });
            }
        }
        Ok(Read::Whole { commit, blob, text })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job::{contract, example};

    const OLD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const NEW: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn rules() -> Value {
        let at = |path: &str| json!({"repo":"wrapper","path":path});
        json!({"context":{"core":at("core.md"),"layers":{
            "implementor":at("implementor.md"),"deputy":at("deputy.md")}}})
    }

    fn names(v: &Value) -> Vec<&'static str> {
        let layers = wanted(&Job::parse(v).unwrap(), &rules(), &[]);
        layers.iter().filter_map(|l| l.key).collect()
    }

    #[test]
    fn a_turn_about_no_repository_has_no_project_s_layer() {
        assert_eq!(names(&example("assign")), ["core", "project", "role"]);
        assert_eq!(names(&example("deputy-answers")), ["core", "role"]);
        // One without a place in the rules is left out.
        let j = Job::parse(&example("assign")).unwrap();
        let layers = wanted(&j, &json!({}), &[]);
        assert!(layers.len() == 1 && layers[0].place.repo == j.repo());
    }

    #[test]
    fn a_layer_that_cannot_be_read_now_has_no_version() {
        let mut v = example("assign");
        v["binding"]["session"] = json!("continued");
        v["layers"] = json!({"core":OLD,"project":OLD});
        let j = Job::parse(&v).unwrap();
        let mut base = begin(&j);
        base.layers = wanted(&j, &rules(), &[]);
        assert_eq!(base.versions(), json!({}));
        base.layers[0].read = Ok(Read::Same { commit: NEW.into() });
        assert_eq!(base.versions(), json!({"core":NEW}));
        // Without the rules the core's place is not known.
        base.layers = wanted(&j, &Value::Null, &[]);
        base.unplaced = Some("denied".into());
        assert_eq!(base.versions(), json!({}));
    }

    #[test]
    fn only_a_run_that_ended_well_gives_the_session_its_versions() {
        let dir = tempfile::tempdir().unwrap();
        let env: Env = [("XDG_STATE_HOME".into(), dir.path().into())].into();
        let j = Job::parse(&example("assign")).unwrap();
        let stated = |base: &Base, launched: bool, error: Option<&str>| {
            let mut run = Run::default();
            (run.launched, run.error) = (launched, error.map(str::to_owned));
            let mut result = json!({});
            base.state(&env, &j, &mut result, &run);
            result.get("layers").cloned()
        };
        let mut v = example("assign");
        v.as_object_mut().unwrap().remove("layers");
        let new = begin(&Job::parse(&v).unwrap());
        assert_eq!(stated(&new, true, None), Some(json!({})));
        assert_eq!(stated(&new, true, Some("died")), Some(json!({})));
        assert_eq!(stated(&new, false, Some("no start")), None);
        v["binding"]["session"] = json!("continued");
        // The bridge does not say what the session has.
        let unknown = begin(&Job::parse(&v).unwrap());
        assert!(unknown.unknown());
        assert_eq!(stated(&unknown, true, None), None);
        v["layers"] = json!({"core":OLD});
        let mut known = begin(&Job::parse(&v).unwrap());
        known.layers = wanted(&j, &rules(), &[]);
        known.layers[0].read = Ok(Read::Same { commit: OLD.into() });
        assert_eq!(stated(&known, true, Some("died")), None);
        assert_eq!(kept(&env, &j), json!({}));
        assert_eq!(stated(&known, true, None), Some(json!({"core":OLD})));
        let place = json!({"commit":OLD,"repo":"wrapper","path":"core.md"});
        assert_eq!(kept(&env, &j), json!({"core":place}));
    }

    #[test]
    fn each_binding_has_a_file_of_its_own_for_its_layers() {
        let dir = tempfile::tempdir().unwrap();
        let env: Env = [("XDG_STATE_HOME".into(), dir.path().into())].into();
        let file = |change: &dyn Fn(&mut Job)| {
            let mut j = Job::parse(&example("assign")).unwrap();
            change(&mut j);
            (j.session_name(), kept_file(&env, &j).unwrap())
        };
        let seat =
            |role: &str, repo: &str| json!({"kind":"worker","role":role,"repo":repo,"issue":3});
        let one = file(&|j| j.seat = seat("review", "final-x"));
        assert_eq!(one, file(&|j| j.seat = seat("review", "final-x")));
        // The two share their written name, and so the name of their sessions.
        let two = file(&|j| j.seat = seat("review-final", "x"));
        assert_eq!(one.0, two.0);
        assert_ne!(one.1, two.1);
        let first = file(&|_| ()).1;
        assert!(first.parent().unwrap().ends_with("expiring"));
        for other in [
            file(&|j| j.binding.host = "other".into()),
            file(&|j| j.binding.account = "other".into()),
            file(&|j| j.binding.model = "other".into()),
            file(&|j| j.binding.number += 1),
        ] {
            assert_ne!(first, other.1);
        }
    }

    #[tokio::test]
    async fn an_end_before_the_first_layer_starts_no_read() {
        let mut v = example("control-seat-topic");
        v["turn_id"] = json!("20261219T111000Z-host-a-architect-1-1");
        v["role"] = json!("architect");
        v["seat"]["name"] = json!("architect");
        v.as_object_mut().unwrap().remove("topic");
        v["binding"].as_object_mut().unwrap().remove("number");
        v["notes"][0]["note"] = contract("roles/note.distil.v1.examples/ok/project.json");
        let j = Job::parse(&v).unwrap();
        let dir = tempfile::tempdir().unwrap();
        // The file is not there, so a layer that is tried says that it has no address.
        let env: Env = [
            (
                "HGL_AI_HOST_FILE".into(),
                dir.path().join("host.toml").into(),
            ),
            ("XDG_STATE_HOME".into(), dir.path().into()),
        ]
        .into();
        let own = Place {
            repo: "demo".into(),
            path: None,
        };
        let extra = [("the project layer of demo".to_owned(), own)];
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let mut control = Control::new(&j, rx);
        let no_places = || Ok(json!({}));
        let base = load(&env, &j, no_places(), &extra, &mut control).await;
        let unset = Err("clone_url is not set in [roles] or [tree]".to_owned());
        assert_eq!(base.layers[0].read, unset);
        // As the read of the rules does, a step takes the end.
        let end = json!({"turn":j.turn_id,"reason":"stuck","decision":{"action":"end"}});
        tx.send(end).await.unwrap();
        let stop = control.stop.clone();
        control.step(stop.asked()).await;
        assert!(control.ended().is_some());
        let base = load(&env, &j, no_places(), &extra, &mut control).await;
        assert_eq!(base.layers.len(), 1);
        assert_eq!(base.layers[0].read, Err("it was not read".to_owned()));
    }
}
