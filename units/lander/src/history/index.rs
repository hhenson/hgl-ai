//! A sorted map in documents of a bounded size. No document is ever changed: a
//! write makes new ones up to a new root, which counts once the evidence head
//! names it. Each name has the digest of what it names, so a lost or changed
//! document is an error, and never an entry that is not there.
use crate::unread;
use anyhow::{Context, Result, ensure};
use futures::{FutureExt, future::BoxFuture};
use hgl_ai_kit::{Hub, Revision, hub};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

pub(super) const NODES: &str = "doc.lander.evidence.index.";

/// What to set, or with `None` to take out.
pub(super) type Changes = BTreeMap<String, Option<Value>>;
/// Index documents and the revisions at which they can be removed.
pub(super) type Nodes = Vec<(String, Revision)>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Ref {
    /// The first key under it.
    first: String,
    id: String,
    sum: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Node {
    Rows(BTreeMap<String, Value>),
    Parts(Vec<Ref>),
}

/// What was used last, up to a fixed number.
#[derive(Clone)]
pub(super) struct Lately<T>(Arc<std::sync::Mutex<Cache<T>>>);

struct Cache<T> {
    most: usize,
    all: VecDeque<(String, T)>,
}

impl<T: Clone> Lately<T> {
    pub fn new(most: usize) -> Self {
        Self(Arc::new(std::sync::Mutex::new(Cache {
            most,
            all: VecDeque::new(),
        })))
    }

    pub fn contains(&self, id: &str) -> bool {
        self.0
            .lock()
            .expect("cache")
            .all
            .iter()
            .any(|(known, _)| known == id)
    }

    pub fn get(&self, id: &str) -> Option<T> {
        self.entry(id, || None)
    }

    fn entry(&self, id: &str, new: impl FnOnce() -> Option<T>) -> Option<T> {
        let mut cache = self.0.lock().expect("cache");
        let found = match cache.all.iter().position(|(known, _)| known == id) {
            Some(at) => cache.all.remove(at)?,
            None => (id.to_owned(), new()?),
        };
        let value = found.1.clone();
        if cache.most > 0 {
            cache.all.push_back(found);
            if cache.all.len() > cache.most {
                cache.all.pop_front();
            }
        }
        Some(value)
    }

    pub fn put(&self, id: &str, value: T) {
        self.entry(id, || Some(value));
    }

    pub fn resize(&self, most: usize) {
        let mut cache = self.0.lock().expect("cache");
        cache.most = most;
        while cache.all.len() > cache.most {
            cache.all.pop_front();
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.0.lock().expect("cache").all.len()
    }
}

#[derive(Clone)]
pub(super) struct Index {
    hub: Arc<dyn Hub>,
    wide: usize,
    read: Lately<(Arc<Node>, Revision)>,
    #[cfg(test)]
    pub(super) reads: usize,
}

fn sum(value: &Value) -> String {
    format!("{:x}", Sha256::digest(value.to_string()))
}

/// The size of even parts, each of at most `wide`.
fn part(rows: usize, wide: usize) -> usize {
    rows.div_ceil(rows.div_ceil(wide).max(1)).max(1)
}

fn change(rows: &mut BTreeMap<String, Value>, changes: Changes) {
    for (key, value) in changes {
        match value {
            Some(value) => rows.insert(key, value),
            None => rows.remove(&key),
        };
    }
}

impl Index {
    pub fn new(hub: Arc<dyn Hub>, wide: usize, cache: usize) -> Self {
        Self {
            hub,
            wide: wide.max(2),
            read: Lately::new(cache),
            #[cfg(test)]
            reads: 0,
        }
    }

    pub fn configure(&mut self, wide: usize, cache: usize) {
        self.wide = wide.max(2);
        self.read.resize(cache);
    }

    async fn node(&mut self, at: &Ref) -> Result<(Arc<Node>, Revision)> {
        if let Some(known) = self.read.get(&at.id) {
            return Ok(known);
        }
        let id = &at.id;
        #[cfg(test)]
        {
            self.reads += 1;
        }
        let doc = self.hub.doc_get(&format!("{NODES}{id}")).await?;
        let doc = doc.with_context(|| format!("lost evidence index {id}"))?;
        ensure!(
            sum(&doc.value) == at.sum,
            "lost evidence: index {id} was changed"
        );
        let node = serde_json::from_value(doc.value).context("invalid evidence index")?;
        let read = (Arc::new(node), doc.revision);
        self.read.put(id, read.clone());
        Ok(read)
    }

    async fn write(&mut self, first: String, node: Node, created: &mut Nodes) -> Result<Ref> {
        let id = hub::new_id();
        let value = serde_json::to_value(&node)?;
        let sum = sum(&value);
        let name = format!("{NODES}{id}");
        let revision = self.hub.doc_create(&name, value).await?;
        created.push((id.clone(), revision));
        self.read.put(&id, (Arc::new(node), revision));
        Ok(Ref { first, id, sum })
    }

    async fn rows(
        &mut self,
        rows: BTreeMap<String, Value>,
        created: &mut Nodes,
    ) -> Result<Vec<Ref>> {
        let size = part(rows.len(), self.wide);
        let rows: Vec<_> = rows.into_iter().collect();
        let mut refs = Vec::new();
        for part in rows.chunks(size) {
            let first = part[0].0.clone();
            let node = Node::Rows(part.iter().cloned().collect());
            refs.push(self.write(first, node, created).await?);
        }
        Ok(refs)
    }

    async fn parts(&mut self, parts: Vec<Ref>, created: &mut Nodes) -> Result<Vec<Ref>> {
        let mut refs = Vec::new();
        for part in parts.chunks(part(parts.len(), self.wide)) {
            let first = part[0].first.clone();
            refs.push(
                self.write(first, Node::Parts(part.to_vec()), created)
                    .await?,
            );
        }
        Ok(refs)
    }

    fn merge<'a>(
        &'a mut self,
        at: Ref,
        changes: Changes,
        old: &'a mut Nodes,
        created: &'a mut Nodes,
    ) -> BoxFuture<'a, Result<Vec<Ref>>> {
        async move {
            let (node, revision) = self.node(&at).await?;
            old.push((at.id, revision));
            let parts = match &*node {
                Node::Rows(rows) => {
                    let mut rows = rows.clone();
                    change(&mut rows, changes);
                    return self.rows(rows, created).await;
                }
                Node::Parts(parts) => parts,
            };
            let mut of: Vec<Changes> = parts.iter().map(|_| Changes::new()).collect();
            for (key, value) in changes {
                let after = parts.partition_point(|p| p.first <= key);
                of[after.saturating_sub(1)].insert(key, value);
            }
            let mut next = Vec::new();
            for (part, changes) in parts.iter().zip(of) {
                if changes.is_empty() {
                    next.push(part.clone());
                } else {
                    next.extend(self.merge(part.clone(), changes, old, created).await?);
                }
            }
            self.parts(next, created).await
        }
        .boxed()
    }

    /// The root after these changes. `None`: it is empty.
    pub async fn update(
        &mut self,
        root: Option<&Ref>,
        changes: Changes,
    ) -> Result<(Option<Ref>, Nodes)> {
        self.stage(root, changes, &mut Nodes::new()).await
    }

    /// Track only fresh nodes. A losing writer must leave shared subtrees
    /// and the winning root's nodes intact, even after a partial merge.
    pub async fn stage(
        &mut self,
        root: Option<&Ref>,
        changes: Changes,
        created: &mut Nodes,
    ) -> Result<(Option<Ref>, Nodes)> {
        let mut old = Nodes::new();
        let mut refs = match root {
            Some(root) => self.merge(root.clone(), changes, &mut old, created).await?,
            None => {
                let mut rows = BTreeMap::new();
                change(&mut rows, changes);
                self.rows(rows, created).await?
            }
        };
        while refs.len() > 1 {
            refs = self.parts(refs, created).await?;
        }
        Ok((refs.pop(), old))
    }

    /// Take away what no root needs. One that stays takes room and nothing else.
    pub async fn forget(&self, old: Nodes) {
        for (id, revision) in old {
            let name = format!("{NODES}{id}");
            if let Err(e) = self.hub.doc_delete(&name, revision).await {
                let why = crate::redact::redact(&e.to_string());
                tracing::warn!(%why, "old evidence index not deleted");
            }
        }
    }

    /// Read each document under this root: an error if one is lost or changed.
    pub async fn check(&mut self, root: Option<&Ref>) -> Result<()> {
        let mut open: Vec<Ref> = root.cloned().into_iter().collect();
        while let Some(at) = open.pop() {
            let (node, _) = self.node(&at).await?;
            if let Node::Parts(parts) = &*node {
                open.extend(parts.iter().cloned());
            }
        }
        Ok(())
    }

    /// Every row whose key begins so, in order.
    pub async fn under(&mut self, root: Option<&Ref>, start: &str) -> Result<Vec<(String, Value)>> {
        self.walk(root, start, true, |_| true).await
    }

    /// [Self::under], of the documents that are left: a lost or changed one is passed over.
    pub async fn left(&mut self, root: Option<&Ref>, start: &str) -> Result<Vec<(String, Value)>> {
        self.walk(root, start, false, |_| true).await
    }

    pub(super) async fn walk(
        &mut self,
        root: Option<&Ref>,
        start: &str,
        whole: bool,
        keep: fn(&str) -> bool,
    ) -> Result<Vec<(String, Value)>> {
        let mut found = Vec::new();
        // The next one to read is the last.
        let mut open: Vec<Ref> = root.cloned().into_iter().collect();
        while let Some(at) = open.pop() {
            let node = match self.node(&at).await {
                Ok((node, _)) => node,
                Err(e) if !whole && unread::is_unreadable(&e) => continue,
                Err(e) => return Err(e),
            };
            match &*node {
                Node::Rows(rows) => {
                    let from = rows.range(start.to_owned()..);
                    let of = from.take_while(|(key, _)| key.starts_with(start));
                    found.extend(
                        of.filter(|(key, _)| keep(key))
                            .map(|(key, value)| (key.clone(), value.clone())),
                    );
                }
                Node::Parts(parts) => {
                    let ends = parts.iter().skip(1).map(|p| Some(p.first.as_str()));
                    let ends = ends.chain([None]);
                    let of = parts.iter().zip(ends).filter(|(part, end)| {
                        let begins = part.first.as_str() <= start || part.first.starts_with(start);
                        begins && end.is_none_or(|end| end > start)
                    });
                    let of: Vec<_> = of.map(|(part, _)| part.clone()).collect();
                    open.extend(of.into_iter().rev());
                }
            }
        }
        Ok(found)
    }

    pub async fn get(&mut self, root: Option<&Ref>, key: &str) -> Result<Option<Value>> {
        let rows = self.under(root, key).await?;
        let mut rows = rows.into_iter();
        Ok(rows.find(|(known, _)| known == key).map(|(_, value)| value))
    }
}

#[cfg(test)]
pub(super) fn assert_node_size(value: &Value, most: usize) {
    let rows = value["rows"].as_object().map(|r| r.len());
    let parts = value["parts"].as_array().map(Vec::len);
    assert!(rows.or(parts).is_some_and(|n| (1..=most).contains(&n)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::hub::memory::MemoryHub;
    use serde_json::json;

    fn key(n: u64) -> String {
        format!("{}#{:020}", n % 3, n)
    }

    #[tokio::test]
    async fn rows_come_back_in_order_from_small_documents_and_old_ones_go() -> Result<()> {
        let (hub, _) = MemoryHub::scripted();
        let own: Arc<dyn Hub> = Arc::new(hub.connect("lander"));
        let mut index = Index::new(own.clone(), 4, 64);
        let mut root = None;
        let mut want = BTreeMap::new();
        for round in 0..20 {
            let mut changes = Changes::new();
            for n in 0..15 {
                // Not in the order of the keys, and some again.
                let n = (round * 11 + n * 7) % 200;
                want.insert(key(n), json!(round));
                changes.insert(key(n), Some(json!(round)));
            }
            let gone = key(round * 5);
            want.remove(&gone);
            changes.insert(gone, None);
            let (new, old) = index.update(root.as_ref(), changes).await?;
            index.forget(old).await;
            root = new;
            // As after a restart.
            index = Index::new(own.clone(), 4, 64);
            for start in ["", "0#", "1#", "2#", "3#"] {
                let found = index.under(root.as_ref(), start).await?;
                let of = want.iter().filter(|(key, _)| key.starts_with(start));
                let of: Vec<_> = of.map(|(k, v)| (k.clone(), v.clone())).collect();
                assert_eq!(found, of, "{round} {start}");
            }
        }
        for w in hub.writes() {
            assert_node_size(&w.value, 4);
        }
        // Only the documents under the root are left.
        let mut under = 0;
        let mut open = vec![root.clone().context("no root")?];
        while let Some(at) = open.pop() {
            under += 1;
            if let Node::Parts(parts) = &*index.node(&at).await?.0 {
                open.extend(parts.iter().cloned());
            }
        }
        assert_eq!(own.doc_keys(NODES).await?.len(), under);
        assert_eq!(
            index.get(root.as_ref(), &key(199)).await?,
            want.get(&key(199)).cloned()
        );
        assert_eq!(index.get(root.as_ref(), "1#").await?, None);

        let all = want.keys().map(|key| (key.clone(), None)).collect();
        let (root, old) = index.update(root.as_ref(), all).await?;
        index.forget(old).await;
        assert!(root.is_none() && own.doc_keys(NODES).await?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn a_lost_or_changed_document_is_an_error() -> Result<()> {
        for gone in [true, false] {
            let (hub, _) = MemoryHub::scripted();
            let own: Arc<dyn Hub> = Arc::new(hub.connect("lander"));
            let rows = (0..9).map(|n| (key(n), Some(json!(n)))).collect();
            let (root, _) = Index::new(own.clone(), 4, 64).update(None, rows).await?;
            let name = own.doc_keys(NODES).await?.remove(0);
            let doc = own.doc_get(&name).await?.context("no document")?;
            if gone {
                own.doc_delete(&name, doc.revision).await?;
            } else {
                own.doc_update(&name, json!({"rows":{}}), doc.revision)
                    .await?;
            }
            let mut index = Index::new(own, 4, 64);
            let e = index.under(root.as_ref(), "").await.unwrap_err();
            assert!(e.to_string().starts_with("lost evidence"), "{e}");
            let e = index.check(root.as_ref()).await.unwrap_err();
            assert!(e.to_string().starts_with("lost evidence"), "{e}");
            // The root or one of its three parts is gone, and the rest is found.
            let left = index.left(root.as_ref(), "").await?.len();
            let of_root = root.is_some_and(|root| name.ends_with(&root.id));
            assert_eq!(left, if of_root { 0 } else { 6 });
        }
        Ok(())
    }

    #[tokio::test]
    async fn wide_and_cache_capacity_can_be_configured() -> Result<()> {
        let (hub, _) = MemoryHub::scripted();
        let own: Arc<dyn Hub> = Arc::new(hub.connect("lander"));
        let rows: Changes = (0..10).map(|n| (key(n), Some(json!(n)))).collect();
        let mut index = Index::new(own, 3, 2);
        let (root, _) = index.update(None, rows).await?;
        assert!(index.read.len() <= 2);
        for w in hub.writes() {
            assert_node_size(&w.value, 3);
        }
        // Shrinking the cache evicts older nodes, and 0 disables caching.
        index.configure(2, 1);
        assert_eq!(index.read.len(), 1);
        let found = index.under(root.as_ref(), "").await?;
        assert_eq!(found.len(), 10);
        assert_eq!(index.read.len(), 1);
        index.configure(2, 0);
        assert_eq!(index.read.len(), 0);
        let found = index.under(root.as_ref(), "").await?;
        assert_eq!(found.len(), 10);
        assert_eq!(index.read.len(), 0);
        // The updated fanout applies to subsequent writes.
        let before = hub.writes().len();
        let more: Changes = (10..16).map(|n| (key(n), Some(json!(n)))).collect();
        let (root, _) = index.update(root.as_ref(), more).await?;
        for w in hub.writes().into_iter().skip(before) {
            assert_node_size(&w.value, 2);
        }
        assert_eq!(index.under(root.as_ref(), "").await?.len(), 16);
        Ok(())
    }
}
