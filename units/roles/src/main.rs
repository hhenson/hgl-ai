fn main() -> std::process::ExitCode {
    use std::os::fd::AsFd;
    hgl_ai_roles::client::hold();
    let stdin = std::io::stdin();
    let cmd = hgl_ai_roles::Roles {
        env: std::env::vars_os().collect(),
        input_fd: Some(stdin.as_fd()),
    };
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let code = hgl_ai_roles::health::run_args(
        &cmd,
        &args,
        hgl_ai_kit::command::parse,
        &mut stdin.lock(),
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    );
    std::process::ExitCode::from(u8::try_from(code).unwrap_or(1))
}
