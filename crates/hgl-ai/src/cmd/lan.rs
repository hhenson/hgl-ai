//! Direct LAN paths to fleet peers (hgl-ai#1159, docs/lan-paths.md).
use super::{Ctx, EXIT_OK};
use hgl_ai_config::lan::Lan;
use hgl_ai_lan::{Path, Resolver, Service, system::System};

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(clap::Subcommand)]
enum Cmd {
    /// Resolve the path to a peer (by its Tailscale name) and report each candidate.
    Resolve {
        peer: String,
        /// Check a TLS endpoint (certificate for the peer's name) instead of ssh.
        #[arg(long)]
        tls: bool,
        /// Port (default: 22 for ssh, 443 for TLS).
        #[arg(long)]
        port: Option<u16>,
    },
    /// The ssh ProxyCommand: `ProxyCommand hgl-ai lan ssh-proxy %h %p`.
    SshProxy { peer: String, port: u16 },
}

fn resolver(ctx: &Ctx) -> anyhow::Result<Resolver<System>> {
    // Only `[lan]` is read: a ProxyCommand needs no hub, seats or credentials.
    let lan = Lan::load(&ctx.config_path()?).map_err(anyhow::Error::msg)?;
    let step = std::time::Duration::from_millis(lan.probe_ms);
    Ok(Resolver::new(lan, System::new(step)))
}

pub async fn run(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
    let resolver = resolver(ctx)?;
    match args.cmd {
        Cmd::Resolve { peer, tls, port } => {
            let service = match (tls, port) {
                (false, p) => Service::Ssh(p.unwrap_or(22)),
                (true, p) => Service::Tls(p.unwrap_or(443)),
            };
            let r = resolver.resolve(&peer, service).await;
            if ctx.json {
                let candidates: Vec<_> = r
                    .candidates
                    .iter()
                    .map(|c| {
                        serde_json::json!({
                            "endpoint": c.addr.to_string(),
                            "source": c.source.as_str(),
                            "outcome": c.outcome.to_string(),
                        })
                    })
                    .collect();
                let (path, endpoint) = match r.path {
                    Path::Lan(a) => ("lan", Some(a.to_string())),
                    Path::Tailscale => ("tailscale", None),
                };
                let out = serde_json::json!({
                    "peer": r.peer,
                    "service": r.service.to_string(),
                    "path": path,
                    "endpoint": endpoint,
                    "candidates": candidates,
                });
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                println!("{r}");
                for c in &r.candidates {
                    println!("  {c}");
                }
            }
            Ok(EXIT_OK)
        }
        Cmd::SshProxy { peer, port } => {
            match hgl_ai_lan::proxy::ssh(&resolver, &peer, port).await {
                Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(EXIT_OK),
                result => {
                    result?;
                    Ok(EXIT_OK)
                }
            }
        }
    }
}
