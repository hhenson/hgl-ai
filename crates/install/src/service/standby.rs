//! A start can remain queued after the handover caller and its lock are
//! gone. Only the service account can see its journal and user manager.
//! Answer a fresh local connection from the deploy UID with the selected
//! slot, or EOF. Never grant the deployer access to the user bus.
use super::{Cmd, System, ab_units::Selection};
use super::{Service, Slot};
#[cfg(target_os = "linux")]
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
};

/// Read the local service account's A/B state without starting or
/// settling either unit. Call under the deployment reservation.
pub fn settled(sys: &dyn System, service: Service) -> Option<Slot> {
    if sys.env().os != crate::env::Os::Linux {
        return None;
    }
    let Selection::Active(slot) = Selection::read(sys, service).ok()? else {
        return None;
    };
    let active = slot.name(service);
    let standby = slot.other().name(service);
    // One manager snapshot, including jobs already queued on inactive units.
    let output = sys
        .query(
            &Cmd::new("/usr/bin/busctl")
                .args([
                    "--user",
                    "--json=short",
                    "call",
                    "org.freedesktop.systemd1",
                    "/org/freedesktop/systemd1",
                    "org.freedesktop.systemd1.Manager",
                    "ListUnitsByNames",
                    "as",
                    "2",
                    &active,
                    &standby,
                ])
                .timeout(std::time::Duration::from_secs(5))
                .bounded_output(16384),
        )
        .ok()?;
    if !output.ok() || output.stdout_invalid {
        return None;
    }
    let reply: serde_json::Value = serde_json::from_str(&output.stdout).ok()?;
    if reply["type"] != "a(ssssssouso)" {
        return None;
    }
    let [units] = reply["data"].as_array()?.as_slice() else {
        return None;
    };
    let rows = units.as_array()?;
    let matches = |name: &str, state: &str, substate: &str| {
        rows.iter().any(|row| {
            row.as_array().is_some_and(|fields| fields.len() == 10)
                && row[0] == name
                && row[2] == "loaded"
                && row[3] == state
                && row[4] == substate
                && row[5] == ""
                && row[7].as_u64() == Some(0)
        })
    };
    (rows.len() == 2
        && matches(&active, "active", "running")
        && matches(&standby, "inactive", "dead"))
    .then_some(slot)
}

#[cfg(target_os = "linux")]
fn address(service: Service, pid: u32) -> String {
    format!("\0hgl-ai-standby-{}-{pid}", service.short())
}

#[cfg(target_os = "linux")]
pub(crate) async fn request(service: Service, pid: u32) -> Option<Slot> {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let mut stream = UnixStream::connect(address(service, pid)).await.ok()?;
        // The name is public. Authenticate the listener against the signed
        // PID, then require the reply to agree with that process's cgroup.
        if stream.peer_cred().ok()?.pid()? != i32::try_from(pid).ok()? {
            return None;
        }
        match stream.read_u8().await.ok()? {
            b'a' => Some(Slot::A),
            b'b' => Some(Slot::B),
            _ => None,
        }
    })
    .await
    .ok()
    .flatten()
}

#[cfg(not(target_os = "linux"))]
pub(crate) async fn request(_: Service, _: u32) -> Option<Slot> {
    None
}

#[cfg(target_os = "linux")]
pub fn serve(sys: &crate::RealSystem, service: Service) {
    let Some(uid) = std::env::var("HGL_AI_DEPLOY_UID")
        .ok()
        .and_then(|v| v.parse().ok())
    else {
        return;
    };
    let sys = crate::RealSystem::new(sys.env().clone());
    if let Err(e) = listen(service, uid, move || settled(&sys, service)) {
        eprintln!("{} standby check unavailable: {e}", service.short());
    }
}

#[cfg(target_os = "linux")]
fn listen(
    service: Service,
    uid: u32,
    check: impl Fn() -> Option<Slot> + Send + Sync + 'static,
) -> std::io::Result<()> {
    let listener = UnixListener::bind(address(service, std::process::id()))?;
    let check = std::sync::Arc::new(check);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            if !stream.peer_cred().is_ok_and(|peer| peer.uid() == uid) {
                continue;
            }
            let check = check.clone();
            if let Ok(Some(slot)) = tokio::task::spawn_blocking(move || check()).await {
                let _ = stream.write_all(slot.letter().as_bytes()).await;
            }
        }
    });
    Ok(())
}

#[cfg(all(test, feature = "integration-tests", target_os = "linux"))]
#[tokio::test]
async fn only_the_configured_uid_gets_a_fresh_slot_from_the_service_pid() {
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    let pid = std::process::id();
    listen(Service::Builder, uid, || Some(Slot::B)).unwrap();
    listen(Service::Bridge, uid ^ 1, || Some(Slot::A)).unwrap();
    assert_eq!(request(Service::Builder, pid).await, Some(Slot::B));
    assert_eq!(request(Service::Bridge, pid).await, None);
}
