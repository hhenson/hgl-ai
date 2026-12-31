use hgl_ai_forge::program::Program;
use std::process::ExitCode;

fn main() -> ExitCode {
    #[cfg(target_os = "linux")]
    if let Some(code) = receive() {
        return code;
    }
    hgl_ai_kit::command::main(&Program::here())
}

/// Git runs this program as a hook of the forge's repositories. It has a hub identity of its
/// own and no API token there.
#[cfg(target_os = "linux")]
fn receive() -> Option<ExitCode> {
    use std::process::Termination as _;
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let (first, rest) = args.split_first()?;
    (first == "receive").then(|| hgl_ai_forge::receiver::run(rest).report())
}
