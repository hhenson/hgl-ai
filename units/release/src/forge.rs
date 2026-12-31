//! The forge as the unit reads it: Git for everything that is in the repository, and the
//! forge's API for the title of a pull request, which v3's lander does not write into the
//! landing. It writes the `main` of a repository that changes on GitHub first, and the tag of a
//! release that is out.

use std::sync::Arc;

use anyhow::{Context as _, Result, anyhow, ensure};
use async_trait::async_trait;
use hgl_ai_kit::settings::expand;
use serde::Deserialize;

use crate::{
    figures::Live,
    git::{Copy, Remote, Shelf, is_plain_tag},
    list::{From, List},
    sources::{Extra, Forge, Landing, Pin, Seen},
};

/// `[release.forge]`, which `install release` writes. Other keys are for other steps.
#[derive(Clone, Debug, Deserialize)]
pub struct Settings {
    /// Such as `https://forge.example/api/v1`.
    pub api_base: String,
    /// The user whose repositories the list names.
    pub owner: String,
    #[serde(default = "main")]
    pub main: String,
    /// The file that holds the token of the unit's own user.
    pub token_file: String,
}

fn main() -> String {
    "main".into()
}

/// The forge of a service.
pub struct Fleet {
    settings: Settings,
    /// The address of the forge's pages, without a slash at its end.
    web: String,
    /// Holds a bare copy of each repository.
    shelf: Arc<Shelf>,
    figures: Arc<Live>,
    list: Arc<List>,
    http: reqwest::Client,
}

impl Fleet {
    pub fn new(
        settings: Settings,
        shelf: Arc<Shelf>,
        figures: Arc<Live>,
        list: Arc<List>,
    ) -> Result<Self> {
        let web = settings.api_base.trim_end_matches('/');
        let web = web
            .strip_suffix("/api/v1")
            .context("[release.forge] api_base does not end in /api/v1")?;
        let url = url::Url::parse(web).map_err(|_| anyhow!("api_base is no address"))?;
        ensure!(
            matches!(url.scheme(), "http" | "https") && url.password().is_none(),
            "[release.forge] api_base is not an HTTP address without a credential"
        );
        let _ = rustls::crypto::ring::default_provider().install_default();
        let http = reqwest::Client::builder()
            .user_agent(concat!("hgl-ai/", env!("CARGO_PKG_VERSION")))
            // The token never follows one.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| anyhow!("cannot build an HTTP client"))?;
        Ok(Self {
            web: web.to_owned(),
            settings,
            shelf,
            figures,
            list,
            http,
        })
    }

    fn wait(&self) -> chrono::Duration {
        self.figures.now(&self.list).fetch_wait
    }

    fn remote(&self, repo: &str) -> Result<Remote> {
        Ok(Remote {
            url: format!("{}/{}/{repo}.git", self.web, self.settings.owner),
            authorization: Some(self.token()?),
            main: self.settings.main.clone(),
        })
    }

    /// Read at each use, so a new one needs no restart. No error shows what it holds.
    fn token(&self) -> Result<String> {
        let unread = || anyhow!("the forge's token_file cannot be read");
        let path = expand(&self.settings.token_file).map_err(|_| unread())?;
        let token = std::fs::read_to_string(path).map_err(|_| unread())?;
        let token = token.trim();
        let plain = !token.is_empty() && token.bytes().all(|b| b.is_ascii_graphic());
        ensure!(plain, "the forge's token_file does not hold one token");
        Ok(format!("token {token}"))
    }

    fn copy(&self, repo: &str) -> Copy {
        // The list has checked the name.
        self.shelf.copy(repo, self.wait())
    }
}

#[async_trait]
impl Forge for Fleet {
    async fn look(&self, repo: &str) -> Result<Seen> {
        self.copy(repo).fetch(&self.remote(repo)?).await
    }

    async fn line(&self, repo: &str, upto: &str) -> Result<Vec<Landing>> {
        self.copy(repo).line(upto).await
    }

    async fn texts(&self, repo: &str, files: &[(&str, &str)]) -> Result<Vec<Option<String>>> {
        self.copy(repo).texts(files).await
    }

    async fn pins(&self, repo: &str, commit: &str) -> Result<Vec<Pin>> {
        self.copy(repo).pins(commit).await
    }

    async fn beyond(&self, repo: &str, of: &str, without: &str) -> Result<Vec<Extra>> {
        self.copy(repo).beyond(of, without).await
    }

    async fn push_main(&self, repo: &str, commit: &str, from: &str) -> Result<()> {
        // Of every other repository the lander alone moves `main`.
        let follows = |s: &crate::list::Sync| s.from == From::Github;
        ensure!(
            self.list.synced(repo).is_some_and(follows),
            "the forge's {repo} does not follow GitHub, by the release list"
        );
        let name = format!("refs/heads/{}", self.settings.main);
        let remote = self.remote(repo)?;
        let push = self.copy(repo);
        push.push(&remote, &name, commit, Some(from)).await
    }

    async fn own_tag(&self, repo: &str, tag: &str) -> Result<Option<String>> {
        self.copy(repo).tag_at(tag).await
    }

    async fn push_tag(&self, repo: &str, tag: &str, commit: &str) -> Result<()> {
        ensure!(
            self.list.release(repo).is_some() && is_plain_tag(tag),
            "{repo} gets no such tag, by the release list"
        );
        let remote = self.remote(repo)?;
        let name = format!("refs/tags/{tag}");
        let push = self.copy(repo);
        push.push(&remote, &name, commit, None).await
    }

    async fn title(&self, repo: &str, pr: u64) -> Result<String> {
        #[derive(Deserialize)]
        struct Pull {
            title: String,
        }
        let owner = &self.settings.owner;
        let url = format!("{}/api/v1/repos/{owner}/{repo}/pulls/{pr}", self.web);
        let asked = self
            .http
            .get(url)
            .timeout(self.wait().to_std().unwrap_or_default());
        let asked = asked.header(reqwest::header::AUTHORIZATION, self.token()?);
        let reply = asked
            .send()
            .await
            .map_err(|_| anyhow!("the forge did not answer"))?;
        let status = reply.status().as_u16();
        ensure!(status == 200, "the forge answered {status}");
        let body = reply
            .bytes()
            .await
            .map_err(|_| anyhow!("the forge's answer broke off"))?;
        let pull: Pull = serde_json::from_slice(&body)
            .map_err(|_| anyhow!("the forge's answer is no pull request"))?;
        Ok(pull.title)
    }
}
