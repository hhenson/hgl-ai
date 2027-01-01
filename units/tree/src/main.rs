fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if hgl_ai_tree::command::health_usage_error(&args).is_some()
        || hgl_ai_tree::command::is_verify_head(&args)
    {
        let mut stdin = std::io::stdin().lock();
        let code = hgl_ai_tree::command::run_args(
            &args,
            hgl_ai_kit::command::parse_process,
            &mut stdin,
            &mut hgl_ai_kit::command::stdout(),
            &mut std::io::stderr(),
        );
        return std::process::ExitCode::from(u8::try_from(code).unwrap_or(1));
    }
    hgl_ai_kit::command::main(&hgl_ai_tree::command::Tree)
}
