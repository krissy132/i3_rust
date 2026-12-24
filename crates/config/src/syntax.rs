//! Parser for the i3neu native configuration syntax.
//!
//! The native syntax is a line-based, human-friendly alternative to TOML:
//!
//! ```text
//! # a comment
//! ## appearance
//! focus_border_color = green
//! mod_key = super
//! -----
//! ## keybinds
//! super + return => spawn kitty
//! super + q => kill
//! -----
//! ## bar
//! date 1
//! time 5
//! -----
//! ```
//!
//! Rules:
//! - `#` starts a comment that runs to the end of the line.
//! - `## name` opens a section.
//! - `-----` is a mandatory separator between sections.
//! - `key = value` sets a setting inside the current section.
//! - Under `keybinds`: `modifiers + key => action` defines a keybinding.
//! - Under `bar`: `module position` places a module at bar position 1–20.
//!
//! The parser produces an [`i3neu_config::model::Config`], so the rest of the
//! codebase (validation, WM, bar, IPC) keeps working unchanged.

use std::collections::HashMap;

use crate::error::ConfigError;
use crate::keysym::lookup_bindable;
use crate::model::{
    Action, AppearanceConfig, BarConfig, BarModuleConfig, BarPadding, Config, Direction,
    Keybinding, LayoutConfig, MirrorMode, Monitor, MovementAxes, PowerConfig, SplitMode, Terminal,
};

/// Maximum number of bar positions.
pub const MAX_BAR_POSITION: u32 = 20;

/// The modifier that the word `super` resolves to in keybindings.
///
/// This is configured via `mod_key = super|alt|control|shift|mod1|...` in the
/// `[appearance]` section. Defaults to `Mod4` (the Windows key).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModifierConfig {
    pub super_modifier: crate::model::Modifier,
}

impl Default for ModifierConfig {
    fn default() -> Self {
        Self {
            super_modifier: crate::model::Modifier::Mod4,
        }
    }
}

impl ModifierConfig {
    fn resolve(&self, name: &str) -> Option<crate::model::Modifier> {
        let lower = name.to_lowercase();
        match lower.as_str() {
            "super" => Some(self.super_modifier),
            "mod1" => Some(crate::model::Modifier::Mod1),
            "mod2" => Some(crate::model::Modifier::Mod2),
            "mod3" => Some(crate::model::Modifier::Mod3),
            "mod4" => Some(crate::model::Modifier::Mod4),
            "control" | "ctrl" => Some(crate::model::Modifier::Control),
            "shift" => Some(crate::model::Modifier::Shift),
            "alt" => Some(crate::model::Modifier::Mod1),
            _ => None,
        }
    }
}

/// A parsed keybinding before validation.
struct RawKeybinding {
    /// Raw modifiers as written, e.g. `["super", "shift"]`.
    modifiers: Vec<String>,
    /// The key name, e.g. `return` or `q`.
    key: String,
    /// The action string after `=>`.
    action: String,
}

/// Parsed representation of the whole file before conversion to `Config`.
struct ParsedFile {
    appearance: AppearanceSection,
    terminal: Option<TerminalSection>,
    layout: Option<LayoutSection>,
    keybinds: Vec<RawKeybinding>,
    bar: Option<BarSection>,
    monitors: Vec<MonitorSection>,
    power: Option<PowerSection>,
}

struct AppearanceSection {
    focus_border_color: Option<String>,
    unfocused_border_color: Option<String>,
    background_color: Option<String>,
    cursor_image: Option<String>,
    cursor_size: Option<u32>,
    background_image: Option<String>,
    mod_key: Option<String>,
}

#[derive(Default)]
struct TerminalSection {
    command: Option<String>,
}

#[derive(Default)]
struct LayoutSection {
    split: Option<String>,
    movement_axes: Option<String>,
}

#[derive(Default)]
struct BarSection {
    enabled: Option<bool>,
    position: Option<String>,
    height: Option<u32>,
    background: Option<String>,
    foreground: Option<String>,
    accent: Option<String>,
    draggable: Option<bool>,
    font_size: Option<u32>,
    font_family: Option<String>,
    padding_left: Option<u32>,
    padding_right: Option<u32>,
    padding_top: Option<u32>,
    padding_bottom: Option<u32>,
    update_interval_ms: Option<u64>,
    modules: Vec<ParsedBarModule>,
}

/// A bar module line parsed from the native syntax.
///
/// `name position` is the short form for an enabled module without extra
/// configuration. An optional inline TOML table after the position carries
/// module options (and `enabled = false` for disabled modules), e.g.
/// `clock 1 { format = "%H:%M", show_seconds = true }`.
#[derive(Debug, Clone)]
struct ParsedBarModule {
    name: String,
    position: u32,
    enabled: bool,
    config: HashMap<String, toml::Value>,
}

/// Commented default bar settings for an unconfigured bar. Every line starts
/// with `#` at column 0, and modules use position `0` (auto).
const COMMENTED_BAR_DEFAULTS: &str = "\
# enabled = true
# position = top
# height = 28
# background = #1e1e2e
# foreground = #cdd6f4
# accent = #78a9ff
# draggable = true
# font_size = 11
# font_family = monospace
# padding_left = 8
# padding_right = 8
# padding_top = 2
# padding_bottom = 2
# update_interval_ms = 1000
# workspaces 0
# clock 0
# battery 0
# cpu 0
# ram 0
# network 0
# gpu 0
";

struct MonitorSection {
    name: String,
    primary: Option<bool>,
    x: Option<i32>,
    y: Option<i32>,
    width: Option<u32>,
    height: Option<u32>,
    scale: Option<f64>,
    mirror_mode: Option<String>,
}

#[derive(Default)]
struct PowerSection {
    dpms: Option<bool>,
    standby_after: Option<u32>,
    suspend_after: Option<u32>,
    off_after: Option<u32>,
}

/// Parse a config file in the native i3neu syntax.
///
/// Returns a fully parsed and validated [`Config`].
pub fn parse_str(text: &str) -> Result<Config, ConfigError> {
    let mut file = ParsedFile {
        appearance: AppearanceSection {
            focus_border_color: None,
            unfocused_border_color: None,
            background_color: None,
            cursor_image: None,
            cursor_size: None,
            background_image: None,
            mod_key: None,
        },
        terminal: None,
        layout: None,
        keybinds: Vec::new(),
        bar: None,
        monitors: Vec::new(),
        power: None,
    };

    let mut current_section: Option<String> = None;
    let mut seen_sections: Vec<String> = Vec::new();

    for (line_no, raw_line) in text.lines().enumerate() {
        let line = raw_line.trim();
        // Skip empty lines.
        if line.is_empty() {
            continue;
        }

        // Section header: `## name` (checked before comments, since `##` also
        // starts with `#`).
        if let Some(rest) = line.strip_prefix("##") {
            let name = rest.trim();
            if name.is_empty() {
                return Err(ConfigError::Syntax {
                    line: line_no + 1,
                    message: "empty section name".to_string(),
                });
            }
            if seen_sections.contains(&name.to_string()) {
                return Err(ConfigError::Syntax {
                    line: line_no + 1,
                    message: format!("duplicate section '{}'", name),
                });
            }
            seen_sections.push(name.to_string());
            current_section = Some(name.to_string());
            continue;
        }

        // Comment: `# ...` (a single `#`, not `##` which is a section header).
        if line.starts_with('#') {
            continue;
        }

        // Section separator: `-----`
        if line == "-----" {
            current_section = None;
            continue;
        }

        // Keybinding: `modifiers + key => action`
        if current_section.as_deref() == Some("keybinds")
            && let Some(idx) = line.find("=>")
        {
            let left = line[..idx].trim();
            let action = line[idx + 2..].trim();
            let kb = parse_keybinding(left, action, line_no + 1)?;
            file.keybinds.push(kb);
            continue;
        }

        // Monitor line: `name key = value ...` (checked before `key = value`
        // because monitor lines can contain multiple `=` signs).
        if current_section.as_deref() == Some("monitors") {
            set_monitor_line(&mut file, line, line_no + 1)?;
            continue;
        }

        // Bar module line: `name [position] [{ key = value, ... }]`.
        // Checked before `key = value` because the module's inline table also
        // contains `=` signs.
        if current_section.as_deref() == Some("bar") {
            let first_eq = line.find('=');
            let is_setting = match first_eq {
                Some(idx) => !line[..idx].trim().contains(char::is_whitespace),
                None => false,
            };
            if !is_setting {
                let module = parse_bar_module(line, line_no + 1)?;
                file.bar
                    .get_or_insert_with(BarSection::default)
                    .modules
                    .push(module);
                continue;
            }
        }

        // A keybinding-like line outside the `keybinds` section is still
        // rejected explicitly. A setting whose value happens to contain `=>`
        // (for example a command) is not mistaken for a keybinding because an
        // assignment has a single key token before its first `=`.
        if let Some(idx) = line.find("=>") {
            let before = &line[..idx];
            let is_assignment = before
                .find('=')
                .is_some_and(|eq| !before[..eq].trim().contains(char::is_whitespace));
            if !is_assignment {
                let left = before.trim();
                return Err(ConfigError::Syntax {
                    line: line_no + 1,
                    message: format!("keybinding '{}' outside of 'keybinds' section", left),
                });
            }
        }

        // Setting: `key = value`
        if let Some(idx) = line.find('=') {
            let key = line[..idx].trim();
            let value = line[idx + 1..].trim();
            set_setting(
                &mut file,
                current_section.as_deref(),
                key,
                value,
                line_no + 1,
            )?;
            continue;
        }

        if !line.is_empty() {
            return Err(ConfigError::Syntax {
                line: line_no + 1,
                message: format!("unexpected line outside of a section: '{line}'"),
            });
        }
    }

    convert_to_config(&file)
}

/// Parse a single keybinding left-hand side.
fn parse_keybinding(
    left: &str,
    action: &str,
    line_no: usize,
) -> Result<RawKeybinding, ConfigError> {
    // Split on `+`. The last part is the key, the rest are modifiers.
    let parts: Vec<&str> = left.split('+').map(str::trim).collect();
    if parts.is_empty() || parts.iter().any(|p| p.is_empty()) {
        return Err(ConfigError::Syntax {
            line: line_no,
            message: format!("invalid keybinding '{left}'"),
        });
    }
    let key = parts.last().unwrap().to_string();
    let modifiers: Vec<String> = parts[..parts.len() - 1]
        .iter()
        .map(|p| p.to_string())
        .collect();

    if action.is_empty() {
        return Err(ConfigError::Syntax {
            line: line_no,
            message: format!("keybinding '{left}' has no action"),
        });
    }

    Ok(RawKeybinding {
        modifiers,
        key,
        action: action.to_string(),
    })
}

/// Set a single `key = value` setting inside the current section.
fn set_setting(
    file: &mut ParsedFile,
    section: Option<&str>,
    key: &str,
    value: &str,
    line_no: usize,
) -> Result<(), ConfigError> {
    match section {
        Some("appearance") => set_appearance(&mut file.appearance, key, value, line_no),
        Some("terminal") => {
            file.terminal.get_or_insert_with(TerminalSection::default);
            set_terminal(file.terminal.as_mut().unwrap(), key, value, line_no)
        }
        Some("layout") => {
            file.layout.get_or_insert_with(LayoutSection::default);
            set_layout(file.layout.as_mut().unwrap(), key, value, line_no)
        }
        Some("bar") => {
            file.bar.get_or_insert_with(BarSection::default);
            set_bar(file.bar.as_mut().unwrap(), key, value, line_no)
        }
        Some("monitors") => {
            // Monitor lines are handled by `set_monitor_line` before this
            // function is reached (they can contain multiple `=` signs).
            Err(ConfigError::Syntax {
                line: line_no,
                message: "monitor setting outside of monitor line parsing".to_string(),
            })
        }
        Some("power") => {
            file.power.get_or_insert_with(PowerSection::default);
            set_power(file.power.as_mut().unwrap(), key, value, line_no)
        }
        Some(other) => Err(ConfigError::Syntax {
            line: line_no,
            message: format!("unknown section '{other}'"),
        }),
        None => Err(ConfigError::Syntax {
            line: line_no,
            message: format!("setting '{key} = {value}' outside of a section"),
        }),
    }
}

fn set_appearance(
    app: &mut AppearanceSection,
    key: &str,
    value: &str,
    line_no: usize,
) -> Result<(), ConfigError> {
    match key {
        "focus_border_color" => app.focus_border_color = Some(value.to_string()),
        "unfocused_border_color" => app.unfocused_border_color = Some(value.to_string()),
        "background_color" => app.background_color = Some(value.to_string()),
        "cursor_image" => app.cursor_image = Some(value.to_string()),
        "cursor_size" => {
            app.cursor_size = Some(parse_u32(key, value, line_no)?);
        }
        "background_image" => app.background_image = Some(value.to_string()),
        "mod_key" => app.mod_key = Some(value.to_string()),
        other => {
            return Err(ConfigError::Syntax {
                line: line_no,
                message: format!("unknown appearance setting '{other}'"),
            });
        }
    }
    Ok(())
}

fn set_terminal(
    term: &mut TerminalSection,
    key: &str,
    value: &str,
    line_no: usize,
) -> Result<(), ConfigError> {
    if key == "command" {
        term.command = Some(value.to_string());
    } else {
        return Err(ConfigError::Syntax {
            line: line_no,
            message: format!("unknown terminal setting '{key}'"),
        });
    }
    Ok(())
}

fn set_layout(
    layout: &mut LayoutSection,
    key: &str,
    value: &str,
    line_no: usize,
) -> Result<(), ConfigError> {
    match key {
        "split" => layout.split = Some(value.to_string()),
        "movement_axes" => layout.movement_axes = Some(value.to_string()),
        other => {
            return Err(ConfigError::Syntax {
                line: line_no,
                message: format!("unknown layout setting '{other}'"),
            });
        }
    }
    Ok(())
}

fn set_bar(
    bar: &mut BarSection,
    key: &str,
    value: &str,
    line_no: usize,
) -> Result<(), ConfigError> {
    match key {
        "enabled" => bar.enabled = Some(parse_bool(key, value, line_no)?),
        "position" => bar.position = Some(value.to_string()),
        "height" => bar.height = Some(parse_u32(key, value, line_no)?),
        "background" => bar.background = Some(value.to_string()),
        "foreground" => bar.foreground = Some(value.to_string()),
        "accent" => bar.accent = Some(value.to_string()),
        "draggable" => bar.draggable = Some(parse_bool(key, value, line_no)?),
        "font_size" => bar.font_size = Some(parse_u32(key, value, line_no)?),
        "font_family" => bar.font_family = Some(value.to_string()),
        "padding_left" => bar.padding_left = Some(parse_u32(key, value, line_no)?),
        "padding_right" => bar.padding_right = Some(parse_u32(key, value, line_no)?),
        "padding_top" => bar.padding_top = Some(parse_u32(key, value, line_no)?),
        "padding_bottom" => bar.padding_bottom = Some(parse_u32(key, value, line_no)?),
        "update_interval_ms" => bar.update_interval_ms = Some(parse_u64(key, value, line_no)?),
        other => {
            return Err(ConfigError::Syntax {
                line: line_no,
                message: format!("unknown bar setting '{other}'"),
            });
        }
    }
    Ok(())
}

fn set_monitor_line(file: &mut ParsedFile, line: &str, line_no: usize) -> Result<(), ConfigError> {
    // `name key1 = value1 key2 = value2 ...`
    let mut parts = line.split_whitespace();
    let name = match parts.next() {
        Some(n) if !n.is_empty() => n.to_string(),
        _ => {
            return Err(ConfigError::Syntax {
                line: line_no,
                message: format!("monitor line needs a name: '{line}'"),
            });
        }
    };

    // Find or create the monitor entry.
    let monitor = if let Some(idx) = file.monitors.iter().position(|m| m.name == name) {
        &mut file.monitors[idx]
    } else {
        file.monitors.push(MonitorSection {
            name: name.clone(),
            primary: None,
            x: None,
            y: None,
            width: None,
            height: None,
            scale: None,
            mirror_mode: None,
        });
        let len = file.monitors.len();
        &mut file.monitors[len - 1]
    };

    // Parse remaining tokens as `key = value` pairs.
    let tokens: Vec<&str> = parts.collect();
    let mut i = 0;
    while i < tokens.len() {
        let key = tokens[i];
        if i + 2 < tokens.len() && tokens[i + 1] == "=" {
            let value = tokens[i + 2];
            match key {
                "primary" => {
                    monitor.primary = Some(parse_bool(key, value, line_no)?);
                }
                "x" => {
                    monitor.x = Some(parse_i32(key, value, line_no)?);
                }
                "y" => {
                    monitor.y = Some(parse_i32(key, value, line_no)?);
                }
                "width" => {
                    monitor.width = Some(parse_u32(key, value, line_no)?);
                }
                "height" => {
                    monitor.height = Some(parse_u32(key, value, line_no)?);
                }
                "scale" => {
                    monitor.scale = Some(parse_f64(key, value, line_no)?);
                }
                "mirror_mode" => {
                    monitor.mirror_mode = Some(value.to_string());
                }
                other => {
                    return Err(ConfigError::Syntax {
                        line: line_no,
                        message: format!("unknown monitor setting '{other}'"),
                    });
                }
            }
            i += 3;
        } else if tokens.len() == 1 {
            // Just a name with no settings: treat as primary monitor.
            monitor.primary = Some(true);
            break;
        } else {
            return Err(ConfigError::Syntax {
                line: line_no,
                message: format!("expected 'key = value' after monitor name, got '{key}'"),
            });
        }
    }
    Ok(())
}

fn set_power(
    power: &mut PowerSection,
    key: &str,
    value: &str,
    line_no: usize,
) -> Result<(), ConfigError> {
    match key {
        "dpms" => power.dpms = Some(parse_bool(key, value, line_no)?),
        "standby_after" => power.standby_after = Some(parse_u32(key, value, line_no)?),
        "suspend_after" => power.suspend_after = Some(parse_u32(key, value, line_no)?),
        "off_after" => power.off_after = Some(parse_u32(key, value, line_no)?),
        other => {
            return Err(ConfigError::Syntax {
                line: line_no,
                message: format!("unknown power setting '{other}'"),
            });
        }
    }
    Ok(())
}

/// Convert the parsed file into a `Config`, validating as we go.
/// Parse a native-syntax bar module line:
/// `name [position] [{ key = value, ... }]`.
fn parse_bar_module(line: &str, line_no: usize) -> Result<ParsedBarModule, ConfigError> {
    let line = line.trim();
    let mut parts = line.splitn(2, char::is_whitespace);
    let name = match parts.next() {
        Some(n) if !n.is_empty() => n.to_string(),
        _ => {
            return Err(ConfigError::Syntax {
                line: line_no,
                message: format!("bar module needs a name: '{line}'"),
            });
        }
    };
    let mut rest = parts.next().unwrap_or("").trim();

    let position = if rest.starts_with('{') || rest.is_empty() {
        0
    } else {
        let (raw, after) = match rest.split_once(char::is_whitespace) {
            Some((raw, after)) => (raw, after.trim()),
            None => (rest, ""),
        };
        let position = raw.parse::<u32>().map_err(|_| ConfigError::Syntax {
            line: line_no,
            message: format!("invalid bar position '{raw}' for module '{name}'"),
        })?;
        if position > MAX_BAR_POSITION {
            return Err(ConfigError::Syntax {
                line: line_no,
                message: format!(
                    "bar position {position} for module '{name}' must be between 1 and {MAX_BAR_POSITION} (or 0 for auto)"
                ),
            });
        }
        rest = after;
        position
    };

    let mut enabled = true;
    let mut config = HashMap::new();
    if !rest.is_empty() {
        if !rest.starts_with('{') {
            return Err(ConfigError::Syntax {
                line: line_no,
                message: format!("unexpected tokens on bar line '{line}'"),
            });
        }
        let document = format!("module = {rest}");
        let table: toml::Table = toml::from_str(&document).map_err(|err| ConfigError::Syntax {
            line: line_no,
            message: format!("invalid bar module options for '{name}': {err}"),
        })?;
        let module_table = table
            .get("module")
            .and_then(toml::Value::as_table)
            .ok_or_else(|| ConfigError::Syntax {
                line: line_no,
                message: format!("bar module options for '{name}' must be an inline table"),
            })?
            .clone();
        for (key, value) in module_table {
            if key == "enabled" {
                enabled = value.as_bool().ok_or_else(|| ConfigError::Syntax {
                    line: line_no,
                    message: format!("bar module '{name}' enabled must be a boolean"),
                })?;
            } else {
                config.insert(key, value);
            }
        }
    }

    Ok(ParsedBarModule {
        name,
        position,
        enabled,
        config,
    })
}

fn convert_to_config(file: &ParsedFile) -> Result<Config, ConfigError> {
    // `mod_key` configures which real modifier the word `super` resolves to in
    // keybindings. Default: Mod4 (Windows key).
    let super_mod = match file.appearance.mod_key.as_deref() {
        None | Some("super") => crate::model::Modifier::Mod4,
        Some("mod1") | Some("alt") => crate::model::Modifier::Mod1,
        Some("mod2") => crate::model::Modifier::Mod2,
        Some("mod3") => crate::model::Modifier::Mod3,
        Some("mod4") => crate::model::Modifier::Mod4,
        Some("control") | Some("ctrl") => crate::model::Modifier::Control,
        Some("shift") => crate::model::Modifier::Shift,
        Some(other) => {
            return Err(ConfigError::Syntax {
                line: 0,
                message: format!("unknown mod_key '{other}'"),
            });
        }
    };
    let modifier_config = ModifierConfig {
        super_modifier: super_mod,
    };

    // Appearance: only present if at least one field was configured.
    let appearance = if file.appearance.focus_border_color.is_some()
        || file.appearance.unfocused_border_color.is_some()
        || file.appearance.background_color.is_some()
        || file.appearance.background_image.is_some()
        || file.appearance.cursor_image.is_some()
        || file.appearance.cursor_size.is_some()
    {
        Some(AppearanceConfig {
            focus_border_color: file.appearance.focus_border_color.clone(),
            unfocused_border_color: file.appearance.unfocused_border_color.clone(),
            background_color: file.appearance.background_color.clone(),
            background_image: file.appearance.background_image.clone(),
            cursor_image: file.appearance.cursor_image.clone(),
            cursor_size: file.appearance.cursor_size,
        })
    } else {
        None
    };

    // Terminal.
    let terminal = Terminal {
        command: file
            .terminal
            .as_ref()
            .and_then(|t| t.command.clone())
            .unwrap_or_else(|| "xterm".to_string()),
    };

    // Layout.
    let split = match file.layout.as_ref().and_then(|l| l.split.as_deref()) {
        None | Some("side_by_side") => SplitMode::SideBySide,
        Some("stacked") => SplitMode::Stacked,
        Some(other) => {
            return Err(ConfigError::Syntax {
                line: 0,
                message: format!("unknown split mode '{other}'"),
            });
        }
    };
    let movement_axes = match file
        .layout
        .as_ref()
        .and_then(|l| l.movement_axes.as_deref())
    {
        None | Some("normal") => MovementAxes::Normal,
        Some("swapped") => MovementAxes::Swapped,
        Some(other) => {
            return Err(ConfigError::Syntax {
                line: 0,
                message: format!("unknown movement_axes '{other}'"),
            });
        }
    };
    let layout = LayoutConfig {
        split,
        movement_axes,
    };

    // Keybindings: resolve `super` through `mod_key`, then validate.
    let mut keybindings = Vec::new();
    for (i, kb) in file.keybinds.iter().enumerate() {
        let mut modifiers: Vec<crate::model::Modifier> = Vec::new();
        for m in &kb.modifiers {
            let resolved = modifier_config
                .resolve(m)
                .ok_or_else(|| ConfigError::Syntax {
                    line: 0,
                    message: format!("unknown modifier '{m}' in keybinding #{}", i),
                })?;
            modifiers.push(resolved);
        }
        modifiers.sort();
        modifiers.dedup();

        let key = kb.key.clone();
        // Validate that the key name is bindable.
        if lookup_bindable(&key).is_none() {
            return Err(ConfigError::Syntax {
                line: 0,
                message: format!("unknown key name '{key}' in keybinding #{}", i),
            });
        }

        let action = parse_action(&kb.action, i)?;

        keybindings.push(Keybinding {
            keys: format_keybinding(&modifiers, &key),
            action,
            protected: false,
        });
    }

    // Bar.
    // Validate duplicate positions before building the BarConfig (the closure
    // below cannot return a Result).
    if let Some(b) = &file.bar {
        let mut seen_positions: std::collections::HashSet<u32> = std::collections::HashSet::new();
        for module in &b.modules {
            let position = module.position;
            if position != 0 && !seen_positions.insert(position) {
                return Err(ConfigError::Syntax {
                    line: 0,
                    message: format!("bar position {position} used more than once"),
                });
            }
        }
    }

    let bar = file.bar.as_ref().map(|b| {
        // Sort modules by position (position 0 = auto, appended at the end).
        // An explicitly empty module list stays empty so TOML and native
        // syntax round-trip losslessly.
        let mut entries = b.modules.clone();
        entries.sort_by_key(|module| {
            if module.position == 0 {
                u32::MAX
            } else {
                module.position
            }
        });
        let modules: Vec<BarModuleConfig> = entries
            .into_iter()
            .map(|module| BarModuleConfig {
                name: module.name,
                enabled: module.enabled,
                config: module.config,
            })
            .collect();

        BarConfig {
            enabled: b.enabled.unwrap_or(true),
            position: b.position.clone().unwrap_or_else(|| "top".to_string()),
            height: b.height.unwrap_or(28),
            background: b
                .background
                .clone()
                .unwrap_or_else(|| "#1e1e2e".to_string()),
            foreground: b
                .foreground
                .clone()
                .unwrap_or_else(|| "#cdd6f4".to_string()),
            accent: b.accent.clone().unwrap_or_else(|| "#78a9ff".to_string()),
            draggable: b.draggable.unwrap_or(true),
            font_size: b.font_size.unwrap_or(11),
            font_family: b
                .font_family
                .clone()
                .unwrap_or_else(|| "monospace".to_string()),
            padding: {
                let defaults = BarPadding::default();
                BarPadding {
                    left: b.padding_left.unwrap_or(defaults.left),
                    right: b.padding_right.unwrap_or(defaults.right),
                    top: b.padding_top.unwrap_or(defaults.top),
                    bottom: b.padding_bottom.unwrap_or(defaults.bottom),
                }
            },
            update_interval_ms: b.update_interval_ms.unwrap_or(1000),
            modules,
        }
    });

    // Monitors.
    let monitors = if file.monitors.is_empty() {
        None
    } else {
        Some(
            file.monitors
                .iter()
                .map(|m| {
                    Ok(Monitor {
                        name: m.name.clone(),
                        primary: m.primary,
                        x: m.x,
                        y: m.y,
                        width: m.width,
                        height: m.height,
                        scale: m.scale,
                        mirror_mode: match m.mirror_mode.as_deref() {
                            None => None,
                            Some("extend") => Some(MirrorMode::Extend),
                            Some("mirror") => Some(MirrorMode::Mirror),
                            Some("auto") => Some(MirrorMode::Auto),
                            Some(other) => {
                                return Err(ConfigError::Syntax {
                                    line: 0,
                                    message: format!("unknown mirror_mode '{other}'"),
                                });
                            }
                        },
                    })
                })
                .collect::<Result<Vec<_>, ConfigError>>()?,
        )
    };

    // Power.
    let power = file.power.as_ref().map(|p| PowerConfig {
        dpms: p.dpms,
        standby_after: p.standby_after,
        suspend_after: p.suspend_after,
        off_after: p.off_after,
    });

    Ok(Config {
        terminal,
        layout,
        keybindings,
        bar,
        appearance,
        monitors,
        power,
    })
}

/// Parse an action string into an [`Action`].
fn parse_action(action: &str, index: usize) -> Result<Action, ConfigError> {
    let trimmed = action.trim();
    if let Some(rest) = trimmed.strip_prefix("spawn ") {
        let command = rest.trim();
        if command.is_empty() {
            return Err(ConfigError::action(
                index,
                "spawn action needs a command".to_string(),
            ));
        }
        return Ok(Action::Spawn {
            command: command.to_string(),
        });
    }
    if let Some(rest) = trimmed.strip_prefix("exec ") {
        let command = rest.trim();
        if command.is_empty() {
            return Err(ConfigError::action(
                index,
                "exec action needs a command".to_string(),
            ));
        }
        return Ok(Action::Exec {
            command: command.to_string(),
        });
    }
    if let Some(rest) = trimmed.strip_prefix("focus ") {
        return Ok(Action::Focus {
            direction: parse_direction(rest.trim(), index)?,
        });
    }
    if let Some(rest) = trimmed.strip_prefix("move_to_workspace ") {
        return Ok(Action::MoveToWorkspace {
            number: parse_workspace(rest.trim(), index)?,
        });
    }
    if let Some(rest) = trimmed.strip_prefix("move ") {
        return Ok(Action::Move {
            direction: parse_direction(rest.trim(), index)?,
        });
    }
    if let Some(rest) = trimmed.strip_prefix("resize ") {
        return Ok(Action::Resize {
            direction: parse_direction(rest.trim(), index)?,
        });
    }
    if let Some(rest) = trimmed.strip_prefix("workspace ") {
        return Ok(Action::Workspace {
            number: parse_workspace(rest.trim(), index)?,
        });
    }
    match trimmed {
        "kill" => Ok(Action::Kill),
        "reload" => Ok(Action::Reload),
        "exit" => Ok(Action::Exit),
        "toggle_float" => Ok(Action::ToggleFloat),
        "toggle_fullscreen" => Ok(Action::ToggleFullscreen),
        other => Err(ConfigError::action(
            index,
            format!("unknown action '{other}'"),
        )),
    }
}

fn parse_direction(dir: &str, index: usize) -> Result<Direction, ConfigError> {
    match dir {
        "left" => Ok(Direction::Left),
        "right" => Ok(Direction::Right),
        "up" => Ok(Direction::Up),
        "down" => Ok(Direction::Down),
        other => Err(ConfigError::action(
            index,
            format!("unknown direction '{other}'"),
        )),
    }
}

fn parse_workspace(num: &str, index: usize) -> Result<u32, ConfigError> {
    let n: u32 = num
        .parse()
        .map_err(|_| ConfigError::action(index, format!("invalid workspace number '{num}'")))?;
    if n == 0 || n > crate::validate::MAX_WORKSPACE {
        return Err(ConfigError::action(
            index,
            format!(
                "workspace number must be between 1 and {}",
                crate::validate::MAX_WORKSPACE
            ),
        ));
    }
    Ok(n)
}

fn format_keybinding(modifiers: &[crate::model::Modifier], key: &str) -> String {
    let mut parts: Vec<String> = modifiers.iter().map(|m| m.to_string()).collect();
    parts.push(key.to_string());
    parts.join("+")
}

fn parse_u32(key: &str, value: &str, line_no: usize) -> Result<u32, ConfigError> {
    value.parse::<u32>().map_err(|_| ConfigError::Syntax {
        line: line_no,
        message: format!("invalid u32 value for '{key}': '{value}'"),
    })
}

fn parse_i32(key: &str, value: &str, line_no: usize) -> Result<i32, ConfigError> {
    value.parse::<i32>().map_err(|_| ConfigError::Syntax {
        line: line_no,
        message: format!("invalid i32 value for '{key}': '{value}'"),
    })
}

fn parse_u64(key: &str, value: &str, line_no: usize) -> Result<u64, ConfigError> {
    value.parse::<u64>().map_err(|_| ConfigError::Syntax {
        line: line_no,
        message: format!("invalid u64 value for '{key}': '{value}'"),
    })
}

fn parse_f64(key: &str, value: &str, line_no: usize) -> Result<f64, ConfigError> {
    value.parse::<f64>().map_err(|_| ConfigError::Syntax {
        line: line_no,
        message: format!("invalid f64 value for '{key}': '{value}'"),
    })
}

fn parse_bool(key: &str, value: &str, line_no: usize) -> Result<bool, ConfigError> {
    match value {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        other => Err(ConfigError::Syntax {
            line: line_no,
            message: format!("invalid boolean value for '{key}': '{other}'"),
        }),
    }
}

/// Serialize a [`Config`] to the native i3neu syntax.
///
/// This is the inverse of [`parse_str`] (best-effort round trip). It is used
/// by `save_atomic` so that changes to the config file take effect immediately
/// without a restart.
pub fn to_native_string(config: &Config) -> Result<String, ConfigError> {
    let mut out = String::new();

    out.push_str("# i3neu configuration\n");
    out.push_str("# Edit this file to customize keybindings, appearance, bar, etc.\n");
    out.push_str("# Lines starting with '#' are comments.\n");
    out.push('\n');

    // --- appearance ---
    if let Some(app) = &config.appearance {
        out.push_str("## appearance\n");
        if let Some(c) = &app.focus_border_color {
            out.push_str(&format!("focus_border_color = {c}\n"));
        }
        if let Some(c) = &app.unfocused_border_color {
            out.push_str(&format!("unfocused_border_color = {c}\n"));
        }
        if let Some(c) = &app.background_color {
            out.push_str(&format!("background_color = {c}\n"));
        }
        if let Some(c) = &app.cursor_image {
            out.push_str(&format!("cursor_image = {c}\n"));
        }
        if let Some(s) = app.cursor_size {
            out.push_str(&format!("cursor_size = {s}\n"));
        }
        if let Some(c) = &app.background_image {
            out.push_str(&format!("background_image = {c}\n"));
        }
        // `mod_key` is not stored in Config; always write the default.
        out.push_str("mod_key = super\n");
        out.push_str("-----\n");
        out.push('\n');
    }

    // --- terminal ---
    out.push_str("## terminal\n");
    out.push_str(&format!("command = {}\n", config.terminal.command));
    out.push_str("-----\n");
    out.push('\n');

    // --- layout ---
    out.push_str("## layout\n");
    out.push_str(&format!(
        "split = {}\n",
        match config.layout.split {
            SplitMode::SideBySide => "side_by_side",
            SplitMode::Stacked => "stacked",
        }
    ));
    out.push_str(&format!(
        "movement_axes = {}\n",
        match config.layout.movement_axes {
            MovementAxes::Normal => "normal",
            MovementAxes::Swapped => "swapped",
        }
    ));
    out.push_str("-----\n");
    out.push('\n');

    // --- keybinds ---
    out.push_str("## keybinds\n");
    for binding in &config.keybindings {
        let action_str = match &binding.action {
            Action::Spawn { command } => format!("spawn {command}"),
            Action::Exec { command } => format!("exec {command}"),
            Action::Kill => "kill".to_string(),
            Action::Reload => "reload".to_string(),
            Action::ToggleFloat => "toggle_float".to_string(),
            Action::ToggleFullscreen => "toggle_fullscreen".to_string(),
            Action::Focus { direction } => format!("focus {direction:?}").to_lowercase(),
            Action::Move { direction } => format!("move {direction:?}").to_lowercase(),
            Action::Resize { direction } => format!("resize {direction:?}").to_lowercase(),
            Action::Workspace { number } => format!("workspace {number}"),
            Action::MoveToWorkspace { number } => format!("move_to_workspace {number}"),
            Action::Exit => "exit".to_string(),
        };
        out.push_str(&format!("{} => {}\n", binding.keys, action_str));
    }
    out.push_str("-----\n");
    out.push('\n');

    // --- bar ---
    out.push_str("## bar\n");
    if let Some(bar) = &config.bar {
        if bar.modules.len() > MAX_BAR_POSITION as usize {
            return Err(ConfigError::Bar {
                message: format!(
                    "bar supports at most {MAX_BAR_POSITION} modules in the native syntax, got {}",
                    bar.modules.len()
                ),
            });
        }
        out.push_str(&format!("enabled = {}\n", bar.enabled));
        out.push_str(&format!("position = {}\n", bar.position));
        out.push_str(&format!("height = {}\n", bar.height));
        out.push_str(&format!("background = {}\n", bar.background));
        out.push_str(&format!("foreground = {}\n", bar.foreground));
        out.push_str(&format!("accent = {}\n", bar.accent));
        out.push_str(&format!("draggable = {}\n", bar.draggable));
        out.push_str(&format!("font_size = {}\n", bar.font_size));
        out.push_str(&format!("font_family = {}\n", bar.font_family));
        out.push_str(&format!("padding_left = {}\n", bar.padding.left));
        out.push_str(&format!("padding_right = {}\n", bar.padding.right));
        out.push_str(&format!("padding_top = {}\n", bar.padding.top));
        out.push_str(&format!("padding_bottom = {}\n", bar.padding.bottom));
        out.push_str(&format!(
            "update_interval_ms = {}\n",
            bar.update_interval_ms
        ));
        for (idx, module) in bar.modules.iter().enumerate() {
            // Use 1-based position for display.
            out.push_str(&format!("{} {}", module.name, idx + 1));
            if !module.enabled || !module.config.is_empty() {
                let mut entries: Vec<(&str, String)> = Vec::new();
                if !module.enabled {
                    entries.push(("enabled", "false".to_string()));
                }
                let mut keys: Vec<&String> = module.config.keys().collect();
                keys.sort();
                for key in keys {
                    if let Some(value) = module.config.get(key) {
                        entries.push((key.as_str(), value.to_string()));
                    }
                }
                entries.sort_by(|a, b| a.0.cmp(b.0));
                out.push_str(" { ");
                for (index, (key, value)) in entries.iter().enumerate() {
                    if index > 0 {
                        out.push_str(", ");
                    }
                    out.push_str(&format!("{key} = {value}"));
                }
                out.push_str(" }");
            }
            out.push('\n');
        }
    } else {
        out.push_str(COMMENTED_BAR_DEFAULTS);
    }
    out.push_str("-----\n");
    out.push('\n');

    // --- monitors ---
    if let Some(monitors) = &config.monitors {
        out.push_str("## monitors\n");
        for m in monitors {
            out.push_str(&m.name);
            if let Some(p) = m.primary {
                out.push_str(&format!(" primary = {p}"));
            }
            if let Some(x) = m.x {
                out.push_str(&format!(" x = {x}"));
            }
            if let Some(y) = m.y {
                out.push_str(&format!(" y = {y}"));
            }
            if let Some(w) = m.width {
                out.push_str(&format!(" width = {w}"));
            }
            if let Some(h) = m.height {
                out.push_str(&format!(" height = {h}"));
            }
            if let Some(s) = m.scale {
                out.push_str(&format!(" scale = {s}"));
            }
            if let Some(mm) = &m.mirror_mode {
                out.push_str(&format!(
                    " mirror_mode = {}",
                    match mm {
                        MirrorMode::Extend => "extend",
                        MirrorMode::Mirror => "mirror",
                        MirrorMode::Auto => "auto",
                    }
                ));
            }
            out.push('\n');
        }
        out.push_str("-----\n");
        out.push('\n');
    }

    // --- power ---
    if let Some(power) = &config.power {
        out.push_str("## power\n");
        if let Some(dpms) = power.dpms {
            out.push_str(&format!("dpms = {dpms}\n"));
        }
        if let Some(s) = power.standby_after {
            out.push_str(&format!("standby_after = {s}\n"));
        }
        if let Some(s) = power.suspend_after {
            out.push_str(&format!("suspend_after = {s}\n"));
        }
        if let Some(s) = power.off_after {
            out.push_str(&format!("off_after = {s}\n"));
        }
        out.push_str("-----\n");
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_minimal_config() {
        let text = "";
        let config = parse_str(text).expect("empty config is valid");
        assert_eq!(config.terminal.command, "xterm");
        assert!(config.keybindings.is_empty());
    }

    #[test]
    fn parses_appearance_section() {
        let text = r##"
## appearance
focus_border_color = green
unfocused_border_color = #333333
background_color = #1e1e2e
cursor_image = /path/to/cursor.png
cursor_size = 24
background_image = /path/to/bg.png
mod_key = super
-----
"##;
        let config = parse_str(text).expect("valid appearance");
        let app = config.appearance.expect("appearance");
        assert_eq!(app.focus_border_color.as_deref(), Some("green"));
        assert_eq!(app.unfocused_border_color.as_deref(), Some("#333333"));
        assert_eq!(app.background_color.as_deref(), Some("#1e1e2e"));
        assert_eq!(app.cursor_image.as_deref(), Some("/path/to/cursor.png"));
        assert_eq!(app.cursor_size, Some(24));
        assert_eq!(app.background_image.as_deref(), Some("/path/to/bg.png"));
    }

    #[test]
    fn parses_terminal_section() {
        let text = "## terminal\ncommand = kitty\n-----\n";
        let config = parse_str(text).expect("valid terminal");
        assert_eq!(config.terminal.command, "kitty");
    }

    #[test]
    fn parses_layout_section() {
        let text = "## layout\nsplit = stacked\nmovement_axes = swapped\n-----\n";
        let config = parse_str(text).expect("valid layout");
        assert_eq!(config.layout.split, SplitMode::Stacked);
        assert_eq!(config.layout.movement_axes, MovementAxes::Swapped);
    }

    #[test]
    fn parses_keybindings() {
        let text = "## keybinds\nsuper + return => spawn kitty\nsuper + q => kill\nsuper + left => focus left\nsuper + shift + left => move left\nsuper + r => reload\n-----\n";
        let config = parse_str(text).expect("valid keybindings");
        assert_eq!(config.keybindings.len(), 5);
        assert_eq!(
            config.keybindings[0].action,
            Action::Spawn {
                command: "kitty".to_string()
            }
        );
        assert_eq!(config.keybindings[1].action, Action::Kill);
        assert_eq!(
            config.keybindings[2].action,
            Action::Focus {
                direction: Direction::Left
            }
        );
        assert_eq!(
            config.keybindings[3].action,
            Action::Move {
                direction: Direction::Left
            }
        );
        assert_eq!(config.keybindings[4].action, Action::Reload);
    }

    #[test]
    fn parses_bar_modules_with_positions() {
        let text = "## bar\ndate 1\ntime 5\ninternet 10\n-----\n";
        let config = parse_str(text).expect("valid bar");
        let bar = config.bar.expect("bar");
        assert_eq!(bar.modules.len(), 3);
        assert_eq!(bar.modules[0].name, "date");
        assert_eq!(bar.modules[1].name, "time");
        assert_eq!(bar.modules[2].name, "internet");
    }

    #[test]
    fn parses_monitors_section() {
        let text = "## monitors\nDP-1 primary = true x = 0 y = 0 scale = 1.0\n-----\n";
        let config = parse_str(text).expect("valid monitors");
        let monitors = config.monitors.expect("monitors");
        assert_eq!(monitors.len(), 1);
        assert_eq!(monitors[0].name, "DP-1");
        assert_eq!(monitors[0].primary, Some(true));
        assert_eq!(monitors[0].x, Some(0));
        assert_eq!(monitors[0].y, Some(0));
        assert_eq!(monitors[0].scale, Some(1.0));
    }

    #[test]
    fn parses_power_section() {
        let text = "## power\ndpms = true\nstandby_after = 300\nsuspend_after = 600\noff_after = 900\n-----\n";
        let config = parse_str(text).expect("valid power");
        let power = config.power.expect("power");
        assert_eq!(power.dpms, Some(true));
        assert_eq!(power.standby_after, Some(300));
        assert_eq!(power.suspend_after, Some(600));
        assert_eq!(power.off_after, Some(900));
    }

    #[test]
    fn rejects_duplicate_section() {
        let text = "## appearance\nfocus_border_color = green\n-----\n## appearance\nfocus_border_color = red\n-----\n";
        let err = parse_str(text).unwrap_err();
        assert!(err.to_string().contains("duplicate section"));
    }

    #[test]
    fn rejects_unknown_section() {
        let text = "## unknown_section\nfoo = bar\n-----\n";
        let err = parse_str(text).unwrap_err();
        assert!(err.to_string().contains("unknown section"));
    }

    #[test]
    fn rejects_unknown_modifier() {
        let text = "## keybinds\nhyper + q => kill\n-----\n";
        let err = parse_str(text).unwrap_err();
        assert!(err.to_string().contains("unknown modifier"));
    }

    #[test]
    fn rejects_unknown_key_name() {
        let text = "## keybinds\nsuper + frobnicate => kill\n-----\n";
        let err = parse_str(text).unwrap_err();
        assert!(err.to_string().contains("unknown key name"));
    }

    #[test]
    fn rejects_duplicate_bar_position() {
        let text = "## bar\ndate 1\ntime 1\n-----\n";
        let err = parse_str(text).unwrap_err();
        assert!(err.to_string().contains("position 1 used more than once"));
    }

    #[test]
    fn comments_are_ignored() {
        let text = "# this is a comment\n## appearance\n# another comment\nfocus_border_color = green\n-----\n";
        let config = parse_str(text).expect("valid with comments");
        assert_eq!(
            config
                .appearance
                .expect("app")
                .focus_border_color
                .as_deref(),
            Some("green")
        );
    }

    #[test]
    fn bar_module_without_position_defaults_to_auto() {
        let text = "## bar\ndate\ntime\n-----\n";
        let config = parse_str(text).expect("valid bar");
        let bar = config.bar.expect("bar");
        assert_eq!(bar.modules.len(), 2);
    }

    #[test]
    fn parses_bar_padding_settings() {
        let text = "## bar\npadding_left = 4\npadding_right = 5\npadding_top = 6\npadding_bottom = 7\n-----\n";
        let config = parse_str(text).expect("valid bar padding");
        let bar = config.bar.expect("bar");
        assert_eq!(bar.padding.left, 4);
        assert_eq!(bar.padding.right, 5);
        assert_eq!(bar.padding.top, 6);
        assert_eq!(bar.padding.bottom, 7);
    }

    #[test]
    fn unconfigured_bar_serializes_commented_defaults_at_column_zero() {
        let config = Config {
            terminal: Terminal {
                command: "xterm".to_string(),
            },
            layout: Default::default(),
            keybindings: vec![],
            bar: None,
            appearance: None,
            monitors: None,
            power: None,
        };
        let text = to_native_string(&config).expect("serialize");
        let bar_block = text
            .split("## bar\n")
            .nth(1)
            .and_then(|rest| rest.split("-----").next())
            .expect("bar section");
        assert!(bar_block.contains("# enabled = true\n"));
        assert!(bar_block.contains("# padding_left = 8\n"));
        assert!(bar_block.contains("# network 0\n"));
        assert!(
            bar_block
                .lines()
                .filter(|line| !line.trim().is_empty())
                .all(|line| line.starts_with('#'))
        );
        let parsed = parse_str(&text).expect("commented defaults parse");
        assert!(parsed.bar.is_none());
    }

    #[test]
    fn empty_bar_module_list_roundtrips_through_native_syntax() {
        let config = Config {
            terminal: Terminal {
                command: "xterm".to_string(),
            },
            layout: Default::default(),
            keybindings: vec![],
            bar: Some(BarConfig {
                modules: vec![],
                ..BarConfig::default()
            }),
            appearance: None,
            monitors: None,
            power: None,
        };
        let text = to_native_string(&config).expect("serialize");
        let reparsed = parse_str(&text).expect("reparse");
        assert_eq!(reparsed.bar.expect("bar").modules.len(), 0);
    }

    #[test]
    fn serializing_more_than_max_bar_modules_is_rejected() {
        let module = BarModuleConfig {
            name: "clock".to_string(),
            enabled: true,
            config: HashMap::new(),
        };
        let config = Config {
            terminal: Terminal {
                command: "xterm".to_string(),
            },
            layout: Default::default(),
            keybindings: vec![],
            bar: Some(BarConfig {
                modules: vec![module; MAX_BAR_POSITION as usize + 1],
                ..BarConfig::default()
            }),
            appearance: None,
            monitors: None,
            power: None,
        };
        let err = to_native_string(&config).unwrap_err();
        assert!(err.to_string().contains("at most"));
        assert!(crate::validate::validate(&config).is_err());
    }

    #[test]
    fn rejects_invalid_and_out_of_range_bar_positions() {
        let invalid = parse_str("## bar\nclock abc\n-----\n").unwrap_err();
        assert!(invalid.to_string().contains("invalid bar position"));

        let too_large = parse_str("## bar\nclock 21\n-----\n").unwrap_err();
        assert!(too_large.to_string().contains("must be between 1 and 20"));
    }

    #[test]
    fn bar_modules_with_auto_position_sort_last() {
        let text = "## bar\nclock 0\nworkspaces 1\nnetwork\n-----\n";
        let config = parse_str(text).expect("valid bar");
        let bar = config.bar.expect("bar");
        let names: Vec<&str> = bar
            .modules
            .iter()
            .map(|module| module.name.as_str())
            .collect();
        assert_eq!(names, ["workspaces", "clock", "network"]);
    }

    #[test]
    fn arrow_in_setting_value_is_not_parsed_as_keybinding() {
        let text = "## terminal\ncommand = sh -c 'echo a=>b'\n-----\n";
        let config = parse_str(text).expect("valid terminal command");
        assert_eq!(config.terminal.command, "sh -c 'echo a=>b'");
    }

    #[test]
    fn parses_and_serializes_bar_module_options_and_disabled_state() {
        let text = "## bar\nclock 1 { format = \"%H:%M\", show_seconds = true }\nworkspaces { enabled = false }\n-----\n";
        let config = parse_str(text).expect("valid bar modules");
        let bar = config.bar.clone().expect("bar");
        assert_eq!(bar.modules.len(), 2);
        assert_eq!(bar.modules[0].name, "clock");
        assert!(bar.modules[0].enabled);
        assert_eq!(
            bar.modules[0].config.get("format"),
            Some(&toml::Value::String("%H:%M".to_string()))
        );
        assert_eq!(
            bar.modules[0].config.get("show_seconds"),
            Some(&toml::Value::Boolean(true))
        );
        assert_eq!(bar.modules[1].name, "workspaces");
        assert!(!bar.modules[1].enabled);

        let serialized = to_native_string(&config).expect("serialize");
        assert!(serialized.contains("clock 1 {"));
        assert!(serialized.contains("format = \"%H:%M\""));
        assert!(serialized.contains("workspaces 2 { enabled = false }"));

        let reparsed = parse_str(&serialized).expect("reparse");
        assert_eq!(reparsed.bar.expect("bar"), bar);
    }

    #[test]
    fn rejects_findings() {
        let bad_options = parse_str("## bar\nclock { format = }\n-----\n").unwrap_err();
        assert!(
            bad_options
                .to_string()
                .contains("invalid bar module options")
        );
        let bad_enabled = parse_str("## bar\nclock { enabled = maybe }\n-----\n").unwrap_err();
        assert!(
            bad_enabled
                .to_string()
                .contains("invalid bar module options")
        );
        let non_bool_enabled =
            parse_str("## bar\nclock { enabled = \"no\" }\n-----\n").unwrap_err();
        assert!(
            non_bool_enabled
                .to_string()
                .contains("enabled must be a boolean")
        );
    }

    #[test]
    fn keybinding_outside_keybinds_is_rejected() {
        let err = parse_str("## appearance\nsuper + q => kill\n-----").unwrap_err();
        assert!(err.to_string().contains("outside of 'keybinds' section"));
    }

    #[test]
    fn workspace_number_out_of_range_is_rejected() {
        let text = "## keybinds\nsuper + 1 => workspace 100\n-----\n";
        let err = parse_str(text).unwrap_err();
        assert!(err.to_string().contains("workspace number must be between"));
    }
}
