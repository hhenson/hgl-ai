//! `hgl-ai client`: configure this host as a client of a hub (docs/install.md).

use hgl_ai_install::{BusHub, DryRun, Os, System, client, service::Service, train};

use super::server::{lift, real_system};
use super::{Ctx, EXIT_OK, EXIT_UNREACHABLE};

pub(super) mod relabel;

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    cmd: Sub,
}

#[derive(clap::Subcommand)]
enum Sub {
    /// Rename this client's host label and move its registered worktrees.
    Relabel(relabel::Args),
    /// Write config.toml, copy the token, check the hub, install the skill and the bridge
    /// and builder services.
    Install(InstallArgs),
    /// Print the skill file used by this account for a runtime.
    SkillPath { runtime: hgl_ai_proto::Runtime },
    /// Start the bridge and builder services as their selected units; a running unselected
    /// unit is selected instead of a second one started. For restore scripts.
    Start {
        /// Print what would change; change nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Configure a LaunchDaemon's private home without installing a login service.
    #[command(hide = true)]
    ConfigureDaemon {
        #[command(flatten)]
        args: InstallArgs,
        #[arg(long)]
        builder: bool,
        #[arg(long)]
        check_credential: bool,
    },
    /// The landing train's user timers, one per repository with a train (Linux). Run as the
    /// account that may call the landing helper.
    Train {
        #[command(subcommand)]
        cmd: TrainTimers,
    },
    /// Remove the bridge service and the skills; keep config.toml and the token unless --purge.
    Uninstall {
        /// Remove the attended macOS client, keeping the user's personal CLI state.
        #[arg(long)]
        single_user: bool,
        /// Also remove config.toml and the token copy.
        #[arg(long)]
        purge: bool,
        /// Print what would change; change nothing.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(clap::Subcommand)]
enum TrainTimers {
    /// Write hgl-ai-train@.service and .timer and enable the timers.
    Install {
        /// The fleet bot's GitHub token, mode 0600; written to train-gh.env beside
        /// config.toml. Not needed with [github] token_file, or to keep an earlier one.
        #[arg(long, value_name = "FILE")]
        token_file: Option<String>,
        /// Enable lingering (`loginctl enable-linger`) so the timers run without a login.
        #[arg(long)]
        linger: bool,
        /// Print what would change; change nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Disable and remove the timers; keep train-gh.env unless --purge.
    Uninstall {
        /// Also remove train-gh.env.
        #[arg(long)]
        purge: bool,
        /// Print what would change; change nothing.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum BuilderRuntime {
    Native,
    Podman,
}

#[derive(clap::Args)]
struct InstallArgs {
    /// Hub URL, `nats://<host>:<port>`.
    #[arg(long)]
    hub: String,
    /// Source credential. A login client copies it to hub.token_file (default beside config.toml) with mode 0600.
    #[arg(long)]
    token_file: String,
    /// This host's label: [a-z0-9-], never a network name.
    #[arg(long)]
    host: String,
    /// Where task directories live (overrides paths.work_root).
    #[arg(long)]
    work_root: Option<String>,
    /// macOS login-session client. Supply --builder-token-file to install its builder.
    #[arg(long, conflicts_with_all = ["client_user", "builder_user", "builder_runtime", "print_root_steps", "linger", "work_root"])]
    single_user: bool,
    /// macOS bridge and seat account (default from the install profile).
    #[arg(long)]
    client_user: Option<String>,
    /// Add a Linux Podman builder beside the native service.
    #[arg(long, value_enum, conflicts_with = "no_builder")]
    builder_runtime: Option<BuilderRuntime>,
    /// Fully qualified builder image pinned by its sha256 manifest digest.
    #[arg(long, requires = "builder_runtime")]
    builder_image: Option<String>,
    /// Builder-role credential (Podman defaults to --token-file, macOS reuses its private copy).
    #[arg(long, conflicts_with = "no_builder")]
    builder_token_file: Option<String>,
    /// Print the owner's installation script without changing the host.
    #[arg(long)]
    print_root_steps: bool,
    /// Enable lingering (`loginctl enable-linger`) so services survive logout.
    #[arg(long)]
    linger: bool,
    /// Do not install the builder service.
    #[arg(long)]
    no_builder: bool,
    /// Record the OS user running a separately installed builder.
    #[arg(long, conflicts_with = "no_builder")]
    builder_user: Option<String>,
    /// Linux, as a builder's own account: configure it as a builder (--token-file its
    /// builder-role credential) and install only its service. A running builder hands
    /// over to the new one.
    #[arg(long, conflicts_with_all = ["single_user", "client_user", "builder_runtime", "builder_token_file", "no_builder", "builder_user", "print_root_steps"])]
    builder_only: bool,
    /// Wait for a handover that is still draining instead of refusing, up to DURATION
    /// (a bare --wait waits up to the configured turn timeout), then hand over
    /// (hgl-ai#1194). The wait reports the outgoing unit's PID and open turns.
    #[arg(
        long,
        value_name = "DURATION",
        num_args = 0..=1,
        require_equals = true,
        value_parser = wait_duration,
        conflicts_with_all = ["single_user", "client_user", "builder_runtime", "print_root_steps"]
    )]
    wait: Option<Option<std::time::Duration>>,
    /// Print what would change; change nothing.
    #[arg(long)]
    dry_run: bool,
}

/// `--wait=DURATION`: positive, and small enough to add to the clock (hgl-ai#1194).
fn wait_duration(s: &str) -> Result<std::time::Duration, String> {
    hgl_ai_config::parse_duration(s)
        .filter(|d| !d.is_zero() && std::time::Instant::now().checked_add(*d).is_some())
        .ok_or_else(|| "expected a positive duration such as 30s or 2h".into())
}

pub async fn run(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
    let real = real_system(ctx)?;
    let dry = DryRun::new(&real);
    let pick = |d: bool| -> &dyn System { if d { &dry } else { &real } };
    let (a, daemon, check_credential) = match args.cmd {
        Sub::SkillPath { runtime } => {
            println!(
                "{}",
                hgl_ai_install::skill::skill_path(real.env(), runtime).display()
            );
            return Ok(EXIT_OK);
        }
        Sub::Relabel(a) => return Box::pin(relabel::run(ctx, a)).await,
        Sub::Train { cmd } => {
            match cmd {
                TrainTimers::Install {
                    token_file,
                    linger,
                    dry_run,
                } => train::install(pick(dry_run), &train::Opts { token_file, linger }),
                TrainTimers::Uninstall { purge, dry_run } => train::uninstall(pick(dry_run), purge),
            }
            .map_err(lift)?;
            return Ok(EXIT_OK);
        }
        Sub::Uninstall {
            purge,
            dry_run,
            single_user,
        } => {
            if single_user || (real.env().os == Os::MacOs && client::single_user::present(&real)) {
                client::single_user::uninstall(pick(dry_run), purge).map_err(lift)?;
            } else if real.env().os == Os::MacOs && client::macos::present(&real) {
                client::macos::uninstall(&real, purge, dry_run).map_err(lift)?;
            } else {
                client::uninstall(pick(dry_run), purge).map_err(lift)?;
            }
            return Ok(EXIT_OK);
        }
        Sub::Start { dry_run } => {
            client::start(pick(dry_run)).map_err(lift)?;
            return Ok(EXIT_OK);
        }
        Sub::Install(a) => (a, None, false),
        Sub::ConfigureDaemon {
            args,
            builder,
            check_credential,
        } => (
            args,
            Some(if builder {
                Service::Builder
            } else {
                Service::Bridge
            }),
            check_credential,
        ),
    };

    let o = client::ClientOpts {
        hub: a.hub,
        token_file: a.token_file,
        host: a.host,
        work_root: a.work_root,
        linger: a.linger,
        builder: !a.no_builder,
        builder_user: a.builder_user,
        wait: a.wait,
    };
    if a.single_user {
        anyhow::ensure!(daemon.is_none(), "--single-user requires client install");
        client::single_user::install(
            pick(a.dry_run),
            &BusHub,
            &o,
            a.builder_token_file.as_deref(),
        )
        .await
        .map_err(lift)?;
        return Ok(EXIT_OK);
    }
    if a.builder_runtime == Some(BuilderRuntime::Podman) {
        anyhow::ensure!(real.env().os == Os::Linux, "Podman builder requires Linux");
        if daemon == Some(Service::Builder) && check_credential {
            client::check_container_credential(&real, &o)
                .await
                .map_err(lift)?;
            return Ok(EXIT_OK);
        }
        anyhow::ensure!(
            daemon.is_none()
                && a.client_user.is_none()
                && o.work_root.is_none()
                && o.builder_user.as_deref().is_none_or(|u| u == "hgl_build"),
            "Podman builder uses hgl_build and named volumes"
        );
        let image = a
            .builder_image
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("supply --builder-image NAME@sha256:DIGEST"))?;
        client::podman::install(
            &real,
            &o,
            image,
            a.builder_token_file.as_deref().unwrap_or(&o.token_file),
            a.print_root_steps || a.dry_run,
        )
        .map_err(lift)?;
        return Ok(EXIT_OK);
    }
    anyhow::ensure!(
        a.builder_image.is_none(),
        "--builder-image requires --builder-runtime podman"
    );
    if let Some(service) = daemon.filter(|_| check_credential) {
        client::check_daemon_credential(&real, &o, service)
            .await
            .map_err(lift)?;
        return Ok(EXIT_OK);
    }
    if a.builder_only {
        anyhow::ensure!(
            daemon.is_none() && real.env().os == Os::Linux,
            "--builder-only installs a Linux builder's service with client install"
        );
        let out = client::install_builder(pick(a.dry_run), &BusHub, &o)
            .await
            .map_err(lift)?;
        if let Some(e) = out.hub_error {
            eprintln!("hgl-ai: {e}");
            return Ok(EXIT_UNREACHABLE);
        }
        return Ok(EXIT_OK);
    }
    if real.env().os == Os::MacOs && daemon.is_none() {
        client::macos::install(
            &real,
            &o,
            a.client_user.as_deref(),
            a.builder_token_file.as_deref(),
            a.print_root_steps || a.dry_run,
        )
        .map_err(lift)?;
        return Ok(EXIT_OK);
    }
    anyhow::ensure!(
        a.client_user.is_none() && a.builder_token_file.is_none() && !a.print_root_steps,
        "--client-user, --builder-token-file and --print-root-steps require macOS client install"
    );
    let out = client::configure(pick(a.dry_run), &BusHub, &o, daemon)
        .await
        .map_err(lift)?;
    if let Some(e) = out.hub_error {
        eprintln!("hgl-ai: {e}");
        return Ok(EXIT_UNREACHABLE);
    }
    Ok(EXIT_OK)
}

/// Legacy entry points cannot start a CLI or step with the attended client's
/// configuration. The single-user launchers have their own checked entry points.
pub(super) fn require_legacy_mode(cfg: &hgl_ai_config::Config) -> anyhow::Result<()> {
    anyhow::ensure!(
        cfg.single_user.is_none(),
        "this operation requires the single-user Seatbelt launcher"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_duration_is_positive_and_adds_to_the_clock() {
        assert_eq!(
            wait_duration("90s").unwrap(),
            std::time::Duration::from_secs(90)
        );
        for bad in ["0s", "0", "-1s", "x", "18446744073709551615s"] {
            assert!(wait_duration(bad).is_err(), "{bad:?}");
        }
    }
}
