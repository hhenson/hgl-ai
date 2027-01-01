//! What the unit's documents on the hub have in common.

use anyhow::Result;
use hgl_ai_kit::Hub;
use serde::de::DeserializeOwned;

/// Take away the document `key` where it is no `T`, as it was read.
pub async fn clear_unread<T: DeserializeOwned>(hub: &dyn Hub, key: &str) -> Result<()> {
    if let Some(doc) = hub.doc_get(key).await?
        && serde_json::from_value::<T>(doc.value).is_err()
    {
        tracing::warn!(%key, "it cannot be read, and is taken away");
        hub.doc_delete(key, doc.revision).await?;
    }
    Ok(())
}
