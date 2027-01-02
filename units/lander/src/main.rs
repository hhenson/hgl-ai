//! The landing service (`serve`), and the land pending, status and override commands.
use anyhow::{Result, bail};
use hgl_ai_kit::{Draft, Hub, UtcClock, command, hub, hub::nats::NatsHub, settings};
use hgl_ai_lander::{
    history::History,
    journal::Journal,
    overrides,
    queue::{PendingLandAsk, read_pending},
    service::{Hosts, Lander},
    settings::{Figures, Live, seconds},
};
use std::sync::Arc;

#[derive(serde::Deserialize)]
struct Settings {
    hub: settings::HubSettings,
    figures: Option<toml::Value>,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct PendingFilter {
    repo: Option<String>,
    overdue: bool,
    limit: Option<usize>,
}

enum Action {
    Serve,
    UpgradeDecisions,
    Override(Box<Draft>),
    Pending(PendingFilter),
    Status(Option<String>),
}

fn is_pending_repo(repo: &str) -> bool {
    !repo.starts_with('-') && hub::is_repo(repo)
}

fn usage(why: impl Into<String>) -> command::Usage {
    command::Usage(why.into())
}

fn parse_limit(value: &str) -> std::result::Result<usize, command::Usage> {
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(usage("--limit requires a positive integer"));
    }
    value
        .parse::<usize>()
        .ok()
        .filter(|&n| n > 0)
        .ok_or_else(|| usage("--limit requires a positive integer"))
}

fn take_option<'a>(
    arg: &'a str,
    flag: &str,
    it: &mut std::slice::Iter<'a, String>,
) -> std::result::Result<Option<&'a str>, command::Usage> {
    if arg == flag {
        let next = it.next().map(String::as_str);
        let value = next.ok_or_else(|| usage(format!("{flag} requires a value")))?;
        return Ok(Some(value));
    }
    let Some(rest) = arg.strip_prefix(flag) else {
        return Ok(None);
    };
    Ok(rest.strip_prefix('='))
}

impl PendingFilter {
    fn parse(args: &[String]) -> std::result::Result<Self, command::Usage> {
        let mut filter = Self::default();
        let mut positional_repo = false;
        let mut flag_repo = false;
        let mut it = args.iter();
        while let Some(arg) = it.next() {
            if arg == "--overdue" {
                if filter.overdue {
                    return Err(usage("duplicate --overdue option"));
                }
                filter.overdue = true;
            } else if let Some(value) = take_option(arg, "--repo", &mut it)? {
                if flag_repo {
                    return Err(usage("duplicate --repo option"));
                }
                if positional_repo {
                    return Err(usage("cannot specify both positional REPO and --repo"));
                }
                if !is_pending_repo(value) {
                    return Err(usage("invalid repository name"));
                }
                flag_repo = true;
                filter.repo = Some(value.to_owned());
            } else if let Some(value) = take_option(arg, "--limit", &mut it)? {
                if filter.limit.is_some() {
                    return Err(usage("duplicate --limit option"));
                }
                filter.limit = Some(parse_limit(value)?);
            } else if arg.starts_with('-') {
                return Err(usage("unknown pending option"));
            } else {
                if flag_repo {
                    return Err(usage("cannot specify both positional REPO and --repo"));
                }
                if positional_repo {
                    return Err(usage("expected at most one repository name"));
                }
                if !is_pending_repo(arg) {
                    return Err(usage("invalid repository name"));
                }
                positional_repo = true;
                filter.repo = Some(arg.clone());
            }
        }
        Ok(filter)
    }

    fn apply(&self, mut asks: Vec<PendingLandAsk>) -> Vec<PendingLandAsk> {
        if self.overdue {
            asks.retain(|ask| ask.overdue);
        }
        if let Some(limit) = self.limit {
            asks.truncate(limit);
        }
        asks
    }
}

async fn run_pending(
    hub: &dyn Hub,
    filter: &PendingFilter,
    overdue_seconds: u32,
) -> Result<command::Done> {
    let asks = read_pending(hub, filter.repo.as_deref(), overdue_seconds).await?;
    let asks = filter.apply(asks);
    let text = if asks.is_empty() {
        "No open Land asks.".into()
    } else {
        asks.iter()
            .map(PendingLandAsk::line)
            .collect::<Vec<_>>()
            .join("\n")
    };
    Ok(command::Done::new(serde_json::to_value(asks)?, text))
}

struct Land;

impl command::Command for Land {
    fn unit(&self) -> &str {
        "lander"
    }

    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    fn groups(&self) -> &[&str] {
        &["land"]
    }

    fn run(&self, ctx: &command::Ctx) -> Result<command::Done> {
        // The front passes its group word on. `land` alone never starts the service.
        let (front, args) = match ctx.args.as_slice() {
            [group, args @ ..] if group == "land" => (true, args),
            args => (false, args),
        };
        let serve = args == ["serve"] || (args.is_empty() && !front && ctx.request.is_none());
        let action = match args {
            _ if serve => Action::Serve,
            [cmd] if cmd == "upgrade-decisions" && ctx.request.is_none() => {
                Action::UpgradeDecisions
            }
            [cmd, args @ ..] if cmd == "override" => {
                if args.is_empty() && ctx.request.is_none() {
                    return Ok(command::Done::new(
                        serde_json::json!(overrides::WAYS),
                        overrides::WAYS.join("\n"),
                    ));
                }
                Action::Override(Box::new(overrides::draft(args, ctx.request.as_ref())?))
            }
            [cmd, args @ ..] if cmd == "status" => {
                let invalid =
                    |why: &str| command::WithValue::new(usage(why), serde_json::json!({}));
                if ctx.request.is_some() {
                    return Err(invalid("status takes no request").into());
                }
                match args {
                    [] => Action::Status(None),
                    [repo] if is_pending_repo(repo) => Action::Status(Some(repo.clone())),
                    _ => return Err(invalid("expected land status [REPO]").into()),
                }
            }
            [cmd, args @ ..] if cmd == "pending" => {
                let wrap = |u| command::WithValue::new(u, serde_json::json!({}));
                if ctx.request.is_some() {
                    return Err(wrap(usage("pending takes no request")).into());
                }
                let filter = PendingFilter::parse(args).map_err(wrap)?;
                Action::Pending(filter)
            }
            _ => bail!("expected land pending, status, override, upgrade-decisions or serve"),
        };
        let cfg: Settings = settings::load_from(&ctx.host_file()?, self.unit())?;
        let (figures, bad) = Figures::of_command(cfg.figures);
        if let Some(why) = bad.filter(|_| !serve) {
            tracing::warn!(%why, "invalid figures, the defaults are in force for this command");
        }
        let mut runtime = if serve {
            tokio::runtime::Builder::new_multi_thread()
        } else {
            tokio::runtime::Builder::new_current_thread()
        };
        runtime.enable_all().build()?.block_on(async {
            let hub = NatsHub::connect(
                &cfg.hub.url,
                &cfg.hub.credential_path()?,
                Arc::new(UtcClock),
            )
            .await?;
            match action {
                Action::Serve => {
                    let live = Live::open(&ctx.host_file()?)?;
                    let lander = Lander::open(Arc::new(hub), Box::new(Hosts), live).await?;
                    lander.run(self.version()).await?;
                    Ok(command::Done::new(serde_json::Value::Null, ""))
                }
                Action::UpgradeDecisions => {
                    let figures = figures.for_command(&hub).await;
                    History::upgrade_decisions(Arc::new(hub), &figures).await?;
                    Ok(command::Done::new(
                        serde_json::json!({"writer_decisions": true}),
                        "Writer decisions are up to date.",
                    ))
                }
                Action::Override(draft) => {
                    let wait = seconds(figures.for_command(&hub).await.override_request_seconds);
                    overrides::send(&hub, *draft, wait).await
                }
                Action::Status(repo) => {
                    let rows = Journal::train_status(&hub, repo.as_deref()).await?;
                    let text = if rows.is_empty() {
                        "No running trains.".into()
                    } else {
                        rows.iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join("\n")
                    };
                    Ok(command::Done::new(serde_json::to_value(rows)?, text))
                }
                Action::Pending(filter) => {
                    let overdue = figures.for_command(&hub).await.overdue_seconds;
                    run_pending(&hub, &filter, overdue).await
                }
            }
        })
    }
}

/// The kit's request errors name the supplied file. Keep only the kind of
/// failure; flag usage errors name no operator text and keep their class.
fn bounded(e: anyhow::Error) -> anyhow::Error {
    if e.downcast_ref::<command::Usage>().is_some() {
        return e;
    }
    if e.chain().any(|c| c.is::<serde_json::Error>()) {
        return anyhow::anyhow!("the request file is not valid JSON");
    }
    match e.chain().find_map(|c| c.downcast_ref::<std::io::Error>()) {
        Some(io) => anyhow::anyhow!("cannot read the request file ({})", io.kind()),
        None => anyhow::anyhow!("cannot read the request file"),
    }
}

fn run(
    args: &[String],
    parsed: Result<command::Ctx>,
    stdin: &mut dyn std::io::Read,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> i32 {
    command::run_parsed(&Land, args, parsed.map_err(bounded), stdin, out, err)
}

fn main() -> std::process::ExitCode {
    hgl_ai_kit::log::init("warn");
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut stdin = std::io::stdin().lock();
    let parsed = command::parse_process(&args, &mut stdin);
    // As the kit's `main`, with no lock on an output: `serve` logs from other threads (hgl-ai#3740).
    let code = run(
        &args,
        parsed,
        &mut stdin,
        &mut command::stdout(),
        &mut std::io::stderr(),
    );
    std::process::ExitCode::from(u8::try_from(code).unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::{clock::parse_stamp, hub::memory::MemoryHub};
    use serde_json::json;

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn the_group_word_of_the_front_changes_no_answer() {
        let answer = |args: &[&str]| {
            let args = strings(args);
            let parsed = command::parse(&args, &mut std::io::empty());
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = run(&args, parsed, &mut std::io::empty(), &mut out, &mut err);
            let text = |b| String::from_utf8(b).unwrap();
            (code, text(out), text(err))
        };
        let ways = format!("{}\n", overrides::WAYS.join("\n"));
        assert_eq!(answer(&["land", "override"]), (0, ways, String::new()));
        let none = "/nonexistent/host.toml";
        for args in [
            &["override"][..],
            &["override", "drop"],
            &["override", "merge", "demo#34", "short", "--reason", "test"],
            &["status", "--host-file", none],
            &["status", "demo", "--host-file", none],
            &["status", "one", "two"],
            &["pending", "--all"],
            &["pending", "demo", "--host-file", none],
            &["pending", "--repo", "demo", "--host-file", none],
            &["pending", "--overdue", "--limit=1", "--host-file", none],
            &["upgrade-decisions", "--host-file", none],
            &["serve", "--host-file", none],
            &["other"],
        ] {
            let front = [&["land"], args].concat();
            assert_eq!(answer(&front), answer(args), "{args:?}");
        }
        // The service starts on no words at all, not on the group word alone.
        for args in [&["land"][..], &["land", "land", "pending"]] {
            let (code, out, err) = answer(args);
            assert_eq!((code, out.as_str()), (1, ""), "{args:?}");
            assert_eq!(
                err,
                "lander: expected land pending, status, override, upgrade-decisions or serve\n"
            );
        }
    }

    #[test]
    fn land_handled_is_dispatched_by_the_kit() {
        let call = |args: &[&str], relay: bool, stdin: &[u8]| {
            let args = strings(args);
            let mut input = stdin;
            let parsed = command::parse(&args, &mut input).map(|mut ctx| {
                if relay {
                    ctx.env.insert("HGL_AI_RELAY".into(), "hub:4222".into());
                }
                ctx
            });
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = run(&args, parsed, &mut std::io::empty(), &mut out, &mut err);
            let text = |b| String::from_utf8(b).unwrap();
            (code, text(out), text(err))
        };

        // The kit intercepts `land handled` (and `lander handled`) before `Land::run`.
        // The unusable relay fails inside the kit's `handled::run`, proving dispatch.
        for args in [
            &["land", "handled"][..],
            &["land", "handled", "--unit", "builder", "--host", "host-w"],
            &["lander", "handled"],
        ] {
            let (code, out, err) = call(args, true, b"");
            assert_eq!((code, out.as_str()), (command::EXIT_FAIL, ""), "{args:?}");
            assert!(err.contains("HGL_AI_RELAY"), "{args:?}: {err}");
        }
        let none = "/nonexistent/host.toml";
        assert_eq!(
            call(&["land", "handled", "--host-file", none], false, b""),
            call(&["lander", "handled", "--host-file", none], false, b""),
        );

        // Usage errors for `land handled` come from the kit with exit code 2.
        let usage = "lander: usage: hgl-ai land handled [--unit UNIT] [--host HOST] [--json]\n";
        assert_eq!(
            call(&["land", "handled", "--other", "x"], true, b""),
            (command::EXIT_USAGE, String::new(), usage.to_string()),
        );
        assert_eq!(
            call(&["land", "handled", "--request", "-"], true, b"{}"),
            (command::EXIT_USAGE, String::new(), usage.to_string()),
        );

        // Bare `land` and non-group invocations still reach `Land::run` and are refused.
        let expected =
            "lander: expected land pending, status, override, upgrade-decisions or serve\n";
        for args in [&["land"][..], &["handled"], &["land", "land", "handled"]] {
            let (code, out, err) = call(args, true, b"");
            assert_eq!(
                (code, out.as_str(), err.as_str()),
                (command::EXIT_FAIL, "", expected),
                "{args:?}"
            );
        }
    }

    #[test]
    fn status_rejects_bad_contract_invocations_before_connecting() -> Result<()> {
        for example in [
            include_str!(
                "../../../contracts/lander/cmd.lander.status.v1.examples/bad/bad-repository.json"
            ),
            include_str!(
                "../../../contracts/lander/cmd.lander.status.v1.examples/bad/extra-option.json"
            ),
            include_str!(
                "../../../contracts/lander/cmd.lander.status.v1.examples/bad/request-file.json"
            ),
        ] {
            let run: serde_json::Value = serde_json::from_str(example)?;
            let args: Vec<String> = serde_json::from_value(run["args"].clone())?;
            let mut ctx = command::parse(&args, &mut std::io::empty())?;
            ctx.request = run.get("request").cloned();
            let err = command::Command::run(&Land, &ctx).unwrap_err();
            let wrapped = err.downcast_ref::<command::WithValue>().unwrap();
            assert!(wrapped.error.is::<command::Usage>());
            assert_eq!(json!(command::exit_code_for(&err)), run["exit"]);
        }
        Ok(())
    }

    #[test]
    fn pending_parses_valid_filters() -> Result<()> {
        assert_eq!(PendingFilter::parse(&[])?, PendingFilter::default());
        let demo = PendingFilter {
            repo: Some("demo".into()),
            overdue: false,
            limit: None,
        };
        for args in [&["demo"][..], &["--repo", "demo"], &["--repo=demo"]] {
            assert_eq!(PendingFilter::parse(&strings(args))?, demo, "{args:?}");
        }
        assert_eq!(
            PendingFilter::parse(&strings(&["--overdue"]))?,
            PendingFilter {
                repo: None,
                overdue: true,
                limit: None,
            }
        );
        for args in [&["--limit", "3"][..], &["--limit=3"]] {
            assert_eq!(
                PendingFilter::parse(&strings(args))?,
                PendingFilter {
                    repo: None,
                    overdue: false,
                    limit: Some(3),
                },
                "{args:?}"
            );
        }
        let combined = PendingFilter {
            repo: Some("a.b_c".into()),
            overdue: true,
            limit: Some(2),
        };
        for args in [
            &["a.b_c", "--overdue", "--limit", "2"][..],
            &["--overdue", "--limit=2", "a.b_c"],
            &["--repo", "a.b_c", "--overdue", "--limit", "2"],
            &["--limit", "2", "--repo=a.b_c", "--overdue"],
        ] {
            assert_eq!(PendingFilter::parse(&strings(args))?, combined, "{args:?}");
        }
        Ok(())
    }

    #[test]
    fn pending_rejects_invalid_filters_and_flags() -> Result<()> {
        let cases: &[(&[&str], &str)] = &[
            (
                &["demo", "--repo", "demo"],
                "both positional REPO and --repo",
            ),
            (
                &["--repo", "demo", "demo"],
                "both positional REPO and --repo",
            ),
            (&["demo", "--repo=other"], "both positional REPO and --repo"),
            (&["demo", "other"], "at most one repository name"),
            (&["--repo", "demo", "--repo", "other"], "duplicate --repo"),
            (&["--repo=demo", "--repo=demo"], "duplicate --repo"),
            (&["--overdue", "--overdue"], "duplicate --overdue"),
            (&["--limit", "1", "--limit", "2"], "duplicate --limit"),
            (&["--limit=1", "--limit=2"], "duplicate --limit"),
            (&["--repo"], "--repo requires a value"),
            (&["--limit"], "--limit requires a value"),
            (&["--limit", "0"], "positive integer"),
            (&["--limit=0"], "positive integer"),
            (&["--limit", "-1"], "positive integer"),
            (&["--limit", "+1"], "positive integer"),
            (&["--limit", "abc"], "positive integer"),
            (&["--limit="], "positive integer"),
            (
                &["--limit", "99999999999999999999999999999"],
                "positive integer",
            ),
            (&["hgl ai"], "invalid repository name"),
            (&["--repo", "hgl ai"], "invalid repository name"),
            (&["--repo="], "invalid repository name"),
            (&["--repo", "-demo"], "invalid repository name"),
            (&["--repo", "--overdue"], "invalid repository name"),
            (&[""], "invalid repository name"),
            (&["--all"], "unknown pending option"),
            (&["-r", "demo"], "unknown pending option"),
            (&["--overdue=true"], "unknown pending option"),
            (&["--repository=demo"], "unknown pending option"),
            (&["--"], "unknown pending option"),
            (&["-"], "unknown pending option"),
        ];
        for &(args, expected) in cases {
            let err: command::Usage = PendingFilter::parse(&strings(args)).unwrap_err();
            assert!(err.to_string().contains(expected), "{args:?}: {err}");
            let mut argv = vec!["--json".into(), "land".into(), "pending".into()];
            argv.extend(strings(args));
            let direct = command::parse(&argv, &mut std::io::empty())?;
            let direct_err = command::Command::run(&Land, &direct).unwrap_err();
            let wrapped = direct_err.downcast_ref::<command::WithValue>().unwrap();
            assert!(wrapped.error.is::<command::Usage>(), "{args:?}");
            assert_eq!(command::exit_code_for(&direct_err), command::EXIT_FAIL);
            let parsed = command::parse(&argv, &mut std::io::empty());
            let (mut out, mut err_out) = (Vec::new(), Vec::new());
            let code = run(&argv, parsed, &mut std::io::empty(), &mut out, &mut err_out);
            assert_eq!(code, 1, "{args:?}");
            let value: serde_json::Value = serde_json::from_slice(&out)?;
            let message = value["error"].as_str().unwrap_or("");
            assert!(message.contains(expected), "{args:?}: {value}");
            let stderr = String::from_utf8(err_out)?;
            assert!(stderr.contains(expected), "{args:?}: {stderr}");
        }
        let argv = strings(&["--json", "pending", "--request", "-"]);
        let mut stdin = &b"{}"[..];
        let direct = command::parse(&argv, &mut stdin)?;
        let direct_err = command::Command::run(&Land, &direct).unwrap_err();
        let wrapped = direct_err.downcast_ref::<command::WithValue>().unwrap();
        assert!(wrapped.error.is::<command::Usage>());
        assert_eq!(command::exit_code_for(&direct_err), command::EXIT_FAIL);
        let mut stdin = &b"{}"[..];
        let parsed = command::parse(&argv, &mut stdin);
        let (mut out, mut err_out) = (Vec::new(), Vec::new());
        let code = run(&argv, parsed, &mut std::io::empty(), &mut out, &mut err_out);
        assert_eq!(code, 1);
        let value: serde_json::Value = serde_json::from_slice(&out)?;
        assert_eq!(value, json!({"error": "pending takes no request"}));
        assert_eq!(
            String::from_utf8(err_out)?,
            "lander: pending takes no request\n"
        );
        // Untrusted option values are not echoed in diagnostics.
        for args in [
            &["--json", "pending", "--repo", "token=example"][..],
            &["--json", "pending", "--limit", "token=example"],
            &["--json", "pending", "--token=example"],
        ] {
            let argv = strings(args);
            let parsed = command::parse(&argv, &mut std::io::empty());
            let (mut out, mut err_out) = (Vec::new(), Vec::new());
            let code = run(&argv, parsed, &mut std::io::empty(), &mut out, &mut err_out);
            assert_eq!(code, 1, "{args:?}");
            let stdout = String::from_utf8(out)?;
            let stderr = String::from_utf8(err_out)?;
            assert!(!stdout.contains("example"), "{args:?}: {stdout}");
            assert!(!stderr.contains("example"), "{args:?}: {stderr}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn pending_filters_asks_by_repo_overdue_and_limit() -> Result<()> {
        let (hub, clock) = MemoryHub::scripted();
        let lander = hub.connect("lander");
        let reader = hub.connect("reader");
        hub.reads("reader", &["doc.lander.queue.>".into()]);
        clock.set(parse_stamp("20261218T204000Z").unwrap());
        let ask = |repo: &str, pr: u64, head: &str, asked_at: &str, request: &str| {
            json!({
                "repo": repo,
                "pr": pr,
                "head": head.repeat(40),
                "asked_at": asked_at,
                "revision": 1,
                "request": request,
            })
        };
        let alpha = json!({
            "repo": "alpha",
            "asks": [
                ask("alpha", 10, "a", "20261218T200000Z", "land-10"),
                ask("alpha", 12, "b", "20261218T200500Z", "land-12"),
                ask("alpha", 11, "c", "20261218T202000Z", "land-11"),
            ],
        });
        let beta = json!({
            "repo": "beta",
            "asks": [
                ask("beta", 20, "d", "20261218T200200Z", "land-20"),
                ask("beta", 21, "e", "20261218T203000Z", "land-21"),
            ],
        });
        let gamma = json!({
            "repo": "gamma",
            "asks": [ask("gamma", 30, "f", "20261218T203500Z", "land-30")],
        });
        lander.doc_create("doc.lander.queue.alpha", alpha).await?;
        lander.doc_create("doc.lander.queue.beta", beta).await?;
        lander.doc_create("doc.lander.queue.gamma", gamma).await?;

        let ids = |done: &command::Done| -> Vec<String> {
            let rows = done.value.as_array().unwrap();
            let mut out = Vec::new();
            for row in rows {
                let repo = row["repo"].as_str().unwrap();
                out.push(format!("{repo}#{}", row["pr"]));
            }
            out
        };
        let run_filter = |args: &[&str]| {
            let filter = PendingFilter::parse(&strings(args));
            let reader = &reader;
            async move { run_pending(reader, &filter?, 1800).await }
        };

        let all = run_filter(&[]).await?;
        let expected = "alpha#10 beta#20 alpha#12 alpha#11 beta#21 gamma#30";
        assert_eq!(ids(&all).join(" "), expected);

        let by_pos = run_filter(&["alpha"]).await?;
        let by_flag = run_filter(&["--repo", "alpha"]).await?;
        let by_inline = run_filter(&["--repo=alpha"]).await?;
        assert_eq!(by_pos, by_flag);
        assert_eq!(by_pos, by_inline);
        assert_eq!(ids(&by_pos), ["alpha#10", "alpha#12", "alpha#11"]);

        let overdue = run_filter(&["--overdue"]).await?;
        assert_eq!(ids(&overdue), ["alpha#10", "beta#20", "alpha#12"]);
        let rows = overdue.value.as_array().unwrap();
        assert!(rows.iter().all(|r| r["overdue"].as_bool() == Some(true)));

        let limited = run_filter(&["--limit", "2"]).await?;
        assert_eq!(ids(&limited), ["alpha#10", "beta#20"]);
        assert_eq!(
            ids(&run_filter(&["--limit", "10"]).await?).join(" "),
            expected
        );

        let combined = run_filter(&["--repo", "alpha", "--overdue", "--limit", "1"]).await?;
        let combined_pos = run_filter(&["alpha", "--overdue", "--limit=1"]).await?;
        assert_eq!(combined, combined_pos);
        assert_eq!(ids(&combined), ["alpha#10"]);
        assert!(combined.text.contains("alpha#10"));
        assert!(combined.text.contains("overdue"));

        let beta_overdue = run_filter(&["--repo", "beta", "--overdue", "--limit", "5"]).await?;
        assert_eq!(ids(&beta_overdue), ["beta#20"]);

        let empty_overdue = run_filter(&["--repo", "gamma", "--overdue"]).await?;
        assert_eq!(empty_overdue.value, json!([]));
        assert_eq!(empty_overdue.text, "No open Land asks.");

        let missing = run_filter(&["--repo", "missing"]).await?;
        assert_eq!(missing.value, json!([]));
        assert_eq!(missing.text, "No open Land asks.");
        Ok(())
    }

    #[test]
    fn request_errors_omit_the_supplied_name() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let bad = dir.path().join("bad.json");
        std::fs::write(&bad, "{")?;
        let missing = dir.path().join("token=example\nseen");
        for (file, why) in [
            (
                missing.to_str().unwrap(),
                "cannot read the request file (entity not found)",
            ),
            (bad.to_str().unwrap(), "the request file is not valid JSON"),
        ] {
            let args: Vec<String> = ["--json", "override", "--request", file]
                .map(String::from)
                .into();
            let parsed = command::parse(&args, &mut std::io::empty());
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = run(&args, parsed, &mut std::io::empty(), &mut out, &mut err);
            assert_eq!(code, 1);
            let value: serde_json::Value = serde_json::from_slice(&out)?;
            assert_eq!(value, serde_json::json!({"error": why}));
            assert_eq!(String::from_utf8(err)?, format!("lander: {why}\n"));
        }
        Ok(())
    }
}
