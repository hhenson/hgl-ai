//! A child that waits on the forge or on tree. It leads its own process group, which a
//! controller's end or a time limit ends whole: git starts transport helpers
//! (hgl-ai#2992).
use crate::{
    Env,
    limits::{CHILD_GRACE, CHILD_KILL_WAIT, Limits, Wait},
};
use hgl_ai_kit::adaptor::proc::{TreeId, reap};
use std::{
    io,
    process::{Output, Stdio},
};
use tokio::{process::Command, sync::watch};

/// Set by a controller's end: the child that runs, or the next one, stops.
#[derive(Clone)]
pub struct Stop {
    on: watch::Sender<bool>,
    /// Names the host file with the waits.
    pub(crate) env: Env,
}

// The environment may hold a credential.
impl std::fmt::Debug for Stop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Stop").field(&*self.on.borrow()).finish()
    }
}

impl Stop {
    pub fn new(env: &Env) -> Self {
        Self {
            on: watch::channel(false).0,
            env: env.clone(),
        }
    }
    pub fn set(&self, on: bool) {
        self.on.send_replace(on);
    }
    pub(crate) async fn asked(&self) {
        let _ = self.on.subscribe().wait_for(|on| *on).await;
    }
}

/// The child's output, or why it was ended before it finished.
pub async fn output(
    cmd: &mut Command,
    stop: &Stop,
    limit: Option<&Wait>,
) -> io::Result<Result<Output, String>> {
    let child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()?;
    let group = TreeId {
        marker: None,
        pgid: child.id().map(|pid| pid as i32),
    };
    // Unpolled during the reap: the leader stays unwaited, so its group id stays its own.
    let done = child.wait_with_output();
    tokio::pin!(done);
    let limits = Limits::read(&stop.env);
    let longest = limit.map(|wait| limits.get(wait)).unwrap_or_default();
    let why = tokio::select! {
        biased;
        out = &mut done => return out.map(Ok),
        () = stop.asked() => "stopped by a controller's end".to_string(),
        () = tokio::time::sleep(longest), if limit.is_some() => {
            let shown = limit.map(|wait| limits.shown(wait)).unwrap_or_default();
            format!("no answer within {}s: {shown}", longest.as_secs())
        }
    };
    let limits = Limits::read(&stop.env);
    reap(
        &group,
        limits.get(&CHILD_GRACE),
        limits.get(&CHILD_KILL_WAIT),
    )
    .await;
    Ok(Err(why))
}
