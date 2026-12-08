//! Normalize a merged PR from a Forgejo delivery or a later REST read (#1421).

use hgl_ai_proto::MergeFact;
use serde_json::Value;

use super::{ForgejoForge, MAX_JSON, pull_ref, resp, sha_at};
use crate::Result;
use crate::forge::ResolvedRepo;

const WHAT: &str = "Forgejo merge";

fn merged_into(pr: &Value, main_branch: &str) -> Result<bool> {
    match pr["merged"].as_bool() {
        Some(false) => return Ok(false),
        Some(true) if pr["state"] == "closed" => {}
        _ => return Err(resp(WHAT, "expected the state of a closed merge")),
    }
    let base = pr["base"]["ref"]
        .as_str()
        .filter(|base| !base.is_empty())
        .ok_or_else(|| resp(WHAT, "missing base.ref"))?;
    Ok(base == main_branch)
}

fn merge_commit(pr: &Value) -> Result<&str> {
    sha_at(pr, "/merge_commit_sha").ok_or_else(|| resp(WHAT, "invalid merge_commit_sha"))
}

/// Map a `pull_request` webhook body after the caller authenticates and routes it.
/// The delivery ID is transport metadata. The merged PR supplies the event identity.
pub fn merge_from_delivery(
    repo: &ResolvedRepo,
    main_branch: &str,
    delivery: &Value,
) -> Result<Option<MergeFact>> {
    if delivery["action"] != "closed" {
        return Ok(None);
    }
    let pr = &delivery["pull_request"];
    if !merged_into(pr, main_branch)? {
        return Ok(None);
    }
    let full_name = format!("{}/{}", repo.owner, repo.repo);
    if !delivery["repository"]["full_name"]
        .as_str()
        .is_some_and(|name| name.eq_ignore_ascii_case(&full_name))
    {
        return Err(resp(WHAT, "delivery names a different repository"));
    }
    let number = pr["number"]
        .as_u64()
        .ok_or_else(|| resp(WHAT, "missing pull request number"))?;
    if let Some(outer) = delivery.get("number")
        && outer.as_u64() != Some(number)
    {
        return Err(resp(WHAT, "delivery names different pull requests"));
    }
    let head = sha_at(pr, "/head/sha").ok_or_else(|| resp(WHAT, "invalid head.sha"))?;
    let merge = merge_commit(pr)?;
    let main = sha_at(pr, "/base/sha").ok_or_else(|| resp(WHAT, "invalid base.sha"))?;
    if main != merge {
        return Err(resp(
            WHAT,
            "delivery base.sha disagrees with merge_commit_sha",
        ));
    }
    Ok(Some(
        MergeFact::new(&repo.repo, number, head, merge, main)
            .map_err(|_| resp(WHAT, "invalid merge fact"))?,
    ))
}

impl ForgejoForge<'_> {
    /// Read one PR for catch-up. Forgejo's recorded merge commit is the base tip
    /// at the merge, including a fast-forward. REST `base.sha` is the live tip.
    pub async fn read_merge_fact(
        &self,
        number: u64,
        main_branch: &str,
    ) -> Result<Option<MergeFact>> {
        let repo = &self.resolved().repo;
        let pr = self.pr_value(repo, number, MAX_JSON).await?;
        if number == 0 || pr["number"].as_u64() != Some(number) {
            return Err(resp(WHAT, "response names a different pull request"));
        }
        if !merged_into(&pr, main_branch)? {
            return Ok(None);
        }
        let merge = merge_commit(&pr)?;
        // Forgejo preserves the merged head under the pull ref, even if the source
        // branch moves or disappears. REST `head.sha` can reflect that branch.
        let reference = pull_ref(number);
        let suffix = reference.strip_prefix("refs/").expect("pull ref prefix");
        let api = self.repo_api(repo)?;
        let refs = self
            .get(WHAT, &format!("{api}/git/refs/{suffix}"), MAX_JSON)
            .await?;
        let Some([found]) = refs.as_array().map(Vec::as_slice) else {
            return Err(resp(WHAT, "expected one stored pull ref"));
        };
        if found["ref"] != reference || found["object"]["type"] != "commit" {
            return Err(resp(
                WHAT,
                "response did not name the stored pull ref commit",
            ));
        }
        let head =
            sha_at(found, "/object/sha").ok_or_else(|| resp(WHAT, "invalid pull ref SHA"))?;
        Ok(Some(
            MergeFact::new(repo, number, head, merge, merge)
                .map_err(|_| resp(WHAT, "invalid merge fact"))?,
        ))
    }
}

#[cfg(test)]
mod tests;
