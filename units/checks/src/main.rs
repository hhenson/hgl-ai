//! `hgl-ai-checks`: the command of the checks unit (`hgl-ai checks ...`).

fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if hgl_ai_checks::health::precheck(&args).is_err() {
        let mut stdin = std::io::stdin().lock();
        let code = hgl_ai_checks::dispatch(
            &hgl_ai_checks::Checks,
            &args,
            hgl_ai_kit::command::parse_process,
            &mut stdin,
            &mut hgl_ai_kit::command::stdout(),
            &mut std::io::stderr(),
        );
        let status = u8::try_from(code).unwrap_or(1);
        return std::process::ExitCode::from(status);
    }
    hgl_ai_kit::command::main(&hgl_ai_checks::Checks)
}
