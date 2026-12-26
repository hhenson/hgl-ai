//! Wire types for `doc.owner.thread.v1` and `req.owner.answer.v2`, moved from
//! v2's `crates/owner/src/model.rs` and adapted to v3's contract schemas.

use std::borrow::Cow;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

pub const OWNER: &str = "owner";
pub const OPERATOR: &str = "operator";

/// The agent's text an answer summary quotes, at most (bytes).
pub const QUOTE_MAX: usize = 256 << 10;

const CLIPPED: &str = " [... shortened; `hgl-ai thread show` reads it whole]";

macro_rules! word_enum {
    ($(#[$m:meta])* $name:ident, $what:literal, { $($var:ident => $s:literal),+ $(,)? }) => {
        $(#[$m])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(rename_all = "lowercase")]
        pub enum $name { $($var),+ }
        impl $name {
            pub fn as_str(self) -> &'static str { match self { $($name::$var => $s),+ } }
        }
        impl FromStr for $name {
            type Err = String;
            fn from_str(s: &str) -> Result<Self, String> {
                match s { $($s => Ok($name::$var),)+ _ => Err(format!("unknown {} {s:?}", $what)) }
            }
        }
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str(self.as_str()) }
        }
    };
}

word_enum!(
    /// A question from a seat, or a conversation the owner started.
    ThreadKind, "thread kind", { Question => "question", Conversation => "conversation" });

word_enum!(
    /// `p1` blocks work now, `p2` blocks work soon, `p3` whenever.
    Priority, "priority", { P1 => "p1", P2 => "p2", P3 => "p3" });

word_enum!(
    /// A question is open until answered or withdrawn; a conversation until closed.
    ThreadState, "thread state", {
    Open => "open", Answered => "answered", Withdrawn => "withdrawn", Closed => "closed" });

word_enum!(
    /// How the owner answered.
    Choice, "answer", { Accept => "accept", Option => "option", Reject => "reject", Other => "other" });

/// One option of a question: a short label, its line, and optional consequence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QOption {
    pub label: String,
    pub line: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub consequence: String,
}

pub fn valid_label(l: &str) -> bool {
    !l.is_empty()
        && l.len() <= 16
        && l.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Thread ids: `q-` or `c-` and eight lower-case hex digits.
pub fn check_id(id: &str) -> Result<(), String> {
    let ok = id.len() == 10
        && (id.starts_with("q-") || id.starts_with("c-"))
        && id[2..]
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase());
    if ok {
        Ok(())
    } else {
        Err(format!(
            "thread id {id:?}: expected q-XXXXXXXX or c-XXXXXXXX"
        ))
    }
}

/// The owner's answer to a question (`doc.owner.thread.v1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answer {
    pub choice: Choice,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
    pub user: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle: Option<String>,
    pub at: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub relayed: bool,
}

/// One message of a thread (`doc.owner.thread.v1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub sender: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle: Option<String>,
    pub at: String,
    pub body: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub relayed: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub outcome: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
}

impl Message {
    pub fn from_slack(&self) -> bool {
        self.via.as_deref() == Some("slack")
            || self
                .user
                .as_deref()
                .is_some_and(|user| user.starts_with("slack:"))
    }

    pub fn source(&self) -> &'static str {
        if self.sender == OPERATOR {
            "Operator"
        } else if self.sender != OWNER {
            "hgl-ai"
        } else if self.from_slack() {
            "Slack"
        } else if self.relayed {
            "Operator"
        } else {
            "Console"
        }
    }
}

/// `doc.owner.thread.<id>` (`doc.owner.thread.v1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Thread {
    pub id: String,
    pub kind: ThreadKind,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<Priority>,
    pub state: ThreadState,
    pub seat: String,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub context: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub question: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<QOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub example: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<Answer>,
    #[serde(default)]
    pub messages: Vec<Message>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub day: Option<String>,
    pub seq: u64,
    #[serde(default)]
    pub older: u64,
    #[serde(default)]
    pub cut: bool,
}

fn clipped(s: &str, max: usize) -> Cow<'_, str> {
    if s.len() <= max {
        return s.into();
    }
    let mut end = max.saturating_sub(CLIPPED.len());
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = s[..end].to_owned();
    out.push_str(CLIPPED);
    out.into()
}

impl Thread {
    pub fn option(&self, label: &str) -> Option<&QOption> {
        self.options.iter().find(|o| o.label == label)
    }

    /// The answer and its note, without a signature.
    pub fn answer_content(&self, a: &Answer) -> String {
        let mut s = match (a.choice, a.option.as_deref()) {
            (Choice::Accept | Choice::Option, Some(l)) => format!(
                "{} {l}: {}",
                a.choice,
                clipped(self.option(l).map_or("", |o| o.line.as_str()), QUOTE_MAX)
            ),
            (Choice::Other, _) => format!("other: {}", a.text.trim()),
            (c, _) => c.to_string(),
        };
        if !a.note.trim().is_empty() {
            s.push_str(&format!(" (note: {})", a.note.trim()));
        }
        s
    }
}
