use serde_json::Value;

use crate::{Error, Result, Settings, exec, invalid, table, train::history};

const MORE_HEADS: &str = r#"query ConflictHeads($owner: String!, $name: String!, $endCursor: String!) {
  repository(owner: $owner, name: $name) {
    pullRequests(states: OPEN, first: 100, after: $endCursor, orderBy: {field: CREATED_AT, direction: ASC}) {
      pageInfo { hasNextPage endCursor }
      nodes { number headRefOid }
    }
  }
}"#;

pub(super) async fn survey(
    gh: &impl exec::Gh,
    settings: &Settings,
    batch: &Value,
) -> Result<Option<(usize, usize)>> {
    let mut counts = None;
    for (index, repo) in settings.repos.iter().enumerate() {
        let reading = &batch["data"][format!("r{index}")];
        let Some(main) = reading.pointer("/main/target/oid").and_then(Value::as_str) else {
            continue;
        };
        match check_repo(gh, settings, repo, reading, main).await {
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
) -> Result<(usize, usize)> {
    let connection = &reading["pullRequests"];
    let mut prs = std::collections::BTreeMap::new();
    add_heads(&mut prs, connection)?;
    if connection["pageInfo"]["hasNextPage"].as_bool() == Some(true) {
        let cursor = connection["pageInfo"]["endCursor"]
            .as_str()
            .ok_or_else(|| invalid("missing open PR cursor"))?;
        let vars = [
            ("owner", settings.owner.clone()),
            ("name", repo.to_owned()),
            ("endCursor", cursor.to_owned()),
        ];
        let pages = exec::graphql(gh, MORE_HEADS, &vars, true)
            .await
            .map_err(crate::redacted_gh_error("reading open PR heads"))?;
        for page in &pages {
            add_heads(&mut prs, &page["data"]["repository"]["pullRequests"])?;
        }
    }
    if connection["totalCount"]
        .as_u64()
        .is_some_and(|total| total > prs.len() as u64)
    {
        return Err(invalid("incomplete open PR heads"));
    }
    let heads = prs.into_values().collect::<Vec<_>>();
    let checked = heads.len();
    let heads = heads.iter().map(String::as_str).collect::<Vec<_>>();
    let conflicts = tokio::time::timeout(
        std::time::Duration::from_secs(90),
        history::count_conflicts(
            &settings.clone_url_for(repo),
            main,
            &heads,
            gh.git_read_token(),
        ),
    )
    .await
    .map_err(|_| invalid("checking PR conflicts timed out"))??;
    Ok((conflicts, checked))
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
