//! Resolve failed gates without mutating the original builder verdict.
use super::*;
use hgl_ai_proto::build::{RunRecord, check_build_id};

pub(crate) struct Replacement {
    pub failed: String,
    pub pass: VerdictValue,
    revision: u64,
    failure: store::rerun::Failure,
}

impl Replacement {
    /// Reuse the winner only at the revision we verified. Older citations
    /// get the same proof checks directly on the cited record.
    pub async fn confirms(
        &self,
        bus: &Bus,
        record: &RunRecord,
        entry: &hgl_ai_bus::BuildEntry,
    ) -> Result<bool> {
        if self.pass.id.as_ref() == Some(&record.summary.id) {
            return Ok(self.revision == entry.revision);
        }
        self.failure
            .confirms_citation(bus, record, entry)
            .await
            .map_err(store_err)
    }
}

pub(super) async fn replacement(
    bus: &Bus,
    w: &Want<'_>,
    fail: &VerdictValue,
) -> Result<Option<Replacement>> {
    let (VerdictWord::Fail, Some(id), Some(_)) = (fail.word, &fail.id, fail.delivery) else {
        return Ok(None);
    };
    if check_build_id(id).is_err()
        || fail.tree.is_none()
        || fail.recipe != Some(w.recipe)
        || !fail.is_for(w.head, w.main)
    {
        return Ok(None);
    }
    let Some(hint) = bus
        .verdict_get(&store::rerun::key(w.repo, w.pr, id))
        .await?
    else {
        return Ok(None);
    };
    let Some(failure) = store::rerun::verified_failure(bus, &w.key(), fail)
        .await
        .map_err(store_err)?
    else {
        return Ok(None);
    };
    let Some((pass, revision)) = failure.winner(bus, &hint.value).await.map_err(store_err)? else {
        return Ok(None);
    };
    Ok(Some(Replacement {
        failed: id.clone(),
        pass,
        revision,
        failure,
    }))
}

pub(crate) type Failures = BTreeMap<String, Option<Replacement>>;

/// An exact failure takes precedence over citations of other scopes or pairs.
pub(crate) async fn failures(
    bus: &Bus,
    repo: &str,
    pr: u64,
    head: &str,
    main: &str,
    tree: &str,
    names: &[String],
) -> Result<Failures> {
    let mut found = BTreeMap::new();
    let Some(recipe) = store::recipe_get(bus, repo, None)
        .await
        .map_err(store_err)?
    else {
        return Ok(found);
    };
    for name in names {
        let w = Want {
            forge: None,
            repo,
            pr,
            head,
            main,
            name,
            recipe: recipe.revision,
        };
        let mut value = store::recorded_verdict(bus, &w.key(), head, main)
            .await
            .map_err(store_err)?;
        let dispatch;
        let mut source = w;
        if !value.as_ref().is_some_and(VerdictValue::judged)
            && let Some(platform) = verdict_platform(name)
        {
            // Land has already computed this merge tree. Apply the gate's
            // same-tree reuse rule before consulting another PR's dispatch.
            let candidates = Box::pin(tree_verdicts(bus, &source, false)).await?;
            if reuse(&candidates, tree).is_some() {
                continue;
            }
            let (entry, _) = dispatch_for(bus, &source, &source.pair(platform)).await?;
            let cutoff =
                chrono::Utc::now().timestamp() - hgl_ai_bus::NOTES_MAX_AGE.as_secs() as i64;
            dispatch = entry
                .filter(|(d, e)| source.matches(&d.asked) && (d.exhausted || e.created > cutoff))
                .map(|(d, _)| d);
            let origin = dispatch_origin(&source, dispatch.as_ref())?;
            if origin.pr != pr || origin.name != name {
                value = store::recorded_verdict(bus, &origin.key(), head, main)
                    .await
                    .map_err(store_err)?;
                source = origin;
            }
        }
        if let Some(fail) = value.filter(|v| v.word == VerdictWord::Fail) {
            let pass = Box::pin(replacement(bus, &source, &fail)).await?;
            found.insert(name.clone(), pass);
        }
    }
    Ok(found)
}
