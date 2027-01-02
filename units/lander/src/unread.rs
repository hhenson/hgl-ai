//! The lander's own saved documents that cannot be read (hgl-ai#4478). It rebuilds
//! them itself. The value as it was is kept in a private document before that.
use crate::redact::redact;
use anyhow::{Context, Result, bail};
use hgl_ai_kit::{Doc, Hub, HubError, Revision};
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

/// How many more names a kept value can have, `.1` and on, where another has its own.
const SPARES: usize = 99;

/// Keep the value whole, under a name of its own content: a repair that was interrupted
/// finds it there. Where that document was damaged itself, it stays, and the value gets the
/// next name that is free. Returns the name.
pub(crate) async fn keep(hub: &dyn Hub, doc: &Doc) -> Result<String> {
    keep_value(hub, &doc.name, &doc.value).await
}

/// Whether [keep] has this value of the own document `name` under `key`.
pub(crate) fn is_kept(key: &str, name: &str, value: &Value) -> bool {
    kept_name(name, value).is_ok_and(|first| (0..=SPARES).any(|n| spare(&first, n) == key))
}

/// What the name of each value begins with that [keep] has of the own document `name`.
pub(crate) fn kept_under(name: &str) -> Result<String> {
    let of = name.strip_prefix(OWN).context("not an own document")?;
    Ok(format!("{KEPT}{of}."))
}

fn spare(first: &str, n: usize) -> String {
    match n {
        0 => first.to_owned(),
        n => format!("{first}.{n}"),
    }
}

fn kept_name(name: &str, value: &Value) -> Result<String> {
    let digest = format!("{:x}", Sha256::digest(value.to_string()));
    Ok(format!("{}{}", kept_under(name)?, &digest[..16]))
}

/// [keep] of a value that was to be in the own document of this name.
pub(crate) async fn keep_value(hub: &dyn Hub, name: &str, value: &Value) -> Result<String> {
    let first = kept_name(name, value)?;
    for n in 0..=SPARES {
        let name = spare(&first, n);
        match hub.doc_create(&name, value.clone()).await {
            Err(HubError::Conflict { .. }) => {}
            created => return Ok(created.map(|_| name)?),
        }
        match hub.doc_get(&name).await {
            Ok(kept) => {
                if kept.context("lost kept value")?.value == *value {
                    return Ok(name);
                }
            }
            // It is not JSON, so it is another value too.
            Err(HubError::Invalid(_)) => {}
            Err(e) => return Err(e.into()),
        }
    }
    bail!("no name is left to keep the old value as {first}")
}

/// Put `new` in the place of an own document that does not read, returning its new revision.
/// The old value is kept before that, and the health check names both.
pub(crate) async fn mend_replace(
    hub: &dyn Hub,
    mended: &Mended,
    doc: &Doc,
    new: Value,
    how: &str,
) -> Result<Revision> {
    let kept = keep(hub, doc).await?;
    let rev = hub.doc_update(&doc.name, new, doc.revision).await?;
    let how = format!("it could not be read: {how}. The old value is in {kept}");
    mended.add(&doc.name, &how);
    Ok(rev)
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
    match new {
        Some(new) => {
            mend_replace(hub, mended, doc, new, how).await?;
            Ok(())
        }
        None => {
            let kept = keep(hub, doc).await?;
            hub.doc_delete(&doc.name, doc.revision).await?;
            let how = format!("it could not be read: {how}. The old value is in {kept}");
            mended.add(&doc.name, &how);
            Ok(())
        }
    }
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
