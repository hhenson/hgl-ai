//! The message that a release is out (hgl-ai#4341): what is out, what is new, what was let
//! pass, and where to see it.

use hgl_ai_kit::Message;
use serde_json::Value;

use crate::{item::shown, settings::Settings};

pub const KIND: &str = "evt.release.published";

/// The lines of the message, and its link: the first of the event's, or else the console.
pub fn message(msg: &Message, settings: &Settings) -> (String, String) {
    let b = &msg.body;
    let max = settings.tuning.title_chars as usize;
    let cut = |s: &str| shown(s, max);

    let version = ["version", "tag"]
        .into_iter()
        .map(|field| text(&b[field]))
        .find(|s| !s.trim().is_empty());
    // A release by an override can state neither.
    let version = version.unwrap_or_else(|| text(&b["release_commit"]).get(..12).unwrap_or(""));
    let repo = msg.env.about.as_ref().and_then(|a| a.repo.as_deref());
    let mut lines = vec![cut(&format!(
        "{} {version} is out",
        repo.unwrap_or("Release")
    ))];

    // What was let pass goes before what is new: the owner is to see it.
    let missing: Vec<_> = list(&b["missing"]).iter().map(|m| cut(text(m))).collect();
    if !missing.is_empty() {
        lines.push(format!(
            "Let out by an override. Missing: {}",
            missing.join("; ")
        ));
    }
    let aside: Vec<_> = list(&b["set_aside"])
        .iter()
        .map(|s| cut(text(&s["step"])))
        .collect();
    if !aside.is_empty() {
        lines.push(format!("Set aside, not checked: {}", aside.join(", ")));
    }

    let entries = list(&b["manifest"]["entries"]);
    let most = settings.tuning.release_headlines as usize;
    if !entries.is_empty() {
        lines.push("New:".into());
        let told = entries.iter().take(most);
        lines.extend(told.map(|e| format!("- {}", cut(text(&e["title"])))));
        let rest = entries.len().saturating_sub(most);
        if rest > 0 {
            lines.push(format!("and {rest} more"));
        }
    }

    // A channel puts the link under the text, so the first one's name is the last line. An
    // address is masked, and never cut.
    let whole = |v: &Value| shown(text(v), usize::MAX);
    let Some((first, others)) = list(&b["links"]).split_first() else {
        return (lines.join("\n"), settings.link(msg.env.about.as_ref()));
    };
    for link in others {
        lines.push(format!(
            "{}: {}",
            cut(text(&link["name"])),
            whole(&link["url"])
        ));
    }
    lines.push(format!("{}:", cut(text(&first["name"]))));
    (lines.join("\n"), whole(&first["url"]))
}

fn list(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}
