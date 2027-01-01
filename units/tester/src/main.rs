fn main() -> std::process::ExitCode {
    #[cfg(windows)]
    if std::env::args_os().nth(1).as_deref() == Some("__packed-step".as_ref()) {
        match hgl_ai_tester::exec::launch::worker() {
            Ok(code) => std::process::exit(code),
            Err(e) => {
                eprintln!("packed step: {e}");
                return std::process::ExitCode::FAILURE;
            }
        }
    }
    #[cfg(unix)]
    if std::env::args_os().nth(1).as_deref()
        == Some(hgl_ai_tester::exec::launch::packed::ARG.as_ref())
    {
        return hgl_ai_tester::exec::launch::packed::run();
    }
    hgl_ai_kit::command::main(&hgl_ai_tester::cli::Test)
}
