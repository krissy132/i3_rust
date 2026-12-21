//! Error types for the config crate.
//!
//! Every error carries enough context (file path, keybinding index, original
//! string) to tell the user *what* is wrong and *where*, which is the basis of
//! the `config --check` dry-run feature.

use std::path::PathBuf;

/// All ways loading or saving a config can fail.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// The config file does not exist.
    #[error("config file not found: {path}")]
    NotFound { path: PathBuf },

    /// The config file could not be read.
    #[error("failed to read config file {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },

    /// The config file could not be parsed as TOML.
    /// The underlying `toml::de::Error` message includes line/column info.
    #[error("TOML parse error: {0}")]
    Toml(#[from] toml::de::Error),

    /// The config file could not be serialized to TOML.
    #[error("TOML serialize error: {0}")]
    Serialize(#[from] toml::ser::Error),

    /// The `keys` string of a keybinding is malformed.
    #[error("keybinding #{index} ('{raw}'): {message}")]
    Keys {
        index: usize,
        raw: String,
        message: String,
    },

    /// An action field is invalid (e.g. empty command).
    #[error("keybinding #{index}: {message}")]
    Action { index: usize, message: String },

    /// Two keybindings use the same effective key combination.
    #[error("duplicate keybinding '{keys}' (keybindings #{first} and #{second})")]
    Duplicate {
        keys: String,
        first: usize,
        second: usize,
    },

    /// The config file could not be written.
    #[error("failed to write config file {path}: {source}")]
    Write {
        path: PathBuf,
        source: std::io::Error,
    },

    /// A backup of the config file could not be written.
    #[error("failed to write backup file {path}: {source}")]
    Backup {
        path: PathBuf,
        source: std::io::Error,
    },

    /// Bar configuration is invalid.
    #[error("bar configuration error: {message}")]
    Bar { message: String },

    /// The native config syntax is invalid.
    #[error("config syntax error at line {line}: {message}")]
    Syntax { line: usize, message: String },

    /// Appearance configuration is invalid.
    #[error("appearance configuration error: {message}")]
    Appearance { message: String },

    /// Monitor configuration is invalid.
    #[error("monitor configuration error: {message}")]
    Monitor { message: String },

    /// Power configuration is invalid.
    #[error("power configuration error: {message}")]
    Power { message: String },
}

impl ConfigError {
    /// Convenience constructor for key-related errors.
    pub(crate) fn keys(index: usize, raw: impl Into<String>, message: impl Into<String>) -> Self {
        ConfigError::Keys {
            index,
            raw: raw.into(),
            message: message.into(),
        }
    }

    /// Convenience constructor for action-related errors.
    pub(crate) fn action(index: usize, message: impl Into<String>) -> Self {
        ConfigError::Action {
            index,
            message: message.into(),
        }
    }
}

/// Outcome of a load attempt that used the fallback chain.
///
/// The WM always starts, even if every config is broken: in the worst case the
/// built-in default is used. The recorded errors are for logging / `--check`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadReport {
    /// Which source the config was loaded from.
    pub source: ConfigSource,
    /// Error message from loading the primary config, if it failed.
    pub primary_error: Option<String>,
    /// Error message from loading the backup config, if it failed.
    pub backup_error: Option<String>,
}

/// Where the effective config came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigSource {
    /// Loaded from the user's primary config file.
    Primary,
    /// Loaded from the last-known-good backup.
    Backup,
    /// Built-in default (every file was broken or missing).
    Builtin,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_display_contains_context() {
        let err = ConfigError::keys(2, "Mod4+", "missing key name");
        assert!(err.to_string().contains("keybinding #2"));
        assert!(err.to_string().contains("Mod4+"));
        assert!(err.to_string().contains("missing key name"));
    }

    #[test]
    fn toml_error_converts() {
        let err: ConfigError = "!!!not toml".parse::<toml::Value>().unwrap_err().into();
        assert!(err.to_string().contains("TOML parse error"));
    }
}
