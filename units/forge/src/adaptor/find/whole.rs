//! One issue with its whole text, in parts where one answer does not hold it. `next` names
//! the place where the part ends, and has a digest of the texts up to there: where one of
//! them changed since, the reader starts again.
use super::files::{Item, Text};
use crate::fact::digest;
use serde_json::{Value, json};

/// A place in the texts: which one, and the byte in it.
type Place = (usize, usize);

/// The issue's own text and then its comments, each with its ID.
fn texts(item: &Item) -> Vec<(Option<u64>, &Text)> {
    let comments = item.comments.iter().map(|c| (Some(c.id), &c.text));
    [(None, &item.text)].into_iter().chain(comments).collect()
}

/// Of the texts that were given up to this place. One that was cut there counts whole: its
/// parts have to be of one text.
fn given(texts: &[(Option<u64>, &Text)], (text, byte): Place) -> String {
    let whole = text + usize::from(byte > 0);
    let given = texts.iter().take(whole);
    let given: Vec<_> = given.map(|(id, text)| (id, &text.body)).collect();
    digest(&given)[..16].to_owned()
}

/// The bytes of `s` from its start that take at most `room` bytes in JSON.
fn fitting(s: &str, room: usize) -> usize {
    let mut size = 0;
    let over = s.char_indices().find(|(_, c)| {
        size += match c {
            '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
            c if *c < ' ' => 6,
            c => c.len_utf8(),
        };
        size > room
    });
    over.map_or(s.len(), |(at, _)| at)
}

/// The place that `after` names, `<fields>-<digest>-<text>-<byte>`.
fn read_next(
    after: &str,
    fields: &str,
    texts: &[(Option<u64>, &Text)],
) -> Result<Place, &'static str> {
    const OTHER: &str = "`after` is not the `next` of this issue";
    let parts: Vec<&str> = after.split('-').collect();
    let [of, known, text, byte] = parts[..] else {
        return Err(OTHER);
    };
    let (Ok(text), Ok(byte)) = (text.parse::<usize>(), byte.parse::<usize>()) else {
        return Err(OTHER);
    };
    if of != fields {
        return Err(OTHER);
    }
    let place = (text, byte);
    let there = texts
        .get(text)
        .is_some_and(|(_, t)| t.body.is_char_boundary(byte));
    if !there || given(texts, place) != known {
        return Err(
            "a text that was given already has changed: read the issue again without `after`",
        );
    }
    Ok(place)
}

/// The part of the issue from `after` on, and the `next` of it where there is more.
pub(super) fn part(
    repo: &str,
    item: &Item,
    fields: &str,
    after: Option<&str>,
    answer_bytes: usize,
) -> Result<(Value, Option<String>), &'static str> {
    let texts = texts(item);
    let (first, mut byte) = match after {
        Some(after) => read_next(after, fields, &texts)?,
        None => (0, 0),
    };
    let mut issue = json!({ "repo": repo, "issue": item.number, "title": item.title,
        "state": item.state, "labels": item.labels, "created_at": item.created_at,
        "updated_at": item.updated_at });
    // Whatever the labels are, there is room for some text, so that a reader goes on.
    let room = answer_bytes.saturating_sub(issue.to_string().len());
    let mut room = room.max(answer_bytes / 2);
    let (mut shown, mut end) = (Vec::new(), None);
    for (n, (id, text)) in texts.iter().enumerate().skip(first) {
        let rest = &text.body[byte..];
        let mut row = json!({ "text": "", "goes_on": true });
        if let Some(id) = id {
            row["comment"] = json!(id);
        }
        for (field, known) in [("by", &text.by), ("at", &text.at)] {
            if let Some(known) = known {
                row[field] = json!(known);
            }
        }
        let head = row.to_string().len() + 1;
        let mut fits = fitting(rest, room.saturating_sub(head));
        if head > room || fits == 0 && !rest.is_empty() {
            if !shown.is_empty() {
                end = Some((n, byte));
                break;
            }
            fits = rest.chars().next().map_or(0, char::len_utf8);
        }
        row["text"] = json!(rest[..fits]);
        if fits < rest.len() {
            shown.push(row);
            end = Some((n, byte + fits));
            break;
        }
        if let Some(row) = row.as_object_mut() {
            row.remove("goes_on");
        }
        room -= (row.to_string().len() + 1).min(room);
        shown.push(row);
        byte = 0;
    }
    issue["texts"] = json!(shown);
    let next = end.map(|(text, byte)| {
        let given = given(&texts, (text, byte));
        format!("{fields}-{given}-{text}-{byte}")
    });
    Ok((issue, next))
}
