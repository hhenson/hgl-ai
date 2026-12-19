fn main() -> std::process::ExitCode {
    hgl_ai_kit::log::init("warn");
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = hgl_ai_seat_claude::cli::main(
        &args,
        &mut std::io::stdin().lock(),
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    );
    std::process::ExitCode::from(u8::try_from(code).unwrap_or(1))
}
