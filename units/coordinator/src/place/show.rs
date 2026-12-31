//! `hgl-ai coordinator why --seat SEAT`: where a standing role serves and why, as its
//! document says it. It reads that alone, so nothing is decided again.
use super::{Serving, serve::load};
use crate::redact::line;
use anyhow::{Context, Error, Result};
use hgl_ai_kit::{
    Hub,
    command::{self, Done, Usage},
    hub::is_seat,
};
use serde_json::json;
use std::fmt::Write;

const USAGE: &str = "usage: hgl-ai coordinator why --seat SEAT";

/// The seat that the arguments ask about, or none where they ask something else. It fails
/// before a file or the hub is read.
pub fn asked(ctx: &command::Ctx) -> Result<Option<String>> {
    let args: Vec<&str> = ctx.args.iter().map(String::as_str).collect();
    let args = args.strip_prefix(&["coordinator"]).unwrap_or(&args);
    let ["why", "--seat", rest @ ..] = args else {
        return Ok(None);
    };
    let usage = |why: &str| Error::from(Usage(format!("{why}; {USAGE}")));
    if ctx.request.is_some() {
        return Err(usage("no request file is taken"));
    }
    match rest {
        [seat] if is_seat(seat) => Ok(Some((*seat).to_owned())),
        [seat] => Err(usage(&format!("{seat:?} is no seat"))),
        _ => Err(usage("--seat takes one seat")),
    }
}

fn place(p: &Serving) -> String {
    let effort = p.effort.as_deref().filter(|e| !e.is_empty());
    let effort = effort.map(|e| format!(", effort {e}")).unwrap_or_default();
    line(&format!(
        "{} ({}{effort}) on {}",
        p.account, p.model, p.host
    ))
}

/// The document of the role, for a person and as JSON with its revision, which
/// `release-seat --at` names.
pub async fn show(hub: &dyn Hub, seat: &str) -> Result<Done> {
    let at = load(hub, seat).await?;
    let (record, revision) =
        at.with_context(|| format!("no standing role {seat} has a place on record"))?;
    let mut out = String::new();
    let verb = match record.waits {
        Some(_) => "waits",
        None => "serves",
    };
    writeln!(
        out,
        "{seat} {verb} at {} since {}",
        place(&record.place),
        line(&record.since)
    )?;
    writeln!(out, "  {}: {}", line(&record.cause), line(&record.reason))?;
    if let Some(from) = &record.from {
        writeln!(out, "  before: {}", place(from))?;
    }
    if let Some(waits) = &record.waits {
        let since = line(&waits.since);
        writeln!(out, "  no room since {since}: {}", line(&waits.reason))?;
        let first = format!("{} ({})", waits.first.account, waits.first.model);
        match &waits.first.until {
            Some(until) => writeln!(out, "  first room: {} at {}", line(&first), line(until))?,
            None => writeln!(out, "  first room: no time is known")?,
        }
    }
    if let Some(pin) = &record.pin {
        let by = line(&format!("{} at {}", pin.by, pin.at));
        writeln!(out, "  pinned by {by}: {}", line(&pin.reason))?;
    }
    if let Some(asked) = &record.asked {
        let at = line(&asked.at);
        writeln!(
            out,
            "  kept here by the controller at {at}: {}",
            line(&asked.reason)
        )?;
    }
    writeln!(
        out,
        "  move {}, rules r{}, revision {}",
        record.number, record.rules, revision.0
    )?;
    let value = json!({"revision":revision.0,"place":record});
    Ok(Done::new(value, out))
}
