//! The front's own `health.v1`, which deploy asks for after a roll.

use std::io;

use hgl_ai_kit::command::{EXIT_FAIL, EXIT_OK};
use hgl_ai_kit::way::{self, Check};
use serde_json::json;

use crate::Reply;
use crate::installed::{Installed, built_in};

const UNIT: &str = "cli";

/// Deploy starts the program where no command tree is beside it, so an empty one is no
/// failure. One that cannot be read is: the front can then run no group.
fn groups(installed: io::Result<Installed>) -> Check {
    let name = "groups";
    let installed = match installed {
        Ok(installed) => installed,
        Err(e) => {
            return Check::fail(
                name,
                format!("cannot read installed units: {e}"),
                "repair or reinstall the unit that is named",
            );
        }
    };
    // No removal of other units frees a name of the front itself.
    let (own, shared): (Vec<_>, Vec<_>) = installed
        .conflicts()
        .into_iter()
        .partition(|group| built_in(group));
    let (mut details, mut fixes) = (Vec::new(), Vec::new());
    if !own.is_empty() {
        let own = own.join(", ");
        details.push(format!("installed units name the front's own {own}"));
        fixes.push(format!("rename or remove {own} in each installed unit"));
    }
    if !shared.is_empty() {
        let shared = shared.join(", ");
        details.push(format!("more than one unit names {shared}"));
        fixes.push(format!("leave {shared} to one unit each"));
    }
    if !details.is_empty() {
        let fix = format!("{}; `hgl-ai help` lists the units", fixes.join("; "));
        return Check::warn(name, details.join("; "), fix);
    }
    match installed.count() {
        0 => Check::ok(name, "no command group is installed here"),
        count => Check::ok(name, format!("{count} installed")),
    }
}

pub fn report(installed: io::Result<Installed>, commit: Option<&str>, json: bool) -> Reply {
    let version = env!("CARGO_PKG_VERSION");
    let checks = [groups(installed)];
    let failed = way::any_fail(&checks);
    let stdout = if json {
        let mut value = way::health(UNIT, version, &checks);
        // An unstamped build states no commit.
        if let Some(commit) = commit {
            value["running_commit"] = json!(commit);
        }
        value.to_string()
    } else {
        format!("{UNIT} {}\n{}", crate::version(commit), checks[0].line())
    };
    Reply {
        code: if failed { EXIT_FAIL } else { EXIT_OK },
        stdout,
        stderr: if failed {
            "hgl-ai: a check failed".into()
        } else {
            String::new()
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn only_a_stamped_build_states_its_commit() {
        let commit = "0123456789abcdef0123456789abcdef01234567";
        for stamp in [None, Some(commit)] {
            let reply = report(Ok(Installed::default()), stamp, true);
            assert_eq!(reply.code, EXIT_OK);
            let value: Value = serde_json::from_str(&reply.stdout).unwrap();
            assert_eq!(value["unit"], UNIT);
            assert_eq!(value.get("running_commit").and_then(Value::as_str), stamp);
        }
    }
}
