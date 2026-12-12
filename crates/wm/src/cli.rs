//! Command-line interface for the `i3neu` binary.
//!
//! The binary doubles as the window manager daemon (default subcommand, or no
//! subcommand at all) and as a client tool set (`status`, `reload`,
//! `config --check`).

use std::path::PathBuf;

use clap::{Parser, Subcommand};

/// i3neu — a robust, easily configurable tiling window manager.
#[derive(Debug, Parser)]
#[command(name = "i3neu", version, about)]
pub struct Cli {
    /// Subcommand; running with no subcommand starts the window manager.
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Run the window manager (default).
    Run(RunArgs),
    /// Show the running window manager's status (requires a running WM).
    Status,
    /// Ask the running WM to reload its config (requires a running WM).
    Reload,
    /// Inspect the config file.
    Config(ConfigArgs),
}

#[derive(Debug, Default, clap::Args)]
pub struct RunArgs {
    /// Path to the config file (default: XDG config dir, `~/.config/i3neu/config.toml`).
    #[arg(long)]
    pub config: Option<PathBuf>,
    /// Path to the IPC socket (default: `$XDG_RUNTIME_DIR/i3neu/ipc.sock`).
    #[arg(long)]
    pub socket: Option<PathBuf>,
    /// Path to the crash-recovery state file (default: XDG state dir,
    /// `~/.local/state/i3neu/state.json`).
    #[arg(long)]
    pub state: Option<PathBuf>,
    /// X display to connect to (default: `$DISPLAY`).
    #[arg(long)]
    pub display: Option<String>,
}

#[derive(Debug, clap::Args)]
pub struct ConfigArgs {
    #[command(subcommand)]
    pub command: ConfigCommand,
}

#[derive(Debug, clap::Subcommand)]
pub enum ConfigCommand {
    /// Parse and validate the config file; exit non-zero on errors.
    Check(ConfigCheckArgs),
}

#[derive(Debug, Default, clap::Args)]
pub struct ConfigCheckArgs {
    /// Check this file instead of the default config path. Makes the check
    /// usable on any file (a candidate config, a file in another location)
    /// without touching the user's real config.
    #[arg(long)]
    pub config: Option<PathBuf>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn no_subcommand_runs_wm() {
        let cli = Cli::try_parse_from(["i3neu"]).unwrap();
        // No subcommand means "run the window manager".
        assert!(cli.command.is_none());
    }

    #[test]
    fn run_accepts_config_socket_and_display() {
        let cli = Cli::try_parse_from([
            "i3neu",
            "run",
            "--config",
            "/tmp/c.toml",
            "--socket",
            "/tmp/s.sock",
            "--state",
            "/tmp/state.json",
            "--display",
            ":1",
        ])
        .unwrap();
        match cli.command {
            Some(Command::Run(args)) => {
                assert_eq!(args.config.unwrap(), PathBuf::from("/tmp/c.toml"));
                assert_eq!(args.socket.unwrap(), PathBuf::from("/tmp/s.sock"));
                assert_eq!(args.state.unwrap(), PathBuf::from("/tmp/state.json"));
                assert_eq!(args.display.as_deref(), Some(":1"));
            }
            other => panic!("expected Run, got {other:?}"),
        }
    }

    #[test]
    fn status_reload_config_check_parse() {
        assert!(matches!(
            Cli::try_parse_from(["i3neu", "status"]).unwrap().command,
            Some(Command::Status)
        ));
        assert!(matches!(
            Cli::try_parse_from(["i3neu", "reload"]).unwrap().command,
            Some(Command::Reload)
        ));
        match Cli::try_parse_from(["i3neu", "config", "check"])
            .unwrap()
            .command
        {
            Some(Command::Config(args)) => {
                assert!(matches!(args.command, ConfigCommand::Check(_)))
            }
            other => panic!("expected Config, got {other:?}"),
        }
    }

    #[test]
    fn unknown_subcommand_fails() {
        assert!(Cli::try_parse_from(["i3neu", "frobnicate"]).is_err());
    }

    #[test]
    fn config_check_accepts_a_file_to_check() {
        // Without a path the check reads the XDG default; with one it reads
        // that file instead — which is what makes it testable and usable on a
        // candidate config.
        let cli = Cli::try_parse_from(["i3neu", "config", "check"]).unwrap();
        match cli.command {
            Some(Command::Config(args)) => match args.command {
                ConfigCommand::Check(check) => assert!(check.config.is_none()),
            },
            other => panic!("expected Config, got {other:?}"),
        }

        let cli = Cli::try_parse_from([
            "i3neu",
            "config",
            "check",
            "--config",
            "/tmp/other/i3neu/config.toml",
        ])
        .unwrap();
        match cli.command {
            Some(Command::Config(args)) => match args.command {
                ConfigCommand::Check(check) => {
                    assert_eq!(
                        check.config.unwrap(),
                        PathBuf::from("/tmp/other/i3neu/config.toml")
                    );
                }
            },
            other => panic!("expected Config, got {other:?}"),
        }
    }
}
