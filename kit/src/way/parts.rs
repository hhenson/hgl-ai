//! What an override's record does not hold whole (hgl-ai#2718): a value of a rewrite that
//! is too large for it, which the kit keeps in parts (`override-record.v1` `before_parts`
//! and `after_parts`, `override-part.v1`), and what a request has over a bound of
//! `override.v2` (`cut`). The figures are those contracts'.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Changed, Override, Record};
use crate::adaptor::stamp::sha256_hex;
use crate::hub::{Hub, HubError, Result};

/// The bytes that one part holds at most, before base64 (`override-part.v1` `data`).
pub(crate) const PART_BYTES: usize = 786_432;
/// The bounds of `override.v2`: characters of a way and of a reason, and bytes of an item
/// as JSON. The record of a refusal gives its reason as many characters as the request's.
const WAY: usize = 64;
const REASON: usize = 4096;
const ITEM: usize = 16_384;
/// The bounds of a record's `set_aside`: its entries, and the characters of one.
const ENTRIES: usize = 64;
const ENTRY: usize = 256;

/// Which of the two values of a rewrite.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Before,
    After,
}

impl Side {
    fn as_str(self) -> &'static str {
        match self {
            Self::Before => "before",
            Self::After => "after",
        }
    }
}

/// A value that is kept in parts: the digest and the length of its JSON text, and how many
/// parts hold it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InParts {
    pub sha256: String,
    pub bytes: u64,
    pub parts: u64,
}

/// `doc.<unit>.override-part.<request>.<side>.<n>` (`override-part.v1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Part {
    pub request: String,
    pub side: Side,
    pub part: u64,
    /// Its bytes of the value's JSON text, in base64.
    pub data: String,
}

impl Part {
    pub(crate) fn name(unit: &str, request: &str, side: Side, part: u64) -> String {
        let side = side.as_str();
        format!("doc.{unit}.override-part.{request}.{side}.{part}")
    }

    /// The parts of `text`, the JSON text of the value `side` of `request`.
    pub(crate) fn split(request: &str, side: Side, text: &str) -> (InParts, Vec<Self>) {
        let parts: Vec<_> = (1..)
            .zip(text.as_bytes().chunks(PART_BYTES))
            .map(|(part, bytes)| Self {
                request: request.to_owned(),
                side,
                part,
                data: encode(bytes),
            })
            .collect();
        let whole = InParts {
            sha256: sha256_hex(text.as_bytes()),
            bytes: text.len() as u64,
            parts: parts.len() as u64,
        };
        (whole, parts)
    }
}

impl Changed {
    /// The value `side` where it is inline, and where the record says that it is in parts.
    pub(crate) fn side(&mut self, side: Side) -> (&mut Option<Value>, &mut Option<Box<InParts>>) {
        match side {
            Side::Before => (&mut self.before, &mut self.before_parts),
            Side::After => (&mut self.after, &mut self.after_parts),
        }
    }

    /// As much of `set_aside` as a record can have, so that no work that was done goes
    /// without its record. The last entry says what is left out and what is cut.
    pub(crate) fn bound(&mut self) {
        let long = |s: &String| s.chars().count() > ENTRY;
        let all = self.set_aside.len();
        if all <= ENTRIES && !self.set_aside.iter().any(long) {
            return;
        }
        self.set_aside.truncate(ENTRIES - 1);
        let (left, cut) = (
            all - self.set_aside.len(),
            self.set_aside.iter().filter(|s| long(s)).count(),
        );
        for entry in &mut self.set_aside {
            *entry = first(entry, ENTRY);
        }
        self.set_aside.push(format!(
            "{left} more, and {cut} cut here at {ENTRY} characters"
        ));
    }
}

impl Record {
    /// The value `side` of a rewrite, whole: inline, or joined from its parts under `unit`,
    /// whose record this is. `None`: the record has none. One that is not what the record's
    /// digest and length say is [`HubError::Invalid`], and so is one of a record that has it
    /// both ways.
    pub async fn value(&self, hub: &dyn Hub, unit: &str, side: Side) -> Result<Option<Value>> {
        let (inline, parts) = match side {
            Side::Before => (&self.changed.before, &self.changed.before_parts),
            Side::After => (&self.changed.after, &self.changed.after_parts),
        };
        let unreadable = |why: String| {
            let (request, side) = (&self.request, side.as_str());
            HubError::Invalid(format!("the value {side} of override {request}: {why}"))
        };
        let whole = match (inline, parts) {
            (Some(_), Some(_)) => return Err(unreadable("it is inline and in parts".into())),
            (inline, None) => return Ok(inline.clone()),
            (None, Some(whole)) => whole,
        };
        let mut text = Vec::new();
        for n in 1..=whole.parts {
            let name = Part::name(unit, &self.request, side, n);
            let doc = hub.doc_get(&name).await?;
            let doc = doc.ok_or_else(|| unreadable(format!("part {n} is missing")))?;
            let part = serde_json::from_value::<Part>(doc.value).ok();
            let part = part.filter(|p| {
                (p.request.as_str(), p.side, p.part) == (self.request.as_str(), side, n)
            });
            let part = part.ok_or_else(|| unreadable(format!("{name} holds another part")))?;
            let bytes = Some(&part.data)
                .filter(|data| data.len() <= PART_BYTES / 3 * 4)
                .and_then(|data| decode(data))
                .ok_or_else(|| unreadable(format!("part {n} does not decode")))?;
            text.extend(bytes);
            if text.len() as u64 > whole.bytes {
                break;
            }
        }
        if text.len() as u64 != whole.bytes || sha256_hex(&text) != whole.sha256 {
            return Err(unreadable("its parts are not of its digest".into()));
        }
        serde_json::from_slice(&text)
            .map(Some)
            .map_err(|e| unreadable(e.to_string()))
    }

    /// Cut a refusal's record to what always fits an event and a document.
    pub(crate) fn bound(&mut self, over: Option<Cut>) {
        self.refusal = self.refusal.as_deref().map(short_refusal);
        let Some(over) = over else { return };
        self.way = short_way(&self.way);
        self.reason = first(&self.reason, REASON);
        if over.item.is_some() {
            self.item.extra.clear();
        }
        self.changed.cut = Some(Box::new(over));
    }
}

/// Each field of a request that the record of its refusal does not hold whole.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cut {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub way: Option<Whole>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<Whole>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<Whole>,
}

/// The length and the digest of what a request gave.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Whole {
    pub bytes: u64,
    pub sha256: String,
}

impl Whole {
    fn of(text: &str) -> Self {
        Self {
            bytes: text.len() as u64,
            sha256: sha256_hex(text.as_bytes()),
        }
    }
}

impl Override {
    /// What of it is over a bound of `override.v2`. `None`: nothing.
    pub(crate) fn over(&self) -> Option<Cut> {
        let long = |s: &str, most| (s.chars().count() > most).then(|| Whole::of(s));
        // A `Value` has the keys of each object in their order, and its text no white space.
        let item = serde_json::to_value(&self.item).expect("an item is JSON");
        let item = item.to_string();
        let cut = Cut {
            way: long(&self.way, WAY),
            reason: long(&self.reason, REASON),
            item: (item.len() > ITEM).then(|| Whole::of(&item)),
        };
        (cut != Cut::default()).then_some(cut)
    }
}

impl Cut {
    /// Why a request with it is refused.
    pub(crate) fn why(&self) -> String {
        let over = [
            (&self.way, format!("its way is over {WAY} characters")),
            (
                &self.reason,
                format!("its reason is over {REASON} characters"),
            ),
            (&self.item, format!("its item is over {ITEM} bytes")),
        ];
        let over = over.into_iter().filter(|(cut, _)| cut.is_some());
        over.map(|(_, why)| why).collect::<Vec<_>>().join(", ")
    }
}

fn first(s: &str, most: usize) -> String {
    s.chars().take(most).collect()
}

/// A way's name as a refusal's record has it.
pub(crate) fn short_way(way: &str) -> String {
    first(way, WAY)
}

/// A refusal as its record has it.
pub(crate) fn short_refusal(why: &str) -> String {
    first(why, REASON)
}

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Base64 with its padding (RFC 4648, section 4).
pub(crate) fn encode(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for three in bytes.chunks(3) {
        let mut group = [0; 3];
        group[..three.len()].copy_from_slice(three);
        let bits = u32::from_be_bytes([0, group[0], group[1], group[2]]);
        for n in 0..4 {
            text.push(match n <= three.len() {
                true => char::from(BASE64[(bits >> (18 - 6 * n)) as usize & 63]),
                false => '=',
            });
        }
    }
    text
}

/// Read it strictly: whole groups, padding at the end alone, unused bits zero.
pub(crate) fn decode(text: &str) -> Option<Vec<u8>> {
    let text = text.as_bytes();
    let padding = text.iter().rev().take_while(|c| **c == b'=').count();
    if text.is_empty() || !text.len().is_multiple_of(4) || padding > 2 {
        return None;
    }
    let mut bytes = Vec::with_capacity(text.len() / 4 * 3);
    let (mut bits, mut held) = (0u32, 0);
    for c in &text[..text.len() - padding] {
        let six = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        bits = bits << 6 | u32::from(six);
        held += 6;
        if held >= 8 {
            held -= 8;
            bytes.push((bits >> held) as u8);
            bits &= (1 << held) - 1;
        }
    }
    (bits == 0).then_some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The vectors of RFC 4648, section 10, and texts that only a lax reader takes.
    #[test]
    fn base64_is_written_with_padding_and_read_strictly() {
        for (bytes, text) in [
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(encode(bytes.as_bytes()), text);
            assert_eq!(decode(text).unwrap(), bytes.as_bytes());
        }
        let all: Vec<u8> = (0..=255).collect();
        assert_eq!(decode(&encode(&all)).unwrap(), all);
        for bad in [
            "", "Zg", "Zg=", "Z===", "====", "Zg==Zg==", "Zm9v\n", "Zm-v", "AB==", "AAB=",
        ] {
            assert_eq!(decode(bad), None, "{bad}");
        }
    }

    /// The parts of the contract's own examples: their record's digest holds.
    #[test]
    fn the_contracts_parts_are_as_the_kit_cuts_them() {
        let dir = crate::testing::data::contracts().join("common");
        let read = |name: &str| -> Value {
            serde_json::from_slice(&std::fs::read(dir.join(name)).unwrap()).unwrap()
        };
        let parts = [1, 2].map(|n| {
            let part = read(&format!("override-part.v1.examples/ok/before-{n}.json"));
            serde_json::from_value::<Part>(part).unwrap()
        });
        let text: Vec<u8> = parts
            .iter()
            .flat_map(|p| decode(&p.data).unwrap())
            .collect();
        let record = read("override-record.v1.examples/ok/rewrite-before-in-parts.json");
        let record: Record = serde_json::from_value(record["body"].clone()).unwrap();
        let (mut whole, own) = Part::split(&record.request, Side::Before, &{
            String::from_utf8(text).unwrap()
        });
        // Each is within the bound; this one text fits one part.
        assert_eq!(own.len(), 1);
        whole.parts = 2;
        assert_eq!(record.changed.before_parts, Some(Box::new(whole)));
    }

    #[test]
    fn a_request_is_over_a_bound_by_its_characters_and_its_items_bytes() {
        let over = |way: usize, reason: usize, more: usize| {
            let mut item = json!({ "id": "m", "z": { "b": 1, "a": "" } });
            let text = item.to_string().len();
            item["z"]["a"] = json!("x".repeat(more - text));
            let ov: Override = serde_json::from_value(json!({ "way": "w".repeat(way),
                "item": item, "reason": "\u{e9}".repeat(reason) }))
            .unwrap();
            ov.over()
        };
        assert_eq!(over(64, 4096, 16_384), None);
        let cut = over(65, 4097, 16_385).unwrap();
        let bytes = [&cut.way, &cut.reason, &cut.item].map(|c| c.as_ref().unwrap().bytes);
        assert_eq!(bytes, [65, 2 * 4097, 16_385]);
        assert_eq!(
            cut.why(),
            "its way is over 64 characters, its reason is over 4096 characters, \
             its item is over 16384 bytes"
        );
        // Its keys are in order at each depth, whatever the request's order.
        let text = format!(
            r#"{{"id":"m","z":{{"a":"{}","b":1}}}}"#,
            "x".repeat(16_385 - 29)
        );
        assert_eq!(cut.item, Some(Whole::of(&text)));
        assert_eq!(
            over(1, 4097, 40).unwrap().why(),
            "its reason is over 4096 characters"
        );
    }

    #[test]
    fn a_long_set_aside_says_what_its_record_lacks() {
        let mut few = Changed {
            set_aside: vec!["\u{e9}".repeat(ENTRY); ENTRIES],
            ..Changed::default()
        };
        let was = few.clone();
        few.bound();
        assert_eq!(few, was);
        few.set_aside[1].push('x');
        few.set_aside.push("last".into());
        few.bound();
        assert_eq!(few.set_aside.len(), ENTRIES);
        assert_eq!(few.set_aside[1], was.set_aside[1]);
        assert_eq!(
            few.set_aside[63],
            "2 more, and 1 cut here at 256 characters"
        );
    }
}
