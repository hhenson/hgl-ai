//! The lander's own saved documents that cannot be read (hgl-ai#4478). It rebuilds
//! them itself. The value as it was is kept in a private document before that.
use crate::redact::redact;
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{Doc, Hub, HubError};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::Mutex;

const OWN: &str = "doc.lander.";
pub(crate) const KEPT: &str = "doc.lander.unread.";

/// Whether what the hub holds was read, and is the fault. Any error of the hub is none: the
/// kit gives a failed read and bytes that are not JSON as the same one.
pub(crate) fn is_unreadable(e: &anyhow::Error) -> bool {
    !e.is::<HubError>()
}

/// Keep the value whole, under a name of its own content: a repair that was interrupted
/// finds it there. Returns that name.
pub(crate) async fn keep(hub: &dyn Hub, doc: &Doc) -> Result<String> {
    keep_value(hub, &doc.name, &doc.value).await
}

/// Where [keep] has this value of the own document `name`.
pub(crate) fn kept_name(name: &str, value: &Value) -> Result<String> {
    let of = name.strip_prefix(OWN).context("not an own document")?;
    let digest = format!("{:x}", Sha256::digest(value.to_string()));
    Ok(format!("{KEPT}{of}.{}", &digest[..16]))
}

/// [keep] of a value that was to be in the own document of this name.
pub(crate) async fn keep_value(hub: &dyn Hub, name: &str, value: &Value) -> Result<String> {
    let name = kept_name(name, value)?;
    match hub.doc_create(&name, value.clone()).await {
        Err(HubError::Conflict { .. }) => {
            let kept = hub.doc_get(&name).await?.context("lost kept value")?;
            ensure!(kept.value == *value, "{name} holds another value");
        }
        created => _ = created?,
    }
    Ok(name)
}

/// Put `new` in the place of an own document that does not read, or nothing. The old value is
/// kept before that, and the health check names both.
pub(crate) async fn mend(
    hub: &dyn Hub,
    mended: &Mended,
    doc: &Doc,
    new: Option<Value>,
    how: &str,
) -> Result<()> {
    let kept = keep(hub, doc).await?;
    match new {
        Some(new) => _ = hub.doc_update(&doc.name, new, doc.revision).await?,
        None => hub.doc_delete(&doc.name, doc.revision).await?,
    }
    let how = format!("it could not be read: {how}. The old value is in {kept}");
    mended.add(&doc.name, &how);
    Ok(())
}

/// What this run rebuilt, for the health check: the last of each document.
#[derive(Default)]
pub(crate) struct Mended(Mutex<BTreeMap<String, String>>);

impl Mended {
    pub fn add(&self, name: &str, how: &str) {
        let how = redact(how);
        tracing::warn!(document = name, %how, "an unreadable document was rebuilt");
        let mut all = self.0.lock().expect("rebuilt documents");
        all.insert(name.into(), how);
    }

    pub fn lines(&self) -> Vec<String> {
        let all = self.0.lock().expect("rebuilt documents");
        all.iter()
            .map(|(name, how)| format!("{name}: {how}"))
            .collect()
    }
}
