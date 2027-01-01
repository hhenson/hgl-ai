//! What a run of the hosted workflow reads and writes at GitHub (hgl-ai#8210). In its own
//! repository it has the token of the run, and in the tap one of the App that is installed there.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context as _, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use hgl_ai_kit::hub::{is_head, is_repo};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use super::{Client, Grant, Session, app::Token, http::Method, owned, place};
use crate::{
    assets::{Asset, Built, Release},
    redact::line,
};

/// A release page, which can be a draft.
pub(crate) struct Held {
    pub id: u64,
    pub release: Release,
}

/// The run that asks: its workflow's file, its tag and commit, its number and its attempt.
pub(crate) struct This<'a> {
    pub file: &'a str,
    pub tag: &'a str,
    pub commit: &'a str,
    pub run: u64,
    pub attempt: u64,
}

fn names(all: &[Value], before: &str, is: impl Fn(&Value) -> bool) -> BTreeSet<String> {
    let its = all.iter().filter(|one| is(one));
    let its = its.filter_map(|one| one["name"].as_str()?.strip_prefix(before));
    its.map(str::to_owned).collect()
}

impl Client {
    /// The repository of the run, with the token that the run was given.
    pub(crate) fn given(&self, repo: &str, token: &str) -> Result<Session<'_>> {
        ensure!(is_repo(repo), "not the name of a repository");
        let figures = self.figures.now(&self.list);
        let (api, owner) = place(&figures)?;
        Ok(Session {
            client: self,
            figures,
            api,
            owner,
            repo: repo.to_owned(),
            grant: Grant {
                word: "hosted",
                rights: owned(&[]),
            },
            token: Mutex::new(Token::given(token)),
        })
    }

    /// The tap, for its formula and the pull request: with a token for it alone.
    pub(crate) async fn formula(&self, tap: &str) -> Result<Session<'_>> {
        let rights = owned(&[("contents", "write"), ("pull_requests", "write")]);
        let word = "formula";
        self.open(tap, Grant { word, rights }).await
    }
}

impl Session<'_> {
    /// The release page of a tag. A draft is in the list alone.
    pub(crate) async fn held(&self, tag: &str) -> Result<Option<Held>> {
        let page = match self.get(&["releases", "tags", tag], &[]).await? {
            Some(page) => Some(page),
            None => self.first(&["releases"], |p| p["tag_name"] == tag).await?,
        };
        let Some(page) = page else {
            return Ok(None);
        };
        let id = page["id"].as_u64();
        let (Some(id), Some(draft)) = (id, page["draft"].as_bool()) else {
            anyhow::bail!("GitHub gave a release page that cannot be read");
        };
        let number = id.to_string();
        let path = ["releases", &number, "assets"];
        let assets = self
            .all(&path, &[], None)
            .await?
            .into_iter()
            .map(serde_json::from_value);
        let assets: Result<Vec<Asset>, _> = assets.collect();
        let assets = assets.ok();
        let assets = assets.context("GitHub gave a file of a release page that cannot be read")?;
        let release = Release { draft, assets };
        Ok(Some(Held { id, release }))
    }

    /// What was built for the tag at its commit: by each run of this workflow that is over, and
    /// by the attempts of this one before it. `artifact`: what the name of a kept file begins with.
    pub(crate) async fn built(&self, this: &This<'_>, artifact: &str) -> Result<Vec<Built>> {
        let runs = self.runs(this.commit).await?.into_iter().filter(|run| {
            run.id != this.run
                && run.status == "completed"
                && run.is_of(this.file)
                && run.head_branch.as_deref() == Some(this.tag)
                // Where GitHub does not say it, the attestation of what it built does.
                && run.is_of_tag(this.tag) != Some(false)
        });
        let mut ids: Vec<_> = runs.map(|run| (run.id, u64::MAX)).collect();
        if this.attempt > 1 {
            ids.push((this.run, this.attempt));
        }
        let mut built = Vec::new();
        for (run, before) in ids {
            let id = run.to_string();
            let path = ["actions", "runs", &id, "jobs"];
            let jobs = self.all(&path, &[("filter", "all")], Some("jobs")).await?;
            let path = ["actions", "runs", &id, "artifacts"];
            let kept = self.all(&path, &[], Some("artifacts")).await?;
            let is_passed = |job: &Value| {
                let attempt = job["run_attempt"].as_u64();
                attempt.is_some_and(|attempt| attempt < before) && job["conclusion"] == "success"
            };
            built.push(Built {
                run,
                from: format!("refs/tags/{}", this.tag),
                commit: this.commit.to_owned(),
                passed: names(&jobs, "build ", is_passed),
                kept: names(&kept, artifact, |one| one["expired"] == false),
            });
        }
        Ok(built)
    }

    /// The text of each of these files of a release page that is there whole.
    pub(crate) async fn texts_of(
        &self,
        release: &Release,
        names: &[String],
    ) -> Result<BTreeMap<String, String>> {
        let mut texts = BTreeMap::new();
        for asset in &release.assets {
            if asset.state == "uploaded" && names.contains(&asset.name) {
                let text = self.file(asset.id).await?.text;
                texts.extend(text.map(|text| (asset.name.clone(), text)));
            }
        }
        Ok(texts)
    }

    /// Make the draft of a tag that is there.
    pub(crate) async fn draft(&self, tag: &str, commit: &str, title: &str) -> Result<Held> {
        let body = json!({
            "tag_name": tag, "target_commitish": commit, "name": title, "draft": true,
            "generate_release_notes": true,
        });
        let made = self.write(Method::POST, &["releases"], &body).await?;
        let id = made["id"].as_u64();
        ensure!(made["draft"] == true, "GitHub did not make a draft");
        Ok(Held {
            id: id.context("GitHub made a draft without its number")?,
            release: Release {
                draft: true,
                assets: Vec::new(),
            },
        })
    }

    pub(crate) async fn take_away(&self, asset: u64) -> Result<()> {
        let path = ["releases", "assets", &asset.to_string()];
        self.write(Method::DELETE, &path, &Value::Null)
            .await
            .map(drop)
    }

    pub(crate) async fn let_out(&self, release: u64) -> Result<()> {
        let path = ["releases", &release.to_string()];
        let body = json!({ "draft": false });
        self.write(Method::PATCH, &path, &body).await.map(drop)
    }

    /// Put this text at `path` of a branch, which is made on `main` where it is not there yet.
    pub(crate) async fn put_text(
        &self,
        branch: &str,
        path: &str,
        text: &str,
        message: &str,
    ) -> Result<()> {
        let name = format!("heads/{branch}");
        let at = match self.at(&name).await? {
            Some(at) => at,
            None => {
                let main = self.at("heads/main").await?;
                let main = main.with_context(|| format!("{} has no main", self.repo))?;
                let body = json!({ "ref": format!("refs/{name}"), "sha": main });
                self.write(Method::POST, &["git", "refs"], &body).await?;
                main
            }
        };
        if self.text(path, &at).await?.as_deref() == Some(text) {
            return Ok(());
        }
        let path: Vec<_> = std::iter::once("contents").chain(path.split('/')).collect();
        let old = self.get(&path, &[("ref", &at)]).await?;
        let mut body =
            json!({ "message": message, "content": STANDARD.encode(text), "branch": branch });
        if let Some(old) = old {
            let old = old["sha"].as_str().filter(|sha| is_head(sha));
            body["sha"] = json!(old.context("GitHub gave a file without its checksum")?);
        }
        self.write(Method::PUT, &path, &body).await.map(drop)
    }

    /// Open a pull request from `branch` to `main`, and give its address.
    pub(crate) async fn open_pull(&self, branch: &str, title: &str, body: &str) -> Result<String> {
        let body = json!({ "title": title, "head": branch, "base": "main", "body": body });
        let made = self.write(Method::POST, &["pulls"], &body).await?;
        let url = made["html_url"].as_str();
        url.map(line)
            .context("GitHub opened a pull request without its address")
    }
}
