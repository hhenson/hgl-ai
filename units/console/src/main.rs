use hgl_ai_console::program::Console;

fn main() -> std::process::ExitCode {
    hgl_ai_kit::command::main(&Console::from_root())
}
