//! The message that a release is out (hgl-ai#4341): what is out, what is new, what was let
//! pass, and where to see it.

use hgl_ai_kit::Message;
use serde_json::Value;

use crate::{item::shown, settings::Settings};

pub const KIND: &str = "evt.release.published";

/// Bytes of the text and its link together. An ntfy server takes 4096 in a message unless
/// it is set otherwise, and one that it refuses would be tried again for ever.
pub(crate) const MOST_BYTES: usize = 4000;
/// Bytes of an address. A longer one is counted and not shown, since a part of it is none.
pub(crate) const LINK_BYTES: usize = 1000;
/// Characters to which the parts are cut before any of them is left out.
pub(crate) const LEAST_CHARS: usize = 100;

/// How much of the event is shown.
struct Limits {
    chars: usize,
    headlines: usize,
    listed: usize,
}

impl Limits {
    /// The next smaller ones: shorter parts, then fewer headlines, then fewer of the rest.
    /// With the smallest, any event is far below [`MOST_BYTES`].
    fn shrink(&mut self) -> bool {
        if self.chars > LEAST_CHARS {
            self.chars = (self.chars / 2).max(LEAST_CHARS);
        } else if self.headlines > 1 {
            self.headlines -= 1;
        } else if self.listed > 1 {
            self.listed -= (self.listed / 16).max(1);
        } else {
            return false;
        }
        true
    }
}

/// The lines of the message, and its link: the first of the event's, or else the console.
pub fn message(msg: &Message, settings: &Settings) -> (String, String) {
    let mut limits = Limits {
        chars: settings.tuning.title_chars as usize,
        headlines: settings.tuning.release_headlines as usize,
        listed: (settings.tuning.release_listed as usize)
            .min(MOST_BYTES)
            .min(
                ["missing", "set_aside", "links"]
                    .into_iter()
                    .map(|key| list(&msg.body[key]).len())
                    .max()
                    .unwrap_or_default(),
            ),
    };
    loop {
        let (text, link) = within(&limits, msg, settings);
        if text.len() + link.len() <= MOST_BYTES || !limits.shrink() {
            return (text, link);
        }
    }
}

fn within(limits: &Limits, msg: &Message, settings: &Settings) -> (String, String) {
    let b = &msg.body;
    let cut = |v: &Value| shown(text(v), limits.chars);

    let version = ["version", "tag"]
        .into_iter()
        .map(|field| text(&b[field]))
        .find(|s| !s.trim().is_empty());
    // A release by an override can state neither.
    let version = version.unwrap_or_else(|| text(&b["release_commit"]).get(..12).unwrap_or(""));
    let repo = msg.env.about.as_ref().and_then(|a| a.repo.as_deref());
    let first = format!("{} {version} is out", repo.unwrap_or("Release"));
    let mut lines = vec![shown(&first, limits.chars)];

    // What was let pass goes before what is new: the owner is to see it.
    let some = |all: &[Value], part: &dyn Fn(&Value) -> String| {
        let mut parts: Vec<_> = all.iter().take(limits.listed).map(part).collect();
        if all.len() > parts.len() {
            parts.push(format!("and {} more", all.len() - parts.len()));
        }
        parts.join("; ")
    };
    let missing = list(&b["missing"]);
    if !missing.is_empty() {
        let missing = some(missing, &cut);
        lines.push(format!("Let out by an override. Missing: {missing}"));
    }
    let aside = list(&b["set_aside"]);
    if !aside.is_empty() {
        let aside = some(aside, &|s| cut(&s["step"]));
        lines.push(format!("Set aside, not checked: {aside}"));
    }

    let entries = list(&b["manifest"]["entries"]);
    if !entries.is_empty() {
        lines.push("New:".into());
        let told = entries.iter().take(limits.headlines);
        lines.extend(told.map(|e| format!("- {}", cut(&e["title"]))));
        let rest = entries.len().saturating_sub(limits.headlines);
        if rest > 0 {
            lines.push(format!("and {rest} more"));
        }
    }

    // An address is masked, and never cut.
    let all = list(&b["links"]);
    let links: Vec<_> = all
        .iter()
        .map(|l| (cut(&l["name"]), shown(text(&l["url"]), usize::MAX)))
        .filter(|(_, url)| url.len() <= LINK_BYTES)
        .take(limits.listed)
        .collect();
    let others = links.iter().skip(1);
    lines.extend(others.map(|(name, url)| format!("{name}: {url}")));
    if all.len() > links.len() {
        lines.push(format!("Links not shown: {}", all.len() - links.len()));
    }
    // A channel puts the link under the text, so the first one's name is the last line.
    let link = match links.into_iter().next() {
        Some((name, url)) => {
            lines.push(format!("{name}:"));
            url
        }
        None => settings.link(msg.env.about.as_ref()),
    };
    (lines.join("\n"), link)
}

fn list(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}
