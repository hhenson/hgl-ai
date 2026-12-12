//! FORGE-12. The only landing write is a push of the verified commit leased on its base.
use std::collections::BTreeSet;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::time::Instant;

use crate::bump::{
    BumpRepo,
    config::Bottle,
    execute::{check_pull, sha, wait, write},
    file_contents,
    files::regular_formula,
    get,
};
use crate::forge::{github::app::TapAccess, version_only::tree};
use crate::{Result, Settings, exec::Gh, guard::Guard, invalid, redacted_gh_error};

pub(super) struct Tap<'a> {
    pub target: &'a BumpRepo,
    pub branch: &'a str,
    pub formula: &'a str,
    pub expected: &'a str,
    pub bottle: Option<&'a Bottle>,
    pub digest: Option<&'a str>,
    pub checks: &'a [String],
    pub land: bool,
}

impl Tap<'_> {
    pub async fn verify<G: Gh>(
        &self,
        runner: &G,
        s: &Settings,
        guard: Guard<'_>,
        deadline: Instant,
        interval: Duration,
    ) -> Result<u64> {
        let access = TapAccess::load(s, &self.target.resolved, self.land)?;
        let gh = &access.api(runner);
        let api = self.target.api();
        let full = self.target.full();
        let reads = Reads {
            gh,
            api: &api,
            target: self.target,
        };
        let owner = self.target.owner();
        let author = s.tap.pr_author_or(owner);
        let path = format!("Formula/{}.rb", self.formula);
        let matches: Vec<Value> = get(
            gh,
            &format!(
                "{api}/pulls?state=all&base=main&head={owner}:{}&per_page=2",
                self.branch
            ),
            1 << 20,
        )
        .await?;
        let [summary] = matches.as_slice() else {
            return Err(invalid(
                "expected one workflow-created tap PR; inspect the release tap job and resume",
            ));
        };
        let number = summary["number"]
            .as_u64()
            .filter(|n| *n > 0)
            .ok_or_else(|| invalid("invalid tap PR number"))?;
        let pr_path = format!("{api}/pulls/{number}");
        let mut head = sha(&summary["head"]["sha"])?.to_owned();
        let mut updating = false;
        loop {
            let pr: Value = get(gh, &pr_path, 1 << 20).await?;
            if updating {
                let next = sha(&pr["head"]["sha"])?;
                if next == head {
                    wait(
                        deadline,
                        interval,
                        "tap branch update pending; rerun release",
                    )
                    .await?;
                    continue;
                }
                head = next.to_owned();
            }
            check_pull(&pr, &full, self.branch, &head, author)?;
            let base = sha(&pr["base"]["sha"])?;
            let main = self.target.main_head(gh).await?;
            let landed = main == head;
            let reported_merge = !self.land && pr["merged"] == true;
            if !landed && !reported_merge {
                open_at(&pr, &main)?;
                if self.land {
                    if !reads.descends(base, &head).await? {
                        if updating {
                            return Err(invalid(
                                "updated tap head still lacks main; rerun release",
                            ));
                        }
                        write(
                            gh,
                            guard,
                            "PUT",
                            &format!("{pr_path}/update-branch"),
                            json!({"expected_head_sha":head}),
                            "updating tap PR branch; rerun release",
                        )
                        .await?;
                        updating = true;
                        wait(
                            deadline,
                            interval,
                            "tap branch update pending; rerun release",
                        )
                        .await?;
                        continue;
                    }
                    reads.only_formula(base, &head, &path).await?;
                }
            }
            if !self.land && !landed {
                // Verification-only targets also report manually merged PRs. GitHub
                // retains their original diff even when main has moved on.
                let files: Vec<Value> =
                    get(gh, &format!("{pr_path}/files?per_page=2"), 2 << 20).await?;
                if pr["changed_files"] != 1
                    || files.len() != 1
                    || files[0]["filename"] != path
                    || !matches!(files[0]["status"].as_str(), Some("added" | "modified"))
                {
                    return Err(invalid("tap PR must change only the configured formula"));
                }
            }
            if !self.land || landed {
                regular_formula(gh, &api, &head, &path).await?;
            }
            let found = self.verify_formula(gh, s, &pr_path, &head, &path).await?;
            if self.land {
                while !reads.green(&head, self.checks).await? {
                    wait(
                        deadline,
                        interval,
                        "tap checks missing or pending; rerun release",
                    )
                    .await?;
                }
            }
            let latest: Value = get(gh, &pr_path, 1 << 20).await?;
            check_pull(&latest, &full, self.branch, &head, author)?;
            if landed {
                return reads.confirm(number, &head).await;
            }
            if reported_merge {
                let commit = sha(&pr["merge_commit_sha"])?;
                regular_formula(gh, &api, commit, &path).await?;
                if latest["merged"] != true
                    || latest["merge_commit_sha"] != commit
                    || file_contents(gh, &api, commit, &path).await? != found
                {
                    return Err(invalid("merged tap formula differs from verified release"));
                }
                return Ok(number);
            }
            let current = self.target.main_head(gh).await?;
            if current == head {
                return Ok(number);
            }
            if current != base {
                return Err(invalid("tap main moved while verifying; rerun release"));
            }
            open_at(&latest, base)?;
            if self.land {
                // Even a failed push may have reached the server, or another command
                // may have won. Never retry a write on a different base here.
                if let Err(error) = access.advance(runner, base, &head, guard).await
                    && crate::guard::not_github(&error)
                {
                    return Err(error);
                }
                return reads.confirm(number, &head).await;
            }
            return Ok(number);
        }
    }

    async fn verify_formula<G: Gh>(
        &self,
        gh: &G,
        s: &Settings,
        pr_path: &str,
        head: &str,
        path: &str,
    ) -> Result<String> {
        let api = self.target.api();
        let found = file_contents(gh, &api, head, path).await?;
        let (anchor, tag) = self
            .bottle
            .map_or((&s.tap.anchor, &s.tap.bottle_tag), |b| (&b.anchor, &b.tag));
        match crate::tap::check_formula(self.expected, &found, anchor, tag, self.digest) {
            Ok(crate::tap::TapFormula::Exact) if self.bottle.is_some() => {
                return Err(invalid("tap bottle target requires its verified stanza"));
            }
            Ok(crate::tap::TapFormula::Exact) => (),
            Ok(crate::tap::TapFormula::Stanza) => {
                let commits: Vec<Value> =
                    get(gh, &format!("{pr_path}/commits?per_page=100"), 2 << 20).await?;
                let first = commits
                    .first()
                    .ok_or_else(|| invalid("missing tap formula commit"))?;
                if file_contents(gh, &api, sha(&first["sha"])?, path).await? != self.expected {
                    return Err(invalid(
                        "tap pull request's formula commit differs from the rendered formula",
                    ));
                }
            }
            Err(_) => {
                return Err(invalid(
                    "tap formula differs from the tagged template and verified asset checksums",
                ));
            }
        }
        Ok(found)
    }
}

fn open_at(pr: &Value, main: &str) -> Result<()> {
    if pr["state"] != "open" || pr["draft"] != false || pr["base"]["sha"] != main {
        return Err(invalid(
            "tap PR closed, draft or base changed; rerun release",
        ));
    }
    Ok(())
}

struct Reads<'a, G> {
    gh: &'a G,
    api: &'a str,
    target: &'a BumpRepo,
}

impl<G: Gh> Reads<'_, G> {
    async fn confirm(&self, number: u64, head: &str) -> Result<u64> {
        if self
            .target
            .main_head(self.gh)
            .await
            .map_err(redacted_gh_error("cannot confirm tap main; rerun release"))?
            != head
        {
            return Err(invalid(
                "tap main is not at the verified head; rerun release",
            ));
        }
        Ok(number)
    }

    async fn descends(&self, base: &str, head: &str) -> Result<bool> {
        let (gh, api) = (self.gh, self.api);
        let comparison: Value = get(
            gh,
            &format!("{api}/compare/{base}...{head}?per_page=1"),
            4 << 20,
        )
        .await?;
        if comparison["base_commit"]["sha"] != base {
            return Err(invalid("tap comparison has the wrong base"));
        }
        let ancestor = sha(&comparison["merge_base_commit"]["sha"])?;
        match comparison["status"].as_str() {
            Some("ahead") if ancestor == base => Ok(true),
            Some("behind" | "diverged") if ancestor != base => Ok(false),
            _ => Err(invalid("inconsistent tap comparison")),
        }
    }

    /// Compare immutable, complete trees. A PR file list is mutable and a compare
    /// response can truncate files. Only the formula and its directory may differ.
    async fn only_formula(&self, base: &str, head: &str, path: &str) -> Result<()> {
        let (gh, api) = (self.gh, self.api);
        let mut old = tree(gh, api, base).await?;
        let mut new = tree(gh, api, head).await?;
        let before = old.remove(path);
        let after = new.remove(path);
        for entries in [&mut old, &mut new] {
            if entries
                .get("Formula")
                .is_some_and(|n| n.kind == "tree" && n.mode == "040000")
            {
                entries.remove("Formula");
            }
        }
        if before == after
            || old != new
            || !after.is_some_and(|n| n.kind == "blob" && n.mode == "100644")
        {
            return Err(invalid("tap PR must change only the configured formula"));
        }
        Ok(())
    }

    async fn green(&self, head: &str, required: &[String]) -> Result<bool> {
        let (gh, api) = (self.gh, self.api);
        let checks: Value = get(
            gh,
            &format!("{api}/commits/{head}/check-runs?filter=latest&per_page=100"),
            3 << 20,
        )
        .await?;
        let statuses: Value = get(
            gh,
            &format!("{api}/commits/{head}/status?per_page=100"),
            3 << 20,
        )
        .await?;
        let runs = checks["check_runs"]
            .as_array()
            .ok_or_else(|| invalid("invalid tap checks"))?;
        let list = statuses["statuses"]
            .as_array()
            .ok_or_else(|| invalid("invalid tap statuses"))?;
        if checks["total_count"] != runs.len()
            || statuses["sha"] != head
            || statuses["total_count"] != list.len()
        {
            return Err(invalid("incomplete or stale tap checks"));
        }
        let mut passed = BTreeSet::new();
        let mut pending = false;
        for c in runs {
            if c["head_sha"] != head {
                return Err(invalid("tap check is for another head"));
            }
            if c["status"] != "completed" {
                pending = true;
                continue;
            }
            match c["conclusion"].as_str() {
                Some("success") => {
                    passed.insert(
                        c["name"]
                            .as_str()
                            .ok_or_else(|| invalid("unnamed tap check"))?,
                    );
                }
                Some("neutral" | "skipped") => (),
                _ => return Err(invalid("tap check failed")),
            }
        }
        for status in list {
            match status["state"].as_str() {
                Some("success") => {
                    passed.insert(
                        status["context"]
                            .as_str()
                            .ok_or_else(|| invalid("unnamed tap status"))?,
                    );
                }
                Some("pending") => pending = true,
                _ => return Err(invalid("tap status failed")),
            }
        }
        Ok(!pending
            && (list.is_empty() || statuses["state"] == "success")
            && !passed.is_empty()
            && required.iter().all(|name| passed.contains(name.as_str())))
    }
}

#[cfg(test)]
mod tests;
