//! seat-codex: the v3 seat adaptor of Codex (cmd.seat.*.v1). See the README.

// Only the integration engine adds the private process case.
#[cfg(test)]
macro_rules! integration_case {
    () => {};
}

pub mod cli;
pub mod codex;
pub mod commands;
