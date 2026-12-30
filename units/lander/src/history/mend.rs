//! A head that cannot be read, or that rests on a page or a part of the index that cannot,
//! is made anew from the pages and EVT (hgl-ai#4478). A place that neither shows is missing: nothing is taken for
//! read that cannot be shown.
use super::*;
use crate::unread;
use hgl_ai_kit::Doc;
use serde::de::DeserializeOwned;

/// The most pages that one document of [LEFT] names.
const NAMED: usize = 4096;
/// After [ENDED]: the pages that a rebuilt copy does not rest on.
const LEFT: &str = "pages-";

/// What the kept heads of earlier copies say.
struct Earlier {
    /// The pages that they name, also by their index.
    named: BTreeSet<String>,
    /// Each of them could be read whole.
    sure: bool,
    /// The last copy that ended with its EVT.
    before: Option<Before>,
    /// When each EVT was made that an earlier repair showed to be that of the copy. One that
    /// was interrupted has named the pages that showed it.
    same: Vec<Time>,
}

struct Page {
    id: String,
    facts: Vec<Message>,
    /// Each of its rows is among `facts`.
    whole: bool,
    /// It says itself that it is of the EVT that the hub has now.
    of_now: bool,
}

/// EVT as the hub has it now.
struct Evt {
    tail: u64,
    /// Each fact, and each event at a place that a page shows.
    events: BTreeMap<u64, Message>,
    gaps: Vec<(u64, u64)>,
    /// Places of events that the kit cannot read.
    unread: Vec<(u64, u64)>,
}

impl Evt {
    /// Whether nothing in EVT speaks against this row of a page.
    fn allows(&self, m: &Message) -> bool {
        let seq = m.place.seq;
        match self.events.get(&seq) {
            Some(there) => there == m,
            None => self.gaps.iter().any(|(a, b)| (*a..=*b).contains(&seq)),
        }
    }

    fn has(&self, m: &Message) -> bool {
        self.events.get(&m.place.seq) == Some(m)
    }
}

fn part<T: DeserializeOwned>(value: &Value, key: &str) -> Option<T> {
    serde_json::from_value(value.get(key)?.clone()).ok()
}

async fn earlier(hub: &Arc<dyn Hub>, figures: &Figures) -> Result<Earlier> {
    let mut index = Index::new(
        hub.clone(),
        figures.evidence_index_rows,
        figures.evidence_index_cache,
    );
    let mut found = Earlier {
        named: BTreeSet::new(),
        sure: true,
        before: None,
        same: Vec::new(),
    };
    for name in hub.doc_keys(ENDED).await? {
        let Some(Doc { value, .. }) = hub.doc_get(&name).await? else {
            continue;
        };
        found.same.extend(part::<Time>(&value, "same"));
        let made = part(&value, "made");
        if made.is_some() || !name[ENDED.len()..].starts_with(LEFT) {
            let before = Before {
                made: made.unwrap_or(Time::UNIX_EPOCH),
                through: part(&value, "through").unwrap_or(0),
            };
            if found
                .before
                .is_none_or(|old| (before.made, before.through) > (old.made, old.through))
            {
                found.before = Some(before);
            }
        }
        match part::<Vec<String>>(&value, "pages") {
            Some(pages) => found.named.extend(pages),
            None => found.sure = false,
        }
        if value.get("root").is_none_or(Value::is_null) {
            // Facts in an index without its root: nothing says which pages it named.
            let indexed = value.get("indexed");
            found.sure &= indexed.is_none_or(|n| n.as_u64() == Some(0));
            continue;
        }
        let Some(root) = part::<Ref>(&value, "root") else {
            found.sure = false;
            continue;
        };
        match index.under(Some(&root), FACT).await {
            Ok(rows) => {
                for (_, page) in rows {
                    match page.as_str() {
                        Some(page) => _ = found.named.insert(page.into()),
                        None => found.sure = false,
                    }
                }
            }
            Err(e) if unread::is_unreadable(&e) => found.sure = false,
            Err(e) => return Err(e),
        }
    }
    Ok(found)
}

/// Each page that says it is of the EVT made at `now`, and each that does not say its EVT and
/// that no earlier copy names, with the rows that can be read. One that says it is of
/// another EVT is left out: a reader that lost wrote it.
async fn pages(hub: &dyn Hub, not: &BTreeSet<String>, now: Time) -> Result<Vec<Page>> {
    let mut found = Vec::new();
    for name in hub.doc_keys(PAGES).await? {
        let id = &name[PAGES.len()..];
        let Some(Doc { value, .. }) = hub.doc_get(&name).await? else {
            continue;
        };
        let made = part::<Time>(&value, "made");
        // What a page says of itself goes before `not`: a repair that lost can have named a
        // page there that the head of the one that won rests on (hgl-ai#5259).
        if made.map_or(not.contains(id), |made| made != now) {
            continue;
        }
        let rows = value["facts"].as_array();
        let facts: Vec<_> = rows
            .into_iter()
            .flatten()
            .filter_map(|row| fact(row).ok())
            .collect();
        found.push(Page {
            id: id.into(),
            whole: rows.is_some_and(|rows| rows.len() == facts.len()),
            facts,
            of_now: made.is_some(),
        });
    }
    Ok(found)
}

/// The pages that this head names, by itself or in what is left of its index.
async fn named_by(hub: &Arc<dyn Hub>, head: &Value, figures: &Figures) -> Result<BTreeSet<String>> {
    let root = part::<Ref>(head, "root");
    let mut index = Index::new(
        hub.clone(),
        figures.evidence_index_rows,
        figures.evidence_index_cache,
    );
    let rows = index.left(root.as_ref(), FACT).await?;
    let listed = head["pages"].as_array().into_iter().flatten();
    let all = listed.chain(rows.iter().map(|(_, page)| page));
    Ok(all.filter_map(Value::as_str).map(str::to_owned).collect())
}

/// Read EVT from its first kept place to its tail. `shown`: the places of the pages.
async fn read(hub: &dyn Hub, shown: &BTreeSet<u64>) -> Result<Evt> {
    let tail = hub.events_tail().await?;
    let mut evt = Evt {
        tail: tail.seq,
        events: BTreeMap::new(),
        gaps: Vec::new(),
        unread: Vec::new(),
    };
    let all = ["evt.>".to_owned()];
    let mut at = Place::new(hub::EVENTS, 0);
    loop {
        let step = hub.event_next(&all, &at, &tail).await?;
        let Some(place) = step.place().cloned() else {
            return Ok(evt);
        };
        match step {
            EventStep::Event(m) if is_fact(&m) || shown.contains(&place.seq) => {
                evt.events.insert(place.seq, *m);
            }
            EventStep::Gap { first, last } => evt.gaps.push((first.seq, last.seq)),
            EventStep::Unread(_) => evt.unread.push((place.seq, place.seq)),
            _ => {}
        }
        at = place;
    }
}

/// These ranges without the places in `shown`.
fn holes(ranges: &[(u64, u64)], shown: &BTreeMap<u64, Message>) -> Vec<(u64, u64)> {
    let mut left = Vec::new();
    for &(a, b) in ranges {
        let mut next = a;
        for (&seq, _) in shown.range(a..=b) {
            if next < seq {
                left.push((next, seq - 1));
            }
            next = seq + 1;
        }
        if next <= b {
            left.push((next, b));
        }
    }
    left
}

/// The ranges in order, each place in one of them.
fn joined(mut ranges: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    ranges.sort_unstable();
    let mut all: Vec<(u64, u64)> = Vec::new();
    for (a, b) in ranges {
        match all.last_mut() {
            Some(last) if a <= last.1 + 1 => last.1 = last.1.max(b),
            _ => all.push((a, b)),
        }
    }
    all
}

/// At most `most` of these [joined] ranges: the oldest that begin after `from` are made one.
/// The earlier ones are too only where they alone are as many.
fn fewer(mut all: Vec<(u64, u64)>, most: usize, from: u64) -> Vec<(u64, u64)> {
    if all.len() > most {
        let early = all.partition_point(|(a, _)| *a <= from);
        let start = if early < most { early } else { 0 };
        let end = start + all.len() - most;
        let one = (all[start].0, all[end].1);
        all.splice(start..=end, [one]);
    }
    all
}

/// Whether the place is in one of these [joined] ranges.
fn within(all: &[(u64, u64)], seq: u64) -> bool {
    let next = all.partition_point(|(_, b)| *b < seq);
    all.get(next).is_some_and(|(a, _)| *a <= seq)
}

/// Record each new page as soon as it is saved. A retry can then reuse the
/// successful prefix even if a later create failed.
pub(super) async fn write_pages(
    hub: &dyn Hub,
    made: Time,
    facts: Vec<&Message>,
    page_bytes: usize,
    written: &mut Vec<(String, BTreeSet<u64>)>,
) -> Result<()> {
    let base = serde_json::to_vec(&page_of(made, &[]))?.len();
    let mut parts: Vec<Vec<Value>> = Vec::new();
    let mut size = 0;
    for m in facts {
        let row = row(m);
        let len = serde_json::to_vec(&row)?.len();
        match parts.last_mut() {
            Some(part) if size + 1 + len <= page_bytes => {
                part.push(row);
                size += 1 + len;
            }
            _ => {
                parts.push(vec![row]);
                size = base + len;
            }
        }
    }
    for rows in parts {
        let id = hub::new_id();
        let name = format!("{PAGES}{id}");
        let places = rows.iter().map(place).collect::<Result<_>>()?;
        hub.doc_create(&name, page_of(made, &rows)).await?;
        written.push((id, places));
    }
    Ok(())
}

/// Keep the names of pages that the new copy does not rest on and that do not say their EVT,
/// so that none of them counts later. One that says it is of this EVT can be of another
/// instance, whose head is the one that counts. `ended`: the copy that they are of, where
/// its EVT is not shown to be this one, which was made at `now`.
async fn leave(hub: &dyn Hub, pages: &[Page], ended: Option<Before>, now: Time) -> Result<()> {
    let of = pages.iter().filter(|page| !page.of_now);
    let ids: Vec<_> = of.map(|page| page.id.as_str()).collect();
    if ids.is_empty() && ended.is_none() {
        return Ok(());
    }
    let mut parts: Vec<_> = ids.chunks(NAMED).collect();
    if parts.is_empty() {
        parts.push(&[]);
    }
    for ids in parts {
        // Each says it all: a repair can stop after any of them.
        let mut value = json!({"pages": ids});
        if let Some(ended) = ended {
            value["made"] = json!(ended.made);
            value["through"] = json!(ended.through);
        } else {
            value["same"] = json!(now);
        }
        let digest = format!("{:x}", Sha256::digest(value.to_string()));
        let name = format!("{ENDED}{LEFT}{}", &digest[..16]);
        match hub.doc_create(&name, value).await {
            // Its name is of its content: an interrupted repair wrote it.
            Ok(_) | Err(HubError::Conflict { .. }) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// Name these pages, each with the places that count in it, in the head: the last
/// `figures.evidence_head_pages` by itself and all earlier ones in a new index. So it stays
/// small with any number.
async fn name_pages(
    hub: &Arc<dyn Hub>,
    head: &mut Head,
    pages: &[(String, BTreeSet<u64>)],
    found: &BTreeMap<u64, Message>,
    figures: &Figures,
) -> Result<()> {
    let keep = figures.evidence_head_pages.max(1);
    let (away, listed) = pages.split_at(pages.len().saturating_sub(keep));
    // A place in two pages counts once, in the later one, as in [History::load].
    let mut of = BTreeMap::new();
    for (id, places) in away {
        of.extend(places.iter().map(|seq| (*seq, id.as_str())));
    }
    for seq in listed.iter().flat_map(|(_, places)| places) {
        of.remove(seq);
    }
    let facts: Vec<_> = of.iter().map(|(seq, id)| (*id, &found[seq])).collect();
    let mut changes = fact_rows(facts.iter().copied());
    for (name, pull) in pulls(facts.iter().map(|(_, m)| *m)) {
        pull_rows(&mut changes, &name, &pull);
    }
    let mut index = Index::new(
        hub.clone(),
        figures.evidence_index_rows,
        figures.evidence_index_cache,
    );
    let (root, _) = index.update(None, changes).await?;
    head.root = root;
    head.indexed = of.len() as u64;
    head.pages = listed.iter().map(|(id, _)| id.clone()).collect();
    Ok(())
}

/// Write a new head for the one that [History::load] refused for this reason. Returns
/// what the health check says of it. A [HubError::Conflict]: another instance was first.
pub(super) async fn mend(
    hub: &Arc<dyn Hub>,
    why: &anyhow::Error,
    figures: &Figures,
) -> Result<String> {
    let saved = hub.doc_get(HEAD).await?;
    let kept = match &saved {
        Some(doc) => format!(
            "the old head is in {}",
            unread::keep(hub.as_ref(), doc).await?
        ),
        None => "the old head is gone".into(),
    };
    let raw = saved.as_ref().map_or(Value::Null, |doc| doc.value.clone());
    let now = evt_made(hub.as_ref()).await?;
    let made = part::<Time>(&raw, "made");
    let Earlier {
        named,
        sure,
        before: ended,
        same: shown_before,
    } = earlier(hub, figures).await?;
    // Only then is a page known to be of this EVT.
    let sure = sure && made == Some(now);
    let own = part::<Before>(&raw, "before");
    let before = own.or(ended);

    let mut pages = pages(hub.as_ref(), &named, now).await?;
    if before.is_some() {
        // A page that does not say its EVT can be of one that is gone, written by a reader
        // that lost. Only the head of this EVT shows that it is not: the times in its
        // envelopes are of the clocks of their senders.
        let shown = match made == Some(now) {
            true => named_by(hub, &raw, figures).await?,
            false => BTreeSet::new(),
        };
        for page in pages.iter_mut().filter(|page| !page.of_now) {
            if !shown.contains(&page.id) {
                page.facts.clear();
            }
            // Its facts go into new pages, which say it at the next repair.
            page.whole = false;
        }
    }
    let rows = || pages.iter().flat_map(|page| &page.facts);
    let shown = rows().map(|m| m.place.seq).collect();
    let evt = read(hub.as_ref(), &shown).await?;
    same_evt(hub.as_ref(), now).await?;

    // Without its time EVT is the same one only if the pages show it.
    let same = shown_before.contains(&now)
        || (rows().any(|m| evt.has(m)) && rows().all(|m| evt.allows(m)));
    let follows = made.map_or(!same, |made| made != now);

    let facts = evt.events.iter().filter(|(_, m)| is_fact(m));
    let mut found: BTreeMap<u64, Message> = facts.map(|(seq, m)| (*seq, m.clone())).collect();
    let mut lost = evt.unread.clone();
    if sure {
        for m in rows().filter(|m| evt.allows(m)) {
            let seq = m.place.seq;
            if found.get(&seq).is_some_and(|other| other != m) {
                // EVT no longer says which of the two it was.
                lost.push((seq, seq));
            } else {
                found.insert(seq, m.clone());
            }
        }
    }
    lost.extend(holes(&evt.gaps, &found));
    let old_missing = part::<Vec<(u64, u64)>>(&raw, "missing");
    if !follows {
        let old = old_missing.iter().flatten();
        let old = old.map(|&(a, b)| (a.max(1), b.min(evt.tail)));
        lost.extend(old.filter(|(a, b)| a <= b));
    }

    // It is never read anew: a new time would be a false proof.
    let told = own.is_some() == raw.get("before").is_some();
    let seats = part::<Seats>(&raw, "seats").filter(|_| told && own == before);
    let through = part(&raw, "through").unwrap_or(0);
    // Ranges that are not in order do not show all that the old head missed.
    let old_missing = old_missing.filter(|ranges| in_order(ranges, through));
    let old = Head {
        through,
        seats: seats.filter(|_| old_missing.is_some()),
        missing: old_missing.unwrap_or_default(),
        before: own,
        ..Head::new(made.unwrap_or(Time::UNIX_EPOCH))
    };
    let mut head = if follows {
        old.follow(now)
    } else {
        Head {
            seats: seats.map(|s| Seats { read: false, ..s }),
            before,
            ..Head::new(now)
        }
    };
    head.through = evt.tail;
    head.rebuilt = Some(hub.clock().now());
    let lost = joined(lost);
    found.retain(|seq, _| !within(&lost, *seq));
    // The places that the old head had read are missing only because they held no fact, if
    // each fact that it counted is here.
    let all = found.range(..=old.through).count() as u64;
    let all = sure && part(&raw, "facts") == Some(all) && old.seats().is_some();
    let after = head.seats.map_or(0, |seats| seats.after);
    let read = all && old.through >= after;
    // Of the later places the bridge's documents tell, also where a fact is given up.
    let early = found.range(..=after).count();
    let most = figures.evidence_missing_ranges.max(1);
    head.missing = fewer(lost, most, if read { after } else { 0 });
    found.retain(|seq, _| !within(&head.missing, *seq));
    head.facts = found.len() as u64;
    let whole = early == found.range(..=after).count();
    if head.seats().is_none()
        && let Some(seats) = &mut head.seats
    {
        seats.read = read && whole;
    }

    if !sure {
        leave(hub.as_ref(), &pages, head.before.filter(|_| follows), now).await?;
    }
    let mut covered = BTreeSet::new();
    let mut whole: Vec<_> = pages
        .iter()
        .filter(|page| {
            sure && page.whole
                && page
                    .facts
                    .iter()
                    .all(|m| found.get(&m.place.seq) == Some(m))
        })
        .filter_map(|page| {
            let places: BTreeSet<_> = page.facts.iter().map(|m| m.place.seq).collect();
            let first = *places.first()?;
            (places.len() == page.facts.len()).then_some((first, &page.id, places))
        })
        .collect();
    whole.sort_unstable();
    let mut all = Vec::new();
    for (_, id, places) in whole {
        covered.extend(places.iter().copied());
        all.push((id.clone(), places));
    }
    let named = all.len();
    let rest = found.iter().filter(|(seq, _)| !covered.contains(seq));
    let rest = rest.map(|(_, m)| m).collect();
    write_pages(hub.as_ref(), now, rest, figures.page_bytes, &mut all).await?;
    name_pages(hub, &mut head, &all, &found, figures).await?;

    let revision = saved.map(|doc| doc.revision);
    write(hub.as_ref(), HEAD, json!(head), revision).await?;
    Ok(format!(
        "{why:#}. Rebuilt from {named} of its pages and EVT through {}: {} facts, {} ranges \
         missing. {kept}",
        head.through,
        head.facts,
        head.missing.len()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::hub::memory::MemoryHub;

    /// hgl-ai#4713.
    #[tokio::test]
    async fn any_number_of_left_pages_is_named_in_documents_of_a_bounded_size() {
        let (hub, _) = MemoryHub::scripted();
        let own: Arc<dyn Hub> = Arc::new(hub.connect("lander"));
        let pages = (0..=2 * NAMED).map(|_| Page {
            id: hub::new_id(),
            facts: Vec::new(),
            whole: true,
            of_now: false,
        });
        let pages: Vec<_> = pages.collect();
        let now = evt_made(own.as_ref()).await.unwrap();
        leave(own.as_ref(), &pages, None, now).await.unwrap();
        let writes = hub.writes();
        assert_eq!(writes.len(), 3);
        for w in writes {
            assert!(w.value["pages"].as_array().unwrap().len() <= NAMED);
        }
        let found = earlier(&own, &Figures::default()).await.unwrap();
        assert!(found.sure && found.before.is_none());
        assert_eq!(found.same, [now; 3]);
        let ids: BTreeSet<_> = pages.into_iter().map(|page| page.id).collect();
        assert_eq!(found.named, ids);
    }

    /// hgl-ai#5254.
    #[tokio::test]
    async fn earlier_picks_the_latest_ended_copy_by_made_not_key_order() {
        let (hub, clock) = MemoryHub::scripted();
        let own: Arc<dyn Hub> = Arc::new(hub.connect("lander"));
        clock.advance(chrono::Duration::seconds(60));
        let t1 = own.clock().now();
        clock.advance(chrono::Duration::seconds(60));
        let t2 = own.clock().now();
        keep(
            own.as_ref(),
            t1,
            json!({"made": t1, "through": 100, "pages": []}),
        )
        .await
        .unwrap();
        keep(
            own.as_ref(),
            t2,
            json!({"made": t2, "through": 500, "pages": []}),
        )
        .await
        .unwrap();
        let epoch = Before {
            made: Time::UNIX_EPOCH,
            through: 0,
        };
        leave(own.as_ref(), &[], Some(epoch), t2).await.unwrap();
        // `before.pages-...` sorts after `before.<timestamp>`.
        let keys = own.doc_keys(ENDED).await.unwrap();
        assert!(keys.last().unwrap()[ENDED.len()..].starts_with(LEFT));

        let found = earlier(&own, &Figures::default()).await.unwrap();
        assert_eq!(
            found.before,
            Some(Before {
                made: t2,
                through: 500
            })
        );

        clock.advance(chrono::Duration::seconds(60));
        let t3 = own.clock().now();
        let newer = Before {
            made: t3,
            through: 700,
        };
        leave(own.as_ref(), &[], Some(newer), t3).await.unwrap();
        let found = earlier(&own, &Figures::default()).await.unwrap();
        assert_eq!(found.before, Some(newer));
    }

    #[test]
    fn ranges_are_joined_and_past_the_limit_the_oldest_after_a_place_are_made_one() {
        let ranges = vec![(9, 9), (1, 2), (3, 4), (12, 20), (6, 7), (14, 15)];
        let all = joined(ranges);
        assert_eq!(all, [(1, 4), (6, 7), (9, 9), (12, 20)]);
        assert!(joined(Vec::new()).is_empty());
        for (most, from, want) in [
            (4, 0, vec![(1, 4), (6, 7), (9, 9), (12, 20)]),
            (3, 0, vec![(1, 7), (9, 9), (12, 20)]),
            (1, 0, vec![(1, 20)]),
            (3, 1, vec![(1, 4), (6, 9), (12, 20)]),
            (3, 6, vec![(1, 4), (6, 7), (9, 20)]),
            // The earlier ones alone are too many.
            (2, 6, vec![(1, 9), (12, 20)]),
        ] {
            assert_eq!(fewer(all.clone(), most, from), want, "{most} {from}");
        }
        let inside: Vec<_> = (0..=21).filter(|seq| within(&all, *seq)).collect();
        let want: Vec<_> = (1..=4).chain(6..=7).chain(9..=9).chain(12..=20).collect();
        assert_eq!(inside, want);
    }
}
