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
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader},
    process::{Child, Command},
    sync::watch,
};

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
    pub(crate) fn stopped(&self) -> bool {
        *self.on.borrow()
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
    output_with_input(cmd, stop, limit, Stdio::null()).await
}

/// Capture a child that receives its input from an already prepared descriptor.
pub async fn output_with_input(
    cmd: &mut Command,
    stop: &Stop,
    limit: Option<&Wait>,
    input: Stdio,
) -> io::Result<Result<Output, String>> {
    run(cmd, stop, limit, None, input, Child::wait_with_output).await
}

#[derive(Clone, Copy)]
pub(crate) enum Prefix<'a> {
    All,
    MatchingLines(&'a std::collections::BTreeSet<&'a str>),
    Bytes(u64),
    FrontMatter(u64),
}

impl Prefix<'_> {
    pub(crate) async fn read(self, input: impl AsyncBufRead + Unpin) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        match self {
            Self::All => {
                let mut input = input;
                input.read_to_end(&mut bytes).await?;
            }
            Self::MatchingLines(wanted) => {
                let mut remaining = wanted.clone();
                let mut input = input;
                let mut line = String::new();
                while !remaining.is_empty() {
                    line.clear();
                    if input.read_line(&mut line).await? == 0 {
                        break;
                    }
                    if remaining.remove(line.trim_end()) {
                        bytes.extend_from_slice(line.as_bytes());
                    }
                }
            }
            Self::Bytes(most) => {
                input.take(most).read_to_end(&mut bytes).await?;
            }
            Self::FrontMatter(most) => {
                // Read through the closing delimiter only. An incomplete header
                // gives no metadata, even if the byte limit cuts a line at "---".
                let mut input = input.take(most + 1);
                let mut opening = true;
                loop {
                    let start = bytes.len();
                    if input.read_until(b'\n', &mut bytes).await? == 0 || input.limit() == 0 {
                        return Ok(Vec::new());
                    }
                    let marker = matches!(&bytes[start..], b"---\n" | b"---\r\n" | b"---");
                    if opening {
                        if !marker {
                            return Ok(Vec::new());
                        }
                        bytes.clear();
                        opening = false;
                    } else if marker {
                        bytes.truncate(start);
                        break;
                    }
                }
            }
        }
        Ok(bytes)
    }
}

/// [`output`] with only the requested prefix of stdout. Then its output is
/// closed, which ends a child that still prints: its status says nothing. Stderr is
/// drained independently and only a bounded diagnostic is retained.
pub(crate) async fn first(
    cmd: &mut Command,
    stop: &Stop,
    limit: Option<&Wait>,
    prefix: Prefix<'_>,
) -> io::Result<Result<Output, String>> {
    first_with_limits(cmd, stop, limit, prefix, None).await
}

pub(crate) async fn first_with_limits(
    cmd: &mut Command,
    stop: &Stop,
    limit: Option<&Wait>,
    prefix: Prefix<'_>,
    settings: Option<&Limits>,
) -> io::Result<Result<Output, String>> {
    run(cmd, stop, limit, settings, Stdio::null(), |child| {
        start_of(child, prefix)
    })
    .await
}

async fn start_of(mut child: Child, prefix: Prefix<'_>) -> io::Result<Output> {
    let stdout = child.stdout.take().expect("piped by `run`");
    let stderr = child.stderr.take().expect("piped by `run`");
    let start = prefix.read(BufReader::new(stdout));
    // Both at once: a child that fills the one waits, and does not end the other.
    let (start, told) = tokio::try_join!(start, stderr_prefix(stderr))?;
    Ok(Output {
        status: child.wait().await?,
        stdout: start,
        stderr: told,
    })
}

const MAX_STDERR: usize = 64 * 1024;
const STDERR_CUT: &[u8] = b"\n[stderr truncated]\n";

async fn stderr_prefix(mut stderr: impl AsyncRead + Unpin) -> io::Result<Vec<u8>> {
    let mut prefix = Vec::new();
    (&mut stderr)
        .take(MAX_STDERR as u64)
        .read_to_end(&mut prefix)
        .await?;
    if tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await? > 0 {
        prefix.truncate(MAX_STDERR - STDERR_CUT.len());
        prefix.extend_from_slice(STDERR_CUT);
    }
    Ok(prefix)
}

async fn run<F: Future<Output = io::Result<Output>>>(
    cmd: &mut Command,
    stop: &Stop,
    limit: Option<&Wait>,
    settings: Option<&Limits>,
    input: Stdio,
    read: impl FnOnce(Child) -> F,
) -> io::Result<Result<Output, String>> {
    if stop.stopped() {
        return Ok(Err("stopped by a controller's end".into()));
    }
    let loaded;
    let limits = match settings {
        Some(limits) => limits,
        None => {
            loaded = Limits::read(&stop.env);
            &loaded
        }
    };
    let child = cmd
        .stdin(input)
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
    let done = read(child);
    tokio::pin!(done);
    let why = tokio::select! {
        biased;
        out = &mut done => return out.map(Ok),
        why = over_with(stop, limit, limits) => why,
    };
    reap(
        &group,
        limits.get(&CHILD_GRACE),
        limits.get(&CHILD_KILL_WAIT),
    )
    .await;
    Ok(Err(why))
}

/// Why a child that gives no answer is ended, once it is time for that.
#[cfg(test)]
pub(crate) async fn over(stop: &Stop, limit: Option<&Wait>) -> String {
    over_with(stop, limit, &Limits::read(&stop.env)).await
}

async fn over_with(stop: &Stop, limit: Option<&Wait>, limits: &Limits) -> String {
    let longest = limit.map(|wait| limits.get(wait)).unwrap_or_default();
    tokio::select! {
        biased;
        () = stop.asked() => "stopped by a controller's end".to_string(),
        () = tokio::time::sleep(longest), if limit.is_some() => {
            let shown = limit.map(|wait| limits.shown(wait)).unwrap_or_default();
            format!("no answer within {}s: {shown}", longest.as_secs())
        }
    }
}

#[cfg(test)]
#[tokio::test]
async fn bounded_stderr_is_drained_and_marked_only_when_cut() {
    let mut exact = vec![b'x'; MAX_STDERR];
    assert_eq!(stderr_prefix(exact.as_slice()).await.unwrap(), exact);
    exact.extend(std::iter::repeat_n(b'y', MAX_STDERR));
    let mut input = exact.as_slice();
    let captured = stderr_prefix(&mut input).await.unwrap();
    assert!(input.is_empty());
    assert_eq!(captured.len(), MAX_STDERR);
    assert!(captured.ends_with(STDERR_CUT));
    assert_eq!(
        captured[..MAX_STDERR - STDERR_CUT.len()],
        exact[..MAX_STDERR - STDERR_CUT.len()]
    );
}

#[cfg(test)]
#[tokio::test]
async fn matching_lines_stop_at_the_last_distinct_candidate() {
    let wanted = ["a", "b"].into_iter().collect();
    let mut history = b"c\nb\nb\na\nunread\n".as_slice();
    let found = Prefix::MatchingLines(&wanted)
        .read(&mut history)
        .await
        .unwrap();
    assert_eq!(found, b"b\na\n");
    assert_eq!(history, b"unread\n");
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn preparation_uses_the_configured_deadline() {
    let host = crate::limits::HostFile::new();
    host.roles("prepare_answer = \"7s\"");
    let stop = Stop::new(&host.env);
    let deadline = over(&stop, Some(&crate::limits::PREPARE_ANSWER));
    tokio::pin!(deadline);
    assert!(futures::poll!(&mut deadline).is_pending());
    tokio::time::advance(std::time::Duration::from_secs(7)).await;
    assert!(deadline.await.contains("prepare_answer is 7s"));
}
