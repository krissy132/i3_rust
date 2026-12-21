//! Integration and property tests for the config crate.

use i3neu_config::{
    Action, Config, Direction, Keybinding, LayoutConfig, MovementAxes, SplitMode, Terminal,
    load_str, model::BarConfig, save_atomic, validate,
};
use proptest::prelude::*;

fn sample_config() -> Config {
    Config {
        terminal: Terminal {
            command: "alacritty".to_string(),
        },
        layout: LayoutConfig {
            split: SplitMode::Stacked,
            movement_axes: MovementAxes::Swapped,
        },
        keybindings: vec![
            Keybinding::new(
                "Mod4+Return",
                Action::Spawn {
                    command: "alacritty".to_string(),
                },
            ),
            Keybinding::new("Mod4+Shift+q", Action::ToggleFloat),
            Keybinding::new("Mod4+1", Action::Workspace { number: 1 }),
            Keybinding::new(
                "Mod4+Down",
                Action::Focus {
                    direction: Direction::Down,
                },
            ),
        ],
        // Native syntax stores bar modules as bare words (`name position`);
        // module-specific `config` maps are not part of the native syntax.
        // Use an empty module list so the save→load roundtrip is lossless.
        bar: Some(BarConfig {
            modules: vec![],
            ..BarConfig::default()
        }),
        appearance: None,
        monitors: None,
        power: None,
    }
}

proptest! {
    /// Any random config built from the model's own types must survive a
    /// serialize → parse round-trip unchanged.
    #[test]
    fn toml_roundtrip_preserves_config(config in any_config()) {
        let text = config.to_toml_string().unwrap();
        let parsed = Config::from_toml_str(&text).unwrap();
        prop_assert_eq!(config, parsed);
    }

    /// The built-in default config must always validate.
    #[test]
    fn builtin_default_is_valid(_ in 0..1u8) {
        let config = i3neu_config::default_config();
        validate(&config).unwrap();
    }

    /// Random key strings either parse into a valid combination or fail with
    /// a helpful message; display(parse(x)) must reparse equal.
    #[test]
    fn key_string_parse_display_roundtrip(keys in "[A-Za-z0-9+]{0,24}") {
        if let Ok(kc) = i3neu_config::KeyCombination::parse(&keys) {
            let displayed = kc.to_string();
            let reparsed = i3neu_config::KeyCombination::parse(&displayed)
                .expect("displayed combination must reparse");
            prop_assert_eq!(kc, reparsed);
        }
    }
}

fn any_config() -> impl Strategy<Value = Config> {
    (
        "[a-z]{1,8}", // terminal command
        prop_oneof![Just(SplitMode::SideBySide), Just(SplitMode::Stacked)],
        prop_oneof![Just(MovementAxes::Normal), Just(MovementAxes::Swapped)],
        prop::collection::vec(any_keybinding(), 0..5),
    )
        .prop_map(|(cmd, split, movement_axes, bindings)| {
            let mut config = Config {
                terminal: Terminal { command: cmd },
                layout: LayoutConfig {
                    split,
                    movement_axes,
                },
                keybindings: bindings,
                bar: Some(BarConfig::default()),
                appearance: None,
                monitors: None,
                power: None,
            };
            // Deduplicate keys to keep the config valid for validation tests.
            let mut seen = std::collections::HashSet::new();
            config.keybindings.retain(|b| seen.insert(b.keys.clone()));
            config
        })
}

fn any_keybinding() -> impl Strategy<Value = Keybinding> {
    prop_oneof![
        ("Mod4", "[a-z]{1,3}").prop_map(|(m, k)| {
            Keybinding::new(
                format!("{m}+{k}"),
                Action::Spawn {
                    command: "term".to_string(),
                },
            )
        }),
        ("Mod4", "[a-z]{1,3}").prop_map(|(m, k)| {
            Keybinding::new(
                format!("{m}+{k}"),
                Action::Exec {
                    command: "echo hi".to_string(),
                },
            )
        }),
        prop::sample::select(vec![
            Direction::Left,
            Direction::Right,
            Direction::Up,
            Direction::Down
        ])
        .prop_map(|d| { Keybinding::new(format!("Mod4+{d:?}"), Action::Focus { direction: d }) }),
        (1u32..=99).prop_map(|n| {
            Keybinding::new(format!("Mod4+{n}"), Action::Workspace { number: n })
        }),
        Just(Keybinding::new("Mod4+x", Action::Kill)),
    ]
}

#[test]
fn full_example_parses_and_validates() {
    let text = r#"
[terminal]
command = "alacritty"

[layout]
split = "stacked"
movement_axes = "swapped"

[[keybinding]]
keys = "Mod4+Return"
action = { type = "spawn", command = "alacritty" }

[[keybinding]]
keys = "Mod4+q"
action = { type = "kill" }

[[keybinding]]
keys = "Mod4+space"
action = { type = "toggle_float" }

[[keybinding]]
keys = "Mod4+5"
action = { type = "workspace", number = 5 }

[[keybinding]]
keys = "Mod4+Left"
action = { type = "focus", direction = "left" }

[[keybinding]]
keys = "Mod4+Shift+Right"
action = { type = "move", direction = "right" }

[[keybinding]]
keys = "Mod4+Ctrl+Up"
action = { type = "resize", direction = "up" }

[[keybinding]]
keys = "Mod4+r"
action = { type = "reload" }
"#;
    let config = load_str(text).expect("example config must be valid");
    assert_eq!(config.keybindings.len(), 8);
    assert_eq!(config.layout.split, SplitMode::Stacked);
    assert_eq!(config.layout.movement_axes, MovementAxes::Swapped);
    assert!(validate(&config).is_ok());
}

#[test]
fn atomic_save_then_load_equal() {
    let dir = std::env::temp_dir().join(format!("i3neu-integ-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    let backup = i3neu_config::backup_path(&path);

    let config = sample_config();
    save_atomic(&config, &path, None).unwrap();

    let reloaded = i3neu_config::load(&path).unwrap();
    assert_eq!(reloaded, config);

    // Second save creates the backup of the first version.
    let mut updated = config.clone();
    updated.terminal.command = "kitty".to_string();
    save_atomic(&updated, &path, Some(&backup)).unwrap();

    let reloaded = i3neu_config::load(&path).unwrap();
    assert_eq!(reloaded.terminal.command, "kitty");
    let backed_up = i3neu_config::load(&backup).unwrap();
    assert_eq!(backed_up, config);

    std::fs::remove_dir_all(&dir).ok();
}
