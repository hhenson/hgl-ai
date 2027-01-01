use crate::{hub::Hub, testing::player::Contracts};
use anyhow::{Context, Result, ensure};

const CONTRACT: &str = "doc.lander.cancel.v1";

/// The lander's saved reason for stopping the build `id`, or `None` without one.
/// A document of another build or outside its contract is an error.
/// Callers choose the ID and decide whether the stop applies to their job.
pub async fn cancellation(h: &dyn Hub, id: &str) -> Result<Option<String>> {
    let Some(doc) = h.doc_get(&format!("doc.lander.cancel.{id}")).await? else {
        return Ok(None);
    };
    let mut contracts = Contracts::built().map_err(anyhow::Error::msg)?;
    ensure!(
        doc.value["id"] == id && contracts.check_value(CONTRACT, &doc.value).is_empty(),
        "invalid cancellation"
    );
    let reason = doc.value["reason"].as_str().context("missing reason")?;
    Ok(Some(reason.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::memory::MemoryHub;
    use serde_json::json;

    const ID: &str = "20261226-082000-abc001";
    const REASON: &str = "ended: the gate failed on macos-arm64";

    #[tokio::test]
    async fn only_a_valid_stop_of_this_build_gives_its_reason() {
        let (hub, _) = MemoryHub::scripted();
        let h = hub.connect("lander");
        assert_eq!(cancellation(&h, ID).await.unwrap(), None);

        let name = format!("doc.lander.cancel.{ID}");
        let valid = json!({"id": ID, "reason": REASON});
        let mut rev = h.doc_create(&name, valid.clone()).await.unwrap();
        let reason = cancellation(&h, ID).await.unwrap();
        assert_eq!(reason.as_deref(), Some(REASON));

        for wrong in [
            json!({"id": "20261226-082000-abc002", "reason": REASON}),
            json!({"id": ID, "reason": "failed"}),
            json!({"id": ID}),
            json!({"reason": REASON}),
        ] {
            rev = h.doc_update(&name, wrong.clone(), rev).await.unwrap();
            let error = cancellation(&h, ID).await.unwrap_err();
            assert_eq!(error.to_string(), "invalid cancellation", "{wrong}");
        }
    }
}
