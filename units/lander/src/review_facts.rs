//! The facts a review decision is judged on (hgl-ai#2526, comment 90732 section 3): what
//! the hub and git prove about a change and about each original receipt at its head. The
//! same facts for every author, family, model and runtime; which of them are enough is the
//! review policy's ([`crate::review_policy`]). `proof`, `main` and `carry` are closed sets
//! of values, and a fact that is absent, conflicting or unread is [`Fact::Unknown`] with
//! its reason. No I/O lives here.

use serde::{Deserialize, Serialize};

/// A fact, or why it is not known (absent, conflicting or unread).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Fact<T> {
    Known(T),
    Unknown(String),
}

impl<T> Fact<T> {
    /// The value, or the reason it is not known.
    pub fn known(&self) -> Result<&T, &str> {
        match self {
            Self::Known(v) => Ok(v),
            Self::Unknown(why) => Err(why),
        }
    }
}

/// The change's facts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub repo: Fact<String>,
    #[serde(default)]
    pub labels: Vec<String>,
    /// Author families from the bound ledger.
    pub authors: Fact<Vec<String>>,
    /// The authors' seats.
    pub contributors: Fact<Vec<String>>,
    /// Families of the architect sign-offs that apply at the head.
    pub signers: Fact<Vec<String>>,
    /// The text of the bound task's `complexity:` label.
    pub class: Fact<String>,
    /// The text of the bound task's `risk:` label.
    pub risk: Fact<String>,
    /// The sequence of the newest finding at the head (`None`: no finding).
    pub last_finding: Fact<Option<u64>>,
}

/// How a receipt is authenticated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Proof {
    /// The hub authenticated the sender.
    Sender,
    /// Signed by the reviewer's pinned key.
    Key,
    /// Shared intake, signed by the bridge that the public registry binds to the seat,
    /// with an authenticated matching request.
    Bridge,
    /// The bridge's stamp and the live seat record agree; the sender is not authenticated.
    Stamp,
}

impl Proof {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sender => "sender",
            Self::Key => "key",
            Self::Bridge => "bridge",
            Self::Stamp => "stamp",
        }
    }
}

/// A receipt's proof, or why it has none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProofFact {
    /// `note` says why no stronger proof holds (e.g. `no review registry configured`).
    Proven {
        kind: Proof,
        note: Option<String>,
    },
    Refused(String),
}

/// How the main a receipt reviewed relates to current main.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MainFact {
    Current,
    /// The receipt names the published base of this clean train. Keep the
    /// independent disjointness result for stages requiring that proof.
    Published {
        not_disjoint: Option<String>,
    },
    /// An earlier main; git proves main's changes since then touch no file of the head,
    /// no global path, no shared commit and no renamed path.
    Disjoint,
    /// Not carried to current main, with the reason (e.g. the file main changed).
    NotCarried(String),
}

impl MainFact {
    /// A train never changes the answer to a disjoint or current stage.
    pub(crate) fn published(self) -> Self {
        match self {
            Self::Disjoint => Self::Published { not_disjoint: None },
            Self::NotCarried(why) => Self::Published {
                not_disjoint: Some(why),
            },
            other => other,
        }
    }

    pub(crate) fn carries(&self) -> bool {
        matches!(
            self,
            Self::Current | Self::Disjoint | Self::Published { not_disjoint: None }
        )
    }
}

/// How a receipt reaches this head: `exact`, or the kind of the carry proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Carry {
    Exact,
    Merge,
    SamePatch,
    Generated,
    Delta,
}

impl Carry {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::Merge => "merge",
            Self::SamePatch => "same-patch",
            Self::Generated => "generated",
            Self::Delta => "delta",
        }
    }
}

/// The worst finding of a receipt (`worst` of `evt.roles.receipt.v2`). One that says none
/// counts as `P1`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Worst {
    #[default]
    P1,
    P2,
    P3,
}

/// One original receipt at the head.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    pub seq: u64,
    pub seat: String,
    pub family: String,
    pub model: String,
    pub effort: Fact<String>,
    /// Read and reported; nothing in code asks for a value of it.
    pub runtime: Fact<String>,
    pub verdict: String,
    pub proof: ProofFact,
    pub main: MainFact,
    pub carry: Carry,
    /// With a verdict other than clean.
    #[serde(default)]
    pub worst: Worst,
    /// The earlier head that it reviewed, where git and the turns prove that the author
    /// alone changed it since. `None`: a receipt at this head, or one that `carry` brings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mended: Option<String>,
}

impl Receipt {
    /// Whether its reviewer is known: without a proved seat, seat is empty and the
    /// family is only a claim.
    pub(crate) fn authenticated(&self) -> bool {
        !self.seat.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_closed_sets_spell_as_the_policy_does() {
        for (p, s) in [
            (Proof::Sender, "sender"),
            (Proof::Key, "key"),
            (Proof::Bridge, "bridge"),
            (Proof::Stamp, "stamp"),
        ] {
            assert_eq!(p.as_str(), s);
            assert_eq!(serde_json::to_value(p).unwrap(), s);
        }
        for (c, s) in [
            (Carry::Exact, "exact"),
            (Carry::Merge, "merge"),
            (Carry::SamePatch, "same-patch"),
            (Carry::Generated, "generated"),
            (Carry::Delta, "delta"),
        ] {
            assert_eq!(c.as_str(), s);
            assert_eq!(serde_json::to_value(c).unwrap(), s);
        }
        assert!(serde_json::from_str::<Proof>("\"trust\"").is_err());
        assert!(serde_json::from_str::<Carry>("\"rebase\"").is_err());
    }

    #[test]
    fn facts_round_trip_with_their_reasons() {
        let r = Receipt {
            seq: 7,
            seat: "r7".into(),
            family: "f".into(),
            model: "m".into(),
            effort: Fact::Unknown("not recorded".into()),
            runtime: Fact::Known("rt".into()),
            verdict: "clean".into(),
            proof: ProofFact::Proven {
                kind: Proof::Stamp,
                note: Some("no review registry configured".into()),
            },
            main: MainFact::NotCarried("main changed a.rs".into()),
            carry: Carry::Merge,
            worst: Worst::P2,
            mended: Some("a".repeat(40)),
        };
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["effort"]["unknown"], "not recorded");
        assert_eq!(v["main"]["not_carried"], "main changed a.rs");
        assert_eq!(serde_json::from_value::<Receipt>(v).unwrap(), r);
        assert_eq!(Fact::<u8>::Unknown("x".into()).known(), Err("x"));
    }
}
