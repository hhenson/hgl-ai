//! The hgl-ai front. Only the installed unit parses the words after the group.

mod health;
mod installed;
pub mod output;
mod worker_client;

pub use worker_client::execute as execute_installed;

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::Path;

use clap::{Parser, Subcommand};
use hgl_ai_kit::command::{EXIT_FAIL, EXIT_USAGE};
use hgl_ai_kit::service::BUILD_COMMIT;
use installed::Installed;
pub use installed::Unit;
use serde_json::{Value, json};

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
    /// Report the health of this program and the groups installed beside it.
    Health,
    #[command(external_subcommand)]
    Group(Vec<OsString>),
}

/// Groups of the front itself. No unit can own one.
const BUILT_IN: [&str; 2] = ["help", "health"];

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

fn shared_json(words: &[OsString]) -> bool {
    let mut args = words.iter();
    let mut word_count = 0;
    let mut after_override = false;
    let mut message_way = false;
    let mut needs_message = false;
    let mut value_of: Option<&OsStr> = None;
    while let Some(arg) = args.next() {
        let is_value = value_of
            .is_some_and(|flag| matches!(flag.to_str(), Some("--reason" | "--thread" | "--id")));
        if std::mem::take(&mut needs_message) || is_value {
            value_of = None;
            continue;
        }
        if arg == "--" {
            break;
        }
        let (flag, inline) = arg
            .to_str()
            .and_then(|a| a.split_once('='))
            .map_or((arg.as_os_str(), false), |(flag, _)| {
                (OsStr::new(flag), true)
            });
        match flag.to_str() {
            Some("--json") if !inline => return true,
            Some("--host-file" | "--request") => {
                if !inline {
                    args.next();
                }
            }
            _ if message_way => {
                if value_of.take().is_none() {
                    value_of = Some(arg);
                }
            }
            _ => {
                message_way = after_override && matches!(arg.to_str(), Some("skip" | "unskip"));
                needs_message = message_way;
                after_override = word_count < 2 && arg == "override";
                word_count += 1;
            }
        }
    }
    false
}

pub struct Invocation<'a> {
    pub group: &'a str,
    pub unit: &'a str,
    pub program: &'a Path,
    pub argv: &'a [OsString],
}

/// The executor receives the program relative to the install root, and every
/// original argument. On Unix a successful exec never returns. Health is local.
pub fn dispatch(
    root: &Path,
    args: &[OsString],
    exec: impl FnOnce(Invocation<'_>) -> io::Result<i32>,
) -> Result<Reply, clap::Error> {
    dispatch_inner(root, args, exec, false)
}

/// Dispatch an executable invocation, including configured operator checks for health.
pub fn dispatch_operator(
    root: &Path,
    args: &[OsString],
    exec: impl FnOnce(Invocation<'_>) -> io::Result<i32>,
) -> Result<Reply, clap::Error> {
    dispatch_inner(root, args, exec, true)
}

fn dispatch_inner(
    root: &Path,
    args: &[OsString],
    exec: impl FnOnce(Invocation<'_>) -> io::Result<i32>,
    operator: bool,
) -> Result<Reply, clap::Error> {
    let cli =
        Cli::try_parse_from(std::iter::once(OsString::from("hgl-ai")).chain(args.iter().cloned()))?;
    // Clap leaves everything after an external group untouched. Front errors
    // use a shared --json, not one that is an override message or option value.
    let mut json = cli.json;
    if matches!(cli.command, Some(Command::Health)) && !cli.help {
        return Ok(health::report(
            Installed::read(root),
            BUILD_COMMIT,
            json,
            operator,
        ));
    }
    let group = match &cli.command {
        Some(Command::Group(words) | Command::Help { words }) if !cli.help => {
            json |= shared_json(words);
            // Bare help and help on a built-in stay here. For nested help
            // the owner receives the entire request, including the help word.
            words
                .first()
                .filter(|word| !BUILT_IN.iter().any(|own| *word == *own))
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
