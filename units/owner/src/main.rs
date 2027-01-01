use std::sync::Arc;

use anyhow::Result;
use chrono::Local;
use hgl_ai_kit::{Check, UtcClock, command, hub::nats::NatsHub, settings};
use hgl_ai_owner::{
    command::{Cmd, parse, read},
    find, old, service,
    settings::Live,
    since::since,
    terminal::{Outbox, check_caller},
    way,
};

#[derive(serde::Deserialize)]
struct Settings {
    hub: settings::HubSettings,
}

struct Owner;

impl command::Command for Owner {
    fn unit(&self) -> &str {
        "owner"
    }

    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    fn checks(&self, ctx: &command::Ctx) -> Vec<Check> {
        let settings = match ctx.host_file() {
            Ok(path) => Live::at(&path).check(),
            Err(e) => Check::fail("settings", format!("{e:#}"), "see the host file's path"),
        };
        let waiting = Outbox::of(&ctx.env).ok().map(|o| o.check());
        [settings].into_iter().chain(waiting).collect()
    }

    fn run(&self, ctx: &command::Ctx) -> Result<command::Done> {
        let args: Vec<&str> = ctx.args.iter().map(String::as_str).collect();
        if ctx.request.is_some() {
            return Err(command::Usage("hgl-ai thread takes no --request".into()).into());
        }
        // The arguments are read whole before the hub is reached.
        let cmd = parse(&args)?;
        if cmd == Cmd::Ways {
            return Ok(way::list());
        }
        // The front gives the kit `thread health`, which it does not know as `health`.
        if cmd == Cmd::Health {
            let checks = self.checks(ctx);
            let lines: String = checks.iter().map(|c| c.line() + "\n").collect();
            let value = hgl_ai_kit::way::health(self.unit(), self.version(), &checks);
            return Ok(command::Done::new(value, lines));
        }
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                if cmd == Cmd::Serve {
                    let path = ctx.host_file()?;
                    let cfg = settings::load_from::<Settings>(&path, "owner")?.hub;
                    let clock = Arc::new(UtcClock);
                    let hub = NatsHub::connect(&cfg.url, &cfg.credential_path()?, clock).await?;
                    let live = Arc::new(Live::at(&path));
                    service::start(Arc::new(hub), live).await?.join().await?;
                    return Ok(command::Done::new(serde_json::Value::Null, ""));
                }
                let live = ctx
                    .host_file()
                    .map_or_else(|_| Live::default(), |p| Live::at(&p));
                // A person's command goes with the caller's own `[hub]`, and one in a control
                // seat's turn by the turn's relay, where there may be no host file.
                let hub = command::hub(ctx, || Ok(settings::load_from(&ctx.host_file()?, "hub")?));
                if let Cmd::Record(words) = cmd {
                    check_caller(&ctx.env)?;
                    let outbox = Outbox::of(&ctx.env)?;
                    let tuning = live.refresh();
                    // Kept first: the words outlast a hub that is away and a stop of this
                    // command.
                    let own = outbox.keep(words, Local::now(), tuning.waiting())?;
                    let hub = hub.await.map_err(|e| outbox.waits(e))?;
                    let wait = live.effective(hub.as_ref()).await.answer_wait();
                    return outbox.send(hub.as_ref(), wait, &own).await;
                }
                let hub = hub.await?;
                match cmd {
                    Cmd::Order(order) => {
                        order
                            .send(
                                hub.as_ref(),
                                live.effective(hub.as_ref()).await.answer_wait(),
                            )
                            .await
                    }
                    Cmd::Find(order) => {
                        let wait = live.effective(hub.as_ref()).await.answer_wait();
                        order
                            .find(hub.as_ref(), wait, |v| {
                                find::printed(v, live.forge().as_deref())
                            })
                            .await
                    }
                    Cmd::Since { start, limit } => {
                        let most = live.effective(hub.as_ref()).await.since_lines as usize;
                        let (most, forge) = (limit.unwrap_or(most), live.forge());
                        Ok(since(hub.as_ref(), &start, most, forge.as_deref()).await?)
                    }
                    Cmd::Import { rows, dry } => {
                        let tuning = live.effective(hub.as_ref()).await;
                        let dry = dry.then(|| tuning.limits());
                        old::bring(hub.as_ref(), rows, dry, tuning.answer_wait()).await
                    }
                    cmd => {
                        live.refresh();
                        read(hub.as_ref(), &cmd, live.forge().as_deref()).await
                    }
                }
            })
    }
}

fn main() -> std::process::ExitCode {
    command::main(&Owner)
}
