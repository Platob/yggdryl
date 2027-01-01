//! Isolated CLI & Claude-CLI-like interactive `Shell` crate built atop `yggdryl` core.

pub mod cli;
pub mod commands;
pub mod shell;

pub use cli::{Cli, Commands};
pub use commands::{ShellCommand, help_text, parse_command};
pub use shell::{Shell, ShellOutput};
