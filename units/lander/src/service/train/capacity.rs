//! The repository lease serializes its gate. A single revision serializes
//! admissions across repositories, even on different lander instances.
use super::*;

const KEY: &str = "doc.lander.trains";

/// Reserve before saving a new gate. Release only after clearing it. A
/// crash in either gap leaves an extra reservation, repaired by the next
/// look under that repository's lease. A lease timeout alone frees nothing.
async fn change(
    hub: &dyn Hub,
    journal: &mut Journal,
    repo: &str,
    limit: Option<u32>,
) -> Result<bool> {
    ensure!(
        journal.train_gate().is_none(),
        "a train still owns the gate"
    );
    let doc = hub.doc_get(KEY).await?;
    let mut owners: BTreeSet<String> = match &doc {
        Some(d) => serde_json::from_value(d.value.clone())?,
        None => BTreeSet::new(),
    };
    match limit {
        Some(n) => {
            if owners.len() >= n as usize {
                return Ok(false);
            }
            // Even if already present, write a new revision to fence a
            // delayed release by a prior holder of this repository.
            owners.insert(repo.to_owned());
        }
        None if !owners.remove(repo) => return Ok(true),
        None => {}
    }
    // Read the global revision BEFORE confirming the repository lease.
    // If a takeover intervenes after refresh, only one writer can win.
    journal.refresh().await?;
    let result = match doc {
        Some(d) => hub.doc_update(KEY, json!(owners), d.revision).await,
        None => hub.doc_create(KEY, json!(owners)).await,
    };
    match result {
        Ok(_) => Ok(true),
        Err(HubError::Conflict { .. }) if limit.is_some() => Ok(false),
        Err(e) => Err(e.into()),
    }
}

pub(super) async fn admit(hub: &dyn Hub, j: &mut Journal, repo: &str, limit: u32) -> Result<bool> {
    change(hub, j, repo, Some(limit)).await
}

pub(in crate::service) async fn release(hub: &dyn Hub, j: &mut Journal, repo: &str) -> Result<()> {
    change(hub, j, repo, None).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::hub::memory::MemoryHub;

    #[tokio::test]
    async fn two_holders_cannot_take_the_last_place() -> Result<()> {
        let (hub, _) = MemoryHub::scripted();
        let own: Arc<dyn Hub> = Arc::new(hub.connect("lander"));
        let mut a = Journal::acquire(own.clone(), "a", "one", seconds(60)).await?;
        let mut b = Journal::acquire(own.clone(), "b", "two", seconds(60)).await?;
        own.doc_create(KEY, json!(["c", "d", "e"])).await?;
        let gate = hub.gate(&format!("put:{KEY}"));
        let other = async {
            gate.reached().await;
            let result = admit(own.as_ref(), &mut b, "b", 4).await;
            gate.open();
            result
        };
        let (first, second) = tokio::join!(admit(own.as_ref(), &mut a, "a", 4), other);
        assert!(!first? && second?);
        assert_eq!(
            own.doc_get(KEY).await?.unwrap().value,
            json!(["b", "c", "d", "e"])
        );
        Ok(())
    }

    #[tokio::test]
    async fn four_places_survive_a_restart_and_a_lower_limit() -> Result<()> {
        let (hub, clock) = MemoryHub::scripted();
        let own: Arc<dyn Hub> = Arc::new(hub.connect("lander"));
        let take = |name| Journal::acquire(own.clone(), name, "one", seconds(60));
        for name in ["a", "b", "c", "d"] {
            let mut j = take(name).await?;
            assert!(admit(own.as_ref(), &mut j, name, 4).await?);
        }
        clock.advance(seconds(61));
        let mut fifth = take("e").await?;
        assert!(!admit(own.as_ref(), &mut fifth, "e", 4).await?);
        let mut prior = Journal::acquire(own.clone(), "a", "two", seconds(60)).await?;
        release(own.as_ref(), &mut prior, "a").await?;
        assert!(!admit(own.as_ref(), &mut fifth, "e", 3).await?);
        assert!(admit(own.as_ref(), &mut fifth, "e", 4).await?);
        Ok(())
    }
}
