//! Validation of a parsed config.
//!
//! Validation is a separate step after parsing (atomic reload relies on it:
//! parse + validate fully *before* applying). It checks:
//!
//! - the terminal command is non-empty
//! - every `keys` string parses into a key combination
//! - action payloads are valid (non-empty commands, workspace range)
//! - no two keybindings use the same effective combination

use std::collections::HashMap;

use crate::error::ConfigError;
use crate::keys::KeyCombination;
use crate::model::{Action, Config};

/// Highest supported numbered workspace.
pub const MAX_WORKSPACE: u32 = 99;

/// Validate a config; returns the first error found (with full context).
pub fn validate(config: &Config) -> Result<(), ConfigError> {
    if config.terminal.command.trim().is_empty() {
        return Err(ConfigError::Action {
            index: usize::MAX, // "config-level" error, not a keybinding
            message: "[terminal] command must not be empty".to_string(),
        });
    }

    let mut seen: HashMap<KeyCombination, usize> = HashMap::new();

    for (index, binding) in config.keybindings.iter().enumerate() {
        let keys = KeyCombination::parse(&binding.keys)
            .map_err(|message| ConfigError::keys(index, &binding.keys, message))?;

        validate_action(index, &binding.action)?;

        if let Some(first) = seen.insert(keys.clone(), index) {
            return Err(ConfigError::Duplicate {
                keys: keys.to_string(),
                first,
                second: index,
            });
        }
    }

    Ok(())
}

fn validate_action(index: usize, action: &Action) -> Result<(), ConfigError> {
    match action {
        Action::Spawn { command } | Action::Exec { command } => {
            if command.trim().is_empty() {
                return Err(ConfigError::action(
                    index,
                    format!("action '{:?}' has an empty command", action_type(action)),
                ));
            }
        }
        Action::Workspace { number } => {
            if *number == 0 || *number > MAX_WORKSPACE {
                return Err(ConfigError::action(
                    index,
                    format!("workspace number must be between 1 and {MAX_WORKSPACE}"),
                ));
            }
        }
        Action::Focus { .. } | Action::Move { .. } | Action::Resize { .. } => {}
        Action::ToggleFloat | Action::Kill | Action::Reload => {}
    }
    Ok(())
}

fn action_type(action: &Action) -> &'static str {
    match action {
        Action::Spawn { .. } => "spawn",
        Action::Exec { .. } => "exec",
        Action::Focus { .. } => "focus",
        Action::Move { .. } => "move",
        Action::Resize { .. } => "resize",
        Action::Workspace { .. } => "workspace",
        Action::ToggleFloat => "toggle_float",
        Action::Kill => "kill",
        Action::Reload => "reload",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Direction, Keybinding, Terminal};

    fn config_with(bindings: Vec<Keybinding>) -> Config {
        Config {
            terminal: Terminal::default(),
            keybindings: bindings,
        }
    }

    fn binding(keys: &str, action: Action) -> Keybinding {
        Keybinding {
            keys: keys.to_string(),
            action,
        }
    }

    #[test]
    fn valid_config_passes() {
        let config = config_with(vec![binding(
            "Mod4+Return",
            Action::Spawn {
                command: "alacritty".to_string(),
            },
        )]);
        assert!(validate(&config).is_ok());
    }

    #[test]
    fn empty_terminal_command_rejected() {
        let mut config = config_with(vec![]);
        config.terminal.command = "   ".to_string();
        let err = validate(&config).unwrap_err();
        assert!(err.to_string().contains("terminal"));
    }

    #[test]
    fn malformed_keys_rejected_with_context() {
        let config = config_with(vec![binding("Mod4+", Action::Kill)]);
        let err = validate(&config).unwrap_err();
        assert!(matches!(err, ConfigError::Keys { index: 0, .. }));
        assert!(err.to_string().contains("keybinding #0"));
    }

    #[test]
    fn empty_command_rejected() {
        let config = config_with(vec![binding(
            "Mod4+Return",
            Action::Spawn {
                command: " ".into(),
            },
        )]);
        let err = validate(&config).unwrap_err();
        assert!(matches!(err, ConfigError::Action { index: 0, .. }));
        assert!(err.to_string().contains("empty command"));
    }

    #[test]
    fn workspace_out_of_range_rejected() {
        let config = config_with(vec![binding("Mod4+1", Action::Workspace { number: 0 })]);
        assert!(validate(&config).is_err());
        let config = config_with(vec![binding("Mod4+1", Action::Workspace { number: 100 })]);
        assert!(validate(&config).is_err());
        let config = config_with(vec![binding("Mod4+1", Action::Workspace { number: 1 })]);
        assert!(validate(&config).is_ok());
    }

    #[test]
    fn duplicates_rejected_with_both_indices() {
        let config = config_with(vec![
            binding("Mod4+q", Action::Kill),
            binding(
                "mod4+Q",
                Action::Spawn {
                    command: "x".into(),
                },
            ),
        ]);
        // "Mod4+q" vs "mod4+Q": key case differs → not duplicates
        assert!(validate(&config).is_ok());

        let config = config_with(vec![
            binding("Mod4+q", Action::Kill),
            binding("Alt+q", Action::Kill), // Alt == Mod1, different
        ]);
        assert!(validate(&config).is_ok());

        let config = config_with(vec![
            binding("Mod4+q", Action::Kill),
            binding("Super+q", Action::Kill), // Super == Mod4 → duplicate
        ]);
        let err = validate(&config).unwrap_err();
        assert!(matches!(
            err,
            ConfigError::Duplicate {
                first: 0,
                second: 1,
                ..
            }
        ));
    }

    #[test]
    fn focus_move_resize_actions_validate() {
        let config = config_with(vec![
            binding(
                "Mod4+Left",
                Action::Focus {
                    direction: Direction::Left,
                },
            ),
            binding(
                "Mod4+Right",
                Action::Move {
                    direction: Direction::Right,
                },
            ),
            binding(
                "Mod4+Up",
                Action::Resize {
                    direction: Direction::Up,
                },
            ),
        ]);
        assert!(validate(&config).is_ok());
    }

    #[test]
    fn error_mentions_first_error_only() {
        let config = config_with(vec![
            binding("BadKeyString", Action::Kill),
            binding("Mod4+", Action::Kill),
        ]);
        let err = validate(&config).unwrap_err();
        // First binding fails; error must reference index 0
        assert!(err.to_string().contains("#0"));
    }
}
