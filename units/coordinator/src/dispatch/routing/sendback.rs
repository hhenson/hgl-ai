//! Send failed work back to the seat that wrote it, once for each visit of a
//! head. From verdict.rs (verdict), state.rs (author_seats, current_seats)
//! and the findings branch of routing.rs.
//!
//! A bound author gets the note first, then the decision that names it. A pin
//! update has no author to answer, so its failure starts an implementor: the
//! bind, the decision with the binding, then the note.
use super::contract_read::{self, Edits};
use super::*;
use crate::{
    allowance::Offered,
    dispatch::step::note_open,
    evt::event_at,
    proof::{ARCHITECT, Objection},
    redact::{QUOTE_CUT, quoted},
    refusal::{Conflicted, Fault, Refusal},
    review::Visit,
};
use hgl_ai_kit::{Place, hub};

/// The rule of a send-back for review findings or an architect's objection.
pub(super) const FINDINGS: &str = "receipt-findings";

/// The architect's correction rounds delivered on this pull request.
#[derive(Serialize, Deserialize)]
pub(super) struct ArchitectRounds {
    pub pr: u64,
    pub count: usize,
    pub last: Named,
}

impl Routing {
    pub(super) fn architect_rounds(&self, pr: u64) -> Option<&ArchitectRounds> {
        self.architect_rounds
            .as_deref()
            .filter(|rounds| rounds.pr == pr)
    }

    /// The author's next head can have another reason than the findings that went
    /// back. A head that is handed in keeps the review that it has.
    pub(in crate::dispatch) fn other_reason(&mut self) {
        self.mending = self.mending.take().filter(|m| !m.open());
    }
}

/// A conflict that the forge alone stated.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Clash {
    /// The EVT place of that statement.
    stated: u64,
    /// The EVT that `stated` is of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stated_in: Option<Origin>,
    /// The EVT place that named the `main` which the note gives.
    main_at: u64,
    /// The EVT that `main_at` is of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    main_in: Option<Origin>,
    /// Nothing else sends the head back.
    alone: bool,
}

impl Clash {
    fn stated(&self) -> At {
        At {
            seq: self.stated,
            origin: self.stated_in,
        }
    }

    fn main_at(&self) -> At {
        At {
            seq: self.main_at,
            origin: self.main_in,
        }
    }

    /// Find the EVT of its places if an earlier version saved it without them.
    /// `base` is the `main` that the note gives.
    pub(super) async fn date(
        &mut self,
        hub: &dyn Hub,
        task: &Task,
        history: &History,
        base: Option<&str>,
    ) -> Result<()> {
        if self.stated_in.is_none() {
            let known = history.mergeable_at(self.stated);
            let known = known.and_then(|at| at.origin);
            self.stated_in = Some(known.unwrap_or(Origin::GONE));
        }
        if self.main_in.is_none() {
            const KINDS: [&str; 3] = [
                "evt.lander.status",
                "evt.lander.refused",
                "evt.lander.landed",
            ];
            // Each repository has a `main` of its own.
            let names = |m: &Message| {
                let about = m.env.about.as_ref();
                let ours = about.is_some_and(|a| a.repo.as_ref() == Some(&task.repo))
                    && matches!(
                        fact(m),
                        Ok(Fact::Lander(_) | Fact::Refusal(_) | Fact::Landed(_))
                    );
                let main = if m.env.kind == "evt.lander.landed" {
                    &m.body["merge"]["resulting_main"]
                } else {
                    &m.body["main"]
                };
                ours && base.is_some() && main.as_str() == base
            };
            let found = Origin::of_place(hub, &KINDS, self.main_at, names).await?;
            self.main_in = Some(found);
        }
        Ok(())
    }

    /// Take over what only a later version saves.
    pub(super) fn dated_as(&mut self, other: &Self) {
        self.stated_in = self.stated_in.or(other.stated_in);
        self.main_in = self.main_in.or(other.main_in);
    }
}

/// What was said of the head that its author has to answer.
#[derive(Clone, Copy, Default)]
pub(super) struct Raised<'a> {
    pub objections: &'a [Objection],
    /// Those of the designer's read.
    pub edits: Option<&'a Edits>,
}

impl Raised<'_> {
    /// Whether nothing was said, so that only the head's own faults count.
    fn alone(&self) -> bool {
        self.objections.is_empty() && self.edits.is_none()
    }
}

enum Author {
    /// The task's bound implementor, or the topic of the control seat that
    /// works the task itself.
    Bound(Seat),
    /// A pin worker answers nothing.
    Pin,
}

fn author(row: &Row, c: &Candidate, pool: &Pool<'_>) -> Result<Author, String> {
    let task = &row.task;
    let worker = task.worker("impl");
    if pool
        .snapshot
        .workers
        .get(&worker)
        .is_some_and(|h| !h.cleared && h.current.is_some())
    {
        return Ok(Author::Bound(worker.seat()));
    }
    let seat = row.review.writers.unassigned_author(&c.head)?;
    match &seat {
        Seat::Topic { name, .. } if pool.rules.seat.iter().any(|s| &s.name == name) => {
            Ok(Author::Bound(seat))
        }
        Seat::Topic { name, .. } => Err(format!("control seat {name} is not configured")),
        _ => Ok(Author::Pin),
    }
}

/// Bind an implementor for the pin update, by the rules that start any task.
/// Its slot and any open PR are the work being admitted.
async fn take_over(
    (hub, reading): (&dyn Hub, &Reading),
    row: &Row,
    (head, pr, class): (&str, u64, Complexity),
    pool: &Pool<'_>,
    fault: &str,
    tuning: &Tuning,
) -> Result<Intent> {
    let task = &row.task;
    let worker = task.worker("impl");
    let mut snapshot = pool.snapshot.clone();
    // A retry competes for its own reservation, never against it.
    if let Some((w, b)) = bound(row.routing.sendback.as_ref())
        && snapshot.pending.get(w) == Some(b)
    {
        snapshot.pending.remove(w);
    }
    reading.slots(hub, &mut snapshot).await?;
    reading
        .restore(hub, task, &mut snapshot, pool.rules, None)
        .await?;
    if let Some(open) = snapshot.pulls.get_mut(&task.repo) {
        open.remove(&pr);
    }
    snapshot.slots.remove(task);
    let pool = Pool {
        snapshot: &snapshot,
        ..*pool
    };
    Ok(match pool.recommend(&worker, class, Request::Bind, None) {
        Ok(pick) => {
            let reason = format!("{fault} on a pin update: {}", pick.reason);
            let mut intent = Intent::at_head(head, pr, "sendback", Some(worker.seat()), reason);
            intent.reviewer = Some((worker, pick.binding));
            intent
        }
        Err(e) => {
            let reason = format!("{fault} on a pin update: no implementor yet: {e}");
            let reason = single_line(&reason, tuning.escalation_bytes);
            let mut intent = Intent::at_head(head, pr, "park", None, reason);
            intent.waits = e.wait();
            if intent.waits.is_none() {
                intent.rule_frees = Some(pool.rule_frees(&worker, class, &e));
            }
            intent
        }
    })
}

fn bound(order: Option<&Order>) -> Option<&(Worker, Binding)> {
    order?.intent.reviewer.as_ref()
}

pub(super) const CUT: &str = "> … (cut here; the EVT place has the rest)\n";

/// Bytes of a character in the note's JSON.
fn cost(c: char) -> usize {
    match c {
        '"' | '\\' | '\n' | '\t' => 2,
        c if c < ' ' => 6,
        c => c.len_utf8(),
    }
}

pub(super) fn encoded(s: &str) -> usize {
    s.chars().map(cost).sum()
}

/// One review or refusal: what names it, then what it says.
pub(super) struct Item {
    pub seq: u64,
    pub head: String,
    pub parts: Vec<String>,
}

/// Join the items within `max_bytes` as JSON. Every item stays named by its
/// place while there is room at all. What they say is cut first, from the end.
pub(super) fn fit(title: String, items: &[Item], max_bytes: usize) -> String {
    let more = |n: usize, seq: u64| format!("\nand {n} more, the last at EVT {seq}\n");
    let mut room = max_bytes.saturating_sub(encoded(&title));
    let mut named = 0;
    for (i, item) in items.iter().enumerate() {
        let left = items.len() - i - 1;
        let tail = if left > 0 {
            encoded(&more(left, u64::MAX))
        } else {
            0
        };
        let need = encoded(&item.head) + encoded(CUT);
        if need + tail > room {
            break;
        }
        room -= need;
        named += 1;
    }
    let rest = &items[named..];
    let last = rest.iter().map(|i| i.seq).max();
    let tail = last.map(|seq| more(rest.len(), seq)).unwrap_or_default();
    let Some(left) = room.checked_sub(encoded(&tail)) else {
        return title;
    };
    room = left;
    let mut out = title;
    for item in &items[..named] {
        out.push_str(&item.head);
        for part in &item.parts {
            let need = encoded(part);
            if need <= room {
                room -= need;
                out.push_str(part);
                continue;
            }
            // The newline that ends the last line shown.
            let mut left = room.saturating_sub(2);
            let kept = part.chars().take_while(|&c| {
                let fits = cost(c) <= left;
                left = left.saturating_sub(cost(c));
                fits
            });
            let kept: String = kept.collect();
            if !kept.trim().is_empty() {
                out.push_str(kept.trim_end());
                out.push('\n');
            }
            // Its room was kept with the item's head.
            out.push_str(CUT);
            room = 0;
            break;
        }
    }
    out + &tail
}

/// A quote through the first character that a reader sees, if it has any of
/// its text. The notice that it was cut is none of it.
fn opening(quote: &str) -> Option<&str> {
    let said = quote.strip_suffix(QUOTE_CUT).unwrap_or(quote);
    let unseen = |c: char| matches!(c, '>' | '\u{fffd}') || c.is_whitespace();
    let (at, c) = said.char_indices().find(|&(_, c)| !unseen(c))?;
    Some(&said[..at + c.len_utf8()])
}

pub(super) fn has_objection_text(text: &str) -> bool {
    opening(&quoted(text.trim_start(), usize::MAX)).is_some()
}

fn item_bytes(item: &Item) -> usize {
    encoded(&item.head) + encoded(CUT) + item.parts.iter().map(|p| encoded(p)).sum::<usize>()
}

// Leave room for the transport envelope and the worker's turn.
const TEXT_LIMIT: usize = hgl_ai_kit::hub::nats::MAX_MESSAGE_BYTES - (64 << 10);

struct CorrectionNote {
    text: String,
    architect_shown: bool,
    architect_whole: bool,
    designer_excerpt: bool,
    /// It has every review's findings and limitations to the last word.
    findings_whole: bool,
}

pub(super) fn objection_archive(key: Option<&str>) -> Option<String> {
    let key = key?.strip_prefix("doc.coordinator.")?;
    Some(format!(
        "Read the retained objection with `nats kv get doc_coordinator {key} --raw`. If it lists parts, remove the `doc.coordinator.` prefix from each key and join their decoded strings in order."
    ))
}

fn feedback_comment(c: &Candidate, seq: u64, title: &str) -> String {
    format!(
        "On PR #{}, look for the `{title}` comment with EVT {seq}.\n",
        c.pr
    )
}

async fn designer_item(hub: &dyn Hub, c: &Candidate, e: &Edits) -> Result<(Item, bool)> {
    let source = hub.read_at(&Place::new(hub::EVENTS, e.seq)).await?;
    let source = source.filter(|m| m.env.id == e.id);
    let said = source.as_ref().and_then(|m| m.body["text"].as_str());
    let mut head = format!(
        "\nThe designer read the change and asks for these edits, at EVT {}. A new head \
             gets a new read, and a Ready at this one does not:\n",
        e.seq
    );
    if said.is_none() {
        head += &feedback_comment(c, e.seq, "Designer contract read: **blocked**");

        head += "EVT no longer has the text. This is how it began, and more can be missing:\n";
    }
    let part = format!("\n{}", quoted(said.unwrap_or(&e.summary), usize::MAX));
    let item = Item {
        seq: e.seq,
        head,
        parts: vec![part],
    };
    Ok((item, said.is_some()))
}

/// Whether the note has each of these to the last word. None is one that is not known
/// whole.
fn all_whole(note: &str, reviews: &[Option<String>]) -> bool {
    let whole = |r: &Option<String>| r.as_ref().is_some_and(|all| note.contains(all));
    reviews.iter().all(whole)
}

async fn text(
    hub: &dyn Hub,
    task: &Task,
    c: &Candidate,
    what: &str,
    raised: Raised<'_>,
    faults: &[(Refusal, Fault)],
    tuning: &Tuning,
) -> Result<CorrectionNote> {
    let shown = |s: &str| quoted(s, tuning.sendback_evidence_bytes);
    let mut max = tuning.sendback_note_bytes;
    let mut note = format!(
        "[coord] Sendback {}#{} at {}: {what}.\n",
        task.repo, c.pr, c.head
    );
    let mut told = false;
    let mut items = Vec::new();
    let mut reviews = Vec::new();
    let ordinary = max;
    let mut architect_whole = false;
    let designer = match raised.edits {
        Some(edits) => Some(designer_item(hub, c, edits).await?),
        None => None,
    };
    for o in raised.objections {
        // The saved receipt keeps one bounded line. Give the author the whole
        // text while EVT still holds the original.
        let whole = event_at(hub, o.at()).await?;
        let field = |k: &str| {
            whole
                .as_ref()
                .and_then(|m| m.body[k].as_str())
                .filter(|s| !s.trim().is_empty())
        };
        let signs = o.role == ARCHITECT;
        let archived = if signs && field("text").is_none() {
            crate::proof::objection_text(hub, o.archive.as_deref()).await?
        } else {
            None
        };
        let source = field(if signs { "text" } else { "evidence" }).or(archived.as_deref());
        let said = source.unwrap_or(&o.summary);
        let evidence = if signs {
            quoted(said.trim_start(), usize::MAX)
        } else {
            shown(said)
        };
        let opening = opening(&evidence);
        let mut parts = vec![if signs && opening.is_none() {
            "\nIt has no text to show, so a Ready at this head does not dispute it.\n".to_owned()
        } else {
            format!("\n{evidence}")
        }];
        if let Some(limits) = field("limitations") {
            parts.push(format!("\nLimitations:\n\n{}", shown(limits)));
        }
        let mut item = Item {
            seq: o.seq,
            head: if signs {
                format!(
                    "\nObjection of {} (architect) at EVT {}:\n",
                    o.reviewer, o.seq
                )
            } else {
                format!(
                    "\nFindings from {} ({}), receipt at EVT {}:\n",
                    o.reviewer, o.model, o.seq
                )
            },
            parts,
        };
        if signs {
            let required = encoded(&note) + item_bytes(&item);
            let designer_bytes = designer.as_ref().map_or(0, |(item, _)| item_bytes(item));
            let reserved = if required + designer_bytes <= TEXT_LIMIT {
                designer_bytes
            } else {
                designer_bytes.min(TEXT_LIMIT / 2)
            };
            let limit = TEXT_LIMIT - reserved;
            architect_whole = source.is_some() && opening.is_some() && required <= limit;
            if source.is_none() {
                item.head += "EVT no longer has the full text.\n";
            } else if required > limit {
                if let Some(read) = objection_archive(o.archive.as_deref()) {
                    item.head += &format!("Ask the operator for the full text. {read}\n");
                } else {
                    item.head += &format!(
                        "Ask the operator for the full event ({}).\n",
                        contract_read::read_event(o.seq)
                    );
                }
            }
            let budget = (ordinary / 2)
                .max(encoded(&note) + item_bytes(&item))
                .min(limit);
            note = fit(note, std::slice::from_ref(&item), budget);
            max = max.max(encoded(&note) + ordinary / 2).min(TEXT_LIMIT);
            told = opening.is_some_and(|text| note.contains(&format!("{}\n{text}", item.head)));
        } else {
            // As it stands in the note if nothing of it is cut. None if more can be
            // missing, since EVT no longer has it.
            reviews.push(source.map(|said| {
                let mut all = format!("{}\n{}", item.head, quoted(said, usize::MAX));
                if let Some(limits) = field("limitations") {
                    all += &format!("\nLimitations:\n\n{}", quoted(limits, usize::MAX));
                }
                all
            }));
            items.push(item);
        }
    }
    // The newest answer describes the head best.
    for (r, fault) in faults.iter().rev() {
        let main = r.main.as_deref().unwrap_or("main");
        let what = match (fault, &r.blocking_member) {
            (Fault::Gate, _) => format!("The gate failed on this head merged onto {main}"),
            (Fault::Conflict, Some(member)) => format!(
                "This head conflicts with {}#{} in the landing group",
                r.repo, member.pr
            ),
            (Fault::Conflict, None) => format!("This head has a merge conflict with {main}"),
        };
        let by = match r.request.as_str() {
            "" => "the forge".to_owned(),
            request => format!("land ask {request}, {}", r.failure),
        };
        items.push(Item {
            seq: r.seq,
            head: format!("\n{what} ({by} at EVT {}):\n", r.seq),
            // Bounded when it was kept.
            parts: vec![format!("\n{}", quoted(&r.line, usize::MAX))],
        });
    }
    let mut excerpt = false;
    if let Some((mut item, retained)) = designer {
        let others = items
            .iter()
            .map(item_bytes)
            .sum::<usize>()
            .min(ordinary / 4);
        if retained && encoded(&note) + item_bytes(&item) > TEXT_LIMIT {
            item.head += &feedback_comment(c, item.seq, "Designer contract read: **blocked**");
            item.head += &format!(
                "Ask the operator for the full event ({}).\n",
                contract_read::read_event(item.seq)
            );
        }
        let required = encoded(&note) + item_bytes(&item);
        max = max.max(required + others).min(TEXT_LIMIT);
        let reserved = others.min(max.saturating_sub(required));
        excerpt = !retained || required > TEXT_LIMIT;
        note = fit(note, &[item], max - reserved);
    }
    let text = fit(note, &items, max);
    Ok(CorrectionNote {
        findings_whole: all_whole(&text, &reviews),
        text,
        architect_shown: told,
        architect_whole,
        designer_excerpt: excerpt,
    })
}

/// Whether this visit's faults start an implementor for a pin update. `entry`
/// is the newest `main` that is known, and the queue's entry in force.
pub(super) fn starts(
    row: &Row,
    c: &Candidate,
    pool: &Pool<'_>,
    raised: Raised<'_>,
    entry: (Option<(At, &str)>, Option<&str>),
) -> bool {
    let ready = row.review.ready_place(&row.task, pool.rules, c);
    (!raised.alone() || !row.faults(raised, ready, entry).is_empty())
        && matches!(author(row, c, pool), Ok(Author::Pin))
}

/// The rule of a send-back for a failed gate and nothing else.
const GATE_FAILED: &str = "gate-failed";

// Only a conflict that can supply the main merge instruction takes
// precedence over the forge's own observation.
fn main_conflict((r, fault): &(Refusal, Fault)) -> bool {
    *fault == Fault::Conflict && r.blocking_member.is_none()
}

/// What to do about this visit's findings, the designer's edits and failed
/// gates, if it has any.
pub(super) async fn correct(
    by: (&dyn Hub, &Reading),
    row: &Row,
    c: &Candidate,
    pool: &Pool<'_>,
    raised: Raised<'_>,
    entry: (Option<(At, &str)>, Option<&str>),
    tuning: &Tuning,
) -> Result<Option<Intent>> {
    let objections = raised.objections;
    let ready = row.review.ready_place(&row.task, pool.rules, c);
    let faults = row.faults(raised, ready, entry);
    let mut why = Vec::new();
    // One rule for both: a Ready at the head disputes either.
    if objections.iter().any(|o| o.role != ARCHITECT) {
        why.push((FINDINGS, "review findings"));
    }
    if objections.iter().any(|o| o.role == ARCHITECT) {
        why.push((FINDINGS, "an architect's objection"));
    }
    if raised.edits.is_some() {
        why.push((contract_read::RULE, "edits of the designer"));
    }
    for (fault, rule, what) in [
        (Fault::Conflict, "merge-conflict", "merge conflict"),
        (Fault::Gate, GATE_FAILED, "failed gate"),
    ] {
        if faults.iter().any(|(_, f)| *f == fault) {
            why.push((rule, what));
        }
    }
    let Some((rule, _)) = why.first() else {
        return Ok(None);
    };
    let mut what = why.iter().map(|(_, w)| *w).collect::<Vec<_>>().join(", ");
    // The reviewer or the architect has answered the author's dispute here.
    if objections
        .iter()
        .any(|o| row.routing.disputed(c.pr, &c.head, &o.role))
    {
        what += " after a dispute, so only a new head enters review again";
    }
    // The decision names the place of the whole text.
    let place = raised.edits.map(|e| contract_read::whole_at(e.seq));
    let place = place.unwrap_or_default();
    let mut intent = match author(row, c, pool) {
        Err(e) => {
            let why = format!("{place}{what}: {e}").into();
            Intent::escalate(c, pool.rules, why, tuning.escalation_bytes)
        }
        Ok(Author::Bound(seat)) => {
            let reason = format!("{place}{what}; {} stays bound", seat.written());
            Intent::new(c, "sendback", Some(seat), reason)
        }
        Ok(Author::Pin) => {
            take_over(
                by,
                row,
                (&c.head, c.pr, c.class.complexity),
                pool,
                &format!("{place}{what}"),
                tuning,
            )
            .await?
        }
    };
    intent.rule = Some((*rule).into());
    if intent.action == "sendback" {
        let note = text(by.0, &row.task, c, &what, raised, &faults, tuning).await?;
        intent.text = Some(note.text);
        intent.edits = raised.edits.map(|e| e.seq);
        intent.excerpt = note.designer_excerpt;
        intent.architect_whole = note.architect_whole;
        let mut signs = objections.iter().filter(|o| o.role == ARCHITECT);
        if let Some(o) = signs.next() {
            (intent.objection, intent.objected) = (Some(o.seq), Some(o.named.clone()));
        }
        let findings = objections.iter().filter(|o| o.role != ARCHITECT);
        intent.told_findings = Some(findings.map(|o| o.named.clone()).collect());
        // An author cannot mend what the note leaves out.
        intent.mends =
            note.findings_whole && why.len() == 1 && objections.iter().any(|o| o.role != ARCHITECT);
        intent.untold = intent.objection.is_some() && !note.architect_shown;
        if let Some((r, _)) = faults.iter().rfind(|pair| main_conflict(pair)) {
            intent.conflict = r.main.clone();
            let main = entry.0.filter(|_| r.request.is_empty());
            intent.clash = main.map(|(main_at, _)| {
                Box::new(Clash {
                    stated: r.seq,
                    stated_in: r.origin,
                    main_at: main_at.seq,
                    main_in: main_at.origin,
                    alone: raised.alone() && faults.len() == 1,
                })
            });
        }
    }
    Ok(Some(intent))
}

impl Row {
    /// This visit's faults that send it back. `entry` is as in [`starts`]. A
    /// failed gate with nothing beside it does not, once its author said that the
    /// fault was elsewhere.
    pub(super) fn faults(
        &self,
        raised: Raised<'_>,
        ready: At,
        entry: (Option<(At, &str)>, Option<&str>),
    ) -> Vec<(Refusal, Fault)> {
        let mut found = self.found(entry);
        let gates = found.iter().filter(|(_, f)| *f == Fault::Gate);
        let gates: Vec<_> = gates.map(|(r, _)| r).collect();
        if raised.alone() && gates.len() == found.len() && self.elsewhere(&gates, ready) {
            found.clear();
        }
        found
    }

    /// Whether the author said that each of these failed gates was not the fault
    /// of the change (#6624), by one more Ready of this visit after it,
    /// whichever came first here. The first Ready of a visit only says that the
    /// change can go on.
    fn elsewhere(&self, gates: &[&Refusal], ready: At) -> bool {
        let newest = gates.iter().map(|r| r.at()).reduce(At::or_newer);
        if !newest.is_some_and(|at| ready.newer(&at)) {
            return false;
        }
        let Some(now) = self.review.visit() else {
            return false;
        };
        let order = self.routing.sendback.as_ref().filter(|o| self.visits(o));
        let mut before = [self.routing.rests_on(&now), order.map(Order::visit)].into_iter();
        before.any(|at| at.is_some_and(|at| ready.newer(&at)))
            || self.review.repeated_ready(&now.head, ready)
    }

    /// The same of the failed gates in force, also where `main` has moved on.
    pub(super) fn gate_again(&self, ready: At) -> bool {
        let Some(now) = self.review.visit() else {
            return false;
        };
        let gates = self.refusals.faults(&now, None).into_iter();
        let gates = gates.filter(|(r, f)| *f == Fault::Gate && !self.routing.replaced(&now, r));
        let gates: Vec<_> = gates.map(|(r, _)| r).collect();
        self.elsewhere(&gates, ready)
    }

    /// Whether a Ready that was kept after this order ends it.
    pub(super) fn ends_for_gate(&self, ready: At, order: &str) -> bool {
        let sent = self.routing.sendback.as_ref();
        sent.is_some_and(|o| o.id == order && self.for_gate(o)) && self.gate_again(ready)
    }

    /// Whether this order sent a failed gate back and nothing else, and is out.
    /// A bind that won has to be finished first.
    pub(super) fn for_gate(&self, order: &Order) -> bool {
        order.sent
            && order.intent.action == "sendback"
            && order.intent.rule.as_deref() == Some(GATE_FAILED)
            && self.visits(order)
    }

    /// The same as [`Self::faults`], whatever was said of them since.
    pub(super) fn found(
        &self,
        (main, newer): (Option<(At, &str)>, Option<&str>),
    ) -> Vec<(Refusal, Fault)> {
        let Some(now) = self.review.visit() else {
            return Vec::new();
        };
        let mut found = Vec::new();
        for (r, fault) in self.refusals.faults(&now, main) {
            if r.blocking_member.is_some() && !self.member_turn {
                continue;
            }
            if newer.is_none_or(|request| r.request == request) && !self.routing.replaced(&now, r) {
                found.push((r.clone(), fault));
            }
        }
        if self.forge_conflicts
            && !found.iter().any(main_conflict)
            && let Some(clash) = self.clash(main)
        {
            found.push((clash, Fault::Conflict));
        }
        found
    }

    /// The conflict of this head that the forge states, with the newest `main`
    /// that the lander named. A head that did not merge with an earlier one is
    /// taken not to merge with this one either.
    fn clash(&self, main: Option<(At, &str)>) -> Option<Refusal> {
        let (_, main) = main?;
        let (now, at) = self.review.unmergeable()?;
        (!self.merged_since(&now, at)).then(|| Refusal::by_forge(&self.task, &now, at, main))
    }

    /// Whether the lander showed after this place that the head merges with
    /// `main`: a later failed gate or prefix conflict proves a clean merge.
    fn merged_since(&self, now: &Visit, at: At) -> bool {
        let later = self.refusals.faults(now, None);
        later
            .iter()
            .any(|(r, f)| (*f == Fault::Gate || r.blocking_member.is_some()) && r.at().newer(&at))
    }

    /// What an operator's `assign` gives the worker to merge, whether the forge
    /// or the lander found the conflict.
    pub(in crate::dispatch) fn conflicted(&self, main: Option<(At, &str)>) -> Option<Conflicted> {
        if self.review.awaits_push() {
            return None;
        }
        let Some(clash) = self.clash(main) else {
            let now = self.review.visit()?;
            return self.refusals.conflicted(&now, self.task.issue);
        };
        Some(Conflicted {
            pr: clash.pr,
            head: clash.head,
            base: clash.main?,
        })
    }

    /// Whether a head that went back for the forge's word alone is known to
    /// merge since, by the forge or by the lander. The forge's newest word that
    /// it does not merge counts again once it is newer than the lander's.
    pub(super) fn withdrawn(&self, back: &Intent) -> bool {
        let Some(clash) = back.clash.as_ref().filter(|c| c.alone) else {
            return false;
        };
        if self.review.merges_since(clash.stated()) {
            return true;
        }
        let Some(now) = self.review.visit() else {
            return false;
        };
        let newest = self.review.unmergeable().map(|(_, at)| at);
        let since = newest.map_or(clash.stated(), |at| at.or_newer(clash.stated()));
        self.merged_since(&now, since)
    }

    /// Whether a head that was sent back, and that the forge says conflicts, is
    /// due a newer `main` than its author was told of. The forge can have meant
    /// a `main` that the lander named only later, so each statement corrects the
    /// base once by one that came after it. One that still has its last note to
    /// work on is told later, if the head stays.
    pub(super) async fn conflicts_anew(
        &self,
        hub: &dyn Hub,
        main: Option<(At, &str)>,
    ) -> Result<bool> {
        let order = self.routing.sendback.as_ref();
        let (Some((at, base)), Some(order), Some((_, stated))) = (
            main,
            order.filter(|o| o.sent && self.visits(o)),
            self.review.unmergeable().filter(|_| self.forge_conflicts),
        ) else {
            return Ok(false);
        };
        let told_since = match &order.intent.clash {
            Some(clash) => clash.main_at().newer(&stated),
            // The lander names the `main` that it tried itself.
            None => order.intent.conflict.is_some(),
        };
        let step = self.stepped.as_ref();
        if (at.newer(&stated) && told_since)
            || self.clash(main).is_none()
            || order.intent.conflict.as_deref() == Some(base)
            || step.is_some_and(|s| s.gave(&order.intent.head, base))
        {
            return Ok(false);
        }
        for id in [Some(order.note_id()), self.last_note.clone()] {
            if let Some(id) = id
                && note_open(hub, &id).await?
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The send-back, or what to do in its place if the bridge refused its bind.
    pub(super) fn or_told(
        &self,
        want: Option<Intent>,
        rules: &Rules,
        at: Revision,
        tuning: &Tuning,
    ) -> Option<Intent> {
        let want = want?;
        let refused = self.routing.unbound.as_ref();
        let told = refused.and_then(|old| old.instead(&want, rules, at, tuning));
        Some(told.unwrap_or(want))
    }

    /// The implementor has this send-back's note.
    pub(super) fn sent_back(&mut self, order: &Order) {
        if order.intent.action == "sendback"
            && order.intent.recipient == Some(self.task.worker("impl").seat())
        {
            self.last_note = Some(order.note_id());
        }
        if order.intent.action == "sendback"
            && order.intent.architect_whole
            && let Some(last) = &order.intent.objected
        {
            let rounds = self.routing.architect_rounds(order.intent.pr);
            if rounds.is_none_or(|rounds| last.at.newer(&rounds.last.at)) {
                self.routing.architect_rounds = Some(Box::new(ArchitectRounds {
                    pr: order.intent.pr,
                    count: rounds.map_or(1, |rounds| rounds.count.saturating_add(1)),
                    last: last.clone(),
                }));
            }
        }
        if order.intent.action == "sendback" {
            let i = &order.intent;
            if i.mends {
                let old = self.routing.mending.take().map(|m| *m);
                let told = i.told_findings.clone().unwrap_or_default();
                let now = Mending::with(old, i.pr, &i.head, told);
                self.routing.mending = Some(Box::new(now));
            } else {
                self.routing.other_reason();
            }
        }
        self.routing.returned(order);
    }

    /// A decision applies to one visit of one head.
    pub(super) fn visits(&self, order: &Order) -> bool {
        if order.intent.rule.as_deref() == Some(pin::RULE) {
            return self
                .pin_block()
                .is_some_and(|p| p.at.is(&order.visit()) && p.head == order.intent.head);
        }
        !self.work.ended
            && self.review.visit().is_some_and(|now| {
                now.holds(order.visit())
                    && order.intent.pr == now.pr
                    && order.intent.head == now.head
            })
    }
}

/// A takeover whose bind the bridge refused for a reason that no new try
/// mends. Under the same rules, tell the controller and do not ask again.
#[derive(Serialize, Deserialize)]
pub(super) struct Unbound {
    revision: Revision,
    intent: Intent,
    reason: String,
}

impl Unbound {
    pub(super) fn new(order: &Order, reason: &str, tuning: &Tuning) -> Self {
        Self {
            revision: order.revision,
            intent: Self::plain(&order.intent),
            reason: single_line(reason, tuning.escalation_bytes),
        }
    }

    // What the note says is nothing of the bind, and can be long.
    fn plain(intent: &Intent) -> Intent {
        Intent {
            text: None,
            conflict: None,
            clash: None,
            ..intent.clone()
        }
    }

    /// What to do in place of this send-back, if it is the refused one.
    pub(super) fn instead(
        &self,
        want: &Intent,
        rules: &Rules,
        at: Revision,
        tuning: &Tuning,
    ) -> Option<Intent> {
        if self.revision != at || self.intent != Self::plain(want) {
            return None;
        }
        let place = want.edits.map(contract_read::whole_at).unwrap_or_default();
        let why = format!(
            "{place}no implementor took over the pin update: {}",
            self.reason
        );
        let mut told = Intent::alert_at(
            &want.head,
            want.pr,
            rules,
            why.into(),
            tuning.escalation_bytes,
        );
        told.rule = want.rule.clone();
        Some(told)
    }
}

impl Order {
    /// A send-back that binds nobody, or a contract read. Its decision names
    /// the note.
    pub(super) fn told_first(&self) -> bool {
        matches!(self.intent.action.as_str(), "sendback" | "forward")
            && self.intent.reviewer.is_none()
    }

    fn told(&self, t: &Task, note: &Message) -> Draft {
        let mut decision = self.decision(t);
        decision.body["note"] = crate::dispatch::step::noted(note);
        if let Some(seat @ Seat::Worker { .. }) = &self.intent.recipient {
            decision.body["worker"] = json!(seat);
        }
        decision
    }
}

impl Handling<'_> {
    /// Send back a pushed pin blocked before Ready or a Ready whose head
    /// does not merge. Also return the places used and what usage holds
    /// back while nobody can be picked.
    pub(super) async fn unstick(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        c: Option<&Candidate>,
        (rules, at): (&Rules, Revision),
        entry: (Option<(At, &str)>, Option<&str>),
    ) -> Result<(Option<Intent>, Snapshot, BTreeSet<Offered>)> {
        let task = j.row.task.clone();
        let mut snapshot = j.snapshot(hub).await?;
        j.row.proofs.restore(&mut snapshot);
        snapshot.tasks.insert(task.clone(), j.row.work.clone());
        self.reading
            .restore(
                hub,
                &task,
                &mut snapshot,
                rules,
                Some((&self.landing, self.tuning.get())),
            )
            .await?;
        let usage = self.reading.usage(hub).await?;
        let (signed_out, waiting) = allowance::state(hub).await?;
        snapshot.waiting_offers = waiting;
        let pool = Pool {
            rules,
            snapshot: &snapshot,
            usage: &usage,
            signed_out: &signed_out,
            now: hub.clock().now(),
        };
        let tuning = self.tuning.get();
        let by = (hub, &self.reading);
        let want = if let Some(pin) = j.row.pin_block() {
            let worker = task.worker("impl");
            let fault = "Ready blocked after push";
            // PR numbers start at one. Zero stays private to the order and
            // is omitted from both envelopes until there is a PR.
            let pr = j.row.review.open_pull().unwrap_or_default();
            let mut intent = if snapshot
                .workers
                .get(&worker)
                .is_some_and(|h| !h.cleared && h.current.is_some())
            {
                Intent::at_head(&pin.head, pr, "sendback", Some(worker.seat()), fault.into())
            } else if let Some(class) = j.row.work.class {
                take_over(by, &j.row, (&pin.head, pr, class), &pool, fault, &tuning).await?
            } else {
                let why = "pin correction waits for task labels".into();
                Intent {
                    rule_frees: Some(false),
                    ..Intent::at_head(&pin.head, pr, "park", None, why)
                }
            };
            intent.rule = Some(pin::RULE.into());
            if intent.action == "sendback" {
                intent.branch = Some(pin.branch.clone());
                intent.text = Some(format!(
                    "[coord] Inspect the pushed merge and submit Ready for {}#{} at {}.\n\n{}",
                    task.repo, task.issue, pin.head, pin.text
                ));
            }
            Some(intent)
        } else {
            let c = c.context("missing conflicting candidate")?;
            correct(by, &j.row, c, &pool, Raised::default(), entry, &tuning).await?
        };
        let want = j.row.or_told(want, rules, at, &tuning);
        // By the same readings as the pick, so that none falls between them.
        let spent = match &want {
            Some(i) if i.waits.is_some() => rules.spent(&usage, &signed_out, pool.now),
            _ => BTreeSet::new(),
        };
        Ok((want, snapshot, spent))
    }

    /// The send-back in force for the current visit. Once its note or its
    /// bind is out it stays as decided, whatever comes later, so its author
    /// gets one note. Before that nobody was told, so it is decided again.
    pub(super) async fn standing(&self, hub: &dyn Hub, row: &Row) -> Result<Option<Intent>> {
        let Some(order) = row
            .routing
            .sendback
            .as_ref()
            .filter(|o| o.intent.action == "sendback" && row.visits(o))
        else {
            return Ok(None);
        };
        // `settle` has just finished one whose note went first.
        let out = order.sent
            || match order.step() {
                Some(step) => {
                    let step = step.of_life(row.life());
                    hub.fetch(&order.id).await?.is_some()
                        || reconcile((hub, &self.reading), &step, "", &mut None).await?
                            == Evidence::Written
                }
                None => false,
            };
        Ok(out.then(|| order.intent.clone()))
    }

    /// The send-back that a Ready at the same visit comes too late for, if
    /// its author's note is out. Judge it when the Ready is folded: neither
    /// event's EVT place tells which one reached the coordinator first.
    pub(in crate::dispatch) async fn told_before(
        &self,
        hub: &dyn Hub,
        row: &Row,
        m: &Message,
        at: At,
    ) -> Result<Option<String>> {
        let about = m.env.about.as_ref();
        let head = about.and_then(|a| a.head.as_ref());
        let pr = about.and_then(|a| a.pr);
        let Some(order) = row.routing.sendback.as_ref().filter(|o| {
            o.intent.action == "sendback"
                && o.intent.rule.as_deref() != Some(pin::RULE)
                && row.visits(o)
                && !row.withdrawn(&o.intent)
                && head == Some(&o.intent.head)
                && row.review.counts(pr, at)
        }) else {
            return Ok(None);
        };
        if let Some(Seat::Topic { name, .. }) = m.env.seat_parts.as_ref().map(|p| &p.seat) {
            let role = m.env.role.as_deref().unwrap_or_default();
            if !row
                .review
                .writers
                .author(name, role, &self.reading.rules(hub).await?.rules)
            {
                return Ok(None);
            }
        }
        let out = order.sent
            || match order.note(&row.task, self.notes.as_ref()) {
                Some(note) => self
                    .kept
                    .on_record_to(hub, &note, order.intent.recipient.as_ref())
                    .await?
                    .is_some(),
                None => false,
            };
        Ok(out.then(|| order.id.clone()))
    }

    /// Finish a send-back that was cut short, before anything else moves on.
    /// A note that is out gets its decision, even when its head has gone. A
    /// bind for a head that has gone is made void, or recorded if it won.
    pub(super) async fn settle(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Revision,
    ) -> Result<()> {
        let Some(mut order) = j
            .row
            .routing
            .sendback
            .clone()
            .filter(|o| !o.sent && o.intent.action == "sendback")
        else {
            return Ok(());
        };
        let current = !j.row.review.awaits_push() && j.row.visits(&order);
        let mut told = false;
        if order.told_first() {
            told = self.record_told(hub, &j.row.task, &order).await?;
            if !told && current {
                return Ok(());
            }
        } else if current {
            return Ok(());
        } else if self.retire(hub, j, &order).await? == Evidence::Written {
            let decision = order.decision(&j.row.task);
            if self.kept.on_record(hub, &decision).await?.is_none() {
                self.kept.publish(hub, decision).await?;
            }
        }
        order.sent = true;
        // A head that has gone can have left its note unsent.
        if told {
            j.row.sent_back(&order);
        }
        j.row.routing.sendback = current.then_some(order);
        *rev = j.save(hub, Some(*rev)).await?;
        Ok(())
    }

    /// Record a send-back, a contract read or a repeated review request whose
    /// note is out. False if it is not.
    pub(in crate::dispatch) async fn record_told(
        &self,
        hub: &dyn Hub,
        task: &Task,
        order: &Order,
    ) -> Result<bool> {
        let note = order
            .note(task, self.notes.as_ref())
            .context("missing note")?;
        let Some(seq) = self
            .kept
            .on_record_to(hub, &note, order.intent.recipient.as_ref())
            .await?
        else {
            return Ok(false);
        };
        self.decide(hub, task, order, seq).await?;
        Ok(true)
    }

    /// Send an order's note, then its decision. Gives the note's place.
    pub(super) async fn tell(&self, hub: &dyn Hub, task: &Task, order: &Order) -> Result<u64> {
        let to = order
            .intent
            .recipient
            .as_ref()
            .context("missing recipient")?;
        let note = order
            .note(task, self.notes.as_ref())
            .context("missing note")?;
        let seq = match self.kept.on_record_to(hub, &note, Some(to)).await? {
            Some(seq) => seq,
            None => self.notes.send(hub, to, note).await?,
        };
        self.decide(hub, task, order, seq).await?;
        Ok(seq)
    }

    async fn decide(&self, hub: &dyn Hub, task: &Task, order: &Order, seq: u64) -> Result<()> {
        let note = hub
            .read_at(&Place::new(hub::NOTES, seq))
            .await?
            .context("note unavailable")?;
        let decision = order.told(task, &note);
        if self.kept.on_record(hub, &decision).await?.is_none() {
            self.kept.publish(hub, decision).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_quote_opens_with_its_text_and_not_with_the_notice_of_its_cut() {
        let late = format!("{}why", " ".repeat(64));
        for none in ["", " \n\t\n", "\u{200b}", late.as_str()] {
            assert_eq!(opening(&quoted(none, 64)), None, "{none:?}");
        }
        assert_eq!(opening(&quoted("\n why", 64)), Some("> \n>  w"));
        assert_eq!(opening(&quoted(&"é".repeat(64), 64)), Some("> é"));
    }

    #[test]
    fn a_note_that_leaves_out_or_cuts_one_of_several_findings_has_them_not_whole() {
        let items: Vec<_> = (0..60)
            .map(|n| Item {
                seq: 50 + n,
                head: format!(
                    "\nFindings from review (model-a), receipt at EVT {}:\n",
                    50 + n
                ),
                parts: vec![format!("\n{}", quoted("P2 small", 64))],
            })
            .collect();
        let reviews: Vec<_> = (items.iter())
            .map(|i| Some(format!("{}{}", i.head, i.parts[0])))
            .collect();
        let note = |max| fit("Sendback\n".to_owned(), &items, max);
        assert!(all_whole(&note(1 << 16), &reviews));
        let short = note(4096);
        assert!(short.contains(" more, the last at EVT 109\n"), "{short}");
        assert!(!all_whole(&short, &reviews));
        // Each is named here, and the last ones have lost their words.
        let named = items.iter().map(|i| encoded(&i.head) + encoded(CUT));
        let cut = note(named.sum::<usize>() + 64);
        assert!(items.iter().all(|i| cut.contains(&i.head)));
        assert!(!all_whole(&cut, &reviews));
        assert!(!all_whole(&note(1 << 16), &[None]));
    }
}
