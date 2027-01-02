//! What was judged of one head, as a value: pure, without I/O.
//! Both `doc.lander.judgement.v1` and `evt.lander.status.v1` are rendered from it
//! alone, with what is known of the ask.
use crate::{
    journal::GateUnit,
    queue::LandAsk,
    standing::{LINE, NAMES, line},
};
use hgl_ai_kit::clock::utc_stamp;
use serde::Serialize;
use serde_json::{Value, json};

/// The item that tells of the ask itself. It is no part of a judgement.
const ASK: usize = 8;

/// The number in [NAMES] of each line, from 1. The last one only keeps a head from a train.
const ITEMS: [usize; 8] = [1, 2, 3, 4, 5, 6, 7, 9];

/// The basis of a judgement (`doc.lander.judgement.v1` `judged`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Basis {
    pub through: u64,
    pub rules: Option<u64>,
    pub settings: Option<String>,
    /// The `main` or published train base that it was judged against.
    pub main: Option<String>,
}

/// The queue position of a land ask (`doc.lander.judgement.v1` `ask`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ask<'a> {
    pub request: &'a str,
    pub place: usize,
    pub of: usize,
}

/// Whether the head can land, by the prerequisites of a landing alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Lands,
    Waits,
    Fails,
}

impl Answer {
    fn word(self) -> &'static str {
        match self {
            Self::Lands => "lands",
            Self::Waits => "waits",
            Self::Fails => "fails",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Holds,
    Missing,
    Fails,
    /// The judge stopped before this line. The status event says `missing`.
    Unjudged,
}

impl Status {
    /// The word of the status event.
    fn word(self) -> &'static str {
        match self {
            Self::Holds => "holds",
            Self::Missing | Self::Unjudged => "missing",
            Self::Fails => "fails",
        }
    }

    /// The word of `doc.lander.judgement.v1`.
    fn doc_word(self) -> &'static str {
        match self {
            Self::Holds => "holds",
            Self::Missing => "missing",
            Self::Fails => "fails",
            Self::Unjudged => "unjudged",
        }
    }
}

/// Which step asks for the line: joining a train, or landing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Needed {
    pub join: bool,
    pub land: bool,
}

/// What a line still needs, as data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Need {
    /// The chain of turns is to be whole again from this head on.
    Chain { breaks_at: String },
    /// No landing ask is in force yet.
    Ask,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub status: Status,
    pub needed: Needed,
    /// For people. Nothing acts on it.
    pub record: String,
    /// The omission or waiver of the flow that the line rests on.
    pub exception: Option<String>,
    pub needs: Vec<Need>,
}

impl Line {
    /// The record as the status shows it, behind the exception.
    fn shown(&self) -> String {
        match &self.exception {
            None => self.record.clone(),
            Some(why) if self.status == Status::Holds => line(why),
            Some(why) => line(&format!("{why}. {}", self.record)),
        }
    }
}

/// Made by [Self::new] alone, so that the answer is always that of the lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Judgement {
    head: String,
    judged: Basis,
    answer: Answer,
    /// The families that wrote the change, where a review conflicts with them.
    wrote: Option<Vec<String>>,
    lines: [Line; ITEMS.len()],
    /// No override lands this head either.
    gone: bool,
    /// The least tier that is enough on `main`, where the label is missing or below it.
    minimum_tier: Option<u8>,
}

/// The worst of these lines.
fn answer<'a>(lines: impl Iterator<Item = &'a Line>) -> Answer {
    lines.fold(Answer::Lands, |worst, line| match (worst, line.status) {
        (Answer::Fails, _) | (_, Status::Fails) => Answer::Fails,
        (_, Status::Missing | Status::Unjudged) => Answer::Waits,
        (worst, Status::Holds) => worst,
    })
}

/// What the status tells beside the judgement.
pub struct Told<'a> {
    pub ask: &'a LandAsk,
    /// Who brought the owner's word for the ask, and its thread.
    pub word: Option<&'a str>,
    pub units: &'a [GateUnit],
    pub place: (usize, usize),
}

impl Judgement {
    /// `proofs` are the prerequisites of a landing, in the order of [NAMES]. `batch` is
    /// what keeps the head from a train.
    pub fn new(
        head: String,
        judged: Basis,
        wrote: Option<Vec<String>>,
        proofs: [Line; 7],
        batch: Line,
        gone: bool,
        minimum_tier: Option<u8>,
    ) -> Self {
        let answer = answer(proofs.iter());
        let [a, b, c, d, e, f, g] = proofs;
        Self {
            head,
            judged,
            answer,
            wrote,
            lines: [a, b, c, d, e, f, g, batch],
            gone,
            minimum_tier,
        }
    }

    pub fn answer(&self) -> Answer {
        self.answer
    }

    /// The seven prerequisites, and what keeps the head from a train.
    pub fn lines(&self) -> &[Line] {
        &self.lines
    }

    /// `doc.lander.judgement.v1`, its body.
    pub fn document(
        &self,
        repo: &str,
        pr: u64,
        issue: Option<u64>,
        ask: Option<Ask<'_>>,
        serial: u64,
    ) -> Value {
        let lines: Vec<_> = ITEMS
            .iter()
            .zip(&self.lines)
            .map(|(item, l)| {
                let mut row = json!({
                    "name": NAMES[item - 1],
                    "status": l.status.doc_word(),
                    "needed": {
                        "join": l.needed.join,
                        "land": l.needed.land,
                    },
                    "record": line(&l.record),
                    "needs": l.needs,
                });
                if let Some(why) = &l.exception {
                    row["exception"] = json!(line(why));
                }
                row
            })
            .collect();
        let ask = ask.map(|a| {
            json!({
                "request": a.request,
                "place": a.place,
                "of": a.of,
            })
        });
        let mut doc = json!({
            "repo": repo,
            "pr": pr,
            "head": self.head,
            "serial": serial,
            "judged": {
                "through": self.judged.through,
                "rules": self.judged.rules,
                "settings": self.judged.settings,
                "main": self.judged.main,
            },
            "answer": self.answer.word(),
            "ask": ask,
            "wrote": self.wrote,
            "lines": lines,
        });
        if let Some(issue) = issue.filter(|&i| i > 0 && i != pr) {
            doc["issue"] = json!(issue);
        }
        if self.gone {
            doc["gone"] = json!(true);
        }
        if let Some(tier) = self.minimum_tier {
            doc["minimum_tier"] = json!(tier);
        }
        doc
    }

    /// Who asked and when, with the way past what is unmet (#4306) where it can land
    /// this head.
    fn asked(&self, told: &Told<'_>) -> String {
        let ask = told.ask;
        let mut asked = format!("asked {} by {}", utc_stamp(ask.asked_at), ask.request);
        if let Some(word) = told.word {
            asked += &line(&format!(", at the owner's word from {word}"));
        }
        if !self.gone && self.answer != Answer::Lands {
            let (repo, pr, head) = (&ask.repo, ask.pr, &self.head);
            let way = format!(
                ". Past what is unmet: hgl-ai land override merge {repo}#{pr} {head} --reason TEXT"
            );
            // The command stays whole. The end of the owner's thread goes first.
            let room = LINE.saturating_sub(way.len());
            asked = line(&asked).chars().take(room).collect();
            asked += &way;
        }
        line(&asked)
    }

    fn summary(&self, ask: &LandAsk, outcome: Answer) -> String {
        let named = |word: &str| {
            let of = ITEMS.iter().zip(&self.lines);
            let of = of.filter(|(_, l)| l.status.word() == word);
            of.map(|(n, _)| NAMES[n - 1]).collect::<Vec<_>>().join(", ")
        };
        let said = match outcome {
            Answer::Fails => format!("fails: {}", named("fails")),
            Answer::Waits => format!("missing: {}", named("missing")),
            Answer::Lands => "all hold; land singly".into(),
        };
        // Include the result of the review check in the summary once the
        // pull request is known and the review has actually been judged.
        let [pull, review, ..] = &self.lines;
        let why = match review.status {
            _ if pull.status != Status::Holds => Some(pull.shown()),
            Status::Missing | Status::Fails => Some(review.record.clone()),
            Status::Holds | Status::Unjudged => None,
        };
        let said = why.map_or(said.clone(), |why| format!("{said} ({why})"));
        line(&format!(
            "{}#{} at {}: {said}",
            ask.repo,
            ask.pr,
            self.head.get(..12).unwrap_or(&self.head)
        ))
    }

    /// `evt.lander.status.v1`, its body.
    pub fn status(&self, told: &Told<'_>) -> Value {
        let ask = told.ask;
        let row = |item: usize, status: Status, record: String| {
            json!({
                "item":item,
                "name":NAMES[item - 1],
                "status":status.word(),
                "record":record
            })
        };
        let rows = ITEMS.iter().zip(&self.lines);
        let rows = rows.map(|(n, l)| row(*n, l.status, l.shown()));
        let mut lines: Vec<_> = rows.collect();
        lines.insert(ASK - 1, row(ASK, Status::Holds, self.asked(told)));
        // The event has always counted what only keeps the head from a train as well.
        let all = answer(self.lines.iter());
        let outcome = match all {
            Answer::Lands => "ready",
            Answer::Waits => "not_ready",
            Answer::Fails => "fails",
        };
        let mut body = json!({
            "repo":ask.repo,
            "pr":ask.pr,
            "head":self.head,
            "main":self.judged.main,
            "outcome":outcome,
            "summary":self.summary(ask, all),
            "ready_too":[],
            "lines":lines,
            "request":ask.request,
            "queue":{"place":told.place.0,"of":told.place.1}
        });
        if !told.units.is_empty() {
            body["units"] = json!(told.units);
        }
        let breaks = self
            .lines
            .iter()
            .flat_map(|l| &l.needs)
            .find_map(|need| match need {
                Need::Chain { breaks_at } => Some(breaks_at),
                _ => None,
            });
        if let Some(breaks_at) = breaks {
            body["review"] = json!({"breaks_at":breaks_at});
        } else if let Some(wrote) = &self.wrote {
            body["review"] = json!({"wrote":wrote});
        }
        if let Some(tier) = self.minimum_tier {
            body["minimum_tier"] = json!(tier);
        }
        body
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::standing::{Broken, Standing, fails, on};

    const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const MAIN: &str = "cccccccccccccccccccccccccccccccccccccccc";

    fn ask() -> LandAsk {
        LandAsk {
            repo: "demo".into(),
            pr: 40,
            issue: Some(12),
            head: HEAD.into(),
            asked_at: hgl_ai_kit::Time::UNIX_EPOCH,
            request: "land-1".into(),
            revision: 1,
            under_way: false,
        }
    }

    fn body(standing: &Standing, units: &[GateUnit]) -> String {
        let body = standing.status(&ask(), Some(MAIN), units, (1, 2));
        assert!(crate::schema::accepts("evt.lander.status.v1", &body));
        body.to_string()
    }

    fn judged(items: impl IntoIterator<Item = usize>) -> Standing {
        let mut standing = Standing::default();
        for item in items {
            standing.take(item, Ok(()));
        }
        standing
    }

    #[test]
    fn a_head_that_holds_lands_and_its_body_keeps_its_bytes() {
        let standing = judged(1..=7);
        let judgement = standing.judgement(HEAD, Some(MAIN));
        assert_eq!(judgement.answer(), Answer::Lands);
        assert!(judgement.lines().iter().all(|l| l.status == Status::Holds));
        let unit = GateUnit {
            unit: "lander".into(),
            platforms: vec!["linux-x86_64".into()],
        };
        let row = |item: usize, record: &str| {
            let name = NAMES[item - 1];
            format!(r#"{{"item":{item},"name":"{name}","record":"{record}","status":"holds"}}"#)
        };
        let mut rows: Vec<_> = (1..=7).map(|n| row(n, "ok")).collect();
        rows.push(row(8, "asked 19700101T000000Z by land-1"));
        rows.push(row(9, "land singly"));
        let want = format!(
            r#"{{"head":"{HEAD}","lines":[{}],"main":"{MAIN}","outcome":"ready","pr":40,"queue":{{"of":2,"place":1}},"ready_too":[],"repo":"demo","request":"land-1","summary":"demo#40 at aaaaaaaaaaaa: all hold; land singly","units":[{{"platforms":["linux-x86_64"],"unit":"lander"}}]}}"#,
            rows.join(",")
        );
        assert_eq!(body(&standing, &[unit]), want);
    }

    #[test]
    fn the_review_line_says_that_small_points_were_mended() {
        let mut standing = judged(1..=7);
        standing.says(2, &crate::review_judge::show::mended(&"b".repeat(40)));
        let judgement = standing.judgement(HEAD, None);
        assert_eq!(judgement.answer(), Answer::Lands);
        let doc = judgement.document("demo", 40, None, None, 1);
        assert!(crate::schema::accepts("doc.lander.judgement.v1", &doc));
        let review = &doc["lines"][1];
        assert_eq!(review["status"], "holds");
        assert_eq!(
            review["record"],
            "reviewed at bbbbbbbbbbbb, small points mended since"
        );
        assert_eq!(review["needs"], json!([]));
    }

    #[test]
    fn a_broken_chain_is_a_need_and_an_unjudged_line_is_told_as_missing() {
        let mut standing = judged([1]);
        standing.take::<()>(2, Err(Broken("b".repeat(40)).into()));
        let judgement = standing.judgement(HEAD, None);
        assert_eq!(judgement.answer, Answer::Waits);
        assert_eq!(judgement.lines[1].status, Status::Missing);
        let breaks_at = "b".repeat(40);
        assert_eq!(judgement.lines[1].needs, [Need::Chain { breaks_at }]);
        assert_eq!(judgement.lines[2].status, Status::Unjudged);
        assert!(!judgement.lines[4].needed.join && judgement.lines[4].needed.land);
        let told: Value = serde_json::from_str(&body(&standing, &[])).unwrap();
        assert_eq!(told["review"], json!({"breaks_at":"b".repeat(40)}));
        assert_eq!(told["lines"][2]["status"], "missing");
        let why = format!("(the chain of turns breaks at {})", "b".repeat(40));
        assert!(told["summary"].as_str().unwrap().ends_with(&why));
    }

    #[test]
    fn what_only_keeps_a_head_from_a_train_leaves_the_answer_and_not_the_event() {
        let mut standing = judged(1..=7);
        standing.take::<()>(9, Err(on(9, "cannot join")));
        assert!(standing.holds());
        let judgement = standing.judgement(HEAD, None);
        assert_eq!(judgement.answer(), Answer::Lands);
        assert_eq!(judgement.lines()[7].status, Status::Missing);
        let told: Value = serde_json::from_str(&body(&standing, &[])).unwrap();
        assert_eq!(told["outcome"], "not_ready");
        assert!(told["summary"].as_str().unwrap().contains("missing: batch"));
        let asked = told["lines"][7]["record"].as_str().unwrap();
        assert!(!asked.contains("override"), "{asked}");
        standing.take::<()>(7, Err(fails(7, "held")));
        assert_eq!(standing.judgement(HEAD, None).answer(), Answer::Fails);
    }

    #[test]
    fn a_short_head_is_told_whole() {
        let judgement = judged(1..=7).judgement("abc", None);
        let told = judgement.status(&Told {
            ask: &ask(),
            word: None,
            units: &[],
            place: (1, 1),
        });
        assert_eq!(told["summary"], "demo#40 at abc: all hold; land singly");
    }

    #[test]
    fn document_matches_schema_for_lands_waits_and_fails() {
        let mut st = judged(1..=7);
        st.rules = Some(17);
        st.settings = Some("[github.gate.demo]\n".into());
        let doc = st.judgement_at(HEAD, 101, Some(MAIN)).document(
            "demo",
            40,
            Some(12),
            Some(Ask {
                request: "land-1",
                place: 1,
                of: 2,
            }),
            7,
        );
        assert!(crate::schema::accepts("doc.lander.judgement.v1", &doc));
        assert_eq!(doc["serial"], 7);
        assert_eq!(doc["answer"], "lands");
        assert_eq!(doc["judged"]["through"], 101);
        assert_eq!(doc["judged"]["rules"], 17);
        assert_eq!(doc["judged"]["main"], MAIN);
        assert_eq!(doc["issue"], 12);
        assert!(doc.get("gone").is_none());
        assert_eq!(doc["lines"].as_array().unwrap().len(), 8);

        let mut broken = judged([1]);
        broken.take::<()>(2, Err(Broken("d".repeat(40)).into()));
        broken.gone = true;
        let doc = broken
            .judgement_at(HEAD, 102, None)
            .document("demo", 40, None, None, 8);
        assert!(crate::schema::accepts("doc.lander.judgement.v1", &doc));
        assert_eq!(doc["answer"], "waits");
        assert_eq!(doc["ask"], Value::Null);
        assert_eq!(doc["judged"]["rules"], Value::Null);
        assert_eq!(doc["judged"]["settings"], Value::Null);
        assert_eq!(doc["gone"], true);
        assert!(doc.get("issue").is_none());
        assert_eq!(
            doc["lines"][1]["needs"],
            json!([{"chain": {"breaks_at": "d".repeat(40)}}])
        );
        assert_eq!(doc["lines"][2]["status"], "unjudged");
    }

    #[test]
    fn unasked_ready_judgement_sets_ask_null_and_ask_need() {
        let mut st = judged([1, 2, 3, 4, 6, 7]);
        st.take::<()>(5, Err(on(5, "the gate has not been asked")));
        st.mark_no_ask();
        let doc = st
            .judgement_at(HEAD, 105, Some(MAIN))
            .document("demo", 40, Some(12), None, 1);
        assert!(crate::schema::accepts("doc.lander.judgement.v1", &doc));
        assert_eq!(doc["ask"], Value::Null);
        assert_eq!(doc["answer"], "waits");
        assert_eq!(doc["lines"][4]["status"], "missing");
        assert_eq!(doc["lines"][7]["name"], "batch");
        assert_eq!(doc["lines"][7]["status"], "missing");
        assert_eq!(doc["lines"][7]["record"], "land ask: missing");
        assert_eq!(doc["lines"][7]["needs"], json!(["ask"]));

        // When all seven prerequisites hold (e.g. testing not required), batch alone
        // does not change `answer`, while `ask` is still null and `batch` needs `"ask"`.
        let mut ungated = judged(1..=7);
        ungated.mark_no_ask();
        let doc =
            ungated
                .judgement_at(HEAD, 106, Some(MAIN))
                .document("demo", 40, Some(12), None, 2);
        assert!(crate::schema::accepts("doc.lander.judgement.v1", &doc));
        assert_eq!(doc["ask"], Value::Null);
        assert_eq!(doc["answer"], "lands");
        assert_eq!(doc["lines"][7]["status"], "missing");
        assert_eq!(doc["lines"][7]["needs"], json!(["ask"]));
    }
}
