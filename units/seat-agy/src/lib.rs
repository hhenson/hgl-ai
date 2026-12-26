//! seat-agy: the v3 seat adaptor of Agy (cmd.seat.*.v1). See the README.

// Only the integration engine adds the private process case.
#[cfg(test)]
macro_rules! integration_case {
    () => {};
}

pub mod agy;
pub mod cli;
pub mod commands;
