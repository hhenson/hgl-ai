use std::process::ExitCode;
fn main() -> ExitCode {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("__remote-helper")) {
        std::process::exit(hgl_ai_builder::cap::remote_helper::main(
            std::env::args_os().skip(2),
        ));
    }
    hgl_ai_kit::command::main(&hgl_ai_builder::cli::Build)
}
