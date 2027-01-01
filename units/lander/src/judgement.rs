//! What was judged of one head, as a value: pure, without I/O.
//! The body of `evt.lander.status.v1` is rendered from it alone, with what is known of
//! the ask.
use crate::{
    journal::GateUnit,
    queue::LandAsk,
    standing::{LINE, NAMES, line},
};
use hgl_ai_kit::clock::utc_stamp;
use serde_json::{Value, json};

/// The item that tells of the ask itself. It is no part of a judgement.
const ASK: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Lands,
    Waits,
    Fails,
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
}

/// Which step asks for the line: joining a train, or landing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Needed {
    pub join: bool,
    pub land: bool,
}

/// What a line still needs, as data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Need {
    /// The chain of turns is to be whole again from this head on.
    Chain { breaks_at: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    /// Its number in [NAMES], from 1.
    pub item: usize,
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Judgement {
    pub head: String,
    /// The `main` that it was judged against.
    pub main: Option<String>,
    pub answer: Answer,
    /// The families that wrote the change, where a review conflicts with them.
    pub wrote: Option<Vec<String>>,
    /// Each item but the ask, in order.
    pub lines: Vec<Line>,
    /// No override lands this head either.
    pub gone: bool,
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
    pub fn new(
        head: String,
        main: Option<String>,
        wrote: Option<Vec<String>>,
        lines: Vec<Line>,
        gone: bool,
    ) -> Self {
        let any = |status| lines.iter().any(|l| l.status == status);
        let answer = if any(Status::Fails) {
            Answer::Fails
        } else if any(Status::Missing) || any(Status::Unjudged) {
            Answer::Waits
        } else {
            Answer::Lands
        };
        Self {
            head,
            main,
            answer,
            wrote,
            lines,
            gone,
        }
    }

    fn line(&self, item: usize) -> Option<&Line> {
        self.lines.iter().find(|l| l.item == item)
    }

    /// Who asked and when, with the way past what is unmet (#4306) where it can land
    /// this head.
    fn asked(&self, told: &Told<'_>) -> String {
        let ask = told.ask;
        let mut asked = format!("asked {} by {}", utc_stamp(ask.asked_at), ask.request);
        if let Some(word) = told.word {
            asked += &line(&format!(", at the owner's word from {word}"));
        }
        let unmet = |l: &Line| l.item < ASK && l.status != Status::Holds;
        if !self.gone && self.lines.iter().any(unmet) {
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

    fn summary(&self, ask: &LandAsk) -> String {
        let named = |word: &str| {
            let of = self.lines.iter().filter(|l| l.status.word() == word);
            of.map(|l| NAMES[l.item - 1]).collect::<Vec<_>>().join(", ")
        };
        let said = match self.answer {
            Answer::Fails => format!("fails: {}", named("fails")),
            Answer::Waits => format!("missing: {}", named("missing")),
            Answer::Lands => "all hold; land singly".into(),
        };
        // Include the result of the review check in the summary once the
        // pull request is known and the review has actually been judged.
        let why = match (self.line(1), self.line(2)) {
            (Some(pull), _) if pull.status != Status::Holds => Some(pull.shown()),
            (_, Some(review)) if matches!(review.status, Status::Missing | Status::Fails) => {
                Some(review.record.clone())
            }
            _ => None,
        };
        let said = why.map_or(said.clone(), |why| format!("{said} ({why})"));
        line(&format!(
            "{}#{} at {}: {said}",
            ask.repo,
            ask.pr,
            &self.head[..12]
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
        let rows = self.lines.iter().map(|l| row(l.item, l.status, l.shown()));
        let mut lines: Vec<_> = rows.collect();
        lines.insert(ASK - 1, row(ASK, Status::Holds, self.asked(told)));
        let outcome = match self.answer {
            Answer::Lands => "ready",
            Answer::Waits => "not_ready",
            Answer::Fails => "fails",
        };
        let mut body = json!({
            "repo":ask.repo,
            "pr":ask.pr,
            "head":self.head,
            "main":self.main,
            "outcome":outcome,
            "summary":self.summary(ask),
            "ready_too":[],
            "lines":lines,
            "request":ask.request,
            "queue":{"place":told.place.0,"of":told.place.1}
        });
        if !told.units.is_empty() {
            body["units"] = json!(told.units);
        }
        let breaks = self.lines.iter().flat_map(|l| &l.needs).next();
        if let Some(Need::Chain { breaks_at }) = breaks {
            body["review"] = json!({"breaks_at":breaks_at});
        } else if let Some(wrote) = &self.wrote {
            body["review"] = json!({"wrote":wrote});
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
        assert_eq!(judgement.answer, Answer::Lands);
        assert!(judgement.lines.iter().all(|l| l.status == Status::Holds));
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
    fn a_line_that_fails_or_keeps_it_from_a_train_decides_the_answer() {
        let mut standing = judged(1..=7);
        standing.take::<()>(9, Err(on(9, "cannot join")));
        let judgement = standing.judgement(HEAD, None);
        assert_eq!(judgement.answer, Answer::Waits);
        // What is set aside is a prerequisite, and a train is none.
        let told: Value = serde_json::from_str(&body(&standing, &[])).unwrap();
        let asked = told["lines"][7]["record"].as_str().unwrap();
        assert!(!asked.contains("override"), "{asked}");
        standing.take::<()>(7, Err(fails(7, "held")));
        assert_eq!(standing.judgement(HEAD, None).answer, Answer::Fails);
    }
}
