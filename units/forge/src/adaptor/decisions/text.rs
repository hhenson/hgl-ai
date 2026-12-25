//! The comment's text. It says whose words each part holds. Every text of somebody stands
//! in a code block of its own: there the forge takes no `@name` as a mention and no
//! `#n` as a reference, so it notifies nobody and closes nothing, and the words stay as
//! they were written.
use super::{Entry, Figures, Issue};
use hgl_ai_kit::redact::redact;
use serde_json::Value;

/// After the name of an issue that gets no comment.
const FOLLOWED: &str = "in a repository that v3 only follows, so it is not recorded there";

/// `unwritten`: those of `to` that get no comment, as v3 only follows their repository.
pub(super) fn comment(
    entry: &Entry,
    thread: Option<&Value>,
    to: &[Issue],
    unwritten: &[Issue],
    later: Option<&Issue>,
    figures: &Figures,
) -> String {
    let id = if entry.is_decision() {
        &entry.body["thread"]
    } else {
        &entry.body["id"]
    };
    let id = id.as_str().unwrap_or_default();
    let mut page = Page {
        parts: Vec::new(),
        whole: match &figures.console_url {
            Some(url) => format!("[thread {id}](<{url}/#thread/{id}>)"),
            None => format!("thread {id}"),
        },
        quoted: figures.quoted,
        short: figures.short,
    };
    if let Some(later) = later {
        page.say(format!(
            "**This is not the newest word on this decision:** a later one is on {later}, and \
             that one holds."
        ));
    }
    if entry.is_decision() {
        decision(&mut page, entry, thread, to, unwritten);
    } else {
        answer(&mut page, entry, thread);
    }
    if entry.stated.is_none() {
        page.say(match to {
            [now, ..] if unwritten.contains(now) => {
                format!("It states no issue. The rules now put it on {now}, {FOLLOWED}.")
            }
            [now, _, ..] => {
                format!("It states no issue, so it is now recorded on {now}, as the rules say.")
            }
            _ => "It states no issue, so it is recorded here, as the rules say.".into(),
        });
    }
    page.parts.join("\n\n")
}

fn decision(
    page: &mut Page,
    entry: &Entry,
    thread: Option<&Value>,
    to: &[Issue],
    unwritten: &[Issue],
) {
    let body = &entry.body;
    let what = body["what"].as_str().unwrap_or_default();
    let id = ident(&body["id"]);
    let (at, whole) = (date(&entry.time), page.whole.clone());
    page.say(match what {
        "corrected" => format!("**Correction of the owner's decision `{id}`**, {at}, in {whole}."),
        "struck" => format!(
            "**The owner struck the decision `{id}`**, {at}, in {whole}. It no longer holds."
        ),
        _ => format!("**Decision of the owner `{id}`**, {at}, in {whole}."),
    });
    if what == "corrected"
        && let [now, before @ ..] = to
        && !before.is_empty()
    {
        let before = before.iter().filter(|issue| !unwritten.contains(issue));
        let before: Vec<_> = before.map(Issue::to_string).collect();
        let mut moved = Vec::new();
        if !before.is_empty() {
            moved.push(format!("It was recorded on {}.", before.join(" and ")));
        }
        // Else it is only recorded somewhere else, which is said at the end.
        if entry.stated.is_some() {
            moved.push(if unwritten.contains(now) {
                format!("It is now about {now}, {FOLLOWED}.")
            } else {
                format!("It is now about {now}.")
            });
        }
        if !moved.is_empty() {
            page.say(moved.join(" "));
        }
    }
    if body["replaces"].is_object() {
        let replaced = format!(
            "It replaces the decision `{}` of thread {}.",
            ident(&body["replaces"]["id"]),
            ident(&body["replaces"]["thread"])
        );
        page.say(replaced);
    }
    page.title(thread);
    let message = &body["message"];
    if message.is_object() {
        let heading = format!(
            "The owner's own message{}, {}:",
            page.by(&message["handle"]),
            date(&message["at"])
        );
        page.say(heading);
        page.quote(&message["text"]);
    } else {
        page.say("The event has no message of the owner.");
    }
    let line = if what == "struck" {
        "The decision in one line, as it was"
    } else {
        "The decision in one line"
    };
    let intro = if body["by"] == "owner" {
        format!("{line}, in the owner's words:")
    } else {
        format!(
            "{line}, written by {} and **not yet confirmed by the owner**:",
            page.name(&body["by"])
        )
    };
    page.say(intro);
    page.quote(&body["line"]);
}

fn answer(page: &mut Page, entry: &Entry, thread: Option<&Value>) {
    let body = &entry.body;
    let relayed = if body["relayed"] == true {
        " The operator relayed it."
    } else {
        ""
    };
    let heading = format!(
        "**Answer of the owner{}**, {}, in {}.{relayed}",
        page.by(&body["handle"]),
        date(&entry.time),
        page.whole
    );
    page.say(heading);
    if let Some(made) = &entry.made {
        let made = ident(&Value::from(made.as_str()));
        page.say(format!("It is the decision `{made}`."));
    }
    page.title(thread);
    let field = |name: &str| thread.map_or(&Value::Null, |thread| &thread[name]);
    if filled(field("question")) {
        let asked = format!("The question, as {} asked it:", page.name(field("seat")));
        page.say(asked);
        page.quote(field("question"));
    }
    let option = &body["option"];
    let choice = match (body["choice"].as_str(), filled(option)) {
        (Some("accept"), true) => {
            format!(
                "The owner accepted the suggestion, option `{}`.",
                ident(option)
            )
        }
        (Some("accept"), false) => "The owner accepted the suggestion.".into(),
        (Some("option"), _) => format!("The owner took option `{}`.", ident(option)),
        (Some("reject"), _) => "The owner rejected it.".into(),
        _ => "The owner took none of the options, and answered in words.".into(),
    };
    page.say(choice);
    let options = field("options").as_array().into_iter().flatten();
    let taken = options
        .filter(|row| filled(option) && row["label"] == *option)
        .find(|row| filled(&row["line"]));
    if let Some(taken) = taken {
        page.say("That option, in the asker's words:");
        page.short(&taken["line"]);
    }
    for (what, words) in [("answer", &body["text"]), ("note", &body["note"])] {
        if filled(words) {
            page.say(format!("The owner's own words, the {what}:"));
            page.quote(words);
        }
    }
}

struct Page {
    parts: Vec<String>,
    /// Where the whole is.
    whole: String,
    quoted: usize,
    short: usize,
}

impl Page {
    fn say(&mut self, text: impl Into<String>) {
        self.parts.push(text.into());
    }

    fn title(&mut self, thread: Option<&Value>) {
        let title = thread.map_or(&Value::Null, |thread| &thread["title"]);
        if filled(title) {
            self.say("The thread's title:");
            self.short(title);
        }
    }

    fn short(&mut self, words: &Value) {
        self.block(words, self.short.min(self.quoted));
    }

    fn quote(&mut self, words: &Value) {
        self.block(words, self.quoted);
    }

    fn block(&mut self, words: &Value, most: usize) {
        // Masked first: a secret that is cut in two would not be known as one.
        let words = redact(words.as_str().unwrap_or_default());
        let shown: String = words.chars().take(most).collect();
        self.say(fenced(&shown));
        if shown.len() < words.len() {
            self.say(format!("It is cut here. The whole is in {}.", self.whole));
        }
    }

    fn by(&self, handle: &Value) -> String {
        if filled(handle) {
            format!(" ({})", self.name(handle))
        } else {
            String::new()
        }
    }

    /// A name inside a sentence: sanitized and capped at `self.short` characters.
    fn name(&self, words: &Value) -> String {
        sanitize(words, Some(self.short))
    }
}

/// Sanitize an inline identifier without truncating it.
fn ident(words: &Value) -> String {
    sanitize(words, None)
}

/// A name inside a sentence: no character that the forge could read as a mention, a
/// reference or markup. A worker's `impl-demo#12` stays.
fn sanitize(words: &Value, most: Option<usize>) -> String {
    let words = redact(words.as_str().unwrap_or_default());
    let mut name = String::new();
    for c in words.chars().take(most.unwrap_or(usize::MAX)) {
        let inside = c == '#' && name.ends_with(|c: char| c.is_ascii_alphanumeric());
        let plain = c.is_ascii_alphanumeric() || "-_.:".contains(c) || inside;
        name.push(if plain { c } else { '-' });
    }
    if name.is_empty() {
        name.push_str("somebody");
    }
    name
}

/// A quoted code block that nothing in `text` ends.
fn fenced(text: &str) -> String {
    let ticks = text.split(|c: char| c != '`').map(str::len).max();
    let fence = "`".repeat(ticks.unwrap_or_default().max(2) + 1);
    let mut block = format!("> {fence}text\n");
    for line in text.lines() {
        // A lone carriage return would end the line and so the quote.
        let line: String = line
            .chars()
            .map(|c| if hidden(c) { '\u{fffd}' } else { c })
            .collect();
        block += &format!("> {line}\n");
    }
    block + "> " + &fence
}

/// Shown as nothing, or able to show the rest in another order.
fn hidden(c: char) -> bool {
    c != '\t' && c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

fn filled(words: &Value) -> bool {
    words.as_str().is_some_and(|words| !words.trim().is_empty())
}

/// `20261223T155800Z` for a reader.
fn date(stamp: &Value) -> String {
    let stamp = stamp.as_str().unwrap_or_default();
    if stamp.len() != 16 || !stamp.is_ascii() {
        return "at an unknown time".into();
    }
    let part = |from: usize, to: usize| &stamp[from..to];
    format!(
        "{}-{}-{} {}:{} UTC",
        part(0, 4),
        part(4, 6),
        part(6, 8),
        part(9, 11),
        part(11, 13)
    )
}
