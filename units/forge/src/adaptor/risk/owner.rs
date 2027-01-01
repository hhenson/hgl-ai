//! The owner's review decision in force on one pull request
//! (contracts/forge/doc.forge.owner-review.v1): v2's `owner_reviews` and
//! `latest_owner_review`. The decision is chosen across the whole pull request. Only a
//! reader compares its commit with a head.
use super::evidence::{self, Evidence, Look, Owner, Seen};
use super::{ForgejoForge, HUB};
use crate::adaptor::{record, review};
use crate::fact::{exact_commit, timestamp};
use hgl_ai_kit::Hub;
use serde_json::{Value, json};
use std::collections::BTreeSet;

const UNREAD: &str = "the review list could not be read to its end";
const MALFORMED: &str = "a row of the review list is malformed";
const UNVERIFIED: &str = "the owner's account could not be verified";

/// `refresh` is the id of this attempt, and `earlier` the last result that says
/// what the owner decided.
pub(super) async fn read(
    hub: &dyn Hub,
    repo: &ForgejoForge,
    number: u64,
    refresh: &Value,
    earlier: Option<&Value>,
) -> Seen {
    let mut look = Look::default();
    let (first, pull) = match evidence::stand(repo, number, &mut look).await {
        Ok(Some(found)) => found,
        Ok(None) => return Seen::Closed,
        Err(why) => return Seen::Unreadable(why),
    };
    let Ok(visit) = evidence::visit(hub, repo, number, &pull, &first, &mut BTreeSet::new()).await
    else {
        return Seen::Unreadable(HUB);
    };
    let owner = Owner::read(repo).await;
    let mut value = json!({"head":first.head,"visit":visit.value()});
    match reviews(repo, number)
        .await
        .and_then(|rows| decide(&rows, &owner))
    {
        Ok((decision, listed)) => {
            let gone = earlier.and_then(|e| withdrawn(e, &decision, &listed, refresh));
            if let Some(gone) = gone {
                value["withdrawn"] = gone;
            }
            value["decision"] = decision;
        }
        Err(why) => value["decision"] = evidence::unknown(why),
    }
    match evidence::stand(repo, number, &mut look).await {
        Ok(Some((last, _))) if first.stays(&last) => (),
        Ok(Some(_)) => return Seen::Moved,
        Ok(None) => return Seen::Closed,
        Err(why) => return Seen::Unreadable(why),
    }
    Seen::Read(Box::new(Evidence {
        value,
        head: first.head,
        visit,
        // No issue makes it old.
        subjects: Some(BTreeSet::new()),
    }))
}

async fn reviews(repo: &ForgejoForge, number: u64) -> Result<Vec<Value>, &'static str> {
    let api = repo.repo_api(&repo.repo).map_err(|_| UNREAD)?;
    let path = format!("{api}/pulls/{number}/reviews");
    review::submitted(repo, &path).await.map_err(|_| UNREAD)
}

/// The decision, and the id of each review in the list. The greatest id decides, also
/// where it is dismissed or is of another commit.
fn decide(rows: &[Value], owner: &Owner<'_>) -> Result<(Value, BTreeSet<u64>), &'static str> {
    let account = owner.id.ok_or(UNVERIFIED)?;
    let mut listed = BTreeSet::new();
    let mut newest: Option<(u64, &Value, &str, &str, bool)> = None;
    for row in rows {
        let id = row["id"].as_u64().filter(|id| *id > 0).ok_or(MALFORMED)?;
        if !listed.insert(id) {
            return Err(MALFORMED);
        }
        let state = row["state"].as_str().ok_or(MALFORMED)?;
        let dismissed = row["dismissed"].as_bool().ok_or(MALFORMED)?;
        let Some(login) = by_owner(row, state, owner.login, account)? else {
            continue;
        };
        let verdict = match state {
            "APPROVED" => "approved",
            "REQUEST_CHANGES" => "changes-requested",
            "COMMENT" | "REQUEST_REVIEW" if dismissed => "other",
            "COMMENT" | "REQUEST_REVIEW" => continue,
            _ => return Err(MALFORMED),
        };
        if newest.as_ref().is_none_or(|(last, ..)| id > *last) {
            newest = Some((id, row, login, verdict, dismissed));
        }
    }
    let Some((id, row, login, verdict, dismissed)) = newest else {
        return Ok((json!({"state":"none"}), listed));
    };
    let commit = match &row["commit_id"] {
        Value::Null => None,
        Value::String(commit) if commit.is_empty() => None,
        Value::String(commit) if exact_commit(commit) => Some(commit),
        _ => return Err(MALFORMED),
    };
    let mut decision = json!({"state":"decided","review":id,"verdict":verdict,
        "dismissed":dismissed,"commit":commit,
        "author":{"id":account,"login":login,"owner":true}});
    if let Some(at) = row["submitted_at"].as_str().and_then(timestamp) {
        decision["at"] = json!(at);
    }
    Ok((decision, listed))
}

/// The owner's login as the row has it. None: the review is of somebody else.
fn by_owner<'a>(
    row: &'a Value,
    state: &str,
    owner: &str,
    account: u64,
) -> Result<Option<&'a str>, &'static str> {
    let user = &row["user"];
    // The forge asks a team for a review with no user. Any other review has one.
    if user.is_null() && state == "REQUEST_REVIEW" {
        return Ok(None);
    }
    let login = user["login"].as_str().ok_or(MALFORMED)?;
    // An account that was deleted has a number below 1.
    let id = user["id"].as_i64().ok_or(MALFORMED)?;
    match (
        login.eq_ignore_ascii_case(owner),
        i64::try_from(account) == Ok(id),
    ) {
        (true, true) if record::is_login(login) => Ok(Some(login)),
        (true, true) => Err(MALFORMED),
        (false, false) => Ok(None),
        // The login or the account is another one than a moment ago.
        _ => Err(UNVERIFIED),
    }
}

/// Why the decision of an earlier result is not the one in force. What an earlier
/// attempt found stays while the decision does.
fn withdrawn(
    earlier: &Value,
    now: &Value,
    listed: &BTreeSet<u64>,
    refresh: &Value,
) -> Option<Value> {
    let before = &earlier["decision"];
    let (old, new) = (before["review"].as_u64(), now["review"].as_u64());
    let how = if old == new {
        if before["dismissed"] == now["dismissed"] {
            return earlier.get("withdrawn").cloned();
        }
        // Where the forge took a dismissal back, nothing is withdrawn.
        (now["dismissed"] == true).then_some("dismissed")?
    } else if !listed.contains(&old?) {
        "deleted"
    } else {
        // An older decision in its place has no name in the contract.
        (new > old).then_some("superseded")?
    };
    Some(json!({"review":old?,"how":how,"refresh":refresh}))
}
