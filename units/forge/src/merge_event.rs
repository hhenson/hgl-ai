//! Normalize a merged PR from a Forgejo delivery or a later REST read (#1421).

use crate::fact::{Event, EventMerge, ForgeFact};
use serde_json::Value;

use super::{ForgejoForge, MAX_JSON, pull_ref, resp, sha_at};
use crate::Result;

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

impl ForgejoForge {
    /// Resolve a `pull_request` delivery after the caller authenticates and routes it.
    /// Forgejo can serialize live branch tips into `head.sha` and `base.sha`. Read
    /// the same historical evidence as catch-up and check the delivered merge SHA.
    pub async fn merge_from_delivery(
        &self,
        main_branch: &str,
        delivery: &Value,
    ) -> Result<Option<Event>> {
        if delivery["action"] != "closed" {
            return Ok(None);
        }
        let pr = &delivery["pull_request"];
        if !merged_into(pr, main_branch)? {
            return Ok(None);
        }
        let full_name = self.full(&self.repo);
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
        let expected_merge = merge_commit(pr)?;
        let fact = self
            .read_recorded_merge(number, main_branch, Some(expected_merge))
            .await?
            .ok_or_else(|| {
                resp(
                    WHAT,
                    "delivery has no recorded merge into the configured branch",
                )
            })?;
        Ok(Some(fact))
    }

    /// Read one PR for catch-up. Forgejo's recorded merge commit is the base tip
    /// at the merge, including a fast-forward. REST `base.sha` is the live tip.
    pub async fn read_merge_fact(&self, number: u64, main_branch: &str) -> Result<Option<Event>> {
        self.read_recorded_merge(number, main_branch, None).await
    }

    /// Forgejo preserves the closed PR head here even if the source
    /// branch moves or disappears. REST head.sha can follow that branch.
    pub(crate) async fn stored_pull_head(&self, number: u64) -> Result<String> {
        const WHAT: &str = "Forgejo pull ref";
        let reference = pull_ref(number);
        let suffix = reference.strip_prefix("refs/").expect("pull ref prefix");
        let api = self.repo_api(&self.repo)?;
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
        Ok(head.to_owned())
    }

    async fn read_recorded_merge(
        &self,
        number: u64,
        main_branch: &str,
        expected_merge: Option<&str>,
    ) -> Result<Option<Event>> {
        if number == 0 {
            return Err(resp(WHAT, "missing pull request number"));
        }
        let repo = &self.repo;
        let pr = self.pr_value(repo, number, MAX_JSON).await?;
        if pr["number"].as_u64() != Some(number) {
            return Err(resp(WHAT, "response names a different pull request"));
        }
        if !merged_into(&pr, main_branch)? {
            return Ok(None);
        }
        let merge = merge_commit(&pr)?;
        if expected_merge.is_some_and(|expected| expected != merge) {
            return Err(resp(
                WHAT,
                "delivery merge_commit_sha disagrees with the recorded merge",
            ));
        }
        let head = self.stored_pull_head(number).await?;
        Ok(Some(
            ForgeFact::PullRequestMerged {
                merge: EventMerge {
                    merge_commit: merge.into(),
                    resulting_main: merge.into(),
                },
            }
            .into_event(repo, Some(number), Some(&head))
            .map_err(|_| resp(WHAT, "invalid merge fact"))?,
        ))
    }
}

#[cfg(test)]
mod tests;
