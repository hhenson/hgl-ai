//! The programs that a step starts. A test has its own in their place.

use std::{
    io::{Read as _, Write as _},
    path::PathBuf,
    process::{Command, Stdio},
};

use anyhow::{Context as _, Result, ensure};

/// One command. It gets the step's environment, with these changes.
#[derive(Clone, Debug)]
pub struct Cmd {
    pub program: String,
    pub args: Vec<String>,
    /// `None`: the program does not get it.
    pub env: Vec<(String, Option<String>)>,
    pub dir: PathBuf,
}

impl Cmd {
    pub fn new(program: &str, args: &[&str], dir: impl Into<PathBuf>) -> Self {
        Self {
            program: program.to_owned(),
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            env: Vec::new(),
            dir: dir.into(),
        }
    }

    pub fn env(mut self, name: &str, value: Option<&str>) -> Self {
        self.env.push((name.to_owned(), value.map(str::to_owned)));
        self
    }
}

pub trait Programs: Send + Sync {
    /// What it printed, once it ended well. Its errors go to the step's own log.
    fn run(&self, cmd: &Cmd) -> Result<String>;
}

pub struct Real;

impl Programs for Real {
    fn run(&self, cmd: &Cmd) -> Result<String> {
        let program = &cmd.program;
        let mut command = Command::new(program);
        command
            .args(&cmd.args)
            .current_dir(&cmd.dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped());
        for (name, value) in &cmd.env {
            match value {
                Some(value) => command.env(name, value),
                None => command.env_remove(name),
            };
        }
        // What is there so far is shown before the program writes beside it.
        std::io::stderr().flush()?;
        let started = command.spawn();
        let mut child = started.with_context(|| format!("{program} does not start"))?;
        let mut said = Vec::new();
        let read = match &mut child.stdout {
            Some(out) => out.read_to_end(&mut said),
            None => Ok(0),
        };
        let ended = child.wait()?;
        read?;
        ensure!(ended.success(), "{program} failed: {ended}");
        String::from_utf8(said).with_context(|| format!("{program} printed no text"))
    }
}
