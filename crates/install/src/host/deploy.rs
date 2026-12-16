//! One deployer owns the private stage for its lifetime. The management
//! record fences every side effect and remembers failures across restarts.
//! Only a fresh fetch of refs/heads/main can begin a build.
mod local;
mod round;
#[cfg(test)]
mod tests;

use std::{path::PathBuf, time::Duration};

use hgl_ai_bus::{Bus, Credential, TickSubscriber, upgrade};
use hgl_ai_config::{Config, HubDeploy};
use hgl_ai_proto::{Kind, Note, Seat, host::DEPLOY_SCHEDULE};

use crate::{Os, Result, System, io_at, other, service::Service};
use local::{Inspection, Local, Status, Verb};

use hgl_ai_proto::host::{AlertPosition, DeployRecord as Record, DeployState as State};

trait Journal {
    fn now(&self) -> i64;
    async fn save(&mut self, record: &Record) -> Result<()>;
    type Ticket;
    async fn reserve(&self) -> Result<(AlertPosition, Self::Ticket)>;
    async fn delivered(&self, sha: &str, at: &AlertPosition) -> Result<bool>;
    async fn alert(&self, sha: &str, why: &str, ticket: &Self::Ticket) -> Result<()>;
    async fn daemons(&self, sha: &str, since_us: i64) -> Result<bool>;
}

struct Hub<'a> {
    bus: &'a Bus,
    host: &'a str,
    controller: Seat,
    services: &'a HubDeploy,
    revision: u64,
}

impl Journal for Hub<'_> {
    fn now(&self) -> i64 {
        chrono::Utc::now().timestamp_micros()
    }
    async fn save(&mut self, record: &Record) -> Result<()> {
        self.revision = self.bus.deploy_replace(record, self.revision).await?;
        Ok(())
    }
    type Ticket = hgl_ai_bus::NotePosition;
    async fn reserve(&self) -> Result<(AlertPosition, Self::Ticket)> {
        let ticket = self.bus.reserve_note_position().await?;
        Ok((
            AlertPosition {
                stream_created: ticket.stream_created.clone(),
                after: ticket.after,
            },
            ticket,
        ))
    }
    async fn delivered(&self, sha: &str, at: &AlertPosition) -> Result<bool> {
        self.bus
            .close_note_position(
                Some(&at.stream_created),
                at.after,
                &self.controller,
                &format!("hub-deploy/{sha}"),
            )
            .await?
            .ok_or_else(|| other("deploy alert history unavailable"))
    }
    async fn alert(&self, sha: &str, why: &str, ticket: &Self::Ticket) -> Result<()> {
        let note = Note::new(
            Seat::new(DEPLOY_SCHEDULE).expect("service name"),
            self.controller.clone(),
            Kind::Note,
            format!("Hub deploy {sha} failed ({why}). See HGL_MANAGEMENT/deploy."),
        );
        self.bus
            .send_with_id_after(&note, &format!("hub-deploy/{sha}"), ticket)
            .await?;
        Ok(())
    }
    async fn daemons(&self, sha: &str, since_us: i64) -> Result<bool> {
        Ok(self
            .bus
            .deploy_daemons(self.host, sha, since_us, self.services)
            .await?)
    }
}

struct Deployer<'a, J> {
    local: Local<'a>,
    hub: J,
    record: Record,
    services: HubDeploy,
}

pub(crate) fn matches(cfg: &Config, cred: Option<&Credential>) -> bool {
    matches!(cred, Some(Credential::Nkey { user: Some(name), role: Some(role), .. })
        if role == "host" && crate::users::deploy_controller(name).is_some_and(|s| s.as_str() == cfg.github.controller))
}

pub async fn run(cfg: &Config, cred: Option<Credential>, sys: &dyn System) -> Result<i32> {
    if sys.env().os != Os::Linux || !matches(cfg, cred.as_ref()) {
        return Err(other(
            "hub deployment requires Linux and its deploy_CONTROLLER host credential",
        ));
    }
    let services = cfg
        .hub_deploy
        .as_ref()
        .ok_or_else(|| other("missing [hub_deploy]"))?;
    let stage = std::env::var_os("HGL_AI_DEPLOY_STAGE")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute() && sys.exists(p))
        .ok_or_else(|| other("missing deploy stage"))?;
    let _guard = sys.lock_exclusive(&stage).map_err(io_at(&stage))?;
    let dir = cfg.data_dir()?.join("deploy");
    let local = Local {
        sys,
        stage,
        src: dir.join("src"),
        target: dir.join("target"),
        url: cfg.resolve_forge_repo("hgl-ai")?.clone_url,
    };
    let mut watch = upgrade::watch_binary();
    let c = crate::hub::connect_as(cfg, cred.clone())
        .await
        .map_err(other)?;
    super::boundary(&c).await?;
    let bus = Bus::connect_configured(cfg, cred).await?;
    if !bus.uses_role_account() {
        return Err(other("deployment requires role accounts"));
    }
    let (record, revision) = bus.deploy_record().await?;
    let hub = Hub {
        bus: &bus,
        host: &cfg.host,
        controller: cfg.controller()?,
        services,
        revision,
    };
    let mut deployer = Deployer {
        local,
        hub,
        record: record.unwrap_or_default(),
        services: services.clone(),
    };
    // Finish an interrupted change even if the scheduler is down.
    Box::pin(deployer.recover()).await?;
    let mut ticks = TickSubscriber::durable(&bus, DEPLOY_SCHEDULE, [DEPLOY_SCHEDULE]).await?;
    loop {
        let tick = tokio::select! {
            biased;
            _ = upgrade::fired(&mut watch) => return Ok(upgrade::EXIT_RESTART),
            tick = ticks.next(Duration::from_secs(30)) => tick?,
        };
        if let Some(tick) = tick {
            // A tick is just a wakeup. Ack before the long build. Intermediate
            // ticks coalesce naturally when the next pass reads current main.
            tick.ack().await?;
            Box::pin(deployer.round()).await?;
        }
    }
}
