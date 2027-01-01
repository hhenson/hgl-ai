use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context as _, Result};
use hgl_ai_kit::{
    Hub, UtcClock, command,
    hub::nats::NatsHub,
    settings::{self, HubSettings, expand},
    way::Check,
};
use hgl_ai_release::{
    List,
    command::{Cmd, act, parse, plan, prepare, status, sync},
    figures::Live,
    forge::{self, Fleet},
    git::{Copies, Shelf},
    github::{Client, http::Http, proof::prove},
    hosted::{Run, Step, programs::Real},
    installed::Installed,
    intake::{self, Intake},
    prepare::Preparer,
    revoked::Rules,
    service,
    sources::{Absent, Forge},
    sync::Syncer,
    way,
};

/// `[release]` of the service's host file, as far as it is fixed from its start.
/// `[release.prepare]`, `[release.sync]` and `[release.intake]` are read again at each use ([`Live`]).
#[derive(serde::Deserialize)]
struct Settings {
    hub: HubSettings,
    forge: Option<forge::Settings>,
    #[serde(flatten)]
    copies: Copied,
}

/// Where the copies of the repositories are. Without it, `release-copies` beside the host
/// file. The proof needs no other key of `[release]` itself, so no hub.
#[derive(serde::Deserialize)]
struct Copied {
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
        if cmd == Cmd::Ways {
            return Ok(way::list());
        }
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                match &cmd {
                    Cmd::Hosted(step) => return hosted(ctx, step).await,
                    Cmd::Serve => return serve(ctx.host_file()?).await,
                    Cmd::GithubProof(repo) => return github_proof(ctx.host_file()?, repo).await,
                    _ => {}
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
                    Cmd::Sync { repo, wait } => sync(hub.as_ref(), repo, *wait).await,
                    Cmd::Status { repo, wait } => {
                        status(hub.as_ref(), &List::own()?, repo.as_deref(), *wait).await
                    }
                    Cmd::Intake(repo) => {
                        intake::show(hub.as_ref(), &List::own()?, repo.as_deref()).await
                    }
                    Cmd::Act(asked) => act(hub.as_ref(), asked).await,
                    Cmd::Override(order) => way::send(hub.as_ref(), order).await,
                    Cmd::Serve
                    | Cmd::Plan(_)
                    | Cmd::Ways
                    | Cmd::GithubProof(_)
                    | Cmd::Hosted(_) => {
                        unreachable!("done above")
                    }
                }
            })
    }
}

impl Copied {
    fn at(&self, host_file: &Path) -> Result<PathBuf> {
        match &self.copies {
            Some(copies) => expand(copies).context("[release] copies"),
            None => Ok(host_file.with_file_name("release-copies")),
        }
    }
}

/// GitHub by `[release.github]` and `[release.public]`, with its copies on `shelf`.
fn github(host_file: &Path, shelf: Arc<Shelf>, list: Arc<List>) -> Result<Client> {
    let figures = Arc::new(Live::new(Some(host_file.to_owned())));
    let git = Arc::new(Copies::new(shelf, figures.clone(), list.clone()));
    let http = Arc::new(Http::new()?);
    Ok(Client::new(figures, list, http, git, Arc::new(UtcClock)))
}

/// In the checkout of the released commit, which is where the workflow starts it.
async fn hosted(ctx: &command::Ctx, step: &Step) -> Result<command::Done> {
    let run = Run {
        env: ctx.env.clone(),
        root: std::env::current_dir()?,
        list: Arc::new(List::own()?),
        http: Arc::new(Http::new()?),
        programs: Box::new(Real),
        clock: Arc::new(UtcClock),
    };
    run.step(step).await
}

async fn github_proof(host_file: PathBuf, repo: &str) -> Result<command::Done> {
    let copied: Copied = settings::load_from(&host_file, "release")?;
    // Beside the service's own copies, which it must not touch.
    let copies = copied.at(&host_file)?.join("github-proof");
    let client = github(&host_file, Shelf::new(copies), Arc::new(List::own()?))?;
    prove(&client.on_scratch(repo)?, repo).await
}

async fn serve(host_file: PathBuf) -> Result<command::Done> {
    let settings: Settings = settings::load_from(&host_file, "release")?;
    // The forge and GitHub share the copies, and so their locks.
    let shelf = Shelf::new(settings.copies.at(&host_file)?);
    let list = Arc::new(List::own()?);
    let figures = Arc::new(Live::new(Some(host_file.clone())));
    let forge: Arc<dyn Forge> = match settings.forge {
        None => Arc::new(Absent("the host file has no [release.forge]")),
        Some(forge) => {
            let (figures, list) = (figures.clone(), list.clone());
            Arc::new(Fleet::new(forge, shelf.clone(), figures, list)?)
        }
    };
    let github = Arc::new(github(&host_file, shelf, list.clone())?);
    let (url, credential) = (&settings.hub.url, settings.hub.credential_path()?);
    let hub = NatsHub::connect(url, &credential, Arc::new(UtcClock)).await?;
    let hub: Arc<dyn Hub> = Arc::new(hub);
    let synced = Arc::new(Live::new(Some(host_file.clone())));
    let syncer = Syncer::new(
        hub.clone(),
        list.clone(),
        synced,
        forge.clone(),
        github.clone(),
    );
    let taken = Arc::new(Live::new(Some(host_file.clone())));
    let intake = Intake::new(hub.clone(), list.clone(), taken, github.clone());
    let preparer = Preparer::new(
        hub.clone(),
        list,
        figures,
        forge,
        github.clone(),
        Rules::new(Some(host_file.clone())),
    )
    .publishing(github);
    let installed = Installed::new(Some(host_file));
    let running = service::start(hub, preparer, syncer, intake, installed).await?;
    running.join().await?;
    Ok(command::Done::new(serde_json::Value::Null, ""))
}

fn main() -> std::process::ExitCode {
    command::main(&Release)
}
