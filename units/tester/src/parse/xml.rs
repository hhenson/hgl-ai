use std::borrow::Cow;
use std::ops::Range;
use std::sync::LazyLock;

use regex::Regex;

static ENTITY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"&(?:lt|gt|amp|quot|apos|#[0-9]+|#x[0-9A-Fa-f]+);").expect("XML entity pattern")
});

fn entities(s: &str) -> impl Iterator<Item = (Range<usize>, char)> + '_ {
    ENTITY.find_iter(s).filter_map(|m| {
        let entity = &s[m.start() + 1..m.end() - 1];
        let ch = match entity {
            "lt" => '<',
            "gt" => '>',
            "amp" => '&',
            "quot" => '"',
            "apos" => '\'',
            _ if entity.starts_with("#x") => {
                char::from_u32(u32::from_str_radix(&entity[2..], 16).ok()?)?
            }
            _ => char::from_u32(entity[1..].parse().ok()?)?,
        };
        Some((m.range(), ch))
    })
}

pub(crate) fn unescape(s: &str) -> Cow<'_, str> {
    let mut entities = entities(s).peekable();
    if entities.peek().is_none() {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len());
    let mut start = 0;
    for (entity, ch) in entities {
        out.push_str(&s[start..entity.start]);
        out.push(ch);
        start = entity.end;
    }
    out.push_str(&s[start..]);
    Cow::Owned(out)
}

/// Translate increasing UTF-8 character boundaries in the decoded view to the
/// serialized XML. A match touching a decoded entity covers its entire spelling.
pub(crate) fn original_offsets(s: &str) -> impl FnMut(usize) -> usize + '_ {
    let mut entities = entities(s).peekable();
    let mut removed = 0;
    move |offset| {
        while let Some((span, ch)) = entities.peek() {
            let shrinkage = span.len() - ch.len_utf8();
            if offset < span.end - removed - shrinkage {
                break;
            }
            removed += shrinkage;
            entities.next();
        }
        offset + removed
    }
}
