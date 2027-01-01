//! The unit's own documents as the hub has them, whichever instance of the unit wrote them. While
//! one instance is exchanged for the next there are two, so what is held in memory never goes by
//! this one's writes alone.

use std::{collections::BTreeSet, sync::Arc};

use hgl_ai_kit::{Doc, Held, HeldDocs, HeldKeys, Hub, HubError, Revision, hub};
use serde_json::Value;
use tokio::sync::OnceCell;

use crate::{
    gate::{DOING, PROPOSED},
    store::{PENDING, THREAD},
};

/// The documents under one prefix, in one copy for all who read them here.
pub(crate) struct Kept {
    prefix: &'static str,
    held: OnceCell<Held>,
}

/// The names of the documents under one prefix, in one copy. Each of these documents goes in the
/// end, and the hub keeps a marker of it: a list from the hub reads all of these again, and the copy
/// only what came since the last look.
pub(crate) struct Names {
    prefix: &'static str,
    held: OnceCell<HeldKeys>,
}

/// The threads' records and the proposals, and the names of the inputs and the acts on their way.
pub(crate) struct Records {
    pub threads: Kept,
    pub proposals: Kept,
    inputs: Names,
    doing: Names,
}

impl Default for Records {
    fn default() -> Self {
        let of = |prefix| Kept {
            prefix,
            held: OnceCell::new(),
        };
        let names = |prefix| Names {
            prefix,
            held: OnceCell::new(),
        };
        Self {
            threads: of(THREAD),
            proposals: of(PROPOSED),
            inputs: names(PENDING),
            doing: names(DOING),
        }
    }
}

impl Records {
    /// What [`Hub::doc_keys`] gives for `prefix`, from the copy where there is one of it.
    pub async fn keys(&self, hub: &dyn Hub, prefix: &str) -> hub::Result<Vec<String>> {
        let kept = [&self.inputs, &self.doing];
        match kept.into_iter().find(|n| prefix.starts_with(n.prefix)) {
            Some(names) => names.under(hub, prefix).await,
            None => hub.doc_keys(prefix).await,
        }
    }
}

impl Names {
    async fn under(&self, hub: &dyn Hub, prefix: &str) -> hub::Result<Vec<String>> {
        let held = self.held.get_or_try_init(|| hub.doc_hold_keys(self.prefix));
        let now = held.await?.newest().await?;
        let names = now.range(prefix.to_owned()..);
        let names = names.take_while(|name| name.starts_with(prefix));
        Ok(names.cloned().collect())
    }
}

/// The document `doc` of a copy. One that [`Kept::news`] could only list is read from the hub.
pub(crate) async fn now(hub: &dyn Hub, doc: &Doc) -> hub::Result<Option<Doc>> {
    match doc.revision {
        Revision(0) => hub.doc_get(&doc.name).await,
        _ => Ok(Some(doc.clone())),
    }
}

impl Kept {
    /// The keys written or deleted since `seen`, which is then what the hub has now.
    pub async fn news(&self, hub: &dyn Hub, seen: &mut HeldDocs) -> hub::Result<Vec<String>> {
        let key = |name: &String| name.strip_prefix(self.prefix).map(str::to_owned);
        let newest = async {
            let held = self.held.get_or_try_init(|| hub.doc_hold(self.prefix));
            held.await?.newest().await
        };
        let now = match newest.await {
            Ok(now) => now,
            // One that is no JSON hides what else was written, so each is read again.
            Err(HubError::Invalid(why)) => {
                tracing::warn!(%why, "every document under {} is read again", self.prefix);
                let names = hub.doc_keys(self.prefix).await?;
                // They are remembered with no revision: gone, or read again, they are news later.
                let created = hub.clock().now();
                let listed = names.into_iter().map(|name| {
                    let doc = Doc {
                        name: name.clone(),
                        value: Value::Null,
                        revision: Revision(0),
                        created,
                    };
                    (name, Arc::new(doc))
                });
                let before = std::mem::replace(seen, Arc::new(listed.collect()));
                let all: BTreeSet<_> = before.keys().chain(seen.keys()).collect();
                return Ok(all.into_iter().filter_map(key).collect());
            }
            Err(e) => return Err(e),
        };
        let at = |docs: &HeldDocs, name: &str| docs.get(name).map(|doc| doc.revision);
        let new = now.keys().filter(|name| at(seen, name) != at(&now, name));
        let gone = seen.keys().filter(|name| !now.contains_key(*name));
        let news = new.chain(gone).filter_map(key).collect();
        *seen = now;
        Ok(news)
    }
}

#[cfg(test)]
mod tests {
    use hgl_ai_kit::hub::memory::MemoryHub;
    use serde_json::json;

    use super::*;
    use crate::dry::Dry;

    /// A dry run holds no copy, so there it is as where one document is no JSON.
    #[tokio::test]
    async fn one_that_is_gone_is_news_also_where_another_cannot_be_read() {
        let (bus, _) = MemoryHub::scripted();
        let hub = bus.connect("owner");
        let name = |id: &str| format!("{THREAD}{id}");
        let gone = hub.doc_create(&name("c-1"), json!({})).await.unwrap();
        hub.doc_create(&name("c-2"), json!({})).await.unwrap();
        let mut seen = HeldDocs::default();
        let news = Records::default().threads.news(&hub, &mut seen).await;
        assert_eq!(news.unwrap(), ["c-1", "c-2"]);

        hub.doc_delete(&name("c-1"), gone).await.unwrap();
        hub.doc_create(&name("c-3"), json!({})).await.unwrap();
        let dry = Dry::new(&hub);
        let news = Records::default().threads.news(&dry, &mut seen).await;
        assert_eq!(news.unwrap(), ["c-1", "c-2", "c-3"]);

        // One that no whole copy ever had, and then all can be read again.
        let there = hub.doc_get(&name("c-3")).await.unwrap().unwrap();
        hub.doc_delete(&name("c-3"), there.revision).await.unwrap();
        let mut whole = seen.clone();
        for hub in [&dry as &dyn Hub, &hub] {
            let mut seen = seen.clone();
            let news = Records::default().threads.news(hub, &mut seen).await;
            assert_eq!(news.unwrap(), ["c-2", "c-3"]);
            whole = seen;
        }
        let news = Records::default().threads.news(&hub, &mut whole).await;
        assert!(news.unwrap().is_empty());
    }
}
