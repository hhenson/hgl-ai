//! Random orders of reads, webhooks, restarts, redirects, removals and
//! timelines that lose records. The forge gives every record a greater id than
//! all before it, on whatever timeline, so the script knows what came first. A
//! subject may show no risk only where the owner removed the label on its own
//! timeline after the last sighting there.
use super::sightings::late;
use super::*;
use std::collections::BTreeSet;

const RUNS: u64 = 100;
const ROUNDS: usize = 16;
const HIGH: &str = "risk-high";

struct Place {
    at: (&'static str, u64),
    labels: &'static str,
    page: &'static str,
}

/// Where the reference 41 can lead, itself first, and then the task.
const PLACES: [Place; 4] = [
    Place {
        at: (HERE, 41),
        labels: "alpha/issues/41/labels",
        page: "alpha/issues/41/timeline?limit=50",
    },
    Place {
        at: ("owner/tools", 5),
        labels: "tools/issues/5/labels",
        page: "tools/issues/5/timeline?limit=50",
    },
    Place {
        at: ("owner/more", 6),
        labels: "more/issues/6/labels",
        page: "more/issues/6/timeline?limit=50",
    },
    Place {
        at: (HERE, 12),
        labels: "alpha/issues/12/labels",
        page: "alpha/issues/12/timeline?limit=50",
    },
];
const ITSELF: usize = 0;
const TASK: usize = 3;

/// SplitMix64: the same orders in every run.
struct Dice(u64);

impl Dice {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) % n as u64) as usize
    }

    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }
}

/// How often the runs came to what they are for.
#[derive(Debug, Default)]
struct Reached {
    cleared: usize,
    held: usize,
    led: usize,
}

/// What really happened, and what the documents may say of it.
struct Truth {
    seed: u64,
    /// The id of the last record.
    id: u64,
    records: [Vec<Value>; 4],
    hidden: BTreeSet<u64>,
    /// The label was seen there when this was the last record.
    sighted: [Option<u64>; 4],
    /// Where a document last had the reference.
    led: usize,
    /// The greatest id that a document stated, and the order of its row.
    last: [u64; 4],
    rows: [Option<Option<u64>>; 4],
    trail: Vec<String>,
    reached: Reached,
}

fn high(record: &Value) -> bool {
    record["label"]["name"] == HIGH
}

fn number(place: usize) -> Value {
    json!({"full_repo":PLACES[place].at.0,"number":PLACES[place].at.1})
}

fn is(row: &Value, place: usize) -> bool {
    row["full_repo"] == PLACES[place].at.0 && row["number"] == PLACES[place].at.1
}

fn list(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

fn labelled(rig: &Rig) -> [bool; 4] {
    std::array::from_fn(|p| rig.world(|w| !there(w, p).labels.is_empty()))
}

fn there(w: &mut World, place: usize) -> &mut Item {
    let (repo, number) = PLACES[place].at;
    w.items.get_mut(&(repo.to_owned(), number)).unwrap()
}

fn leads(rig: &Rig) -> usize {
    let to = rig.world(|w| w.item(41).moved.clone());
    let found = |(repo, number): (String, u64)| {
        PLACES
            .iter()
            .position(|p| p.at == (repo.as_str(), number))
            .unwrap()
    };
    to.map_or(ITSELF, found)
}

impl Truth {
    fn new(seed: u64) -> Self {
        Self {
            seed,
            id: 1_000,
            records: Default::default(),
            hidden: BTreeSet::new(),
            sighted: [None; 4],
            led: ITSELF,
            last: [0; 4],
            rows: [None; 4],
            trail: vec![],
            reached: Reached::default(),
        }
    }

    /// The label is added or removed on record.
    fn record(&mut self, place: usize, added: bool, by_owner: bool) -> Value {
        self.id += 1;
        let user = if by_owner { owner() } else { dev() };
        let record = event(self.id, added, HIGH, DATE, user);
        self.records[place].push(record.clone());
        record
    }

    fn toggle(&mut self, rig: &Rig, place: usize, by_owner: bool) {
        let add = !labelled(rig)[place];
        self.record(place, add, by_owner);
        let labels = if add { vec![HIGH.to_owned()] } else { vec![] };
        rig.world(|w| there(w, place).labels = labels);
    }

    fn step(&mut self, rig: &Rig, dice: &mut Dice) {
        let place = dice.below(4);
        let what = match dice.below(12) {
            0..=4 => {
                let by_owner = !dice.one_in(3);
                self.toggle(rig, place, by_owner);
                format!("toggle {place} owner={by_owner} id={}", self.id)
            }
            5 => {
                self.id += 1;
                let record = json!({"id":self.id,"type":"comment"});
                self.records[place].push(record);
                format!("comment {place} id={}", self.id)
            }
            6 | 7 => {
                let count = 1 + dice.below(3);
                // Only what was read: a record that the forge never showed
                // looks like a new one when it comes.
                let ids = self.records[place].iter().rev();
                let ids = ids.filter_map(|r| r["id"].as_u64());
                let read = ids.filter(|id| *id <= self.last[place]);
                self.hidden.extend(read.take(count));
                format!("shorten {place} by {count}")
            }
            8 => {
                self.hidden.clear();
                "restore".into()
            }
            9 => {
                let to = dice.below(3);
                let (repo, number) = PLACES[to].at;
                let moved = (to != ITSELF).then(|| (repo.to_owned(), number));
                rig.world(|w| w.item(41).moved = moved);
                format!("lead to {to}")
            }
            10 => {
                // The forge is behind: no record of it.
                let on = labelled(rig)[place];
                let labels = if on { vec![] } else { vec![HIGH.to_owned()] };
                rig.world(|w| there(w, place).labels = labels);
                format!("label without a record {place} {}", !on)
            }
            _ => {
                rig.world(|w| w.down.push(PLACES[place].page));
                format!("unreadable {place}")
            }
        };
        self.trail.push(what);
        self.show(rig);
    }

    fn visible(&self, place: usize) -> Vec<Value> {
        let shown = |r: &&Value| !self.hidden.contains(&r["id"].as_u64().unwrap());
        self.records[place].iter().filter(shown).cloned().collect()
    }

    fn show(&self, rig: &Rig) {
        for place in 0..4 {
            let mut rows = self.visible(place);
            if place == ITSELF {
                rows.insert(0, closes(241));
            }
            rig.world(|w| there(w, place).timeline = rows);
        }
    }

    /// Something changes while the next attempt reads. This gives the last
    /// record before it.
    fn during(&mut self, rig: &Rig, dice: &mut Dice) -> Option<usize> {
        let place = if dice.one_in(2) { TASK } else { leads(rig) };
        let read = 1 + dice.below(2);
        let page = PLACES[place].page;
        let kind = dice.below(3);
        self.trail.push(format!("during {place} {read} {kind}"));
        let record = (kind == 0 && labelled(rig)[place]).then(|| self.record(place, false, true));
        let recorded = record.is_some();
        rig.world(|w| {
            w.at(PLACES[place].labels, read, move |w| {
                if kind == 2 {
                    w.down.push(page);
                } else {
                    there(w, place).labels.clear();
                }
                there(w, place).timeline.extend(record);
            });
        });
        recorded.then_some(place)
    }

    fn see(&mut self, place: usize, id: u64) {
        self.sighted[place] = self.sighted[place].max(Some(id));
    }

    /// `before` and `labels`: the last record and the labels when the attempt
    /// of this document began.
    fn check(&mut self, rig: &Rig, doc: &Value, before: u64, labels: [bool; 4]) {
        assert_eq!(doc["state"], "read");
        let read = &doc["read"];
        let now = leads(rig);
        // What was seen on 41 itself is that of the issue that answers for it.
        if now != ITSELF && self.sighted[ITSELF].take().is_some() {
            self.see(now, before);
        }
        let references = &read["closing"]["references"];
        let led = list(references).any(|r| is(&r["to"], now));
        if led && now != self.led {
            if self.sighted[self.led].is_some() {
                self.see(now, before);
                self.reached.led += 1;
            }
            self.led = now;
        }
        for place in 0..4 {
            self.never_falls(doc, place);
            let Some(subject) = list(&read["subjects"]).find(|s| is(s, place)) else {
                continue;
            };
            if labels[place] {
                self.see(place, before);
            }
            let clears = |r: &Value| r["body"] == "" && r["user"] == owner();
            if !rig.world(|w| w.down.contains(&PLACES[place].page)) {
                let rows = rig.world(|w| there(w, place).timeline.clone());
                let latest = rows.iter().rfind(|r| high(r));
                if let Some(record) = latest.filter(|r| !clears(r)) {
                    self.see(place, record["id"].as_u64().unwrap());
                }
            }
            let transitions = &subject["transitions"];
            if transitions["state"] != "known" {
                self.reached.held += 1;
                continue;
            }
            let latest = list(&transitions["latest"]).find(|t| t["label"] == HIGH);
            let removed = |t: &Value| t["action"] == "removed" && t["actor"]["owner"] == true;
            let shown = list(&subject["labels"]["names"]).any(|name| name == HIGH);
            if shown || latest.is_some_and(|t| !removed(t)) {
                continue;
            }
            // It shows no risk.
            if let Some(sighted) = self.sighted[place].take() {
                let id = latest.and_then(|t| t["id"].as_u64());
                assert!(
                    id.is_some_and(|id| id > sighted),
                    "{place}: seen after {sighted}, cleared by {id:?}\n{doc:#}"
                );
                self.reached.cleared += 1;
            }
        }
    }

    // On one timeline, neither what was read of it nor the order of a row.
    fn never_falls(&mut self, doc: &Value, place: usize) {
        let results = ["read", "kept"].map(|part| list(&doc[part]["subjects"]));
        let last = results
            .into_iter()
            .flatten()
            .filter(|s| is(s, place))
            .filter_map(|s| s["transitions"]["last"].as_u64());
        let kept = list(&doc["seen"]["timelines"]).filter(|t| is(t, place));
        let last = last.chain(kept.filter_map(|t| t["last"].as_u64())).max();
        let mut rows = list(&doc["seen"]["labels"]).filter(|r| is(r, place));
        let row = rows.next().map(|r| r["from"].as_u64());
        let read = self.last[place];
        match (self.rows[place], row) {
            (Some(Some(old)), Some(Some(from))) => assert!(from >= old, "{place}: {old} {from}"),
            (Some(None), Some(Some(from))) => assert!(from > read, "{place}: {read} {from}"),
            _ => (),
        }
        self.rows[place] = row;
        // A row's order says as much.
        let last = last.max(row.flatten().map(|from| from - 1)).unwrap_or(0);
        assert!(last >= read, "{place}: {} {read} {last}", number(place));
        self.last[place] = last;
    }
}

impl Drop for Truth {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("run {}: {:#?}", self.seed, self.trail);
        }
    }
}

/// The document once nothing is due.
async fn settled(rig: &Rig) -> Value {
    rig.idle().await;
    rig.doc().await.unwrap().value
}

async fn asked(rig: &Rig, id: &str) -> Value {
    rig.ingress.docs.risk.read_asked("alpha", 40, id);
    let doc = settled(rig).await;
    assert_eq!(doc["read"]["refresh"]["asks"], json!([id]));
    doc
}

async fn run(seed: u64) -> Reached {
    let mut dice = Dice(seed);
    let mut world = World::new();
    world.edit("closes #41", DATE);
    for place in &PLACES[1..3] {
        let (repo, number) = place.at;
        world
            .items
            .insert((repo.to_owned(), number), Item::default());
    }
    let rig = Rig::unbound(world).await;
    bind(&rig.bus, 40, 12).await;
    let mut truth = Truth::new(seed);
    truth.show(&rig);
    let mut rig = rig.restarted().await;
    rig.idle().await;
    for round in 0..ROUNDS {
        for _ in 0..1 + dice.below(3) {
            truth.step(&rig, &mut dice);
        }
        let labels = labelled(&rig);
        if dice.one_in(4) {
            let task = dice.one_in(3);
            truth.trail.push(format!("webhook task={task}"));
            // One of an issue that no document names is not of this document.
            let doc = rig.doc().await.unwrap().value;
            let named = task || list(&doc["read"]["closing"]["references"]).next().is_some();
            let number = if task { 12 } else { 41 };
            // Where 41 answers as another issue, the event itself is refused.
            let answer = late(&rig, "issues", "label_updated", number).await;
            assert_eq!(answer.is_ok(), task || leads(&rig) == ITSELF);
            if named {
                truth.see(if task { TASK } else { leads(&rig) }, truth.id);
            }
            let doc = settled(&rig).await;
            truth.check(&rig, &doc, truth.id, labels);
        }
        if dice.one_in(4) {
            truth.trail.push("restart".into());
            rig = rig.restarted().await;
            let doc = settled(&rig).await;
            truth.check(&rig, &doc, truth.id, labels);
        }
        let before = truth.id;
        let changed = match dice.one_in(3) {
            true => truth.during(&rig, &mut dice),
            false => None,
        };
        truth.trail.push(format!("read {round}"));
        let doc = asked(&rig, &format!("r{round}")).await;
        // What waits for a read that did not come did not happen.
        let waiting = rig.world(|w| std::mem::take(&mut w.changes).len());
        if let Some(place) = changed.filter(|_| waiting > 0) {
            truth.records[place].pop();
        }
        truth.check(&rig, &doc, before, labels);
        rig.world(|w| w.down.clear());
    }
    // The way out is always there: the owner adds the label and removes it.
    truth.hidden.clear();
    for turn in ["added", "removed"] {
        for place in [leads(&rig), TASK] {
            if turn == "added" && labelled(&rig)[place] {
                truth.toggle(&rig, place, true);
            }
            truth.toggle(&rig, place, true);
        }
        truth.trail.push(turn.into());
        truth.show(&rig);
        let labels = labelled(&rig);
        let doc = asked(&rig, turn).await;
        truth.check(&rig, &doc, truth.id, labels);
        assert_eq!(doc["read"]["complete"], true, "{turn}: {doc:#}");
        valid("doc.forge.risk.v1", &doc);
    }
    for place in [leads(&rig), TASK] {
        assert_eq!(truth.sighted[place], None);
    }
    std::mem::take(&mut truth.reached)
}

#[tokio::test(start_paused = true)]
async fn in_any_order_only_a_later_removal_by_the_owner_clears_a_sighting() {
    let mut all = Reached::default();
    for seed in 0..RUNS {
        let reached = run(seed).await;
        all.cleared += reached.cleared;
        all.held += reached.held;
        all.led += reached.led;
    }
    // Each kind comes often enough to mean something.
    let least = RUNS as usize / 2;
    assert!(all.cleared.min(all.held).min(all.led) >= least, "{all:?}");
}
