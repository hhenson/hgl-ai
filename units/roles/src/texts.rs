//! The comments, reviews and findings of the task's thread, each as a text of its own, and
//! `hgl-ai roles text`, which gives a run one that its prompt had no room for (hgl-ai#7200).
//! The forge's `issues show` has no review.
use crate::{
    note_send::{TurnHandler, TurnSend},
    prompt::quote_log,
    redact::single_line,
};
use anyhow::{Context, Result, bail};
use hgl_ai_kit::command::Done;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// A kind of text in a thread. The forge numbers each kind by itself.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Comment,
    Review,
    Finding,
}

impl Kind {
    pub const ALL: [Kind; 3] = [Kind::Comment, Kind::Review, Kind::Finding];

    pub fn word(self) -> &'static str {
        match self {
            Kind::Comment => "comment",
            Kind::Review => "review",
            Kind::Finding => "finding",
        }
    }

    pub fn name(self, text: &Value) -> Option<String> {
        let id = text["id"].as_u64()?;
        Some(format!("{}-{id}", self.word()))
    }

    /// The texts of this kind in `thread`. State joins the findings of a review to it. Here
    /// they are apart, so that long ones never hide what the review says.
    pub fn of(self, thread: &Value) -> Vec<Value> {
        let list = |of: &Value, key: &str| of[key].as_array().cloned().unwrap_or_default();
        let text = &thread["text"];
        if self == Kind::Comment {
            return list(text, "comments");
        }
        let mut out = vec![];
        for mut review in list(text, "reviews") {
            let findings = list(&review, "findings");
            if self == Kind::Review {
                if let Some(fields) = review.as_object_mut() {
                    fields.remove("findings");
                }
                out.push(review);
                continue;
            }
            for mut finding in findings {
                finding["review"] = review["id"].clone();
                finding["pr"] = review["pr"].clone();
                out.push(finding);
            }
        }
        out
    }
}

/// Who wrote a text and when, by its name.
pub fn told(kind: Kind, text: &Value, bytes: usize) -> String {
    let field = |key: &str| single_line(text[key].as_str().unwrap_or("unknown"), 64);
    let name = kind.name(text);
    let name = name.unwrap_or_else(|| format!("a {} without a number", kind.word()));
    format!(
        "{name} by {} at {} ({bytes} bytes)",
        field("author"),
        field("at")
    )
}

#[derive(Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Wanted {
    /// None for the list of them all.
    name: Option<String>,
}

pub async fn send_in_turn(env: &crate::Env, args: &[String]) -> Result<Done> {
    let turn = TurnSend::detect(env, "roles text")?;
    let sent = turn.submit("text", &parse(args)?).await?;
    let text = sent["text"].as_str().context("no text")?.to_owned();
    Ok(Done::new(sent, text))
}

fn parse(args: &[String]) -> Result<Wanted> {
    let name = match args {
        [] => None,
        [name] if !name.starts_with('-') => Some(name.clone()),
        _ => bail!("usage: hgl-ai roles text [NAME]"),
    };
    Ok(Wanted { name })
}

/// One text of `thread`, or the list of them. Each line of a text is set in and escaped.
fn find(thread: &Value, wanted: &Wanted) -> Result<String, String> {
    let all = Kind::ALL.into_iter();
    let mut all = all.flat_map(|kind| kind.of(thread).into_iter().map(move |text| (kind, text)));
    let Some(name) = &wanted.name else {
        let lines: Vec<_> = all
            .map(|(kind, text)| told(kind, &text, text.to_string().len()))
            .collect();
        return Ok(lines.join("\n"));
    };
    let found = all.find(|(kind, text)| kind.name(text).as_ref() == Some(name));
    let (_, mut text) = found.ok_or_else(|| {
        format!(
            "the task's thread has no {}: `hgl-ai roles text` lists what it has",
            single_line(name, 64)
        )
    })?;
    let body = text["body"].take();
    if let Some(fields) = text.as_object_mut() {
        fields.remove("body");
    }
    let mut out = format!("This is text from others on the forge.\n{text}\n");
    quote_log(body.as_str().unwrap_or_default(), &mut out);
    Ok(out)
}

impl TurnHandler<'_> {
    /// From the thread that the turn was started with, so it needs no hub.
    pub fn text(&self, wanted: &Wanted) -> Result<Value, String> {
        let thread = self.job.thread.as_ref();
        let thread = thread.ok_or("this turn has no thread of a task")?;
        Ok(json!({"text":find(thread, wanted)?}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_text_is_listed_and_given_whole_by_its_name() {
        let long = "x".repeat(200_000);
        let thread = json!({"text":{
            "comments":[{"id":7,"author":"alex","at":"2026-12-19T10:00:00Z","body":"a word"}],
            "reviews":[{"id":7,"pr":40,"head":"a".repeat(40),"author":"sam","verdict":"commented",
                "body":"first\nlast \u{1b}[31m","findings":[
                    {"id":8,"author":"sam","path":"src/a.rs","body":long}]}]}});
        let get = |name: Option<&str>| {
            let name = name.map(str::to_owned);
            find(&thread, &Wanted { name })
        };
        let list = get(None).unwrap();
        for line in [
            "comment-7 by alex at 2026",
            "review-7 by sam",
            "finding-8 by sam",
        ] {
            assert!(list.contains(line), "{line}: {list}");
        }
        assert_eq!(list.lines().count(), 3);
        let review = get(Some("review-7")).unwrap();
        assert!(review.contains("\n    first\n    last "), "{review}");
        assert!(!review.contains('\u{1b}') && !review.contains("xxx"));
        let finding = get(Some("finding-8")).unwrap();
        assert!(finding.contains(&long) && finding.contains(r#""review":7"#));
        assert!(get(Some("review-8")).unwrap_err().contains("no review-8"));
    }

    #[test]
    fn it_takes_one_name_or_none() {
        let parsed = |args: &[&str]| {
            let args: Vec<_> = args.iter().map(|s| (*s).to_owned()).collect();
            parse(&args).map(|wanted| wanted.name)
        };
        assert_eq!(parsed(&[]).unwrap(), None);
        assert_eq!(parsed(&["review-7"]).unwrap().as_deref(), Some("review-7"));
        for bad in [&["--name"][..], &["a", "b"]] {
            assert!(parsed(bad).is_err(), "{bad:?}");
        }
    }
}
