use serde_json::Value;

use crate::{Error, Result, Settings, exec, invalid, table, train::history};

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
    batch: &Value,
    cache: &mut Cache,
) -> Result<Option<(usize, usize)>> {
    let mut counts = None;
    for (index, repo) in settings.repos.iter().enumerate() {
        let reading = &batch["data"][format!("r{index}")];
        let Some(main) = reading.pointer("/main/target/oid").and_then(Value::as_str) else {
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
    reading: &Value,
    main: &str,
    cache: &mut RepoCache,
) -> Result<(usize, usize)> {
    let connection = &reading["pullRequests"];
    let mut prs = std::collections::BTreeMap::new();
    add_heads(&mut prs, connection)?;
    if connection["pageInfo"]["hasNextPage"].as_bool() == Some(true) {
        // The coordinator limits its rich table for repos without trains. REST can list
        // all heads without spending GraphQL points on the rest of this survey.
        let path = format!(
            "repos/{}/pulls?state=open&per_page=100",
            settings.full(repo)
        );
        let listed = exec::get_list(gh, &path)
            .await
            .map_err(crate::redacted_gh_error("reading open PR heads"))?;
        prs.clear();
        for pr in listed {
            let number = pr["number"]
                .as_u64()
                .ok_or_else(|| invalid("invalid PR number"))?;
            let head = pr
                .pointer("/head/sha")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid("missing PR head"))?;
            prs.insert(number, head.to_owned());
        }
    }
    if connection["totalCount"]
        .as_u64()
        .is_some_and(|total| total > prs.len() as u64)
    {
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
    let conflicts = tokio::time::timeout(
        std::time::Duration::from_secs(90),
        history::conflicting_heads(
            &settings.clone_url_for(repo),
            main,
            &missing,
            gh.git_read_token(),
        ),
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

fn add_heads(prs: &mut std::collections::BTreeMap<u64, String>, connection: &Value) -> Result<()> {
    if !connection["nodes"].is_array() {
        return Err(invalid("missing open PR heads"));
    }
    for pr in table::nodes(connection, &[]) {
        let number = pr["number"]
            .as_u64()
            .ok_or_else(|| invalid("invalid PR number"))?;
        let head = pr["headRefOid"]
            .as_str()
            .ok_or_else(|| invalid("missing PR head"))?;
        prs.insert(number, head.to_owned());
    }
    Ok(())
}
