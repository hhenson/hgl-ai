fn main() -> std::process::ExitCode {
    if std::env::args_os().nth(1).as_deref()
        == Some(hgl_ai_tester::exec::launch::packed::ARG.as_ref())
    {
        return hgl_ai_tester::exec::launch::packed::run();
    }
    hgl_ai_kit::command::main(&hgl_ai_tester::cli::Test)
}
