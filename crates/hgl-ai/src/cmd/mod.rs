//! Command groups. Exit status (docs/design.md §2): 0 success, 1 failure, 2 usage,
//! 3 a gate not satisfied, 10 hub unreachable.

pub mod agent;
mod audit;
pub mod backtest;
pub mod bridge;
pub mod build;
pub mod builder;
pub mod cap;
pub mod client;
pub mod config;
pub mod console;
pub mod doctor;
pub mod event;
pub mod fleet;
pub mod forge;
pub mod gh;
pub mod hold;
pub mod host;
pub mod lan;
pub mod land;
pub mod note;
pub mod owner;
pub mod precheck;
pub mod review;
pub mod route;
pub mod runbook;
pub mod schedule;
pub mod scheduler;
pub mod screen;
pub mod seat;
pub mod sequence;
pub mod server;
pub mod slack;
pub mod state;
pub mod tree;
pub mod usage;
pub mod work;

use std::path::PathBuf;

use anyhow::Context as _;
use hgl_ai_config::Config;

pub const EXIT_OK: i32 = 0;
pub const EXIT_FAIL: i32 = 1;
pub const EXIT_NOT_READY: i32 = 3;
pub const EXIT_UNREACHABLE: i32 = 10;

/// Global options every command sees.
pub struct Ctx {
    pub config_path: Option<PathBuf>,
    pub json: bool,
}

impl Ctx {
    pub fn config_path(&self) -> anyhow::Result<PathBuf> {
        match &self.config_path {
            Some(p) => Ok(p.clone()),
            None => Ok(Config::default_path()?),
        }
    }

    pub fn load_config(&self) -> anyhow::Result<Config> {
        let p = self.config_path()?;
        Config::load(&p).with_context(|| {
            format!(
                "no usable configuration at {}; run `hgl-ai client install`",
                p.display()
            )
        })
    }
}

/// Raise the soft file-descriptor limit to the hard one for a daemon and the processes
/// it starts (hgl-ai#1157, hgl-ai#1146). Parallel steps exhaust a 1024 login or service
/// default; a failed raise is a warning, never fatal.
pub(crate) fn raise_nofile(what: &str) {
    match hgl_ai_cap::nofile::raise() {
        Ok(Some(soft)) => tracing::debug!("{what}: soft file-descriptor limit raised to {soft}"),
        Ok(None) => {}
        Err(e) => tracing::warn!(
            "{what}: cannot raise the soft file-descriptor limit ({e}); parallel steps may run \
             out of descriptors"
        ),
    }
}

/// A gate that is not satisfied; maps to exit status 3.
#[derive(Debug, thiserror::Error)]
#[error("not ready: {0}")]
pub struct NotReady(pub String);

pub fn exit_code_for(e: &anyhow::Error) -> i32 {
    if e.downcast_ref::<NotReady>().is_some() {
        return EXIT_NOT_READY;
    }
    if let Some(hgl_ai_bus::BusError::Unreachable { .. }) = e.downcast_ref::<hgl_ai_bus::BusError>()
    {
        return EXIT_UNREACHABLE;
    }
    EXIT_FAIL
}

/// A repository argument as its one key ([`hgl_ai_proto::repo_key`]): GitHub's names ignore
/// case, so `Alpha` and `alpha` are one repository's records, locks and pins.
pub(crate) fn repo_arg(s: &str) -> Result<String, String> {
    Ok(hgl_ai_proto::repo_key(s))
}
