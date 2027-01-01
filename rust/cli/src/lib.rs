//! Isolated CLI & Claude-CLI-like interactive `Shell` crate built atop `yggdryl` core.

pub mod cli;
pub mod commands;
pub mod helper;
pub mod shell;
pub mod style;

pub use cli::{Cli, Commands};
pub use commands::{
    COMMAND_SPECS, CommandCategory, CommandSpec, ShellCommand, find_command_spec, help_text,
    parse_command, render_help, render_quick_menu, suggest_commands,
};
pub use helper::ShellHelper;
pub use shell::{Shell, ShellOutput};
pub use style::{Spinner, Theme, format_bytes, format_duration_ms};
