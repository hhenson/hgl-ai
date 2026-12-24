//! The context layers that a session starts from (page 2, context in layers), as `main` or
//! the request's version has them on the forge. Only [`crate::distil`]'s turn loads them yet.
use crate::{
    Env, Git, Result, TreeError, Trees, check_head,
    distil::Place,
    job::{Job, matches},
    redact::single_line,
    soft_limit::Control,
};
use hgl_ai_kit::settings;
use serde::Deserialize;
use serde_json::{Value, json};
use std::ffi::OsStr;

/// Where a project's layer starts. No row of the rules places it.
const PROJECT: &str = "AGENTS.md";
/// Far above the cap of any layer, which is about 30,000 tokens.
const MAX_BYTES: usize = 1 << 20;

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

/// `[tree]` of the host file, of which this takes the one key: roles and tree reach the same
/// forge under the same login.
#[derive(Deserialize)]
struct Remote {
    clone_url: String,
}

/// The core, the project's and the role's, in that order, and then the layer `own` that the
/// note is for, where it is none of them. One that cannot be read holds up nothing: a note
/// comes once, and its lines would be lost.
pub async fn load(
    env: &Env,
    j: &Job,
    rules: &Value,
    own: &Place,
    control: &mut Control<'_>,
) -> Vec<Layer> {
    let mut layers = wanted(j, rules, own);
    let url = settings::host_file_from(|key| env.get(OsStr::new(key)).cloned())
        .and_then(|file| settings::load_from::<Remote>(&file, "tree"))
        .map(|remote| remote.clone_url);
    for layer in &mut layers {
        let read = match &url {
            Ok(url) => {
                let version = layer.key.and_then(|key| j.layers[key].as_str());
                let url = url.replace("{repo}", &layer.place.repo);
                let stop = control.stop.clone();
                let read = read(&url, layer.place.file(), version, stop);
                control.step(read).await.map_err(|e| e.to_string())
            }
            Err(e) => Err(format!("the host file gives no [tree] clone_url: {e}")),
        };
        layer.read = read.map_err(|why| single_line(&why, 300));
        if let Err(why) = &layer.read {
            tracing::warn!("{} is not read: {why}", layer.name);
        }
        if control.ended().is_some() {
            break;
        }
    }
    layers
}

fn wanted(j: &Job, rules: &Value, own: &Place) -> Vec<Layer> {
    let note = &j.items()[0].note;
    let context = &rules["context"];
    let repo = [&note["body"]["repo"], &note["env"]["about"]["repo"]];
    let repo = repo.into_iter().find_map(Value::as_str);
    let project = repo
        .filter(|s| matches(s, crate::distil::REPO))
        .map(|repo| Place {
            repo: repo.into(),
            path: None,
        });
    let base = [
        (
            "core",
            "the core layer".to_owned(),
            crate::distil::row(&context["core"]),
        ),
        ("project", "the project layer".to_owned(), project),
        (
            "role",
            format!("the layer of the role {}", j.role),
            crate::distil::row(&context["layers"][&j.role]),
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
    if layers.iter().all(|l| l.place != *own) {
        layers.push(Layer {
            key: None,
            name: crate::distil::layer(j),
            place: own.clone(),
            read: unread(),
        });
    }
    layers
}

/// The file at `version`, else at the tip of `main`, with that commit.
async fn read(
    url: &str,
    file: &str,
    version: Option<&str>,
    stop: crate::child::Stop,
) -> Result<(String, String)> {
    let dir = tempfile::tempdir().map_err(|e| TreeError::io(&std::env::temp_dir(), e))?;
    let git = Git::default();
    git.run(dir.path(), ["init", "--quiet"])?;
    let mut trees = Trees::new(dir.path().to_owned(), git);
    trees.git.stop = stop;
    let (git, dir) = (&trees.git, dir.path());
    let commit = match version {
        Some(version) => version.to_owned(),
        None => {
            let main = ["ls-remote", "--", url, "refs/heads/main"];
            let listed = git.remote(dir, main).await?;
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
    git.remote(dir, fetch).await?;
    let blob = format!("{commit}:{file}");
    let text = git.run_bytes_env(dir, ["cat-file", "blob", &blob], &[])?;
    if text.len() > MAX_BYTES {
        let why = format!("{file} has {} bytes, over {MAX_BYTES}", text.len());
        return Err(TreeError::Invalid(why));
    }
    Ok((commit, String::from_utf8_lossy(&text).into_owned()))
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
