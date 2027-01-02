//! Acquire only the existing implementor tree. The bridge holds the offer
//! reservation. This path has no turn, launch, round end or message outbox.
use super::{Checkout, claim_lock, claim_lock_to_share, state_dir};
use crate::{
    Env, Git, TaskFile, Trees, child::Stop, job::matches, launch, limits::host_table,
    run_lock::RunLock, triage::shared_clone, work::follow::Offer,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{io::ErrorKind, path::PathBuf, sync::Arc};

async fn task_row(env: &Env, offer: &Offer, stop: &Stop) -> Result<Option<Value>> {
    let rows = launch::task_trees(env, &offer.repo, stop).await?;
    let task = json!({"repo":offer.repo,"issue":offer.issue});
    let rows = rows.as_array().context("invalid tree list")?;
    let mut found = rows
        .iter()
        .filter(|row| row["task"] == task && row["kind"] == "task" && row["review"] != true);
    let row = found.next().cloned();
    ensure!(found.next().is_none(), "ambiguous task tree");
    Ok(row)
}

fn task_key(host: &str, offer: &Offer) -> Result<String> {
    ensure!(matches(host, "^[a-z0-9][a-z0-9-]{0,31}$"), "invalid host");
    let key = format!("{host}={}={}", offer.repo, offer.issue);
    Ok(key)
}

/// The original place and branch survive in host state even if Tree removes
/// the work journal. The merge ID itself belongs to the work journal.
#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
struct Place {
    branch: String,
    path: PathBuf,
    life: Option<u64>,
    created_at: String,
}

impl Place {
    fn from_row(row: &Value, key: &str) -> Result<Self> {
        ensure!(row["key"] == key, "wrong tree");
        let place: Self = serde_json::from_value(row.clone())?;
        ensure!(
            !place.branch.is_empty() && place.branch != "main" && place.path.is_absolute(),
            "invalid task place"
        );
        Ok(place)
    }

    fn record_path(env: &Env, key: &str, o: &Offer) -> Result<PathBuf> {
        Ok(state_dir(env)?
            .join(format!("{key}.follow"))
            .join(format!("{}-{}-{}.json", o.pr, o.head, o.main)))
    }

    fn remember(&self, env: &Env, key: &str, o: &Offer) -> Result<()> {
        let path = Self::record_path(env, key, o)?;
        if let Some(original) = Self::read(env, key, o)? {
            ensure!(
                original.branch == self.branch,
                "follow target changed branch"
            );
        } else {
            let parent = path.parent().context("missing follow record directory")?;
            std::fs::create_dir_all(parent)?;
            let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
            serde_json::to_writer(&mut tmp, self)?;
            tmp.as_file().sync_all()?;
            tmp.persist(path)?;
        }
        Ok(())
    }

    fn read(env: &Env, key: &str, o: &Offer) -> Result<Option<Self>> {
        match crate::read_regular(&Self::record_path(env, key, o)?) {
            Ok(text) => Ok(Some(serde_json::from_str(&text)?)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn intact(&self, original: Option<&Self>) -> bool {
        self.life.is_some() && original.map_or(self.life == Some(0), |original| original == self)
    }
}

pub(crate) async fn check(env: &Env, request: &Value) -> Result<Value> {
    let offer = Offer::parse_target(request)?;
    let stop = Stop::new(env);
    let config = host_table(env, "tree").map_err(anyhow::Error::msg)?;
    let host = config
        .get("host")
        .and_then(Value::as_str)
        .context("missing tree host")?;
    let key = task_key(host, &offer)?;
    let _claim = claim_lock(env, &key)?;
    let current = task_row(env, &offer, &stop)
        .await?
        .map(|row| Place::from_row(&row, &key))
        .transpose()?;
    let original = Place::read(env, &key, &offer)?;
    let branch = original
        .as_ref()
        .or(current.as_ref())
        .context("missing task branch")?;
    let intact = current
        .as_ref()
        .is_some_and(|place| place.intact(original.as_ref()));

    let paths = current
        .as_ref()
        .map(|place| Checkout::paths(place.path.clone(), false))
        .transpose()?;
    let result = if let Some((src, dir)) = paths {
        // A checkout returned directly by Tree may precede its first Roles
        // state directory. The task claim still fences a concurrent follow.
        let journal = dir.try_exists()?.then_some(dir.as_path());
        let _turn = journal.map(Checkout::lock).transpose()?;
        let mut trees = Trees::new(src, Git::default());
        trees.git.under(stop.clone());
        trees
            .follow_check(journal, &branch.branch, &offer, intact)
            .await?
    } else {
        let clone = shared_clone(env, &offer.repo)?;
        let git = Git::default();
        let url = git.run(
            &clone,
            ["--git-dir=.", "config", "--get", "remote.origin.url"],
        )?;
        let scratch = tempfile::tempdir()?;
        git.run(scratch.path(), ["init", "--quiet"])?;
        git.run(
            scratch.path(),
            ["config", "remote.origin.url", url.trim_end()],
        )?;
        let mut trees = Trees::new(scratch.path().to_owned(), git);
        trees.git.under(stop.clone());
        trees
            .follow_check(None, &branch.branch, &offer, false)
            .await?
    };
    let after = task_row(env, &offer, &stop)
        .await?
        .map(|row| Place::from_row(&row, &key))
        .transpose()?;
    ensure!(current == after, "task place changed during follow-check");
    Ok(result)
}

pub(crate) async fn run(env: &Env, request: &Value) -> Result<Value> {
    let offer = Offer::parse(request)?;
    let stop = Stop::new(env);
    let row = task_row(env, &offer, &stop)
        .await?
        .context("missing task tree")?;
    let host = row["host"].as_str().context("missing host")?;
    let key = task_key(host, &offer)?;
    let place = Place::from_row(&row, &key)?;
    let branch = &place.branch;
    let claim = Arc::new(claim_lock_to_share(env, &key)?);
    let _idle = RunLock::new(env, &key)?.settle().await?;
    place.remember(env, &key, &offer)?;
    // Tree's worker claim requires a turn-shaped token. Reserve a stable one
    // per task so a crash (even in make or free) cannot strand the checkout.
    let seat = json!({"kind":"worker","role":"impl","repo":offer.repo,"issue":offer.issue});
    let task = json!({"repo":offer.repo,"issue":offer.issue});
    let user = json!({"kind":"turn","seat":seat,"turn":"19700101T000000Z-follow"});
    let mut make = json!({"kind":"task","task":task,"user":user,
        "create":{"kind":"implement","title":"","branch":branch}});
    if let Some(life) = place.life.filter(|&life| life > 0) {
        make["life"] = life.into();
    }
    // A divergent remote can block tree's refresh. Take the tree unchanged
    // in that case so the ref check can still report stale_head. The only
    // claim this recovery can replace is our own.
    make["recover"] = json!({"turn":user["turn"]});
    let made = launch::request(env, "hgl-ai", &["tree", "make"], &make, &stop).await;
    let made = match made {
        Err(e) if !e.is::<launch::Interrupted>() => return Err(e),
        other => other,
    };
    let result = async {
        let made = made?;
        let meta = made["file"].clone();
        let file: TaskFile = serde_json::from_value(meta.clone())?;
        let dir = launch::task_dir(&made)?;
        ensure!(
            made["key"] == key
                && made["reused"] == true
                && dir == place.path
                && meta["created_at"] == place.created_at
                && !file.review
                && file.repo == offer.repo
                && file.issue == offer.issue
                && file.branch.as_deref() == Some(branch.as_str()),
            "wrong follow tree"
        );
        let mut ck = Checkout::open(dir, file, meta, true)?;
        ck.trees.git.under(stop.clone());
        ck.trees.git.git.follow_claim = Some(Arc::clone(&claim));
        ck.trees.follow(&ck.dir, &ck.file, &offer).await
    }
    .await;
    let free = json!({"key":key,"user":user});
    let released = launch::request(env, "hgl-ai", &["tree", "free"], &free, &stop).await;
    if let Err(e) = &result
        && e.is::<launch::Interrupted>()
    {
        return result;
    }
    let released = released?;
    ensure!(
        released["key"] == key && released["freed"] == true,
        "tree user was not held"
    );
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_life_cannot_prove_the_original_journal_is_intact() {
        let state = tempfile::tempdir().unwrap();
        let env = Env::from([("XDG_STATE_HOME".into(), state.path().as_os_str().into())]);
        let offer = Offer::parse_target(&json!({
            "repo": "demo", "issue": 7, "pr": 9,
            "head": "a".repeat(40), "main": "b".repeat(40)
        }))
        .unwrap();
        let key = task_key("host", &offer).unwrap();
        let mut place = Place {
            branch: "topic".into(),
            path: state.path().join("place"),
            life: Some(0),
            created_at: "start".into(),
        };
        assert!(place.intact(None));
        place.remember(&env, &key, &offer).unwrap();
        let original = Place::read(&env, &key, &offer).unwrap().unwrap();
        assert!(place.intact(Some(&original)));
        place.life = Some(12);
        assert!(!place.intact(Some(&original)));
        assert!(!place.intact(None));
        place.remember(&env, &key, &offer).unwrap();
        assert_eq!(Place::read(&env, &key, &offer).unwrap(), Some(original));
        place.life = None;
        assert!(!place.intact(Some(&place)));
    }
}
