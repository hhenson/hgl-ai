//! Each step starts in a waiting copy of this tester. The service owns
//! the only job handle, including throughout cancellation and log drain.
pub(crate) use super::diagnostic::{PIPED_LOG_BYTES, append_stop_reason};
use super::{Cancel, StepRun, StepSpec, Workspace};
use crate::cap::{CapSpec, Method};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::powershell;
use hgl_ai_kit::windows::{Directory, job, validate};
use std::{
    fs::File,
    io::{self, Read, Write},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Instant,
};

pub(crate) const RECOVERY: &str =
    "unconfirmed step job cleanup, verify descendants have exited before clearing the job markers";
impl Method {
    pub fn detect() -> Self {
        Self::Job
    }
}

#[derive(Clone, Default)]
pub struct Launcher {
    records: PathBuf,
    program: Option<Arc<(PathBuf, File)>>,
    fenced: Arc<AtomicBool>,
}

impl Launcher {
    pub fn recorded(records: PathBuf, _: Method) -> Self {
        Self {
            records,
            ..Self::default()
        }
    }

    fn markers(&self) -> io::Result<Directory> {
        if self.records.as_os_str().is_empty() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Directory::open(&self.records.join("jobs"), true)
    }

    /// A kill closes job handles but gives the replacement no proof of drain.
    pub fn take_over(&self) -> Result<()> {
        let markers = self.markers()?;
        ensure!(
            std::fs::read_dir(markers.path())?.next().is_none(),
            RECOVERY
        );
        Ok(())
    }
    pub fn fenced(&self) -> bool {
        self.fenced.load(Ordering::Acquire)
    }
    pub fn why(&self) -> Option<super::Why> {
        self.fenced().then_some(super::Why::Unproven)
    }
    pub fn health_why(&self) -> Option<super::Why> {
        self.why()
    }

    /// An error while no command may start.
    pub fn check(&self) -> Result<()> {
        ensure!(!self.fenced(), RECOVERY);
        Ok(())
    }
    pub fn recheck(&self) -> Result<()> {
        self.check()
    }

    // Windows rolls use side-by-side programs. Pin this one until the
    // last owner finishes, even if the active service changes.
    pub fn keep_program(&mut self, _: &Path, program: File) -> io::Result<()> {
        let path = std::env::current_exe()?;
        self.program = Some(Arc::new((path, program)));
        Ok(())
    }

    #[cfg(feature = "integration")]
    pub fn installed(&mut self, path: &Path) -> io::Result<()> {
        self.program = Some(Arc::new((path.to_owned(), File::open(path)?)));
        Ok(())
    }

    pub(super) fn run(
        &self,
        ws: &Workspace,
        step: &StepSpec,
        log: &Path,
        cancel: &Cancel,
    ) -> StepRun {
        self.execute(ws, step, log, cancel)
            .unwrap_or_else(|error| StepRun {
                error: Some(error.to_string()),
                unreachable: self.fenced(),
                ..Default::default()
            })
    }

    fn execute(
        &self,
        ws: &Workspace,
        step: &StepSpec,
        log: &Path,
        cancel: &Cancel,
    ) -> Result<StepRun> {
        ensure!(!self.fenced(), RECOVERY);
        let program = self.program.as_ref().context("missing tester program")?;
        let cwd = Path::new(&step.cwd);
        validate(cwd).context("invalid packed working directory")?;
        ensure!(cwd.is_relative(), "invalid packed working directory");
        let root = Directory::open(Path::new(&ws.src), false)?;
        let dir = Directory::open(&root.path().join(cwd), false)?;
        ensure!(dir.path().starts_with(root.path()), "outside pack");
        let scratch = step.scratch.as_ref().context("missing scratch")?;
        let mut output = File::create(log)?;
        let (mut reader, writer) = io::pipe()?;
        let mut command = Command::new(&program.0);
        // A targeted Ctrl+Break drains the service without stopping this step.
        command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP);
        command.env_clear();
        for name in [
            "SystemRoot",
            "SystemDrive",
            "WINDIR",
            "COMSPEC",
            "PATH",
            "PATHEXT",
            "PSModulePath",
            "NUMBER_OF_PROCESSORS",
            "PROCESSOR_ARCHITECTURE",
        ] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        let powershell =
            PathBuf::from(std::env::var_os("SystemRoot").context("missing SystemRoot")?)
                .join("System32/WindowsPowerShell/v1.0/powershell.exe");
        ensure!(powershell.is_file(), "missing Windows PowerShell");
        command
            .envs(step.env.iter().map(|(k, v)| (k, v)))
            .env("TEMP", scratch)
            .env("TMP", scratch)
            .env("USERPROFILE", super::step_home(scratch))
            .arg("__packed-step")
            .arg(powershell)
            .arg(encoded(&step.script))
            .current_dir(dir.path())
            .stdin(Stdio::piped())
            .stdout(writer.try_clone()?)
            .stderr(writer);
        let markers = self.markers()?;
        let (tx, rx) = mpsc::channel();
        let stop = tx.clone();
        if !cancel.goes_on() {
            return Ok(StepRun {
                stopped: true,
                ..Default::default()
            });
        }
        let started = cancel.launch(|| -> Result<_> {
            let mut child = command.spawn()?;
            let job = job::assign(&child, step.mem_bytes)?;
            // The worker cannot launch descendants until this durable
            // marker exists. Only successful job drain removes it.
            let marker = tempfile::NamedTempFile::new_in(markers.path())?;
            marker.as_file().sync_all()?;
            let (file, marker) = marker.keep()?;
            drop(file);
            let start = Instant::now();
            if let Err(error) = child.stdin.take().unwrap().write_all(&[1]) {
                if job.finish().is_ok() {
                    std::fs::remove_file(marker)?;
                } else {
                    self.fenced.store(true, Ordering::Release);
                }
                return Err(error.into());
            }
            Ok(((child, job, start, marker), move || {
                let _ = stop.send(None);
            }))
        })?;
        drop(command);
        let Some(((mut child, job, start, marker), _hook)) = started else {
            return Ok(StepRun {
                held_back: true,
                ..Default::default()
            });
        };
        let mut run = StepRun {
            launched: Some(start),
            cap: Some(step.mem_bytes),
            ..Default::default()
        };
        std::thread::scope(|scope| -> Result<()> {
            scope.spawn(move || {
                let _ = tx.send(Some(child.wait()));
            });
            let pump = scope.spawn(move || -> io::Result<_> {
                let kept = io::copy(&mut reader.by_ref().take(step.log_budget), &mut output)?;
                let lost = io::copy(&mut reader, &mut io::sink())?;
                Ok((kept, lost))
            });
            let end = rx.recv_timeout(step.time.saturating_sub(start.elapsed()));
            if let Err(e) = job.finish() {
                self.fenced.store(true, Ordering::Release);
                return Err(e);
            }
            std::fs::remove_file(marker)
                .inspect_err(|_| self.fenced.store(true, Ordering::Release))?;
            match end {
                Ok(Some(status)) => run.exit = status?.code(),
                Ok(None) => run.stopped = true,
                Err(mpsc::RecvTimeoutError::Timeout) => run.limit = Some("time"),
                Err(e) => return Err(e.into()),
            }
            let (kept, lost) = pump.join().expect("output reader")?;
            run.parsed_bytes = Some(kept);
            run.output_incomplete = lost != 0;
            Ok(())
        })?;
        run.wall = start.elapsed();
        append_stop_reason(
            log,
            &run,
            &CapSpec::new(step.mem_bytes).with_time(step.time),
        )?;
        Ok(run)
    }
}

fn encoded(script: &str) -> String {
    let run = format!("$ErrorActionPreference = 'Stop'\n{script}");
    powershell::encode_ps(&powershell::step_script(&run))
}

/// No PowerShell or packed program runs before assignment.
pub fn worker() -> Result<i32> {
    job::await_assignment()?;
    let mut args = std::env::args_os().skip(2);
    let shell = args.next().context("missing PowerShell")?;
    let script = args.next().context("missing step")?;
    let status = Command::new(shell)
        .args(powershell::ARGS)
        .arg(script)
        .stdin(Stdio::null())
        .status()?;
    Ok(status.code().unwrap_or(1))
}
