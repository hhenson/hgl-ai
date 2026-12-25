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

const TOO_SMALL: &str = "the issue does not fit in [forge.find] answer_bytes: raise answer_bytes";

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

/// The part of the issue from `after` on, encoded whole within `answer_bytes`.
pub(super) fn part(
    repo: &str,
    item: &Item,
    fields: &str,
    after: Option<&str>,
    as_of: String,
    filling: bool,
    answer_bytes: usize,
) -> Result<Value, String> {
    let texts = texts(item);
    let (first, mut byte) = match after {
        Some(after) => read_next(after, fields, &texts)?,
        None => (0, 0),
    };
    let issue = json!({
        "repo": repo,
        "issue": item.number,
        "title": item.title,
        "state": item.state,
        "labels": item.labels,
        "created_at": item.created_at,
        "updated_at": item.updated_at,
        "texts": [],
    });
    let mut value = json!({ "issue": issue, "as_of": as_of });
    if filling {
        value["filling"] = json!(true);
    }
    let base_len = value.to_string().len();
    let next_len = |text_idx: usize, byte_pos: usize| {
        let cursor = format!("{fields}-{}-{text_idx}-{byte_pos}", "0".repeat(16));
        r#","next":"#.len() + json!(cursor).to_string().len()
    };
    let (mut shown, mut end, mut used) = (Vec::new(), None, 0);
    for (n, (id, text)) in texts.iter().enumerate().skip(first) {
        let rest = &text.body[byte..];
        let is_last = n + 1 == texts.len();
        let sep = usize::from(!shown.is_empty());
        let mut row = json!({ "text": "" });
        if let Some(id) = id {
            row["comment"] = json!(id);
        }
        for (field, known) in [("by", &text.by), ("at", &text.at)] {
            if let Some(known) = known {
                row[field] = json!(known);
            }
        }
        let whole_head = row.to_string().len();
        let whole_next = if is_last { 0 } else { next_len(n + 1, 0) };
        let whole_needed = base_len + used + sep + whole_head + whole_next;
        let fits_all = whole_needed <= answer_bytes
            && fitting(rest, answer_bytes - whole_needed) == rest.len();
        if fits_all {
            row["text"] = json!(rest);
            used += sep + row.to_string().len();
            shown.push(row);
            byte = 0;
            continue;
        }
        if rest.is_empty() {
            if !shown.is_empty() {
                end = Some((n, byte));
                break;
            }
            return Err(TOO_SMALL.into());
        }
        row["goes_on"] = json!(true);
        let split_head = row.to_string().len();
        let min_needed = base_len + used + sep + split_head + next_len(n, byte + 1);
        let mut fits = if min_needed <= answer_bytes {
            fitting(rest, answer_bytes - min_needed)
        } else {
            0
        };
        while fits > 0 {
            let needed = base_len + used + sep + split_head + next_len(n, byte + fits);
            let next_fits = fitting(rest, answer_bytes.saturating_sub(needed));
            if next_fits == fits {
                break;
            }
            fits = next_fits;
        }
        if fits == 0 {
            if !shown.is_empty() {
                end = Some((n, byte));
                break;
            }
            return Err(TOO_SMALL.into());
        }
        row["text"] = json!(&rest[..fits]);
        shown.push(row);
        end = Some((n, byte + fits));
        break;
    }
    value["issue"]["texts"] = json!(shown);
    if let Some((text, byte)) = end {
        let given = given(&texts, (text, byte));
        value["next"] = json!(format!("{fields}-{given}-{text}-{byte}"));
    }
    if value.to_string().len() > answer_bytes {
        return Err(TOO_SMALL.into());
    }
    Ok(value)
}
