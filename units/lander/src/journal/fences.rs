use super::*;

/// A head whose entry an operator dropped (#3384). A request that was sent
/// before the drop can still come: the coordinator's count no more, until the
/// branch has left the head and is pushed to it again after this EVT place.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub(super) struct Fence {
    pub(super) pr: u64,
    pub(super) task: u64,
    pub(super) head: String,
    pub(super) after: u64,
    /// When the hub made the EVT of that place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) made: Option<Time>,
    /// The revision of the dispatch document that the drop was saved over. EVT can stand
    /// still from one drop to the next. 0: saved before this field.
    #[serde(default)]
    pub(super) over: u64,
    /// A landing ended it. The document stays: see [Journal::end_fences].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) ended: bool,
}

impl Fence {
    pub(super) fn end(&self) -> Self {
        Self {
            ended: true,
            ..self.clone()
        }
    }
}

/// The document of a spent REQ place.
#[derive(Deserialize)]
pub(super) struct SpentPlace {
    #[serde(deserialize_with = "request_id")]
    pub(super) request: String,
}

/// One that names no request says nothing of the place, as one that does not read.
pub(super) fn request_id<'de, D: serde::Deserializer<'de>>(from: D) -> Result<String, D::Error> {
    let id = String::deserialize(from)?;
    match hub::is_id(&id) {
        true => Ok(id),
        false => Err(serde::de::Error::custom("it names no request")),
    }
}

/// The documents of a pull request's fences.
pub(super) fn fences_key(repo: &str, pr: u64) -> Result<String> {
    Ok(format!("doc.lander.fence.{}.{pr}.", queue::token(repo)?))
}

pub(super) const BESIDE: NotNow = NotNow("the lander cannot use a document beside its queue");

/// Read a document beside the queue. That it does not read says nothing of an ask, which can
/// even be for another pull request (hgl-ai#5258).
pub(super) fn beside<T: DeserializeOwned>(doc: Doc) -> Result<T> {
    let Doc { name, value, .. } = doc;
    let read = serde_json::from_value(value);
    read.with_context(|| format!("{name} cannot be read"))
        .context(BESIDE)
}

/// Write a document that never changes.
pub(super) async fn write_once(hub: &dyn Hub, key: &str, value: Value) -> Result<()> {
    match hub.doc_create(key, value.clone()).await {
        Ok(_) => Ok(()),
        Err(HubError::Conflict { .. }) => {
            let same = hub.doc_get(key).await?.is_some_and(|d| d.value == value);
            match same {
                true => Ok(()),
                false => Err(anyhow::anyhow!("conflicting document {key}").context(BESIDE)),
            }
        }
        Err(e) => Err(e.into()),
    }
}

impl Journal {
    /// The same for a fence. A later drop of the head can have replaced it.
    pub(super) async fn archive_fence(&self, fence: &Fence) -> Result<()> {
        let hub = self.hub.as_ref();
        let key = fence.key(&self.repo)?;
        let Some(old) = hub.doc_get(&key).await? else {
            hub.doc_create(&key, json!(fence)).await?;
            return Ok(());
        };
        let Ok(known) = Fence::deserialize(&old.value) else {
            let how = "written anew from the queue";
            return self.mend(&old, Some(json!(fence)), how).await;
        };
        if known.at() < fence.at() {
            hub.doc_update(&key, json!(fence), old.revision).await?;
        }
        Ok(())
    }

    /// A landing ends the fences of its pull request. Each stays as a document that says so,
    /// also one that was still in the dispatch document: a former holder's
    /// [Self::archive_fence] can be on its way, without the lease, and would bring back one
    /// that is not there (hgl-ai#5255).
    ///
    /// This holder can be the former one by now, and the next one can have archived a later
    /// drop. So the lease is confirmed between the reads and the writes: a drop that is later
    /// than that has moved the revision.
    pub(super) async fn end_fences(&self, pr: u64) -> Result<()> {
        for fence in self.kept.fences.iter().filter(|f| f.pr == pr) {
            self.archive_fence(fence).await?;
        }
        let mut docs = Vec::new();
        for key in self.hub.doc_keys(&fences_key(&self.repo, pr)?).await? {
            docs.extend(self.hub.doc_get(&key).await?);
        }
        self.confirm().await?;
        for doc in docs {
            match Fence::deserialize(&doc.value) {
                Ok(fence) if fence.ended => {}
                Ok(fence) => {
                    let end = json!(fence.end());
                    self.hub.doc_update(&doc.name, end, doc.revision).await?;
                }
                Err(_) => self.mend(&doc, None, "a landing ended the fence").await?,
            }
        }
        Ok(())
    }
}
