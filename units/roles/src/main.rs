fn main() -> std::process::ExitCode {
    // Leave stdin unlocked between request parsing and the result. The
    // bridge can end a turn even before its first warning.
    let cmd = hgl_ai_roles::Roles {
        env: std::env::vars_os().collect(),
    };
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let code = hgl_ai_kit::command::run(
        &cmd,
        &args,
        &mut std::io::stdin(),
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    );
    std::process::ExitCode::from(code as u8)
}
