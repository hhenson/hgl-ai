//! Resolve publicly visible titles without forwarding console or forge credentials.

use std::collections::{BTreeSet, HashMap};
use std::sync::LazyLock;
use std::time::Duration;

use futures::stream::{self, StreamExt};
use hgl_ai_config::{Config, forge::ResolvedRepo};
use hgl_ai_proto::redact::single_line;
use serde::Deserialize;
use url::Url;

use super::{FETCH_CONCURRENCY, RunningBuildOut};

static CLIENT: LazyLock<Result<reqwest::Client, reqwest::Error>> = LazyLock::new(|| {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(2))
        .build()
});

#[derive(Deserialize)]
struct Pull {
    number: u64,
    title: String,
    base: PullBase,
}

#[derive(Deserialize)]
struct PullBase {
    repo: Repository,
}

#[derive(Deserialize)]
struct Repository {
    private: bool,
    visibility: Option<String>,
}

impl Pull {
    fn public_title(&self, number: u64) -> Option<String> {
        (self.number == number
            && !self.base.repo.private
            && self
                .base
                .repo
                .visibility
                .as_deref()
                .is_none_or(|v| v == "public")
            && !self.title.trim().is_empty())
        .then(|| single_line(self.title.trim(), 200))
    }
}

fn pull_url(profile: &ResolvedRepo, repo: &str, number: u64) -> Option<Url> {
    let mut url = Url::parse(&profile.api_base).ok()?;
    url.path_segments_mut().ok()?.pop_if_empty().extend([
        "repos",
        &profile.owner,
        repo,
        "pulls",
        &number.to_string(),
    ]);
    Some(url)
}

async fn title(config: &Config, repo: &str, number: u64) -> Option<String> {
    let profile = config.resolve_forge_repo(repo).ok()?;
    let url = pull_url(&profile, repo, number)?;
    let pull: Pull = CLIENT
        .as_ref()
        .ok()?
        .get(url)
        .header(reqwest::header::USER_AGENT, "hgl-ai-console")
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?
        .json()
        .await
        .ok()?;
    pull.public_title(number)
}

pub(super) async fn fill<'a>(
    config: &Config,
    runs: impl IntoIterator<Item = &'a mut RunningBuildOut>,
) {
    let runs: Vec<_> = runs.into_iter().filter(|run| run.pr.is_some()).collect();
    let pr_keys: BTreeSet<_> = runs
        .iter()
        .filter_map(|run| Some((run.repo.clone(), run.pr?)))
        .collect();
    let titles: HashMap<_, _> = stream::iter(pr_keys.into_iter().map(|(repo, pr)| async move {
        let title = title(config, &repo, pr).await;
        ((repo, pr), title)
    }))
    .buffer_unordered(FETCH_CONCURRENCY)
    .collect()
    .await;
    for run in runs {
        if let Some(pr) = run.pr {
            run.title = titles.get(&(run.repo.clone(), pr)).cloned().flatten();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_require_explicit_public_visibility_and_the_requested_pull() {
        let mut pull: Pull = serde_json::from_value(serde_json::json!({
            "number": 23,
            "title": "Build status\nupdate",
            "base": {"repo": {"private": false}}
        }))
        .unwrap();
        assert_eq!(
            pull.public_title(23).as_deref(),
            Some(r"Build status\nupdate")
        );
        assert_eq!(pull.public_title(24), None);
        pull.base.repo.visibility = Some("internal".into());
        assert_eq!(pull.public_title(23), None);
        pull.base.repo.visibility = None;
        pull.base.repo.private = true;
        assert_eq!(pull.public_title(23), None);
    }
}
