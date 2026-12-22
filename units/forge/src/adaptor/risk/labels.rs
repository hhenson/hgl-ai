//! Every label that this adaptor has seen on a subject, in
//! `doc.forge.labels.*`. The forge's history can lack the record of a label
//! that was there: only this shows it, also after a restart.
use super::IssueRef;
use crate::fact::digest;
use hgl_ai_kit::{Hub, HubError};
use serde_json::json;
use std::collections::BTreeSet;

/// Add `names`, in lower case, and give every name ever added.
pub(super) async fn remember(
    hub: &dyn Hub,
    who: &IssueRef,
    names: BTreeSet<String>,
) -> Result<BTreeSet<String>, HubError> {
    let key = format!("doc.forge.labels.{}", digest(who));
    loop {
        let doc = hub.doc_get(&key).await?;
        let mut all: BTreeSet<String> = match &doc {
            Some(doc) => serde_json::from_value(doc.value["seen"].clone())
                .map_err(|_| HubError::Invalid(format!("cannot read {key}")))?,
            None => BTreeSet::new(),
        };
        let had = all.len();
        all.extend(names.iter().cloned());
        if all.len() == had {
            return Ok(all);
        }
        let value = json!({"full_repo":who.full_repo,"number":who.number,"seen":all});
        let written = match doc {
            Some(doc) => hub.doc_update(&key, value, doc.revision).await,
            None => hub.doc_create(&key, value).await,
        };
        match written {
            Ok(_) => return Ok(all),
            // Another writer, or an earlier write whose answer was lost.
            Err(HubError::Conflict { .. }) => (),
            Err(e) => return Err(e),
        }
    }
}
