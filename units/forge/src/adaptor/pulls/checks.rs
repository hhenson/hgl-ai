//! The hosted checks at a head: v2's `commit_checks` and `check_summary`.
use crate::{
    ForgejoForge, MAX_JSON, PAGE_LIMIT, Result, fact::CheckCounts, fact::Checks, http, not_found,
    resp, sha_at,
};
use serde_json::Value;
use std::collections::BTreeSet;

const WHAT: &str = "commit statuses";

/// What the latest statuses at `head` make together.
pub(super) async fn read(repo: &ForgejoForge, head: &str) -> Result<(Checks, Option<CheckCounts>)> {
    let (mut passed, mut failed) = (0, false);
    let rows = rows(repo, head).await?;
    for row in &rows {
        let state = row.get("status").or_else(|| row.get("state"));
        match state.and_then(Value::as_str) {
            Some("success") => passed += 1,
            Some("failure" | "error") => failed = true,
            Some(_) => (),
            None => return Err(resp(WHAT, "a status without its state")),
        }
    }
    let total = rows.len() as u64;
    let state = match total {
        0 => return Ok((Checks::None, None)),
        _ if failed => Checks::Fail,
        _ if passed == total => Checks::Pass,
        _ => Checks::Pending,
    };
    Ok((state, Some(CheckCounts { passed, total })))
}

/// The latest status of each context at `head`, complete. The forge counts them
/// all in `X-Total-Count`: `total_count` is the page's length. A commit with
/// none answers `{}` without the header.
pub(in crate::adaptor) async fn rows(repo: &ForgejoForge, head: &str) -> Result<Vec<Value>> {
    let api = repo.repo_api(&repo.repo)?;
    let mut contexts = BTreeSet::new();
    let mut rows = Vec::new();
    let mut total: Option<u64> = None;
    for page in 1..=http::MAX_PAGES {
        let url = repo.url(&format!(
            "{api}/commits/{head}/status?limit={PAGE_LIMIT}&page={page}"
        ));
        let reply = repo
            .fetch(&url, http::JSON, MAX_JSON, WHAT)
            .await?
            .ok_or_else(|| not_found(WHAT))?;
        let body: Value =
            serde_json::from_str(&reply.body).map_err(|_| resp(WHAT, "invalid JSON"))?;
        let statuses = match body.get("statuses") {
            Some(Value::Array(rows)) => rows.as_slice(),
            Some(Value::Null) | None => &[],
            _ => return Err(resp(WHAT, "malformed statuses")),
        };
        let header = reply
            .header("x-total-count")
            .map(|t| t.trim().parse::<u64>())
            .transpose()
            .map_err(|_| resp(WHAT, "malformed X-Total-Count"))?;
        if statuses.is_empty() {
            // A page that counts statuses which it does not have is never read
            // as no checks.
            let none = matches!(body.get("total_count"), None | Some(Value::Null))
                || body["total_count"] == 0;
            if page == 1 && body.is_object() && header.unwrap_or(0) == 0 && none {
                return Ok(rows);
            }
            return Err(resp(WHAT, "empty page before the statuses were complete"));
        }
        let count = header.ok_or_else(|| resp(WHAT, "no X-Total-Count"))?;
        if total.replace(count).is_some_and(|prev| prev != count) {
            return Err(resp(WHAT, "X-Total-Count changed between pages"));
        }
        if sha_at(&body, "/sha") != Some(head) {
            return Err(resp(WHAT, "a page names another commit or none"));
        }
        for row in statuses {
            let context = row["context"]
                .as_str()
                .ok_or_else(|| resp(WHAT, "a status without its context"))?;
            if !contexts.insert(context.to_owned()) {
                return Err(resp(WHAT, "a context repeats"));
            }
            rows.push(row.clone());
        }
        let read = contexts.len() as u64;
        if read > count {
            return Err(resp(WHAT, "more statuses than X-Total-Count"));
        }
        if read == count {
            return Ok(rows);
        }
    }
    Err(resp(WHAT, "too many pages"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{http::scripted::Scripted, provider};
    use serde_json::json;
    use std::sync::Arc;

    const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn page(n: usize) -> String {
        format!("repos/Owner/alpha/commits/{HEAD}/status?limit=50&page={n}")
    }

    fn rows(rows: &[(&str, &str)]) -> String {
        let rows = rows.iter();
        let rows = rows.map(|(context, status)| json!({"context":context,"status":status}));
        json!({"sha":HEAD,"statuses":rows.collect::<Vec<_>>()}).to_string()
    }

    async fn of(script: Scripted) -> Result<(Checks, Option<(u64, u64)>)> {
        let (state, counts) = read(&provider(Arc::new(script)), HEAD).await?;
        Ok((state, counts.map(|c| (c.passed, c.total))))
    }

    fn new() -> Scripted {
        Scripted::new("https://forge.example/api/v1")
    }

    #[tokio::test(start_paused = true)]
    async fn the_statuses_of_every_page_make_one_state() {
        assert_eq!(
            of(new().ok(&page(1), "{}")).await.unwrap(),
            (Checks::None, None)
        );
        for (last, state, passed) in [
            ("success", Checks::Pass, 3),
            ("pending", Checks::Pending, 2),
            ("warning", Checks::Pending, 2),
            ("failure", Checks::Fail, 2),
            ("error", Checks::Fail, 2),
        ] {
            let first = rows(&[("a", "success"), ("b", "success")]);
            let script = new().page(&page(1), &first, 3, None);
            let script = script.page(&page(2), &rows(&[("c", last)]), 3, None);
            assert_eq!(of(script).await.unwrap(), (state, Some((passed, 3))));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn incomplete_or_foreign_statuses_are_no_answer() {
        let one = rows(&[("a", "success")]);
        for script in [
            new().status(&page(1), 503),
            new().status(&page(1), 404),
            new().ok(&page(1), "[]"),
            new().ok(&page(1), r#"{"total_count":1}"#),
            new().page(&page(1), "{}", 1, None),
            new().ok(&page(1), &one),
            new().page(&page(1), &one.replace('a', "b"), 1, None),
            new().page(&page(1), &rows(&[("a", "success"); 2]), 2, None),
            new().page(
                &page(1),
                &rows(&[("a", "success"), ("b", "success")]),
                1,
                None,
            ),
            new()
                .page(&page(1), &one, 2, None)
                .page(&page(2), &rows(&[("b", "success")]), 3, None),
            new()
                .page(&page(1), &one, 2, None)
                .page(&page(2), "{}", 2, None),
            new().page(
                &page(1),
                &json!({"sha":HEAD,"statuses":[{"context":"a"}]}).to_string(),
                1,
                None,
            ),
        ] {
            assert!(of(script).await.is_err());
        }
    }
}
