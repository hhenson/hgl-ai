//! `hgl-ai-checks`: the command of the checks unit (`hgl-ai checks ...`).

fn main() -> std::process::ExitCode {
    let args: Result<Vec<_>, _> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.into_string())
        .collect();
    let Ok(args) = args else {
        eprintln!("command arguments must be valid UTF-8");
        return std::process::ExitCode::FAILURE;
    };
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
