//! The picture as it was after some event, so that a restart folds only what
//! came later. It is a copy: where it does not fit the index or this fold,
//! the whole index is read again.
//!
//! `doc.state.picture.head` names the parts of one picture in order. A part
//! is named by its digest, so one that did not change is not written again,
//! and the head always names whole parts of one save.
use super::*;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

const HEAD: &str = "doc.state.picture.head";
const PARTS: &str = "doc.state.picture.";
// As a string in JSON a part can take twice its size, below the hub's limit.
const PART_BYTES: usize = 500 * 1024;
/// The issues whose tasks are saved together. Work is mostly on issues with
/// near numbers, so the parts of old ones stay as they are.
const GROUP: u64 = 50;
/// The sources and schemas that decide what a fold gives (build.rs). A build
/// that folds differently must fold the stored events again.
pub(super) const FOLD: &str = env!("HGL_STATE_FOLD");

/// The events between two saves, and so about the most that a start reads.
pub(super) struct Every(pub u64);
impl Default for Every {
    fn default() -> Self {
        Self(1_000)
    }
}

#[derive(Serialize, Deserialize)]
struct Head {
    fold: String,
    through: u64,
    entries: u64,
    sections: Vec<Section>,
}
#[derive(Serialize, Deserialize)]
struct Section {
    name: String,
    parts: Vec<String>,
}

/// The saved picture with the entries after it, up to `before`, or why the
/// whole index must be read.
pub(super) async fn resume(
    hub: &dyn Hub,
    delivering: Option<u64>,
    before: Option<u64>,
    reading: &Reading,
) -> Result<Result<Picture, String>> {
    let no = |why: &str| Ok(Err(why.to_owned()));
    let Some(doc) = hub.doc_get(HEAD).await? else {
        return no("no picture is saved");
    };
    let Ok(head) = serde_json::from_value::<Head>(doc.value) else {
        return no("the saved picture was set aside");
    };
    let is_covered = |seq: Option<u64>| seq.is_some_and(|seq| seq <= head.through);
    if head.fold != FOLD {
        return no("the saved picture is of a build that folds otherwise");
    }
    if is_covered(delivering) || is_covered(before) {
        return no("the event comes before the end of the saved picture");
    }
    let mut later = places(hub).await?;
    let covered = later.partition_point(|&seq| seq <= head.through);
    // Another writer can have added an earlier entry since.
    if covered as u64 != head.entries {
        return no("the index has another event before the end of the saved picture");
    }
    later.retain(|&seq| before.is_none_or(|limit| seq < limit));
    // After a late event some written parts can be obsolete, which only the
    // whole read finds.
    if delivering.is_some() && later.last().copied() != delivering {
        return no("the event comes before others that are folded");
    }
    let Some(mut picture) = load(hub, &head, reading).await? else {
        return no("the saved picture cannot be read");
    };
    let tail = &later[covered..];
    let total = tail.len();
    reading.began(format!(
        " from the picture saved at place {} and {total} later events",
        head.through
    ));
    let mut entries = read_entries(hub, tail, "later events read", reading).await?;
    let pending_tail =
        if delivering.is_none() && before.is_none() && entries.last().is_some_and(Entry::can_defer)
        {
            entries.pop().map(|entry| entry.msg.place.seq)
        } else {
            None
        };
    if let Some(at) = late::rewind(&picture, &entries, delivering) {
        let count = picture.entries + entries.len() as u64;
        let from = picture.points[at].place;
        let start = later.partition_point(|&seq| seq < from);
        let mut suffix =
            read_entries(hub, &later[start..covered], "later events read", reading).await?;
        suffix.append(&mut entries);
        if let Some(mut relinked) =
            late::refold(hub, picture, at, &suffix, delivering, count, reading).await?
            && !relinked.table.moved
        {
            relinked.pending_tail = pending_tail;
            return Ok(Ok(relinked));
        }
        reading.began(String::new());
        return no("a late link could not be folded from its saved point");
    }
    let mut why = picture
        .fold_later(hub, &entries, delivering, reading)
        .await?;
    // The task that had the event before can have documents that only the
    // whole read finds.
    if why.is_none() && picture.table.moved {
        why = Some("a later link moves an event from one task to another".into());
    }
    picture.pending_tail = pending_tail;
    Ok(match why {
        Some(why) => {
            reading.began(String::new());
            Err(why)
        }
        None => Ok(picture),
    })
}

async fn load(hub: &dyn Hub, head: &Head, reading: &Reading) -> Result<Option<Picture>> {
    let total: usize = head.sections.iter().map(|s| s.parts.len()).sum();
    let mut n = 0;
    let mut texts = Vec::new();
    for section in &head.sections {
        let mut text = String::new();
        for part in &section.parts {
            reading
                .step("parts of the saved picture read", n, total)
                .await;
            n += 1;
            let Some(doc) = hub.doc_get(&format!("{PARTS}{part}")).await? else {
                return Ok(None);
            };
            let piece = super::text(&doc.value["text"]);
            if digest(piece) != *part {
                return Ok(None);
            }
            text.push_str(piece);
        }
        texts.push((section.name.as_str(), text));
    }
    // One that cannot be read is no error: the index has it all.
    Ok(join(&texts)
        .ok()
        .filter(|p| p.through == head.through && p.entries == head.entries))
}

/// Write `picture`, whose documents and index entries are all written.
pub(super) async fn save(hub: &dyn Hub, picture: &Picture, reading: &Reading) -> Result<()> {
    // Read before the check of the writer. A writer that takes over later and
    // discards the head makes the write below fail.
    let old = hub.doc_get(HEAD).await?;
    check_writer(hub, picture.writer).await?;
    let mut there: BTreeSet<String> = hub.doc_keys(PARTS).await?.into_iter().collect();
    there.remove(HEAD);
    let mut used = BTreeSet::new();
    let mut sections = Vec::new();
    let texts = split(picture)?;
    let total: usize = texts.iter().map(|(_, text)| pieces(text).len()).sum();
    let mut n = 0;
    for (name, text) in texts {
        let mut parts = Vec::new();
        for piece in pieces(&text) {
            reading.step("parts of the picture saved", n, total).await;
            n += 1;
            let part = digest(piece);
            let key = format!("{PARTS}{part}");
            if !there.contains(&key) && !used.contains(&key) {
                match hub.doc_create(&key, json!({"text":piece})).await {
                    Ok(_) | Err(HubError::Conflict { .. }) => {}
                    Err(e) => return Err(e.into()),
                }
            }
            used.insert(key);
            parts.push(part);
        }
        sections.push(Section { name, parts });
    }
    let head = serde_json::to_value(Head {
        fold: FOLD.into(),
        through: picture.through,
        entries: picture.entries,
        sections,
    })?;
    match old {
        Some(old) => hub.doc_update(HEAD, head, old.revision).await?,
        None => hub.doc_create(HEAD, head).await?,
    };
    // With no head before, a writer that took over had none to discard.
    if !owns(hub, picture.writer).await? {
        return discard(hub).await;
    }
    for key in there.difference(&used) {
        if let Some(doc) = hub.doc_get(key).await? {
            hub.doc_delete(key, doc.revision).await?;
        }
    }
    Ok(())
}

/// No start uses the saved picture after this. The next save removes its parts.
pub(super) async fn discard(hub: &dyn Hub) -> Result<()> {
    while let Some(doc) = hub.doc_get(HEAD).await? {
        // Written also over one discarded before: a save under way must fail.
        match hub
            .doc_update(HEAD, json!({"discarded":true}), doc.revision)
            .await
        {
            Err(HubError::Conflict { .. }) => {}
            written => return Ok(written.map(drop)?),
        }
    }
    Ok(())
}

fn digest(text: &str) -> String {
    format!("{:x}", Sha256::digest(text))
}

fn pieces(mut text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    while text.len() > PART_BYTES {
        let mut end = PART_BYTES;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let (piece, rest) = text.split_at(end);
        out.push(piece);
        text = rest;
    }
    out.push(text);
    out
}

fn split(picture: &Picture) -> Result<Vec<(String, String)>> {
    let mut out = split_picture(picture)?;
    // Unchanged documents stay in the hub. For a rewind, retain the values
    // on both sides of each point for keys that changed across any point.
    let mut changed = BTreeSet::new();
    for point in &picture.points {
        let old = &point.picture.docs;
        changed.extend(
            old.keys()
                .chain(picture.docs.keys())
                .filter(|&key| old.get(key) != picture.docs.get(key)),
        );
    }
    let docs = |p: &Picture| {
        let rows: Vec<_> = changed
            .iter()
            .filter_map(|&key| p.docs.get(key).map(|doc| (key, doc.as_ref())))
            .collect();
        serde_json::to_string(&rows)
    };
    if !picture.points.is_empty() {
        out.push(("docs".into(), docs(picture)?));
    }
    for (n, point) in picture.points.iter().enumerate() {
        let prefix = format!("point/{n}");
        out.push((
            format!("{prefix}/link"),
            serde_json::to_string(&(&point.link, point.place))?,
        ));
        out.push((format!("{prefix}/docs"), docs(&point.picture)?));
        for (name, text) in split_picture(&point.picture)? {
            out.push((format!("{prefix}/{name}"), text));
        }
    }
    Ok(out)
}

fn split_picture(picture: &Picture) -> Result<Vec<(String, String)>> {
    let mut ids: Vec<_> = picture.ids.iter().map(|(id, seq)| (seq, id)).collect();
    // By place, so that a later event changes only the last part.
    ids.sort_unstable();
    let mut out = vec![
        ("rest".to_owned(), serde_json::to_string(picture)?),
        ("ids".to_owned(), serde_json::to_string(&ids)?),
        ("days".to_owned(), serde_json::to_string(&picture.days)?),
    ];
    groups("work", &picture.work, &mut out)?;
    groups("threads", &picture.threads, &mut out)?;
    Ok(out)
}
fn groups<T: Serialize>(
    kind: &str,
    of: &BTreeMap<Task, Arc<T>>,
    out: &mut Vec<(String, String)>,
) -> Result<()> {
    let mut groups: BTreeMap<_, Vec<_>> = BTreeMap::new();
    for (task, v) in of {
        let group = (&task.repo, task.issue / GROUP);
        groups.entry(group).or_default().push((task, v.as_ref()));
    }
    for ((repo, n), rows) in groups {
        out.push((format!("{kind}/{repo}/{n}"), serde_json::to_string(&rows)?));
    }
    Ok(())
}

fn join(sections: &[(&str, String)]) -> Result<Picture> {
    let mut base = Vec::new();
    let mut points: BTreeMap<usize, Vec<_>> = BTreeMap::new();
    for (name, text) in sections {
        if let Some(point) = name.strip_prefix("point/") {
            let (n, section) = point.split_once('/').context("invalid point section")?;
            points.entry(n.parse()?).or_default().push((section, text));
        } else {
            base.push((*name, text));
        }
    }
    let mut picture = join_picture(&base)?;
    for parts in points.into_values() {
        let text = parts.iter().find(|(name, _)| *name == "link");
        let (link, place) = serde_json::from_str(text.context("no point link")?.1)?;
        let point = late::Point {
            link,
            place,
            picture: join_picture(&parts)?,
        };
        picture.points.push(point);
    }
    Ok(picture)
}

fn join_picture(sections: &[(&str, &String)]) -> Result<Picture> {
    let rest = sections.iter().find(|(name, _)| *name == "rest");
    let mut picture: Picture = serde_json::from_str(&rest.context("no picture")?.1)?;
    for (name, text) in sections {
        match name.split('/').next().unwrap_or_default() {
            "rest" | "link" => {}
            "docs" => {
                let rows: Vec<(String, Value)> = serde_json::from_str(text)?;
                picture.docs = rows.into_iter().map(|(k, v)| (k, Arc::new(v))).collect();
            }
            "ids" => {
                let ids: Vec<(u64, String)> = serde_json::from_str(text)?;
                picture.ids = ids.into_iter().map(|(seq, id)| (id, seq)).collect();
            }
            "days" => picture.days = serde_json::from_str(text)?,
            "work" => {
                let rows: Vec<(Task, tasks::Work)> = serde_json::from_str(text)?;
                let rows = rows.into_iter().map(|(t, v)| (t, Arc::new(v)));
                picture.work.extend(rows);
            }
            "threads" => {
                let rows: Vec<(Task, thread::Thread)> = serde_json::from_str(text)?;
                let rows = rows.into_iter().map(|(t, v)| (t, Arc::new(v)));
                picture.threads.extend(rows);
            }
            other => anyhow::bail!("unknown section {other}"),
        }
    }
    picture.saved = picture.entries;
    picture.saved_through = picture.through;
    Ok(picture)
}

/// A map whose key is no string, as a list of pairs.
pub(super) mod pairs {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::collections::BTreeMap;

    pub fn serialize<K: Serialize, V: Serialize, S: Serializer>(
        map: &BTreeMap<K, V>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        s.collect_seq(map)
    }
    pub fn deserialize<'de, K, V, D>(d: D) -> Result<BTreeMap<K, V>, D::Error>
    where
        K: Deserialize<'de> + Ord,
        V: Deserialize<'de>,
        D: Deserializer<'de>,
    {
        Ok(Vec::<(K, V)>::deserialize(d)?.into_iter().collect())
    }
}

/// [`pairs`] of maps that are such maps themselves.
pub(super) mod nested {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::collections::BTreeMap;

    type Maps<A, K, V> = BTreeMap<A, BTreeMap<K, V>>;

    pub fn serialize<A: Serialize, K: Serialize, V: Serialize, S: Serializer>(
        maps: &Maps<A, K, V>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        s.collect_seq(maps.iter().map(|(a, m)| (a, m.iter().collect::<Vec<_>>())))
    }
    pub fn deserialize<'de, A, K, V, D>(d: D) -> Result<Maps<A, K, V>, D::Error>
    where
        A: Deserialize<'de> + Ord,
        K: Deserialize<'de> + Ord,
        V: Deserialize<'de>,
        D: Deserializer<'de>,
    {
        let maps = Vec::<(A, Vec<(K, V)>)>::deserialize(d)?;
        Ok(maps
            .into_iter()
            .map(|(a, m)| (a, m.into_iter().collect()))
            .collect())
    }
}

/// A value that may be missing, as a list. A null is a value here, which
/// serde reads back as none.
pub(super) mod one {
    use serde::{Deserialize, Deserializer, Serializer};
    use serde_json::Value;

    pub fn serialize<S: Serializer>(v: &Option<Value>, s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(v)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
        Ok(Vec::<Value>::deserialize(d)?.pop())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_text_is_cut_between_characters_and_joins_again() {
        // The first cut would fall inside a character.
        let text = format!("x{}", "\u{e9}".repeat(PART_BYTES));
        let parts = pieces(&text);
        assert_eq!(parts.len(), 3);
        assert!(parts.iter().all(|p| p.len() <= PART_BYTES));
        assert!(parts.concat() == text);
        assert_eq!(pieces(""), [""]);
    }

    #[test]
    fn a_null_value_is_not_read_back_as_none() {
        #[derive(Serialize, Deserialize)]
        struct Held {
            #[serde(with = "one")]
            v: Option<Value>,
        }
        for v in [None, Some(Value::Null), Some(json!("a"))] {
            let text = serde_json::to_string(&Held { v: v.clone() }).unwrap();
            assert_eq!(serde_json::from_str::<Held>(&text).unwrap().v, v);
        }
    }
}
