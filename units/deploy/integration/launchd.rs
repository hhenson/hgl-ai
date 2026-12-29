//! launchd runs this same executable as the version with work to finish.
//! The other version is sleep, so both take one numeric argument.
//!
//! A sandbox can withhold the launchd domain. Then nothing runs, the output says NOT RUN and
//! the status is 0. With `--required` that is a failure, for a run that has to give evidence.
#[cfg(target_os = "macos")]
fn main() -> anyhow::Result<()> {
    use hgl_ai_deploy::mac::rehearsal::{Outcome, rolls};

    let args: Vec<_> = std::env::args().skip(1).collect();
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    let required = match args.as_slice() {
        ["86400"] => return worker(),
        [] => false,
        ["--required"] => true,
        _ => anyhow::bail!("expected no argument or --required"),
    };
    match rolls()? {
        Outcome::Passed(domain) => println!("PASSED integration_launchd: all checks in {domain}"),
        Outcome::NotRun(domain) => {
            let why = format!(
                "NOT RUN integration_launchd: the sandbox withholds {domain}, so no check ran"
            );
            anyhow::ensure!(!required, "{why}");
            println!("{why}");
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[tokio::main(flavor = "current_thread")]
async fn worker() -> anyhow::Result<()> {
    use std::os::unix::net::UnixDatagram;
    use tokio::signal::unix::{SignalKind, signal};

    let mut stop = signal(SignalKind::terminate())?;
    let socket = UnixDatagram::bind("worker")?;
    socket.send_to(&std::process::id().to_be_bytes(), "events")?;
    stop.recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("signal stream ended"))?;
    socket.send_to(b"draining", "events")?;
    let mut reply = [0; 1];
    socket.recv(&mut reply)?;
    anyhow::ensure!(reply == [1], "unexpected release");
    socket.send_to(b"finished", "events")?;
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn main() {}
