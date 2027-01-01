//! What the client goes by: the App (`[release.github]`, which `install release` writes),
//! and `[release.public]`, where GitHub is and every figure. Both are read again at each
//! step ([`crate::figures::Live`]).

use anyhow::{Context as _, Result, anyhow, ensure};
use chrono::Duration;
use hgl_ai_kit::hub::is_repo;
use serde::Deserialize;

use crate::{
    figures::{Kept, count, table, wait},
    list::List,
};

/// The release App.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct App {
    pub app_id: u64,
    /// Its private key in PEM form, a file that only the unit's login can read.
    pub key_file: String,
}

/// `[release.public]` as it is written. Each key but the two addresses may be left out.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Table {
    api_base: Option<String>,
    web_base: Option<String>,
    owner: Option<String>,
    answer_wait: Option<String>,
    git_wait: Option<String>,
    renew_before: Option<String>,
    min_life: Option<String>,
    clock_skew: Option<String>,
    poll_every: Option<String>,
    run_wait: Option<String>,
    page_size: Option<usize>,
    max_pages: Option<usize>,
    max_bytes: Option<usize>,
    max_message: Option<usize>,
    max_tag_depth: Option<usize>,
    index_base: Option<String>,
    market_base: Option<String>,
    file_wait: Option<String>,
    max_file: Option<usize>,
}

/// What is in force.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Public {
    pub app: App,
    /// GitHub's API and its pages, each without a slash at its end. Neither has a default:
    /// without them the unit has no GitHub.
    pub api_base: Option<String>,
    pub web_base: Option<String>,
    /// Whose repositories the list names there. Without it, the owner on the forge.
    pub owner: Option<String>,
    /// How long one answer, and one command of Git, may take.
    pub answer_wait: Duration,
    pub git_wait: Duration,
    /// A token with less time left than this is replaced.
    pub renew_before: Duration,
    /// A new token is taken only with at least this much time left, and at most the hour that
    /// GitHub gives and what the two clocks may differ.
    pub min_life: Duration,
    pub clock_skew: Duration,
    /// How often a workflow is looked at, and for how long the proof waits for one.
    pub poll_every: Duration,
    pub run_wait: Duration,
    /// Entries on one page of a list, pages of one list, and bytes of all its answers.
    pub page_size: usize,
    pub max_pages: usize,
    pub max_bytes: usize,
    /// Characters of GitHub's own words in an error.
    pub max_message: usize,
    /// Objects that are looked at under a ref to find its commit: a tag can be of a tag.
    pub max_tag_depth: usize,
    /// Where the package index answers for `PACKAGE/VERSION/json`, and where the Marketplace
    /// is. Without the one that a release needs it gets no tag.
    pub index_base: Option<String>,
    pub market_base: Option<String>,
    /// How long a published file may take to read, and the most bytes of one.
    pub file_wait: Duration,
    pub max_file: usize,
}

impl Default for Public {
    fn default() -> Self {
        Self {
            app: App::default(),
            api_base: None,
            web_base: None,
            owner: None,
            answer_wait: Duration::seconds(30),
            git_wait: Duration::minutes(10),
            renew_before: Duration::minutes(5),
            min_life: Duration::minutes(1),
            clock_skew: Duration::minutes(5),
            poll_every: Duration::seconds(10),
            run_wait: Duration::minutes(15),
            page_size: 100,
            max_pages: 100,
            max_bytes: 16 << 20,
            max_message: 300,
            max_tag_depth: 8,
            index_base: None,
            market_base: None,
            file_wait: Duration::minutes(10),
            max_file: 2 << 30,
        }
    }
}

/// An address that a credential may go to: HTTPS, or HTTP on this host alone.
fn address(key: &str, value: Option<String>) -> Result<Option<String>> {
    let Some(value) = value else { return Ok(None) };
    let url = url::Url::parse(&value).map_err(|_| anyhow!("{key} is no address"))?;
    let own = matches!(url.host(), Some(url::Host::Ipv4(ip)) if ip.is_loopback());
    ensure!(
        url.scheme() == "https" || (url.scheme() == "http" && own),
        "{key} is not an HTTPS address"
    );
    ensure!(
        url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "{key} is not a plain address"
    );
    Ok(Some(value.trim_end_matches('/').to_owned()))
}

impl Public {
    /// Of a run of the hosted workflow, which GitHub tells where it is. It has no host file.
    pub(crate) fn hosted(api: &str, web: &str, owner: &str) -> Result<Self> {
        ensure!(is_repo(owner), "the owner is not the name of an account");
        Ok(Self {
            api_base: address("GITHUB_API_URL", Some(api.to_owned()))?,
            web_base: address("GITHUB_SERVER_URL", Some(web.to_owned()))?,
            owner: Some(owner.to_owned()),
            ..Self::default()
        })
    }
}

impl Kept for Public {
    const NAME: &'static str = "public";

    fn of(release: &mut toml::Table, _: &List) -> Result<Self> {
        let of: Table = table(release, Self::NAME)?;
        let app: App = table(release, "github").context("[release.github]")?;
        let forge = release.get("forge").and_then(|forge| forge.get("owner"));
        let forge = forge.and_then(toml::Value::as_str).map(str::to_owned);
        let owner = of.owner.or(forge);
        ensure!(
            owner.as_deref().is_none_or(is_repo),
            "owner is not the name of an account"
        );
        let d = Self::default();
        let renew_before = wait("renew_before", of.renew_before, d.renew_before)?;
        // GitHub gives an hour. With more than half of it kept back a step would only renew.
        ensure!(
            renew_before <= Duration::minutes(30),
            "renew_before is more than 30 minutes"
        );
        let min_life = wait("min_life", of.min_life, d.min_life)?;
        ensure!(
            min_life <= Duration::minutes(30),
            "min_life is more than 30 minutes"
        );
        let clock_skew = wait("clock_skew", of.clock_skew, d.clock_skew)?;
        // With more, a token of another length than GitHub's hour would be taken.
        ensure!(
            clock_skew <= Duration::minutes(30),
            "clock_skew is more than 30 minutes"
        );
        Ok(Self {
            app,
            api_base: address("api_base", of.api_base)?,
            web_base: address("web_base", of.web_base)?,
            owner,
            answer_wait: wait("answer_wait", of.answer_wait, d.answer_wait)?,
            git_wait: wait("git_wait", of.git_wait, d.git_wait)?,
            renew_before,
            min_life,
            clock_skew,
            poll_every: wait("poll_every", of.poll_every, d.poll_every)?,
            run_wait: wait("run_wait", of.run_wait, d.run_wait)?,
            page_size: count("page_size", of.page_size, d.page_size, 100)?,
            max_pages: count("max_pages", of.max_pages, d.max_pages, 10_000)?,
            max_bytes: count("max_bytes", of.max_bytes, d.max_bytes, 1 << 30)?,
            max_message: count("max_message", of.max_message, d.max_message, 2000)?,
            max_tag_depth: count("max_tag_depth", of.max_tag_depth, d.max_tag_depth, 100)?,
            index_base: address("index_base", of.index_base)?,
            market_base: address("market_base", of.market_base)?,
            file_wait: wait("file_wait", of.file_wait, d.file_wait)?,
            max_file: count("max_file", of.max_file, d.max_file, 1 << 40)?,
        })
    }

    fn line(&self, _: &List) -> String {
        let or = |value: &Option<String>| value.clone().unwrap_or_else(|| "not set".into());
        format!(
            "App {}; owner {}; api_base {}; web_base {}; answer_wait {}s, git_wait {}s, \
             renew_before {}s, min_life {}s, clock_skew {}s, poll_every {}s, run_wait {}s, \
             page_size {}, max_pages {}, max_bytes {}, max_message {}, max_tag_depth {}; index_base \
             {}; market_base {}; file_wait {}s, max_file {}",
            self.app.app_id,
            or(&self.owner),
            or(&self.api_base),
            or(&self.web_base),
            self.answer_wait.num_seconds(),
            self.git_wait.num_seconds(),
            self.renew_before.num_seconds(),
            self.min_life.num_seconds(),
            self.clock_skew.num_seconds(),
            self.poll_every.num_seconds(),
            self.run_wait.num_seconds(),
            self.page_size,
            self.max_pages,
            self.max_bytes,
            self.max_message,
            self.max_tag_depth,
            or(&self.index_base),
            or(&self.market_base),
            self.file_wait.num_seconds(),
            self.max_file,
        )
    }
}
