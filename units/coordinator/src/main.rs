use anyhow::Result;
use hgl_ai_coordinator::{
    Dispatch, Kept, Live, Refiller, Settings, Tuning, accounts, blocked, health, one_more, place,
    step, triage, why,
};
use hgl_ai_kit::{
    Check, Hub, Service, UtcClock, command,
    hub::nats::NatsHub,
    settings::{self, HubSettings},
};
use std::{
    future::Future,
    path::{Path, PathBuf},
    sync::Arc,
};

/// The part of the service's table that a read needs. The operator's host file
/// has no table of this unit, only the common `[hub]`.
#[derive(serde::Deserialize)]
struct Reader {
    hub: Option<HubSettings>,
}

fn reader(path: &Path) -> Result<HubSettings> {
    let own: Reader = settings::load_from(path, "coordinator")?;
    Ok(match own.hub {
        Some(hub) => hub,
        None => settings::load_from(path, "hub")?,
    })
}

/// The figures of a command. What is wrong with them does not stop it.
fn figures(ctx: &command::Ctx) -> Tuning {
    let (tuning, bad) = Tuning::of_command(ctx);
    for line in bad {
        eprintln!("coordinator: {line}; the default is in force for this command");
    }
    tuning
}

/// The same with the live rules over them, for a command that waits on the hub.
async fn live_figures(ctx: &command::Ctx, hub: &dyn Hub) -> Tuning {
    let (tuning, bad) = figures(ctx).for_command(hub).await;
    if let Some(why) = bad {
        eprintln!("coordinator: {why}; the host file's figures are in force for this command");
    }
    tuning
}

fn with_hub<Fut>(ctx: &command::Ctx, run: impl FnOnce(Arc<dyn Hub>) -> Fut) -> Result<command::Done>
where
    Fut: Future<Output = Result<command::Done>>,
{
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            // A turn has its relay, and may have no host file.
            let hub = command::hub(ctx, || reader(&ctx.host_file()?)).await?;
            run(hub).await
        })
}

struct Coordinator;

impl command::Command for Coordinator {
    fn unit(&self) -> &str {
        "coordinator"
    }

    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    fn checks(&self, ctx: &command::Ctx) -> Vec<Check> {
        health::checks(ctx)
    }

    fn run(&self, ctx: &command::Ctx) -> Result<command::Done> {
        if health::asked(ctx)? {
            return health::run(self, ctx);
        }
        if let Some(asked) = accounts::asked(ctx)? {
            return with_hub(ctx, |hub| async move {
                accounts::show(hub.as_ref(), &asked).await
            });
        }
        if let Some(asked) = blocked::asked(ctx)? {
            return with_hub(ctx, |hub| async move {
                blocked::show(hub.as_ref(), &asked).await
            });
        }
        if let Some(asked) = triage::asked(ctx)? {
            return with_hub(ctx, |hub| async move {
                triage::show(hub.as_ref(), &asked).await
            });
        }
        if let Some(asked) = one_more::asked(ctx)? {
            return with_hub(ctx, |hub| async move {
                let tuning = live_figures(ctx, hub.as_ref()).await;
                one_more::send(hub.as_ref(), asked, &tuning).await
            });
        }
        if let Some(seat) = place::asked(ctx)? {
            return with_hub(
                ctx,
                |hub| async move { place::show(hub.as_ref(), &seat).await },
            );
        }
        if let Some(place) = why::message_asked(ctx)? {
            return with_hub(ctx, |hub| async move {
                why::turn_message(hub.as_ref(), place).await
            });
        }
        let step = step::asked(ctx)?;
        let asked = match step {
            Some(_) => None,
            None => why::asked(ctx)?,
        };
        let path = ctx.host_file()?;
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                if let Some(step) = step {
                    let hub = connect(&reader(&path)?).await?;
                    let tuning = live_figures(ctx, &hub).await;
                    return step::send(&hub, step, &tuning).await;
                }
                let Some(task) = asked else {
                    serve(path).await?;
                    return Ok(command::Done::new(serde_json::Value::Null, ""));
                };
                let hub = connect(&reader(&path)?).await?;
                let (done, beside) = why::why(&hub, &task, &figures(ctx)).await?;
                for line in beside {
                    eprintln!("coordinator: {line}");
                }
                Ok(done)
            })
    }
}

async fn connect(hub: &HubSettings) -> Result<NatsHub> {
    Ok(NatsHub::connect(&hub.url, &hub.credential_path()?, Arc::new(UtcClock)).await?)
}

async fn serve(path: PathBuf) -> Result<()> {
    let config: Settings = settings::load_from(&path, "coordinator")?;
    anyhow::ensure!(config.bind_seconds > 0, "invalid bind_seconds");
    let hub: Arc<dyn hgl_ai_kit::Hub> = Arc::new(connect(&config.hub).await?);
    let service = Service::new("coordinator", env!("CARGO_PKG_VERSION"), hub.clone());
    let kept = Kept::default();
    let landing = std::fs::read_to_string(config.landing)?;
    let dispatch = Dispatch {
        notes: Arc::new(hgl_ai_coordinator::Inbox),
        landing: toml::from_str(&landing)?,
        bind_seconds: config.bind_seconds,
        tuning: Live::at(path.clone()),
        kept: kept.clone(),
    };
    let monitor = hgl_ai_coordinator::expected::Monitor::new(&dispatch.landing);
    let refiller = Refiller::new(dispatch.notes.clone(), toml::from_str(&landing)?);
    let running = dispatch.start(service).await?;
    // Parked rows wake when their task timeline catches up (wake.rs).
    tokio::select! {
        done = running.join() => done?,
        never = hgl_ai_coordinator::expected::watch(monitor, hub.clone(), Live::at(path.clone()), kept.clone()) => match never {},
        never = hgl_ai_coordinator::watch_follow(hub.clone(), Live::at(path.clone()), kept.clone()) => match never {},
        never = hgl_ai_coordinator::watch_accounts(hub.clone(), Live::at(path.clone()), kept.clone()) => match never {},
        never = place::watch_places(hub.clone(), Live::at(path.clone()), kept.clone()) => match never {},
        never = refiller.watch(hub.clone(), Live::at(path.clone()), kept.clone()) => match never {},
        never = hgl_ai_coordinator::watch_retries(hub.clone()) => match never {},
        never = hgl_ai_coordinator::watch(hub, Live::at(path), kept) => match never {},
    }
    Ok(())
}

fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let checked = accounts::check_raw(&args)
        .and_then(|_| blocked::check_raw(&args))
        .and_then(|_| triage::check_raw(&args))
        .and_then(|_| health::check_raw(&args));
    if let Err(err) = checked {
        hgl_ai_kit::log::init("warn");
        let mut stdin = std::io::stdin().lock();
        let code = command::run_parsed(
            &Coordinator,
            &args,
            Err(err),
            &mut stdin,
            &mut command::stdout(),
            &mut std::io::stderr(),
        );
        return std::process::ExitCode::from(u8::try_from(code).unwrap_or(1));
    }
    command::main(&Coordinator)
}
