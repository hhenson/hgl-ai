//! Why the picker refuses, as a word beside the text. The word is stated where
//! the refusal is made, so no reader takes the text apart (#3886).
use serde::{Deserialize, Serialize};
use std::{cmp::Reverse, fmt};

/// What stands against a choice. The words from `full` to `off` are those of
/// an account in `doc.coordinator.accounts`, in that contract's order: from
/// what ends by itself to what needs a person.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Cause {
    /// Every place of a limit is taken.
    Full,
    /// The repository's pull request limit holds this start.
    RepoFull,
    /// A window is at the rules' own figure.
    Stop,
    /// The vendor's limit is reached.
    Spent,
    Reserved,
    /// No reading says what is left.
    Unread,
    SignedOut,
    Hold,
    /// The fleet has stopped new starts.
    Pause,
    /// The rules give no place at all: none will ever come free.
    Off,
    /// The family wrote the change, or none is left that did not.
    Family,
    /// Something is wrong or missing.
    Wrong,
}

/// What a parked task waits for: `for` of `evt.coordinator.decision`. In the
/// contract's order, from what ends by itself to what needs a person.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum For {
    Room,
    Allowance,
    Hold,
    Family,
    Owner,
    /// Private journal word. On the wire this refines a hold.
    Pause,
}

impl Cause {
    pub fn word(self) -> For {
        match self {
            Self::Full | Self::RepoFull => For::Room,
            Self::Stop | Self::Spent | Self::Reserved | Self::Unread => For::Allowance,
            Self::Hold => For::Hold,
            Self::Pause => For::Pause,
            Self::Family => For::Family,
            Self::SignedOut | Self::Off | Self::Wrong => For::Owner,
        }
    }
}

/// A refusal: the text for a person, and its cause if a word is true of it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "Saved")]
pub struct Refusal {
    pub why: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cause: Option<Cause>,
}

/// A step that was saved before #3886 has the text alone.
#[derive(Deserialize)]
#[serde(untagged)]
enum Saved {
    Text(String),
    Typed {
        why: String,
        #[serde(default)]
        cause: Option<Cause>,
    },
}

impl From<Saved> for Refusal {
    fn from(saved: Saved) -> Self {
        match saved {
            Saved::Text(why) => Self { why, cause: None },
            Saved::Typed { why, cause } => Self { why, cause },
        }
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.why)
    }
}

/// A text alone states no cause.
impl From<String> for Refusal {
    fn from(why: String) -> Self {
        Self::plain(why)
    }
}

impl From<&str> for Refusal {
    fn from(why: &str) -> Self {
        Self::plain(why)
    }
}

impl From<Refusal> for String {
    fn from(refusal: Refusal) -> Self {
        refusal.why
    }
}

impl Refusal {
    pub(crate) fn new(cause: Cause, why: impl Into<String>) -> Self {
        Self {
            why: why.into(),
            cause: Some(cause),
        }
    }

    /// No word is true of it.
    pub(crate) fn plain(why: impl Into<String>) -> Self {
        Self {
            why: why.into(),
            cause: None,
        }
    }

    pub(crate) fn wrong(why: impl Into<String>) -> Self {
        Self::new(Cause::Wrong, why)
    }

    /// A limit that is reached. `places` are those that tasks can have of it:
    /// where there are none, none ever comes free.
    pub(crate) fn limit(places: usize, why: impl Into<String>) -> Self {
        let cause = if places == 0 { Cause::Off } else { Cause::Full };
        Self::new(cause, why)
    }

    pub fn word(&self) -> Option<For> {
        self.cause.map(Cause::word)
    }

    /// The word of a wait that ends with no person's help: a place comes free,
    /// or an allowance is back (#4138).
    pub(crate) fn wait(&self) -> Option<For> {
        self.word()
            .filter(|word| matches!(word, For::Room | For::Allowance))
    }

    /// The same cause in another text.
    pub(crate) fn told(self, text: impl FnOnce(String) -> String) -> Self {
        Self {
            why: text(self.why),
            cause: self.cause,
        }
    }

    /// Its rank where every cause must end. One without a word must not hide
    /// behind a wait, and hides nothing that is the owner's.
    fn weight(&self) -> (u8, Option<For>) {
        let word = self.word();
        let class = match word {
            Some(For::Owner) => 2,
            None => 1,
            Some(_) => 0,
        };
        (class, word)
    }

    /// Both must end. The text of the other shows only where it decides.
    pub(crate) fn and(self, other: Self) -> Self {
        if other.weight() > self.weight() {
            Self {
                why: format!("{} and {}", self.why, other.why),
                cause: other.cause,
            }
        } else {
            self
        }
    }
}

/// One of these is enough, as one of several accounts is: the first by the
/// contract's order. One without a word is no choice at all.
pub(crate) fn any(refusals: impl IntoIterator<Item = Refusal>) -> Option<Refusal> {
    refusals
        .into_iter()
        .min_by_key(|r| (r.word().is_none(), r.word()))
}

/// Each of these must end, as for the author and each review of a task: the
/// last by the contract's order.
pub(crate) fn all(refusals: impl IntoIterator<Item = Refusal>) -> Option<Refusal> {
    refusals.into_iter().min_by_key(|r| Reverse(r.weight()))
}

/// As `all`, with the text of each.
pub(crate) fn all_told(refusals: Vec<Refusal>) -> Option<Refusal> {
    let texts: Vec<_> = refusals.iter().map(|r| r.why.clone()).collect();
    let last = all(refusals)?;
    Some(last.told(|why| {
        let mut texts = texts;
        if let Some(index) = texts.iter().position(|text| *text == why) {
            texts.remove(index);
        }
        std::iter::once(why)
            .chain(texts)
            .collect::<Vec<_>>()
            .join(" and ")
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn each_cause_has_the_contracts_word() {
        for (cause, name, word) in [
            (Cause::Full, "full", "room"),
            (Cause::Stop, "stop", "allowance"),
            (Cause::Spent, "spent", "allowance"),
            (Cause::Reserved, "reserved", "allowance"),
            (Cause::Unread, "unread", "allowance"),
            (Cause::SignedOut, "signed-out", "owner"),
            (Cause::Hold, "hold", "hold"),
            (Cause::Off, "off", "owner"),
            (Cause::Family, "family", "family"),
            (Cause::Wrong, "wrong", "owner"),
        ] {
            assert_eq!(json!(cause), name);
            assert_eq!(json!(cause.word()), word, "{name}");
        }
    }

    #[test]
    fn one_is_enough_or_all_must_end() {
        let full = || Refusal::new(Cause::Full, "full");
        let spent = || Refusal::new(Cause::Spent, "spent");
        let wrong = || Refusal::wrong("wrong");
        let plain = || Refusal::plain("plain");
        assert_eq!(any([plain(), wrong(), full(), spent()]), Some(full()));
        assert_eq!(any([plain()]), Some(plain()));
        assert_eq!(all([full(), spent()]), Some(spent()));
        assert_eq!(all([full(), plain(), spent()]), Some(plain()));
        assert_eq!(all([plain(), wrong(), full()]), Some(wrong()));
        assert_eq!(any([]).or(all([])), None);
        assert_eq!(full().and(full()), full());
        assert_eq!(
            full().and(spent()),
            Refusal::new(Cause::Spent, "full and spent")
        );
    }

    #[test]
    fn a_saved_refusal_is_read_with_and_without_its_cause() {
        let old: Refusal = serde_json::from_value(json!("account limit")).unwrap();
        assert_eq!(old, Refusal::plain("account limit"));
        for refusal in [old, Refusal::new(Cause::Off, "account limit")] {
            let saved = json!(refusal);
            assert_eq!(serde_json::from_value::<Refusal>(saved).unwrap(), refusal);
        }
    }
}
