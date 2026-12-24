use std::{path::PathBuf, sync::Arc};

use anyhow::{Context as _, Result};
use hgl_ai_kit::{
    Hub, UtcClock, command,
    hub::nats::NatsHub,
    settings::{self, HubSettings, expand},
    way::Check,
};
use hgl_ai_release::{
    List,
    command::{Cmd, parse, plan, prepare, status},
    figures::Live,
    forge::{self, Fleet},
    prepare::Preparer,
    service,
    sources::{Absent, Forge},
};

/// `[release]` of the service's host file, as far as it is fixed from its start.
/// `[release.prepare]` is read again at each use ([`Live`]).
#[derive(serde::Deserialize)]
struct Settings {
    hub: HubSettings,
    forge: Option<forge::Settings>,
    /// Where the copies of the repositories are. Without it, `release-copies` beside the
    /// host file.
    copies: Option<String>,
}

struct Release;

impl command::Command for Release {
    fn unit(&self) -> &str {
        "release"
    }

    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    fn checks(&self, _ctx: &command::Ctx) -> Vec<Check> {
        vec![service::check(&List::own())]
    }

    fn run(&self, ctx: &command::Ctx) -> Result<command::Done> {
        let cmd = parse(ctx)?;
        if let Cmd::Plan(repo) = &cmd {
            return plan(&List::own()?, repo);
        }
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                if cmd == Cmd::Serve {
                    return serve(ctx.host_file()?).await;
                }
                // The unit's own credential is in a login that nobody else reads: a reader
                // goes with the caller's `[hub]`, or with the relay of its turn.
                let caller = || Ok(settings::load_from(&ctx.host_file()?, "hub")?);
                let hub = command::hub(ctx, caller).await?;
                match &cmd {
                    Cmd::Prepare {
                        repo,
                        version,
                        wait,
                    } => prepare(hub.as_ref(), repo, version.as_deref(), *wait).await,
                    _ => status(hub.as_ref(), &List::own()?).await,
                }
            })
    }
}

async fn serve(host_file: PathBuf) -> Result<command::Done> {
    let settings: Settings = settings::load_from(&host_file, "release")?;
    let list = Arc::new(List::own()?);
    let figures = Arc::new(Live::new(Some(host_file.clone())));
    let forge: Arc<dyn Forge> = match settings.forge {
        None => Arc::new(Absent("the host file has no [release.forge]")),
        Some(forge) => {
            let copies = match &settings.copies {
                Some(copies) => expand(copies).context("[release] copies")?,
                None => host_file.with_file_name("release-copies"),
            };
            Arc::new(Fleet::new(forge, copies, figures.clone(), list.clone())?)
        }
    };
    let github = Arc::new(Absent("this version has no GitHub client (hgl-ai#4349)"));
    let (url, credential) = (&settings.hub.url, settings.hub.credential_path()?);
    let hub = NatsHub::connect(url, &credential, Arc::new(UtcClock)).await?;
    let hub: Arc<dyn Hub> = Arc::new(hub);
    let preparer = Preparer::new(hub.clone(), list, figures, forge, github);
    service::start(hub, preparer).await?.join().await?;
    Ok(command::Done::new(serde_json::Value::Null, ""))
}

fn main() -> std::process::ExitCode {
    command::main(&Release)
}
