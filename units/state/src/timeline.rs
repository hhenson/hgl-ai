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
    // Cutoffs in this interval leave every closed timeline on the same
    // side of expiry. A heartbeat then needs only the rules read.
    #[serde(skip)]
    checked: Option<(i64, Option<i64>)>,
}

impl Retention {
    pub(super) fn published(&mut self, old: Self) {
        self.expired = old.expired;
        self.checked = None;
    }

    fn excludes(&self, key: &str) -> bool {
        let Some(rest) = key.strip_prefix("doc.state.timeline.") else {
            return false;
        };
        let root = if rest.matches('.').count() == 2 {
            key.rsplit_once('.').unwrap().0
        } else {
            key
        };
        self.expired.contains(root)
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

pub(super) async fn retain(
    hub: &dyn Hub,
    picture: &mut Picture,
    reading: &Reading,
    delivering: Option<u64>,
) -> Result<()> {
    let timelines = &picture.timelines;
    if timelines.closed.is_empty() && timelines.expired.is_empty() {
        return Ok(());
    }
    let rules = command::rules(hub, "doc.rules.rules").await?;
    let now = hub.clock().now();
    let cutoff = rules.as_ref().map_or(i64::MIN, |r| cutoff(r, now));
    if let Some((since, next)) = timelines.checked
        && cutoff >= since
        && next.is_none_or(|at| cutoff < at)
    {
        return Ok(());
    }
    let past = |done: &i64| *done <= cutoff;
    let mut fenced = false;

    // Reopening or extending retention needs even the middle parts, which
    // a saved picture does not carry. Include the current pending delivery.
    if timelines
        .expired
        .iter()
        .any(|key| !timelines.closed.get(key).is_some_and(past))
    {
        let mut restored = Picture {
            writer: picture.writer,
            epoch: picture.epoch.clone(),
            ..Default::default()
        };
        replay(
            hub,
            &mut restored,
            delivering,
            None,
            delivering.is_none(),
            reading,
        )
        .await?;
        // A previous save must not hide the restored parts on a restart
        // with shorter retention.
        rebuild::begin_epoch(hub, &reading.fold, &mut restored).await?;
        fenced = true;
        *picture = restored;
    }

    let due: Vec<_> = picture
        .timelines
        .closed
        .iter()
        .filter(|(key, done)| past(done) && !picture.timelines.expired.contains(*key))
        .map(|(key, _)| key.clone())
        .collect();
    for key in &due {
        picture.timelines.expired.insert(key.clone());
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
    let next = timelines
        .closed
        .values()
        .filter(|&&at| at > cutoff)
        .min()
        .copied();
    timelines.checked = Some((cutoff, next));
    if !timelines.expired.is_empty() {
        picture.dirty.retain(|key| !timelines.excludes(key));
        picture.stored.retain(|key, _| !timelines.excludes(key));
        picture.docs.retain(|key, _| !timelines.excludes(key));
    }
    picture.resave |= fenced;
    Ok(())
}
