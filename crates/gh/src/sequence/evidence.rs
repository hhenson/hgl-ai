use hgl_ai_proto::{TaskKey, check_head, parse_stamp};
use serde::{Deserialize, Serialize};

use super::Binding;
use crate::forge::PullIdentity;
use crate::{Result, invalid};

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct LandingProof {
    pub binding: Binding,
    pub target_branch: String,
    pub merge: String,
    pub acknowledged_at: String,
}

impl LandingProof {
    pub(super) fn check(&self, task: &TaskKey) -> Result<()> {
        self.binding.check(task)?;
        if check_head(&self.merge).is_err() || parse_stamp(&self.acknowledged_at).is_none() {
            return Err(invalid("invalid stored sequence landing proof"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Observation {
    Open,
    Unconfirmed { reason: &'static str },
    Confirmed(LandingProof),
}

/// Confirm a historical merge using the Forge PR and the matching acknowledgement.
/// The current tip of the target branch and Land asks play no part in the proof.
pub fn reconcile(
    repo: &str,
    full_repo: &str,
    target_branch: &str,
    binding: &Binding,
    pull: &PullIdentity,
    log: &str,
) -> Observation {
    let wait = |reason| Observation::Unconfirmed { reason };
    let pr = &pull.pr;
    if pr.number != binding.pr
        || !pull
            .base_repo
            .as_deref()
            .is_some_and(|name| name.eq_ignore_ascii_case(full_repo))
    {
        return wait("Forge did not confirm the bound repository and PR number");
    }
    if pr.base != target_branch {
        return wait("the pull request targets a different branch");
    }
    if check_head(&binding.head).is_err() || !pr.head.eq_ignore_ascii_case(&binding.head) {
        return wait("the Forge head differs from the bound head");
    }
    let number = format!("#{}", binding.pr);
    let acknowledgements = log.lines().filter_map(|line| {
        let mut fields = line.split_ascii_whitespace();
        let at = fields.next()?;
        (fields.next()?.eq_ignore_ascii_case(repo) && fields.next()? == number)
            .then(|| (at, fields.next()))
    });
    if !pr.merged || pr.state != "closed" {
        return if pr.state == "open" && !pr.merged {
            if acknowledgements.clone().next().is_some() {
                wait("landed.log names the pull request while Forge shows it open")
            } else {
                Observation::Open
            }
        } else {
            wait("Forge has not confirmed a merge of the bound pull request")
        };
    }
    let Some(merge) = pr
        .merge_commit
        .as_deref()
        .filter(|sha| check_head(sha).is_ok())
    else {
        return wait("Forge has no full merge SHA for the pull request");
    };
    let mut acknowledged_at = None;
    for (at, logged) in acknowledgements {
        let Some(logged) = logged.filter(|sha| check_head(sha).is_ok()) else {
            return wait("landed.log has an incomplete acknowledgement for this pull request");
        };
        if parse_stamp(at).is_none() {
            return wait("landed.log has an incomplete acknowledgement for this pull request");
        }
        if !logged.eq_ignore_ascii_case(merge) {
            return wait("landed.log disagrees with the Forge merge SHA");
        }
        acknowledged_at.get_or_insert(at);
    }
    match acknowledged_at {
        Some(at) => Observation::Confirmed(LandingProof {
            binding: binding.clone(),
            target_branch: target_branch.to_owned(),
            merge: merge.to_ascii_lowercase(),
            acknowledged_at: at.to_owned(),
        }),
        None => wait("landed.log has no acknowledgement for this pull request"),
    }
}

#[cfg(test)]
mod tests;
