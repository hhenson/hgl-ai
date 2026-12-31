//! The index retains the events. Only the writer removes timeline parts.
use super::*;
use hgl_ai_kit::clock::parse_stamp;

/// How many seconds the rules keep a timeline after its task ends.
fn kept(rules: &Value) -> i64 {
    let s = text(&rules["timeline_kept"]).trim();
    let (n, scale) = match s.as_bytes().last() {
        Some(b's') => (&s[..s.len() - 1], 1),
        Some(b'm') => (&s[..s.len() - 1], 60),
        Some(b'h') => (&s[..s.len() - 1], 3600),
        Some(b'd') => (&s[..s.len() - 1], 86400),
        _ => (s, 1),
    };
    if n.is_empty() {
        0
    } else {
        n.parse::<i64>().unwrap_or(i64::MAX).saturating_mul(scale)
    }
}

pub(super) fn cutoff(rules: &Value, now: hgl_ai_kit::Time) -> i64 {
    now.timestamp().saturating_sub(kept(rules))
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct Retention {
    closed: BTreeMap<String, i64>,
    // Like stored, this describes the last publication, even after a late link.
    expired: BTreeSet<String>,
    // Parts the previous writer still had when this fold took over.
    pending: BTreeSet<String>,
    // Cutoffs in this interval leave every closed timeline on the same
    // side of expiry. A heartbeat then needs only the rules read.
    #[serde(skip)]
    checked: Option<(i64, Option<i64>)>,
}

impl Retention {
    pub(super) fn has_expired(&self) -> bool {
        !self.expired.is_empty()
    }

    pub(super) fn published(&mut self, old: Self) {
        self.expired = old.expired;
        self.pending = old.pending;
        self.checked = None;
    }

    fn expired_root<'a>(&self, key: &'a str) -> Option<&'a str> {
        let rest = key.strip_prefix("doc.state.timeline.")?;
        let root = if rest.matches('.').count() == 2 {
            key.rsplit_once('.').unwrap().0
        } else {
            key
        };
        self.expired.contains(root).then_some(root)
    }

    // The prepared picture deliberately has no value for this key.
    // Publication rechecks the rules and revision before removing it.
    pub(super) fn still_stored(&mut self, key: &str) -> bool {
        let Some(root) = self.expired_root(key) else {
            return false;
        };
        self.pending.insert(root.into());
        self.checked = None;
        true
    }

    pub(super) fn fold(&mut self, key: &str, first: &Value) {
        if let Some(done) = parse_stamp(text(&first["done_at"])) {
            self.closed.insert(key.into(), done.timestamp());
            self.checked = None;
        } else if self.closed.remove(key).is_some() {
            self.checked = None;
        }
    }
}

/// True if restoring a timeline replaced the picture by a full index read.
pub(super) async fn retain(
    hub: &dyn Hub,
    picture: &mut Picture,
    reading: &Reading,
    delivering: Option<u64>,
    cause: Option<&Message>,
) -> Result<bool> {
    // A reader beside the writer has no claim. It can change only its picture.
    let beside = picture.writer == 0;
    let timelines = &picture.timelines;
    if timelines.closed.is_empty() && timelines.expired.is_empty() {
        reading.invalid_rules(false);
        return Ok(false);
    }
    let rules = hub.doc_get("doc.rules.rules").await?.map(|doc| doc.value);
    let invalid = rules
        .as_ref()
        .is_some_and(|r| !schema::accepts("doc.rules.v2", r));
    reading.invalid_rules(invalid);
    // Invalid rules authorize neither deletion nor a longer retention.
    // With no rules document the existing policy keeps every timeline.
    let cutoff = (!invalid).then(|| {
        rules
            .as_ref()
            .map_or(i64::MIN, |r| cutoff(r, hub.clock().now()))
    });
    if let Some(end) = cutoff
        && let Some((since, next)) = timelines.checked
        && end >= since
        && next.is_none_or(|at| end < at)
    {
        return Ok(false);
    }
    let mut replayed = false;
    let mut fenced = false;

    // Reopening or extending retention needs even the middle parts, which
    // a saved picture does not carry. Include the current pending delivery.
    if let Some(key) = timelines
        .expired
        .iter()
        .find(|key| match timelines.closed.get(*key) {
            None => true,
            Some(done) => cutoff.is_some_and(|end| *done > end),
        })
    {
        let why = if timelines.closed.contains_key(key) {
            "retention was extended"
        } else {
            "the task reopened"
        };
        reading.whole(&format!("restoring {key} because {why}"), cause);
        let mut restored = Picture {
            writer: picture.writer,
            epoch: picture.epoch.clone(),
            ..Default::default()
        };
        replay(
            hub,
            &mut restored,
            delivering,
            beside.then_some(u64::MAX),
            delivering.is_none(),
            reading,
        )
        .await?;
        // A previous save must not hide the restored parts on a restart
        // with shorter retention.
        if !beside {
            rebuild::begin_epoch(hub, &reading.fold, &mut restored).await?;
            fenced = true;
        }
        if invalid {
            // The index knows which tasks are closed, but only the old
            // picture knows which of their timelines had already expired.
            let mut previous = std::mem::take(&mut picture.timelines);
            previous
                .expired
                .retain(|key| restored.timelines.closed.contains_key(key));
            previous
                .pending
                .retain(|key| previous.expired.contains(key));
            restored.timelines.published(previous);
        }
        *picture = restored;
        replayed = true;
    }

    let due: Vec<_> = picture
        .timelines
        .closed
        .iter()
        .filter(|(key, done)| {
            cutoff.is_some_and(|end| **done <= end)
                && (!picture.timelines.expired.contains(*key)
                    || picture.timelines.pending.contains(*key))
        })
        .map(|(key, _)| key.clone())
        .collect();
    for key in &due {
        picture.timelines.expired.insert(key.clone());
        if beside {
            picture.resave = true;
            continue;
        }
        picture.timelines.pending.remove(key);
        let mut parts = hub.doc_keys(&format!("{key}.")).await?;
        parts.retain(|name| rebuild::part_of(key, name).is_some());
        parts.push(key.clone());
        for name in parts {
            let Some(old) = hub.doc_get(&name).await? else {
                continue;
            };
            ensure!(
                picture.is_pending_fold(&old.value["folded"])
                    || !newer_fold(hub, &old.value, picture.through).await?,
                "newer fold already published"
            );
            // A crash between parts must not leave a usable saved picture
            // that still counts the deleted parts as stored.
            if !fenced {
                rebuild::begin_epoch(hub, &reading.fold, picture).await?;
                fenced = true;
            }
            check_writer(hub, picture.writer).await?;
            hub.doc_delete(&name, old.revision).await?;
        }
    }
    let timelines = &mut picture.timelines;
    timelines.checked = cutoff.map(|end| {
        let next = timelines
            .closed
            .values()
            .filter(|&&at| at > end)
            .min()
            .copied();
        (end, next)
    });
    if !timelines.expired.is_empty() {
        picture
            .dirty
            .retain(|key| timelines.expired_root(key).is_none());
        picture
            .stored
            .retain(|key, _| timelines.expired_root(key).is_none());
        picture
            .docs
            .retain(|key, _| timelines.expired_root(key).is_none());
    }
    picture.resave |= fenced;
    Ok(replayed)
}
