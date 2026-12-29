//! The hgl-ai front. Only the installed unit parses the words after the group.

mod installed;
pub mod output;
mod worker_client;

pub use worker_client::execute as execute_installed;

use std::ffi::OsString;
use std::io;
use std::path::Path;

use clap::{Parser, Subcommand};
use hgl_ai_kit::command::{EXIT_FAIL, EXIT_USAGE};
use installed::Installed;
pub use installed::Unit;
use serde_json::{Value, json};

const fn is_head(s: &str) -> bool {
    if s.len() != 40 {
        return false;
    }
    let mut bytes = s.as_bytes();
    while let [digit, rest @ ..] = bytes {
        if !digit.is_ascii_hexdigit() {
            return false;
        }
        bytes = rest;
    }
    true
}

/// Deploy builds supply the full commit. Cargo tracks this input without consulting Git.
const BUILD_COMMIT: Option<&str> = {
    let commit = option_env!("HGL_AI_BUILD_COMMIT");
    if let Some(sha) = commit {
        assert!(is_head(sha), "HGL_AI_BUILD_COMMIT must be 40 hex digits");
    }
    commit
};

fn version(commit: Option<&str>) -> String {
    let package = env!("CARGO_PKG_VERSION");
    match commit {
        Some(sha) => format!("{package} ({})", &sha[..12]),
        None => package.into(),
    }
}

static VERSION: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| version(BUILD_COMMIT));

#[derive(Parser)]
#[command(
    name = "hgl-ai",
    disable_help_flag = true,
    disable_help_subcommand = true,
    version = VERSION.as_str(),
    about = "Coordination tooling for a mixed fleet of coding agents"
)]
struct Cli {
    /// Configuration file (default: $XDG_CONFIG_HOME/hgl-ai/config.toml).
    #[arg(long, global = true, env = "HGL_AI_CONFIG", hide_env_values = true)]
    config: Option<std::path::PathBuf>,
    /// Print machine-readable JSON where a command supports it.
    #[arg(long, global = true)]
    json: bool,
    /// List the installed command groups.
    #[arg(short, long)]
    help: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// List installed groups or ask a unit for help on a command.
    Help {
        #[arg(trailing_var_arg = true, value_name = "COMMAND")]
        words: Vec<OsString>,
    },
    #[command(external_subcommand)]
    Group(Vec<OsString>),
}

#[derive(Debug, Default)]
pub struct Reply {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

fn failure(json: bool, code: i32, mut result: Value, message: String) -> Reply {
    let mut reply = Reply {
        code,
        ..Reply::default()
    };
    if json {
        result["message"] = json!(message);
        reply.stdout = result.to_string();
    } else {
        reply.stderr = format!("hgl-ai: {message}");
    }
    reply
}

pub struct Invocation<'a> {
    pub group: &'a str,
    pub unit: &'a str,
    pub program: &'a Path,
    pub argv: &'a [OsString],
}

/// The executor receives the program relative to the install root, and every
/// original argument. On Unix a successful exec never returns.
pub fn dispatch(
    root: &Path,
    args: &[OsString],
    exec: impl FnOnce(Invocation<'_>) -> io::Result<i32>,
) -> Result<Reply, clap::Error> {
    let cli =
        Cli::try_parse_from(std::iter::once(OsString::from("hgl-ai")).chain(args.iter().cloned()))?;
    // Clap leaves everything after an external group untouched. Only front
    // errors need to know if --json appeared there, before any child argv.
    let mut json = cli.json;
    let group = match &cli.command {
        Some(Command::Group(words) | Command::Help { words }) if !cli.help => {
            json |= words
                .iter()
                .take_while(|arg| *arg != "--")
                .any(|arg| arg == "--json");
            // Bare help and help on the built-in stay here. For nested help
            // the owner receives the entire request, including the help word.
            words
                .first()
                .filter(|word| *word != "help")
                .map(|word| word.to_string_lossy())
        }
        None if !cli.help => {
            return Ok(failure(
                json,
                EXIT_USAGE,
                json!({"error":"no group"}),
                "a command group is required; `hgl-ai help` lists them".into(),
            ));
        }
        _ => None,
    };
    let installed = match Installed::read(root) {
        Ok(installed) => installed,
        Err(e) => {
            let result = if group.is_none() {
                json!({"groups":[]})
            } else {
                json!({"error":"no program"})
            };
            return Ok(failure(
                json,
                EXIT_FAIL,
                result,
                format!("cannot read installed units: {e}"),
            ));
        }
    };
    let Some(group) = group else {
        return Ok(installed.help(json));
    };
    let unit = match installed.owners(&group) {
        [] => {
            return Ok(failure(
                json,
                EXIT_FAIL,
                json!({"error":"unknown group", "group":group}),
                format!("no installed unit names the group {group}; `hgl-ai help` lists them"),
            ));
        }
        [unit] => unit,
        owners => {
            let names = installed::names(owners);
            return Ok(failure(
                json,
                EXIT_FAIL,
                json!({"error":"group of two units", "group":group, "units":names}),
                format!(
                    "group {group} belongs to multiple units: {}",
                    names.join(", ")
                ),
            ));
        }
    };
    let program = format!(
        "units/{0}/bin/hgl-ai-{0}{1}",
        unit.name,
        std::env::consts::EXE_SUFFIX
    );
    let invocation = Invocation {
        group: &group,
        unit: &unit.name,
        program: Path::new(&program),
        argv: args,
    };
    Ok(match exec(invocation) {
        Ok(code) => Reply {
            code,
            ..Reply::default()
        },
        Err(e) => failure(
            json,
            EXIT_FAIL,
            json!({"error":"no program", "group":group}),
            format!("cannot run {program}: {e}"),
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::Cli;
    use clap::CommandFactory;

    #[test]
    fn version_only_abbreviates_a_stamped_build() {
        let package = env!("CARGO_PKG_VERSION");
        assert_eq!(super::version(None), package);
        assert_eq!(
            super::version(Some("0123456789abcdef0123456789abcdef01234567")),
            format!("{package} (0123456789ab)")
        );
        assert_eq!(
            Cli::command().render_version(),
            format!("hgl-ai {}\n", *super::VERSION)
        );
    }
}
