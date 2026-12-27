//! launchd runs this same executable as the version with work to finish.
//! The other version is sleep, so both take one numeric argument.
#[cfg(target_os = "macos")]
fn main() -> anyhow::Result<()> {
    if std::env::args().nth(1).as_deref() == Some("86400") {
        return worker();
    }
    hgl_ai_deploy::mac::rehearsal::rolls()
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
