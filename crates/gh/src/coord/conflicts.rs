use crate::forge::{self, Forge, RepoRound, Round};
use crate::{Error, Result, Settings, exec, invalid, train::history};

use std::collections::BTreeMap;

/// A merge-tree result is immutable for the same (main, head). Keep only open heads.
#[derive(Default)]
pub(super) struct Cache {
    repos: BTreeMap<String, RepoCache>,
}

#[derive(Default)]
struct RepoCache {
    main: String,
    heads: BTreeMap<String, bool>,
}

pub(super) async fn survey(
    gh: &impl exec::Gh,
    settings: &Settings,
    round: &Round,
    cache: &mut Cache,
) -> Result<Option<(usize, usize)>> {
    let mut counts = None;
    for repo in &settings.repos {
        let Some(reading) = round.repo(repo) else {
            continue;
        };
        let Some(main) = reading.main.as_deref() else {
            continue;
        };
        let entry = cache.repos.entry(repo.clone()).or_default();
        match check_repo(gh, settings, repo, reading, main, entry).await {
            Ok((conflict, checked)) => {
                let (all_conflicts, all_checked) = counts.get_or_insert((0, 0));
                *all_conflicts += conflict;
                *all_checked += checked;
            }
            Err(error @ (Error::Auth(_) | Error::RateLimited(_))) => return Err(error),
            Err(_) => tracing::warn!(repo, "could not check PR conflicts against main"),
        }
    }
    Ok(counts)
}

async fn check_repo(
    gh: &impl exec::Gh,
    settings: &Settings,
    repo: &str,
    reading: &RepoRound,
    main: &str,
    cache: &mut RepoCache,
) -> Result<(usize, usize)> {
    let mut prs = std::collections::BTreeMap::new();
    add_heads(&mut prs, reading)?;
    if reading.more {
        // The coordinator limits its rich table for repos without trains; the forge lists
        // every open head on its own.
        // Building the adapter reads the repository's token here, on this host: a token
        // that cannot be read skips this repository only. The forge's own refusal or rate
        // limit, below, still stops the survey.
        let adapter = forge::for_repo(gh, settings, repo)
            .map_err(|_| invalid("the repository's credential cannot be read"))?;
        let listed = adapter
            .open_pr_heads(repo)
            .await
            .map_err(crate::redacted_gh_error("reading open PR heads"))?;
        prs.clear();
        for pr in listed {
            prs.insert(pr.number, pr.head);
        }
    }
    if reading.total.is_some_and(|total| total > prs.len() as u64) {
        return Err(invalid("incomplete open PR heads"));
    }
    if cache.main != main {
        cache.main = main.to_owned();
        cache.heads.clear();
    }
    let open: std::collections::BTreeSet<_> = prs.values().map(String::as_str).collect();
    cache.heads.retain(|head, _| open.contains(head.as_str()));
    let missing: Vec<_> = open
        .into_iter()
        .filter(|head| !cache.heads.contains_key(*head))
        .collect();
    let auth = fetch_auth(gh.git_read_token(), settings, repo)?;
    let auth = auth.git_read();
    let conflicts = tokio::time::timeout(
        std::time::Duration::from_secs(90),
        history::conflicting_heads(&settings.clone_url_for(repo), main, &missing, auth),
    )
    .await
    .map_err(|_| invalid("checking PR conflicts timed out"))??;
    for head in missing {
        cache
            .heads
            .insert(head.to_owned(), conflicts.contains(head));
    }
    Ok((
        prs.values().filter(|head| cache.heads[*head]).count(),
        prs.len(),
    ))
}

impl FetchAuth {
    pub(crate) fn git_read(&self) -> history::GitRead<'_> {
        match self {
            FetchAuth::Github(token) => history::GitRead::Github(token.as_deref()),
            FetchAuth::Header(header) => history::GitRead::Header(header),
        }
    }
}

/// The credential of a repository's conflict fetch (hgl-ai#1220).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum FetchAuth {
    /// GitHub, through `gh`'s credential helper, with this token if any.
    Github(Option<String>),
    /// Another forge: this `Authorization` header, never through `gh`.
    Header(String),
}

/// The same credential as the repository's API read: another forge's profile token, never
/// GitHub's; a GitHub repository's own profile token when it has one, else `fleet` (the
/// token `gh` runs with). A token that cannot be read skips this repository only: it is
/// not the GitHub sign-in the survey stops for.
pub(crate) fn fetch_auth(
    fleet: Option<&str>,
    settings: &Settings,
    repo: &str,
) -> Result<FetchAuth> {
    let unreadable = |_| invalid("the repository's profile token cannot be read");
    if !settings.github_serves(repo) {
        return forge::git_read_header(settings, repo)
            .map(FetchAuth::Header)
            .map_err(unreadable);
    }
    if settings.has_own_credential(repo) {
        return forge::read_token(settings, repo)
            .map(|token| FetchAuth::Github(Some(token)))
            .map_err(unreadable);
    }
    Ok(FetchAuth::Github(fleet.map(str::to_owned)))
}

fn add_heads(prs: &mut std::collections::BTreeMap<u64, String>, reading: &RepoRound) -> Result<()> {
    let pulls = reading
        .pulls
        .as_ref()
        .ok_or_else(|| invalid("missing open PR heads"))?;
    if pulls.len() != reading.listed {
        return Err(invalid("missing PR head"));
    }
    for pr in pulls {
        prs.insert(pr.number, pr.head.clone());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil;

    fn read(repo: &str) -> RepoRound {
        RepoRound {
            repo: repo.into(),
            main: Some("1".repeat(40)),
            pulls: Some(Vec::new()),
            listed: 0,
            complete: true,
            more: false,
            total: Some(0),
        }
    }

    #[tokio::test]
    async fn an_unreadable_forge_token_skips_its_repository_only() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let mut s = testutil::settings();
        s.repos = vec!["alpha".into(), "beta".into()];
        testutil::on_forgejo(&mut s, "alpha", dir.path());
        let file = s.role_credential_for("alpha").token_file.unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        // With and without more open pull requests than the round listed: the first builds
        // the adapter (and reads the token) before the fetch's own credential.
        for more in [false, true] {
            let round = Round {
                repos: vec![
                    RepoRound {
                        more,
                        ..read("alpha")
                    },
                    read("beta"),
                ],
                missing: Vec::new(),
                allowance: crate::table::RateLimit::unmetered(),
            };
            let gh = exec::fake::FakeGh::default();
            let counts = survey(&gh, &s, &round, &mut Cache::default())
                .await
                .unwrap();
            assert_eq!(counts, Some((0, 0)), "beta is still counted (more: {more})");
        }
        // The forge's own rate limit on a listing still stops the survey.
        let round = Round {
            repos: vec![RepoRound {
                more: true,
                ..read("beta")
            }],
            missing: Vec::new(),
            allowance: crate::table::RateLimit::unmetered(),
        };
        let refused = exec::fake::FakeGh::default().fail("", "HTTP 403: API rate limit exceeded");
        let e = survey(&refused, &s, &round, &mut Cache::default())
            .await
            .unwrap_err();
        assert!(matches!(e, Error::RateLimited(_)), "{e:?}");
    }

    #[test]
    fn each_repository_fetches_with_its_api_credential() {
        use base64::Engine as _;
        let dir = tempfile::tempdir().unwrap();
        let mut s = testutil::settings();
        s.repos = vec!["alpha".into(), "beta".into(), "gamma".into()];
        testutil::on_forgejo(&mut s, "alpha", dir.path());
        testutil::with_own_github_token(&mut s, "beta", dir.path());
        let fleet = Some("fleet-token");
        let basic = base64::engine::general_purpose::STANDARD
            .encode(format!("x-access-token:{}", testutil::PROFILE_TOKEN));
        assert_eq!(
            fetch_auth(fleet, &s, "alpha").unwrap(),
            FetchAuth::Header(format!("Basic {basic}"))
        );
        assert_eq!(
            fetch_auth(fleet, &s, "beta").unwrap(),
            FetchAuth::Github(Some(testutil::PROFILE_TOKEN.into())),
            "a GitHub repository's own profile token, as its API read"
        );
        assert_eq!(
            fetch_auth(fleet, &s, "gamma").unwrap(),
            FetchAuth::Github(Some("fleet-token".into()))
        );
    }
}
