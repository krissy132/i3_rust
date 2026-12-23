//! Config model (TOML), parser, validation, and fallback logic for the
//! i3-rust window manager.
//!
//! Design rules (see `AGENTS.md`):
//! - Pure data + parsing + validation; no display dependencies.
//! - Parsing and validation are separate steps so the WM can do atomic reloads.
//! - The fallback chain guarantees the WM always starts.

pub mod error;
pub mod fallback;
pub mod keys;
pub mod keysym;
pub mod model;
pub mod parse;
pub mod syntax;
pub mod validate;
pub mod watch;

pub use error::{ConfigError, ConfigSource, LoadReport};
pub use fallback::{
    BACKUP_SUFFIX, CONFIG_PATH_ENV_VAR, backup_path, create_first_run_config, default_config,
    default_config_path, ensure_default_keybindings, load_with_fallback, resolve_config_path,
    save_atomic,
};
pub use keys::KeyCombination;
pub use keysym::lookup as lookup_keysym;
pub use keysym::{UnresolvableKey, lookup_bindable, unresolvable_keys};
pub use model::{
    Action, Config, Direction, EffectivePower, Keybinding, LayoutConfig, Modifier, MovementAxes,
    SplitMode, Terminal,
};
pub use parse::{load, load_str};
pub use syntax::parse_str;
pub use validate::{
    MAX_BAR_FONT_SIZE, MAX_BAR_HEIGHT, MAX_WORKSPACE, validate, validate_with_key_names,
};
