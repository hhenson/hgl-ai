fn main() -> std::process::ExitCode {
    hgl_ai_kit::log::init("warn");
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = hgl_ai_kit::adaptor::frame::main::<hgl_ai_seat_claude::commands::SeatClaude>(
        &args,
        Box::new(std::io::BufReader::new(std::io::stdin())),
        &mut hgl_ai_kit::command::raw_stdout(),
        &mut std::io::stderr(),
    );
    std::process::ExitCode::from(u8::try_from(code).unwrap_or(1))
}
