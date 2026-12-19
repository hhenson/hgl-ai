//! `hgl-ai-checks`: the command of the checks unit (`hgl-ai checks ...`).

fn main() -> std::process::ExitCode {
    hgl_ai_kit::command::main(&hgl_ai_checks::Checks)
}
