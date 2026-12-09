//! Loading and parsing of config files.

use std::path::Path;

use crate::error::ConfigError;
use crate::model::Config;
use crate::validate;

/// Parse a config from a TOML string and validate it.
pub fn load_str(text: &str) -> Result<Config, ConfigError> {
    let config = Config::from_toml_str(text)?;
    validate::validate(&config)?;
    Ok(config)
}

/// Load a config from a file: read, parse, validate.
pub fn load(path: &Path) -> Result<Config, ConfigError> {
    let text = std::fs::read_to_string(path).map_err(|source| match source.kind() {
        std::io::ErrorKind::NotFound => ConfigError::NotFound {
            path: path.to_path_buf(),
        },
        _ => ConfigError::Read {
            path: path.to_path_buf(),
            source,
        },
    })?;
    load_str(&text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_str_valid() {
        let config = load_str(
            r#"
[terminal]
command = "alacritty"

[[keybinding]]
keys = "Mod4+Return"
action = { type = "spawn", command = "alacritty" }
"#,
        )
        .expect("valid config");
        assert_eq!(config.terminal.command, "alacritty");
    }

    #[test]
    fn load_str_reports_parse_errors() {
        let err = load_str("this is not toml = =").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("TOML parse error"));
    }

    #[test]
    fn load_str_reports_validation_errors_with_index() {
        let err = load_str(
            r#"
[[keybinding]]
keys = "no modifier here"
action = { type = "kill" }
"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("keybinding #0"));
    }

    #[test]
    fn load_missing_file_is_not_found() {
        let err = load(Path::new("/definitely/does/not/exist.toml")).unwrap_err();
        assert!(matches!(err, ConfigError::NotFound { .. }));
    }
}
