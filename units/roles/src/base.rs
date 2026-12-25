//! The context layers that a session starts from (page 2, context in layers), as `main` or
//! the request's version has them on the forge. The turns of [`crate::lines`] and
//! [`crate::deputy`] load them, and [`crate::open`] fetches a record as they are fetched.
use crate::{
    Env, Git, Result, TreeError, Trees, check_head,
    job::{Job, matches},
    limits::{FORGE_ANSWER, Limits, Wait},
    lines::Place,
    redact::single_line,
    soft_limit::Control,
};
use serde_json::{Value, json};
use std::io::Read;

/// Where a project's layer starts. No row of the rules places it.
const PROJECT: &str = "AGENTS.md";
/// Far above the cap of any layer, which is about 30,000 tokens.
const MAX_BYTES: u64 = 1 << 20;

/// One layer, for the prompt.
pub struct Layer {
    /// Its name in the request's and the result's `layers`; none for one beside the base.
    pub key: Option<&'static str>,
    pub name: String,
    pub place: Place,
    /// The commit and the text, or why it is not at hand.
    pub read: std::result::Result<(String, String), String>,
}

impl Place {
    pub fn file(&self) -> &str {
        self.path.as_deref().unwrap_or(PROJECT)
    }
}

/// The core, the project's and the role's, in that order, and then the layer `own` that the
/// note is for, where it is none of them. Without an `own` the turn is about no project, and
/// has the core and the role's alone. One that cannot be read holds up nothing: a note
/// comes once, and its lines would be lost.
pub async fn load(
    env: &Env,
    j: &Job,
    rules: &Value,
    own: Option<&Place>,
    control: &mut Control<'_>,
) -> Vec<Layer> {
    let mut layers = wanted(j, rules, own);
    let limits = Limits::read(env);
    for layer in &mut layers {
        // Also an end that came before the first layer: the next step would forget it.
        if control.ended().is_some() {
            break;
        }
        let read = match limits.clone_url(&layer.place.repo) {
            Ok(url) => {
                let version = layer.key.and_then(|key| j.layers[key].as_str());
                let stop = control.stop.clone();
                let read = read(&url, layer.place.file(), version, stop);
                control.step(read).await.map_err(|e| e.to_string())
            }
            Err(why) => Err(why),
        };
        layer.read = read.map_err(|why| single_line(&why, 300));
        if let Err(why) = &layer.read {
            tracing::warn!("{} is not read: {why}", layer.name);
        }
    }
    layers
}

fn wanted(j: &Job, rules: &Value, own: Option<&Place>) -> Vec<Layer> {
    let note = &j.items()[0].note;
    let context = &rules["context"];
    // Only a project's lines name it in the body. The bridge stamps the worker that sent them,
    // and leaves `about` empty.
    let env = &note["env"];
    let repo = [
        &note["body"]["repo"],
        &env["seat_parts"]["repo"],
        &env["about"]["repo"],
    ];
    let repo = repo.into_iter().find_map(Value::as_str);
    let project = repo
        .filter(|s| own.is_some() && matches(s, crate::lines::REPO))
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
    let unread = || Err("it was not read".to_owned());
    let mut layers: Vec<_> = base
        .into_iter()
        .filter_map(|(key, name, place)| {
            Some(Layer {
                key: Some(key),
                name,
                place: place?,
                read: unread(),
            })
        })
        .collect();
    if let Some(own) = own
        && layers.iter().all(|l| l.place != *own)
    {
        layers.push(Layer {
            key: None,
            name: crate::lines::layer(j),
            place: own.clone(),
            read: unread(),
        });
    }
    layers
}

/// A repository of the turn's own with one commit of the forge's.
pub struct Fetched {
    dir: tempfile::TempDir,
    trees: Trees,
    pub commit: String,
}

impl Fetched {
    /// Whether the commit has the file or the directory `path`.
    pub fn has(&self, path: &str) -> Result<bool> {
        let object = format!("{}:{path}", self.commit);
        let found = self
            .trees
            .git
            .output(self.dir.path(), ["cat-file", "-e", &object])?;
        Ok(found.ok)
    }

    /// The size of the file `path`.
    fn size(&self, path: &str) -> Result<u64> {
        let blob = format!("{}:{path}", self.commit);
        let git = &self.trees.git;
        let size = git.run(self.dir.path(), ["cat-file", "-s", &blob])?;
        let size = size.trim();
        size.parse()
            .map_err(|_| TreeError::Invalid(format!("{path} has no size: {size}")))
    }

    /// The first `most` bytes of the file `path` as text, and how many more it has.
    pub fn start(&self, path: &str, most: u64) -> Result<(String, u64)> {
        let blob = format!("{}:{path}", self.commit);
        let args = ["cat-file".to_owned(), "blob".into(), blob];
        let git = &self.trees.git;
        let (text, more) = git.read(self.dir.path(), &args, |out| {
            let mut text = Vec::new();
            Read::take(&mut *out, most).read_to_end(&mut text)?;
            // To its end: Git fails where nobody reads on.
            let more = std::io::copy(out, &mut std::io::sink())?;
            Ok((text, more))
        })?;
        Ok((String::from_utf8_lossy(&text).into_owned(), more))
    }
}

/// Fetch `version` of the repository at `url`, else the tip of its `main`. Each Git command has
/// `answer` for the forge. Without it only `stop` ends one.
pub async fn fetch(
    url: &str,
    version: Option<&str>,
    stop: crate::child::Stop,
    answer: Option<&'static Wait>,
) -> Result<Fetched> {
    let dir = tempfile::tempdir().map_err(|e| TreeError::io(&std::env::temp_dir(), e))?;
    let git = Git {
        host: stop.clone(),
        ..Git::default()
    };
    git.run(dir.path(), ["init", "--quiet"])?;
    let mut trees = Trees::new(dir.path().to_owned(), git);
    trees.git.under(stop);
    trees.git.answer = answer;
    let (git, at) = (&trees.git, dir.path());
    let commit = match version {
        Some(version) => version.to_owned(),
        None => {
            let main = ["ls-remote", "--", url, "refs/heads/main"];
            let listed = git.remote(at, main).await?;
            let tip = listed.split_whitespace().next();
            tip.ok_or_else(|| TreeError::Invalid("the forge has no main of it".into()))?
                .to_owned()
        }
    };
    check_head(&commit)?;
    let fetch = [
        "fetch",
        "--quiet",
        "--no-tags",
        "--depth=1",
        "--",
        url,
        &commit,
    ];
    git.remote(at, fetch).await?;
    Ok(Fetched { dir, trees, commit })
}

/// The file at `version`, else at the tip of `main`, with that commit.
async fn read(
    url: &str,
    file: &str,
    version: Option<&str>,
    stop: crate::child::Stop,
) -> Result<(String, String)> {
    let fetched = fetch(url, version, stop, Some(&FORGE_ANSWER)).await?;
    // Before the read, which holds the whole file in memory.
    let size = fetched.size(file)?;
    if size > MAX_BYTES {
        let why = format!("{file} has {size} bytes, over {MAX_BYTES}");
        return Err(TreeError::Invalid(why));
    }
    let (text, _) = fetched.start(file, MAX_BYTES)?;
    Ok((fetched.commit, text))
}

/// The versions that the session has, as the turn's result states them.
pub fn versions(layers: &[Layer]) -> Value {
    let mut versions = json!({});
    for layer in layers {
        if let (Some(key), Ok((commit, _))) = (layer.key, &layer.read) {
            versions[key] = json!(commit);
        }
    }
    versions
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job::{contract, example};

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
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let mut control = Control::new(&j, rx);
        let layers = load(&env, &j, &Value::Null, Some(&own), &mut control).await;
        let unset = Err("[roles] clone_url is not set".to_owned());
        assert_eq!(layers[0].read, unset);
        // As the read of the rules does, a step takes the end.
        let end = json!({"turn":j.turn_id,"reason":"stuck","decision":{"action":"end"}});
        tx.send(end).await.unwrap();
        let stop = control.stop.clone();
        control.step(stop.asked()).await;
        assert!(control.ended().is_some());
        let layers = load(&env, &j, &Value::Null, Some(&own), &mut control).await;
        assert_eq!(layers.len(), 1);
        assert_eq!(layers[0].read, Err("it was not read".to_owned()));
    }
}
