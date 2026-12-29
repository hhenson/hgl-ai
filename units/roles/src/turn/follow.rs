//! Acquire only the existing implementor tree. The bridge holds the offer
//! reservation. This path has no turn, launch, round end or message outbox.
use super::{Checkout, claim_lock};
use crate::{
    Env, TaskFile, child::Stop, job::matches, launch, run_lock::RunLock, work::follow::Offer,
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

pub(crate) async fn run(env: &Env, request: &Value) -> Result<Value> {
    let offer = Offer::parse(request)?;
    let stop = Stop::new(env);
    let rows = launch::task_trees(env, &offer.repo, &stop).await?;
    let task = json!({"repo":offer.repo,"issue":offer.issue});
    let rows = rows.as_array().context("invalid tree list")?;
    let mut found = rows
        .iter()
        .filter(|row| row["task"] == task && row["kind"] == "task" && row["review"] != true);
    let row = found.next().context("missing task tree")?;
    ensure!(found.next().is_none(), "ambiguous task tree");
    let host = row["host"].as_str().context("missing host")?;
    let key = format!("{host}={}={}", offer.repo, offer.issue);
    ensure!(
        matches(host, "^[a-z0-9][a-z0-9-]{0,31}$") && row["key"] == key,
        "wrong tree"
    );
    let branch = row["branch"].as_str().context("missing task branch")?;
    let valid = !branch.is_empty() && branch != "main";
    ensure!(valid, "invalid task branch");

    let _claim = claim_lock(env, &key)?;
    let _idle = RunLock::new(env, &key)?.settle().await?;
    // Tree's worker claim requires a turn-shaped token. Reserve a stable one
    // per task so a crash (even in make or free) cannot strand the checkout.
    let seat = json!({"kind":"worker","role":"impl","repo":offer.repo,"issue":offer.issue});
    let user = json!({"kind":"turn","seat":seat,"turn":"19700101T000000Z-follow"});
    let mut make = json!({"kind":"task","task":task,"user":user,
        "create":{"kind":"implement","title":"","branch":branch}});
    if row["life"].as_u64().is_some_and(|life| life > 0) {
        make["life"] = row["life"].clone();
    }
    // A divergent remote can block tree's refresh. Take the tree unchanged
    // in that case so the ref check can still report stale_head. The only
    // claim this recovery can replace is our own.
    make["recover"] = json!({"turn":user["turn"]});
    let made = launch::request(env, "hgl-ai", &["tree", "make"], &make, &stop).await?;
    let result = async {
        let meta = made["file"].clone();
        let file: TaskFile = serde_json::from_value(meta.clone())?;
        ensure!(
            made["key"] == key
                && made["reused"] == true
                && !file.review
                && file.repo == offer.repo
                && file.issue == offer.issue
                && file.branch.as_deref() == Some(branch),
            "wrong follow tree"
        );
        let mut ck = Checkout::open(launch::task_dir(&made)?, file, meta, true)?;
        ck.trees.git.under(stop.clone());
        ck.trees.follow(&ck.dir, &ck.file, &offer).await
    }
    .await;
    let free = json!({"key":key,"user":user});
    let released = launch::request(env, "hgl-ai", &["tree", "free"], &free, &stop).await?;
    ensure!(
        released["key"] == key && released["freed"] == true,
        "tree user was not held"
    );
    result
}
