use hgl_ai_forge::{program::Program, receiver};
use std::process::{ExitCode, Termination as _};

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    // Git runs this program as a hook of the forge's repositories. It has a
    // hub identity of its own and no API token there.
    if let Some((first, rest)) = args.split_first()
        && first == "receive"
    {
        return receiver::run(rest).report();
    }
    hgl_ai_kit::command::main(&Program)
}
