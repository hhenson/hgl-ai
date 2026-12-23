//! Runs one test program and stops it once it has written nothing for a time (hgl-ai#3322).
//! `ci/v3-gate.sh` compiles this with rustc alone and names it as Cargo's runner, so it sees
//! no build and no wait for one, and the unit's other test programs still run.
//!
//! HGL_AI_V3_TEST_SILENCE_SECONDS is the time. HGL_AI_V3_SILENT_FILE takes a line for each
//! test that was running, `test NAME`, or `program NAME` where the output names none.
use std::{
    collections::BTreeSet,
    env,
    error::Error,
    fs::OpenOptions,
    io::{Read, Write, pipe, stdout},
    path::Path,
    process::{Command, ExitCode, id},
    sync::mpsc::{RecvTimeoutError, channel},
    thread,
    time::Duration,
};

const LIMIT: &str = "HGL_AI_V3_TEST_SILENCE_SECONDS";
const FILE: &str = "HGL_AI_V3_SILENT_FILE";
/// As `timeout` has it.
const STOPPED: u8 = 124;

/// The tests that libtest's output says are running. With one thread it writes a test's name
/// before the test runs; with more, only its warning after 60 seconds names one.
#[derive(Default)]
struct Running {
    line: Vec<u8>,
    slow: BTreeSet<String>,
}

impl Running {
    fn take(&mut self, bytes: &[u8]) {
        for part in bytes.split_inclusive(|b| *b == b'\n') {
            self.line.extend_from_slice(part);
            if part.ends_with(b"\n") {
                let line = String::from_utf8_lossy(&self.line).into_owned();
                if let Some(test) = line.strip_prefix("test ") {
                    if let Some((name, _)) = test.split_once(" has been running for over ") {
                        self.slow.insert(name.to_owned());
                    } else if let Some(name) = before_result(test) {
                        self.slow.remove(name);
                    }
                }
                self.line.clear();
            }
        }
    }

    fn names(mut self) -> BTreeSet<String> {
        let line = String::from_utf8_lossy(&self.line);
        if let Some(name) = line.strip_prefix("test ").and_then(before_result) {
            self.slow.insert(name.to_owned());
        }
        self.slow
    }
}

fn before_result(test: &str) -> Option<&str> {
    let (name, _) = test.split_once(" ... ")?;
    Some(name.strip_suffix(" - should panic").unwrap_or(name))
}

/// `root` and all that it started, by their parents. A child whose parent has ended is not
/// found: the builder's own cap ends that one with the step.
fn tree(root: u32) -> Vec<u32> {
    let listed = Command::new("ps")
        .args(["-A", "-o", "pid=,ppid="])
        .output()
        .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
        .unwrap_or_default();
    let pairs: Vec<(u32, u32)> = listed
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace().map(str::parse);
            Some((fields.next()?.ok()?, fields.next()?.ok()?))
        })
        .collect();
    let mut found = vec![root];
    let mut next = 0;
    while let Some(parent) = found.get(next).copied() {
        next += 1;
        for (pid, of) in &pairs {
            if *of == parent && !found.contains(pid) {
                found.push(*pid);
            }
        }
    }
    found
}

fn main() -> Result<ExitCode, Box<dyn Error>> {
    let mut args = env::args_os().skip(1);
    let program = args.next().ok_or("expected a program")?;
    let seconds: u64 = env::var(LIMIT)?.parse()?;
    let file = env::var_os(FILE).ok_or("no HGL_AI_V3_SILENT_FILE")?;

    let (mut output, input) = pipe()?;
    let mut command = Command::new(&program);
    command
        .args(args)
        .stdout(input.try_clone()?)
        .stderr(input.try_clone()?)
        .env_remove(LIMIT)
        .env_remove(FILE);
    // A Cargo that a test starts has nothing to do with this runner.
    for (key, _) in env::vars_os() {
        let name = key.to_string_lossy();
        if name.starts_with("CARGO_TARGET_") && name.ends_with("_RUNNER") {
            command.env_remove(&key);
        }
    }
    let mut child = command.spawn()?;
    drop(command); // It holds the pipe too.
    let pid = child.id();

    // What the program left running can hold the pipe open, so its end is no end of the
    // output. This mark is: it comes after all that the program wrote.
    let mark = format!("\0v3-silence {} ended\0", id()).into_bytes();
    let ended = {
        let (mark, mut input) = (mark.clone(), input);
        thread::spawn(move || {
            let status = child.wait();
            input.write_all(&mark).and(status)
        })
    };
    let (send, receive) = channel();
    thread::spawn(move || {
        let mut buffer = [0; 65536];
        while let Ok(count @ 1..) = output.read(&mut buffer) {
            if send.send(buffer[..count].to_vec()).is_err() {
                break;
            }
        }
    });

    let mut running = Running::default();
    let mut held: Vec<u8> = Vec::new();
    let mut stopped = false;
    let mut out = stdout();
    loop {
        // After a stop only the mark is left to come.
        let next = if stopped {
            receive.recv().map_err(|_| RecvTimeoutError::Disconnected)
        } else {
            receive.recv_timeout(Duration::from_secs(seconds))
        };
        match next {
            Ok(bytes) => {
                held.extend(bytes);
                let end = held.windows(mark.len()).position(|part| part == mark);
                // The start of a mark that a read has cut waits for the rest.
                let ready = end.unwrap_or_else(|| {
                    (0..held.len())
                        .find(|at| mark.starts_with(&held[*at..]))
                        .unwrap_or(held.len())
                });
                let text: Vec<u8> = held.drain(..ready).collect();
                out.write_all(&text)?;
                out.flush()?;
                running.take(&text);
                if end.is_some() {
                    break;
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                stopped = true;
                let name = Path::new(&program).file_name().unwrap_or(&program);
                let name = name.to_string_lossy();
                let tests = std::mem::take(&mut running).names();
                let mut lines: Vec<String> = tests.iter().map(|t| format!("test {t}")).collect();
                if lines.is_empty() {
                    lines.push(format!("program {name}"));
                }
                writeln!(
                    out,
                    "\nv3-silence: {name} wrote nothing for {seconds} s ({LIMIT}) and is stopped. It was running: {}",
                    lines.join(", ")
                )?;
                out.flush()?;
                let mut silent = OpenOptions::new().create(true).append(true).open(&file)?;
                silent.write_all((lines.join("\n") + "\n").as_bytes())?;
                Command::new("/bin/sh")
                    .args(["-c", "kill -KILL \"$@\" 2>/dev/null", "sh"])
                    .args(tree(pid).iter().map(u32::to_string))
                    .status()?;
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    let status = ended
        .join()
        .map_err(|_| "the wait for the program failed")??;
    if stopped {
        return Ok(ExitCode::from(STOPPED));
    }
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        writeln!(out, "v3-silence: the program ended by signal {signal}")?;
        return Ok(ExitCode::from(128 + signal as u8));
    }
    Ok(ExitCode::from(status.code().unwrap_or(1) as u8))
}
