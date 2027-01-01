//! The question of unit release, `evt.release.question` (hgl-ai#4341): what it is about, as
//! its card shows it. The rest of its body is that of a role's question.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::event::{Ask, Refused, refuse};

/// The unit that asks. Its thread names it where another names a seat.
pub const RELEASE: &str = "release";
/// The option that lets a release out.
pub const YES: &str = "yes";
/// How the line of `missing` begins that says so where `known_bugs` is absent, as the contract's
/// example `bugs-not-read` and unit release have it. A looser match would take the title of an
/// issue, which other lines quote.
const UNREAD_BUGS: &str = "The known open P1 bugs could not be read";

/// The version and the commit that a question is about: an answer counts for no other.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cut {
    pub version: String,
    pub commit: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Release {
    #[serde(flatten)]
    pub cut: Cut,
    #[serde(default)]
    since: Option<String>,
    #[serde(default)]
    changes: Vec<Landing>,
    #[serde(default)]
    note: String,
    #[serde(default)]
    proofs: Vec<Proof>,
    /// `None`: they could not be read, and `missing` says so.
    #[serde(default)]
    known_bugs: Option<Vec<Bug>>,
    #[serde(default)]
    missing: Vec<String>,
    /// The envelope id of the override that it goes out under, where something is missing.
    #[serde(default, rename = "override")]
    override_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
struct Landing {
    #[serde(default)]
    pr: Option<u64>,
    title: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
struct Proof {
    name: String,
    #[serde(default)]
    platform: Option<String>,
    state: String,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
struct Bug {
    repo: String,
    issue: u64,
    title: String,
}

impl Proof {
    fn line(&self) -> String {
        let mut s = self.name.clone();
        if let Some(platform) = &self.platform {
            s.push_str(&format!(" {platform}"));
        }
        s.push_str(&format!(": {}", self.state));
        if let Some(text) = &self.text {
            s.push_str(&format!(", {text}"));
        }
        if let Some(url) = &self.url {
            s.push_str(&format!(" ({url})"));
        }
        s
    }
}

impl Release {
    /// The release that the body of an `ask` is about, whose schema accepts it.
    pub fn of(body: &Value, ask: &Ask) -> Result<Self, Refused> {
        // The labels are of the two by the schema, and `Ask::validate` refuses one twice.
        if ask.options.len() != 2 {
            return Err(refuse(
                "a release's question has the options yes and not_now",
            ));
        }
        let release: Self = serde_json::from_value(body["release"].clone())
            .map_err(|e| refuse(format!("its release cannot be read: {e}")))?;
        let missing = !release.missing.is_empty();
        let unread = |line: &String| line.trim_start().starts_with(UNREAD_BUGS);
        if release.known_bugs.is_none() && !release.missing.iter().any(unread) {
            return Err(refuse(
                "its release has no known_bugs, and missing does not say so",
            ));
        }
        match (missing, release.override_id.is_some()) {
            (true, false) => Err(refuse("its release has something missing and no override")),
            (false, true) => Err(refuse("its release has an override and nothing missing")),
            _ => Ok(release),
        }
    }

    /// Whether the body of a `withdraw` has nothing of an `ask`.
    pub fn check_withdraw(body: &Value) -> Result<(), Refused> {
        match ["options", "release"]
            .into_iter()
            .find(|field| body.get(field).is_some())
        {
            Some(field) => Err(refuse(format!("a release's withdraw has no {field}"))),
            None => Ok(()),
        }
    }

    /// What the owner has to know before a yes: what is missing comes first.
    pub fn text(&self) -> String {
        let Cut { version, commit } = &self.cut;
        let mut parts = vec![match &self.since {
            Some(since) => format!("Version {version} at commit {commit}, after {since}."),
            None => format!("Version {version} at commit {commit}, the first release."),
        }];
        let mut list = |title: &str, lines: Vec<String>| {
            if !lines.is_empty() {
                let lines: Vec<_> = lines.iter().map(|l| format!("- {l}")).collect();
                parts.push(format!("{title}:\n\n{}", lines.join("\n")));
            }
        };
        list("Missing", self.missing.clone());
        list("Proofs", self.proofs.iter().map(Proof::line).collect());
        let bug = |b: &Bug| format!("{}#{} {}", b.repo, b.issue, b.title);
        let bugs = match &self.known_bugs {
            Some(bugs) if bugs.is_empty() => vec!["none".to_owned()],
            Some(bugs) => bugs.iter().map(bug).collect(),
            None => vec!["not read".to_owned()],
        };
        list("Known open P1 bugs", bugs);
        let landing = |l: &Landing| match l.pr {
            Some(pr) => format!("{} (#{pr})", l.title),
            None => l.title.clone(),
        };
        list("Changes", self.changes.iter().map(landing).collect());
        if !self.note.trim().is_empty() {
            parts.push(format!("Release note:\n\n{}", self.note.trim()));
        }
        parts.join("\n\n")
    }
}
