//! `hgl-ai issues find`: `req.forge.find`, asked of the adaptor, which has the copy. In a
//! control seat's turn it goes by the turn's relay, like every command of the kit.
use crate::{adaptor::FindFigures, schema, text::plain};
use anyhow::{Context as _, Result, anyhow, bail};
use chrono::{Duration, Local, NaiveDate, TimeZone, Utc};
use hgl_ai_kit::{
    Answer, Draft, Hub, Reply, State,
    clock::{parse_stamp, utc_stamp},
    command::{self, Command, Ctx, Done, Usage, WithValue},
    settings,
};
use serde::Deserialize;
use serde_json::{Value, json};

const TEXT: &str = "usage: hgl-ai issues find WORDS... [--repo R] [--open] [--from D] [--to D]
                          [--limit N] [--after NEXT] [--json]
Finds issues and pull requests by their titles, texts and comments, the newest first. Each
word must be there, in any order, also inside a longer word; words in quotes are one phrase.
--repo can be given more than once. D is a day of this machine, YYYY-MM-DD, or a time,
YYYYMMDDTHHMMSSZ: --from and --to go by the last change, and --to a day has that day too.";

fn usage(why: impl std::fmt::Display) -> anyhow::Error {
    Usage(format!("{why}\n{TEXT}")).into()
}

/// `at` as a stamp: one as it is, or a day of the zone `zone`, `days` after it begins.
fn stamp(zone: &impl TimeZone, flag: &str, at: &str, days: i64) -> Result<String> {
    if parse_stamp(at).is_some() {
        return Ok(at.to_owned());
    }
    let day = NaiveDate::parse_from_str(at, "%Y-%m-%d").ok();
    let time = day.filter(|_| at.len() == 10).and_then(|day| {
        day.checked_add_signed(Duration::days(days))?
            .and_hms_opt(0, 0, 0)
    });
    // Where the clocks go forward at midnight, the next hour.
    let time = time.and_then(|t| {
        let next = t.checked_add_signed(Duration::hours(1))?;
        let of = |t| zone.from_local_datetime(&t).earliest();
        of(t).or_else(|| of(next))
    });
    let time = time.ok_or_else(|| {
        usage(format!(
            "{flag} {at:?} is neither a day, YYYY-MM-DD, nor a time, YYYYMMDDTHHMMSSZ"
        ))
    })?;
    Ok(utc_stamp(time.with_timezone(&Utc)))
}

/// The body of the request for these arguments, whole, before the hub is reached.
pub(crate) fn parse(args: &[&str], zone: &impl TimeZone) -> Result<Value> {
    let ["issues", "find", rest @ ..] = args else {
        return Err(usage("issues has one command, find"));
    };
    let (mut body, mut words, mut repos) = (json!({}), Vec::new(), Vec::new());
    let mut rest = rest.iter();
    while let Some(&arg) = rest.next() {
        if !arg.starts_with("--") {
            // An argument of several words came in the quotes of the shell.
            words.push(
                match arg.contains(char::is_whitespace) && !arg.contains('"') {
                    true => format!("\"{arg}\""),
                    false => arg.to_owned(),
                },
            );
            continue;
        }
        let field = match arg {
            "--open" => "state",
            "--repo" => "repos",
            "--from" => "from",
            "--to" => "to",
            "--limit" => "limit",
            "--after" => "after",
            _ => return Err(usage(format!("unexpected argument {arg:?}"))),
        };
        if body.get(field).is_some() {
            return Err(usage(format!("{arg} is given twice")));
        }
        if arg == "--open" {
            body[field] = json!("open");
            continue;
        }
        let value = rest.next();
        let value = *value.ok_or_else(|| usage(format!("{arg} needs a value")))?;
        match arg {
            "--repo" => repos.push(value),
            "--from" => body[field] = json!(stamp(zone, arg, value, 0)?),
            "--to" => body[field] = json!(stamp(zone, arg, value, 1)?),
            "--limit" => {
                let n: u64 = value
                    .parse()
                    .map_err(|_| usage(format!("--limit {value:?} is no number")))?;
                body[field] = json!(n);
            }
            _ => body[field] = json!(value),
        }
    }
    if words.is_empty() {
        return Err(usage("find needs a word to look for"));
    }
    body["words"] = json!(words.join(" "));
    if !repos.is_empty() {
        body["repos"] = json!(repos);
    }
    if !schema::accepts("req.forge.find.v1", &body) {
        return Err(usage("the arguments do not match req.forge.find.v1"));
    }
    Ok(body)
}

fn time(at: &Value) -> String {
    let at = at.as_str().unwrap_or_default();
    parse_stamp(at).map_or_else(
        || plain(at, false),
        |at| at.format("%Y-%m-%d %H:%M UTC").to_string(),
    )
}

/// What a person reads of an answer. The text is others' words.
fn printed(v: &Value) -> String {
    let mut s = String::new();
    for row in v["issues"].as_array().into_iter().flatten() {
        let word = |field: &str| row[field].as_str().unwrap_or_default();
        let head = format!(
            "{}#{}  {}  {}",
            word("repo"),
            row["issue"],
            word("state"),
            word("title")
        );
        s.push_str(&format!(
            "{}  {}\n",
            time(&row["updated_at"]),
            plain(&head, false)
        ));
        for hit in row["hits"].as_array().into_iter().flatten() {
            let part = |field: &str| hit[field].as_str().unwrap_or_default();
            let place = match hit["comment"].as_u64() {
                Some(id) => format!("comment {id}"),
                None => "text".into(),
            };
            let line = format!(
                "{place}: {}[{}]{}",
                part("before"),
                part("hit"),
                part("after")
            );
            s.push_str(&format!("    {}\n", plain(&line, false)));
        }
    }
    if s.is_empty() {
        s.push_str("nothing found\n");
    }
    if let Some(next) = v["next"].as_str() {
        let next = plain(next, false);
        s.push_str(&format!("There is more: the same with --after {next}\n"));
    }
    if v["filling"] == true {
        s.push_str("The copy of the issues is still being filled, so some can be missing.\n");
    } else {
        s.push_str(&format!("As of {}\n", time(&v["as_of"])));
    }
    let withheld = v["withheld"].as_array().into_iter().flatten();
    let withheld: Vec<_> = withheld.filter_map(Value::as_str).collect();
    if !withheld.is_empty() {
        let names = plain(&withheld.join(", "), false);
        s.push_str(&format!(
            "Not searched, since they are private or not known to be public: {names}\n"
        ));
    }
    s
}

pub(crate) async fn ask(hub: &dyn Hub, body: Value, wait: u32) -> Result<Done> {
    let until = hub.clock().now() + Duration::seconds(wait.into());
    let answer = hub
        .request(Draft::new("req.forge.find", body), until)
        .await?;
    let reply = match answer {
        Answer::Reply(m) => m,
        Answer::NoAnswer { id } => bail!(
            "no answer to {id} in {wait} seconds ([forge.find] answer_wait_s): see the health \
             of forge, and ask again"
        ),
    };
    let (id, reply) = Reply::of(&reply.body).context("invalid reply")?;
    if reply.state == State::Refused {
        let value = reply.body(&id);
        let reason = reply.with_reason().reason.unwrap_or_default();
        let why = anyhow!("find refused: {} ({id})", plain(&reason, false));
        return Err(WithValue::new(why, value).into());
    }
    let value = reply.value.context("a search with no result")?;
    let text = printed(&value);
    Ok(Done::new(value, text))
}

/// What the command reads of `[forge]`, which on most machines is not the adaptor's.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Caller {
    find: FindFigures,
}

pub struct Issues;

impl Command for Issues {
    fn unit(&self) -> &str {
        "forge"
    }

    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    fn run(&self, ctx: &Ctx) -> Result<Done> {
        if ctx.request.is_some() {
            return Err(usage("issues takes no --request"));
        }
        let args: Vec<&str> = ctx.args.iter().map(String::as_str).collect();
        let body = parse(&args, &Local)?;
        // There may be no host file in a seat's turn.
        let caller = ctx
            .host_file()
            .ok()
            .and_then(|file| settings::load_from::<Caller>(&file, "forge").ok());
        let wait = caller.unwrap_or_default().find.answer_wait_s;
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let hub = command::hub(ctx, || Ok(settings::load_from(&ctx.host_file()?, "hub")?));
                ask(hub.await?.as_ref(), body, wait).await
            })
    }
}

#[cfg(test)]
mod tests;
