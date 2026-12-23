//! Loading and parsing of config files.
//!
//! Two formats are supported: TOML (the historical format) and the native
//! i3neu syntax (see [`crate::syntax`]). The format is detected automatically
//! by looking at the first non-empty, non-comment line: if it starts with `[`
//! it is TOML, otherwise it is the native syntax.

use std::path::Path;

use crate::error::ConfigError;
use crate::model::Config;
use crate::syntax;
use crate::validate;

/// Parse a config from a string and validate it.
///
/// The format is detected automatically:
/// - TOML: first non-empty, non-comment line starts with `[`.
/// - Native syntax: anything else (see [`crate::syntax::parse_str`]).
pub fn load_str(text: &str) -> Result<Config, ConfigError> {
    if looks_like_toml(text) {
        let config = Config::from_toml_str(text)?;
        validate::validate(&config)?;
        return Ok(config);
    }

    let config = syntax::parse_str(text)?;
    validate::validate(&config)?;
    Ok(config)
}

/// Detect whether `text` looks like a TOML file.
///
/// Heuristic: the first non-empty line that is not a comment (`# ...`) decides:
/// - a native-syntax section header (`## ...`) → native syntax
/// - anything else → TOML (including TOML files that begin with top-level
///   assignments such as `keybinding = []` before the first `[table]`)
/// - only comments/empty lines → default to TOML (empty config is valid TOML)
fn looks_like_toml(text: &str) -> bool {
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("##") {
            return false; // native syntax section header
        }
        if trimmed.starts_with('#') {
            continue; // comment
        }
        return true;
    }
    // Empty or comment-only file: default to TOML.
    true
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
        // Input that looks like TOML (starts with `[`) but is invalid TOML.
        let err = load_str("[broken toml = =").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("TOML parse error"));
    }

    #[test]
    fn load_str_detects_toml_with_top_level_array_before_tables() {
        // `toml::to_string_pretty` emits empty arrays such as `keybinding = []`
        // before the first `[table]` header; this is still TOML, not native.
        let config = crate::model::Config::default();
        let text = config.to_toml_string().expect("serialize");
        assert!(text.starts_with("keybinding = []"), "{text}");
        let parsed = load_str(&text).expect("TOML with leading top-level array");
        assert_eq!(parsed, config);
    }

    #[test]
    fn load_str_detects_native_syntax() {
        // Native syntax (starts with `##`) is parsed as native, not TOML.
        let config = load_str("## appearance\nfocus_border_color = #78a9ff\n-----\n")
            .expect("native syntax should parse");
        assert_eq!(
            config
                .appearance
                .expect("app")
                .focus_border_color
                .as_deref(),
            Some("#78a9ff")
        );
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
