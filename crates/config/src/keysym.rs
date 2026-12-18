//! Resolution of the key names written in a config (`Mod4+Return`, `Mod4+q`)
//! into raw X11 keysyms.
//!
//! The name → keysym step is **display-independent**: a keysym is a plain
//! protocol constant, not a connection to a display. That is why the table
//! lives here instead of in the `wm` crate — parsing, validation and
//! `config --check` all need to know whether a name is spellable, without
//! talking to an X server. The *keycode* that a keysym maps to is a purely
//! runtime property of the keyboard layout, so that step stays in `wm`'s X11
//! backend.
//!
//! This table is the **single** key-name → keysym table of the workspace:
//! `i3neu_wm::keysym::keysym_from_name` resolves through it (and additionally
//! refuses modifier keys, which are meaningless as the key of a combination).
//! Keeping one table instead of two is deliberate: two tables drift apart, and
//! then `config --check` accepts key names that the running WM silently never
//! grabs. When a name is added here, it therefore works everywhere at once.
//!
//! Resolution rules:
//! 1. A single character is its own keysym: `q` → 0x71, `Q` → 0x51, a lone
//!    space → 0x20 (`XK_space`). Supported range: Latin-1 (0x20-0x7e and
//!    0xa0-0xff, exactly the keysym range of `keysymdef.h`), which is what
//!    keeps `q` and `Q` apart and lets `ä`/`ö`/`ü` bind on a layout that
//!    produces them (see the note on case in [`crate::keys::KeyCombination`]).
//! 2. Multi-character names are looked up in the frozen X11 keysym table
//!    below, first exactly as written, then case-insensitively as a
//!    convenience (`return`, `RETURN` and `Return` all mean `XK_Return`).
//! 3. Anything else is not a key name we can express — the caller decides what
//!    to do with that (the WM skips the binding with a warning; validation
//!    deliberately stays permissive so one bad name cannot invalidate a whole
//!    config).
//!
//! An unknown name never returns a "fallback" keysym (e.g. NoSymbol): silently
//! grabbing `NoSymbol` would make a binding that can never fire look like a
//! working one.

use std::fmt;

use crate::model::Config;

/// The canonical X11 keysym names supported in `keys` strings.
///
/// The values are the frozen core-protocol keysyms (`keysymdef.h`); they have
/// not changed in decades and are identical across every X server. `space` is
/// spelled out rather than left to the single-character rule so `Mod4+space`
/// works exactly like `Mod4+ `… without surprises about printable whitespace.
static NAMES: &[(&str, u32)] = &[
    // --- Core ---
    ("Alt_L", 0xffe9),
    ("Alt_R", 0xffea),
    ("BackSpace", 0xff08),
    ("Break", 0xff6b),
    ("Cancel", 0xff69),
    ("Caps_Lock", 0xffe5),
    ("Clear", 0xff0b),
    ("Control_L", 0xffe3),
    ("Control_R", 0xffe4),
    ("Delete", 0xffff),
    ("Down", 0xff54),
    ("End", 0xff57),
    ("Escape", 0xff1b),
    ("Find", 0xff68),
    ("Home", 0xff50),
    ("Hyper_L", 0xffed),
    ("Hyper_R", 0xffee),
    ("Insert", 0xff63),
    ("ISO_Lock", 0xfe01),
    ("ISO_Level3_Shift", 0xfe03),
    ("ISO_Level5_Shift", 0xfe11),
    ("Left", 0xff51),
    ("Linefeed", 0xff0a),
    ("Menu", 0xff67),
    ("Meta_L", 0xffe7),
    ("Meta_R", 0xffe8),
    ("Mode_switch", 0xff7e),
    ("Multi_key", 0xff20),
    ("Next", 0xff56),
    ("Num_Lock", 0xff7f),
    ("Page_Down", 0xff56),
    ("Page_Up", 0xff55),
    ("Pause", 0xff13),
    ("Print", 0xff61),
    ("Prior", 0xff55),
    ("Redo", 0xff66),
    ("Return", 0xff0d),
    ("Right", 0xff53),
    ("Scroll_Lock", 0xff14),
    ("Shift_L", 0xffe1),
    ("Shift_Lock", 0xffe6),
    ("Shift_R", 0xffe2),
    ("space", 0x20),
    ("Super_L", 0xffeb),
    ("Super_R", 0xffec),
    ("Sys_Req", 0xff15),
    ("Tab", 0xff09),
    ("Undo", 0xff65),
    ("Up", 0xff52),
    // --- Keypad ---
    ("KP_0", 0xffb0),
    ("KP_1", 0xffb1),
    ("KP_2", 0xffb2),
    ("KP_3", 0xffb3),
    ("KP_4", 0xffb4),
    ("KP_5", 0xffb5),
    ("KP_6", 0xffb6),
    ("KP_7", 0xffb7),
    ("KP_8", 0xffb8),
    ("KP_9", 0xffb9),
    ("KP_Add", 0xffab),
    ("KP_Begin", 0xff9d),
    ("KP_Decimal", 0xffae),
    ("KP_Delete", 0xff9f),
    ("KP_Divide", 0xffaf),
    ("KP_Down", 0xff99),
    ("KP_End", 0xff9c),
    ("KP_Enter", 0xff8d),
    ("KP_Equal", 0xffbd),
    ("KP_F1", 0xff91),
    ("KP_F2", 0xff92),
    ("KP_F3", 0xff93),
    ("KP_F4", 0xff94),
    ("KP_Home", 0xff95),
    ("KP_Insert", 0xff9e),
    ("KP_Left", 0xff96),
    ("KP_Multiply", 0xffaa),
    ("KP_Next", 0xff9b),
    ("KP_Page_Down", 0xff9b),
    ("KP_Page_Up", 0xff9a),
    ("KP_Prior", 0xff9a),
    ("KP_Right", 0xff98),
    ("KP_Separator", 0xffac),
    ("KP_Space", 0xff80),
    ("KP_Subtract", 0xffad),
    ("KP_Tab", 0xff89),
    ("KP_Up", 0xff97),
    // --- Punctuation (Latin-1 keysyms with their classic names) ---
    ("ampersand", 0x26),
    ("apostrophe", 0x27),
    ("asciicircum", 0x5e),
    ("asciitilde", 0x7e),
    ("asterisk", 0x2a),
    ("at", 0x40),
    ("backslash", 0x5c),
    ("bar", 0x7c),
    ("braceleft", 0x7b),
    ("braceright", 0x7d),
    ("bracketleft", 0x5b),
    ("bracketright", 0x5d),
    ("colon", 0x3a),
    ("comma", 0x2c),
    ("dollar", 0x24),
    ("equal", 0x3d),
    ("exclam", 0x21),
    ("grave", 0x60),
    ("greater", 0x3e),
    ("less", 0x3c),
    ("minus", 0x2d),
    ("nobreakspace", 0xa0),
    ("numbersign", 0x23),
    ("parenleft", 0x28),
    ("parenright", 0x29),
    ("percent", 0x25),
    ("period", 0x2e),
    ("plus", 0x2b),
    ("question", 0x3f),
    ("quotedbl", 0x22),
    ("quoteleft", 0x60),
    ("quoteright", 0x27),
    ("semicolon", 0x3b),
    ("slash", 0x2f),
    ("underscore", 0x5f),
    // --- XF86 multimedia keys ---
    ("XF86AudioLowerVolume", 0x1008ff11),
    ("XF86AudioMicMute", 0x1008ffb2),
    ("XF86AudioMute", 0x1008ff12),
    ("XF86AudioNext", 0x1008ff17),
    ("XF86AudioPause", 0x1008ff31),
    ("XF86AudioPlay", 0x1008ff14),
    ("XF86AudioPrev", 0x1008ff16),
    ("XF86AudioRaiseVolume", 0x1008ff13),
    ("XF86AudioRecord", 0x1008ff1c),
    ("XF86AudioStop", 0x1008ff15),
    ("XF86Back", 0x1008ff26),
    ("XF86Bluetooth", 0x1008ff94),
    ("XF86Calculator", 0x1008ff1d),
    ("XF86Close", 0x1008ff56),
    ("XF86Display", 0x1008ff59),
    ("XF86Favorites", 0x1008ff30),
    ("XF86Forward", 0x1008ff27),
    ("XF86HomePage", 0x1008ff18),
    ("XF86iTouch", 0x1008ff60),
    ("XF86Mail", 0x1008ff19),
    ("XF86MonBrightnessDown", 0x1008ff03),
    ("XF86MonBrightnessUp", 0x1008ff02),
    ("XF86New", 0x1008ff68),
    ("XF86Open", 0x1008ff6b),
    ("XF86PowerDown", 0x1008ff21),
    ("XF86PowerOff", 0x1008ff2a),
    ("XF86Refresh", 0x1008ff29),
    ("XF86Reload", 0x1008ff73),
    ("XF86RFKill", 0x1008ffb5),
    ("XF86Save", 0x1008ff77),
    ("XF86ScreenSaver", 0x1008ff2d),
    ("XF86Search", 0x1008ff1b),
    ("XF86Sleep", 0x1008ff2f),
    ("XF86Stop", 0x1008ff28),
    ("XF86TouchpadToggle", 0x1008ffa9),
    ("XF86WakeUp", 0x1008ff2b),
    ("XF86WebCam", 0x1008ff8f),
    ("XF86WLAN", 0x1008ff95),
    // --- Function keys ---
    ("F1", 0xffbe),
    ("F2", 0xffbf),
    ("F3", 0xffc0),
    ("F4", 0xffc1),
    ("F5", 0xffc2),
    ("F6", 0xffc3),
    ("F7", 0xffc4),
    ("F8", 0xffc5),
    ("F9", 0xffc6),
    ("F10", 0xffc7),
    ("F11", 0xffc8),
    ("F12", 0xffc9),
    ("F13", 0xffca),
    ("F14", 0xffcb),
    ("F15", 0xffcc),
    ("F16", 0xffcd),
    ("F17", 0xffce),
    ("F18", 0xffcf),
    ("F19", 0xffd0),
    ("F20", 0xffd1),
    ("F21", 0xffd2),
    ("F22", 0xffd3),
    ("F23", 0xffd4),
    ("F24", 0xffd5),
    ("F25", 0xffd6),
    ("F26", 0xffd7),
    ("F27", 0xffd8),
    ("F28", 0xffd9),
    ("F29", 0xffda),
    ("F30", 0xffdb),
    ("F31", 0xffdc),
    ("F32", 0xffdd),
    ("F33", 0xffde),
    ("F34", 0xffdf),
    ("F35", 0xffe0),
];

/// Convenient aliases: names a user is likely to write that are not the
/// canonical X11 spelling. Each alias must be case-insensitively unique and
/// must not collide with a canonical name — the test suite asserts both.
static ALIASES: &[(&str, u32)] = &[
    // <Return> is the PC keyboard name i3 users know.
    ("Enter", 0xff0d),
    ("Esc", 0xff1b),
    ("Super", 0xffeb),
    ("Win", 0xffeb),
    ("Alt", 0xffe9),
    ("Ctrl", 0xffe3),
    ("Control", 0xffe3),
    ("Shift", 0xffe1),
];

/// The keysym for a key name as written in a config, or `None` if this name
/// cannot be expressed as a keysym.
///
/// See the module documentation for the resolution order.
pub fn lookup(name: &str) -> Option<u32> {
    // Rule 1 runs on the *raw* name first: a single character is its own
    // keysym, and a lone space is exactly that (`XK_space`, 0x20). Trimming
    // the name first would silently swallow the one character whose meaning
    // *is* the whitespace.
    if let Some(keysym) = single_character_keysym(name) {
        return Some(keysym);
    }

    let name = name.trim();
    if name.is_empty() {
        return None;
    }

    // Rule 1 on the trimmed name, so a name padded with spaces (" ä ") behaves
    // exactly like the bare character.
    if let Some(keysym) = single_character_keysym(name) {
        return Some(keysym);
    }

    // Rule 2a: canonical name, exactly as written.
    if let Some((_, keysym)) = NAMES.iter().find(|(candidate, _)| *candidate == name) {
        return Some(*keysym);
    }
    // Rule 2b: alias, exactly as written (canonical names win over aliases).
    if let Some((_, keysym)) = ALIASES.iter().find(|(candidate, _)| *candidate == name) {
        return Some(*keysym);
    }

    // Rule 2c: case-insensitive match against canonical names and aliases —
    // X11 keysym names are capitalised inconsistently (`Return`, `space`,
    // `ISO_Level3_Shift`), so accepting any casing is friendlier than rejecting.
    for table in [NAMES, ALIASES] {
        if let Some((_, keysym)) = table
            .iter()
            .find(|(candidate, _)| candidate.eq_ignore_ascii_case(name))
        {
            return Some(*keysym);
        }
    }

    None
}

/// Whether a keysym denotes a modifier or lock key.
///
/// These keys change modifier state instead of producing an ordinary key
/// event, so they cannot be the key part of a useful binding. The numeric
/// ranges are the frozen `keysymdef.h` families used by X11's modifier-key
/// classification; keeping the check beside the name table lets every
/// consumer (the WM grab path, `config --check`, and the GUI) apply exactly
/// the same rule without a second name table.
pub fn is_modifier_keysym(keysym: u32) -> bool {
    matches!(
        keysym,
        0xfe01..=0xfe13 // ISO lock/level family
            | 0xff14 // Scroll_Lock
            | 0xff7e..=0xff7f // Mode_switch, Num_Lock
            | 0xffe1..=0xffee // Shift/Control/Caps/Alt/Super/Meta/Hyper
    )
}

/// Resolve a key name to a keysym that may be used as a binding's key.
///
/// This is [`lookup`] plus the modifier/lock-key rule. Modifier keys are
/// syntactically valid X11 keysyms but are not meaningful as the non-modifier
/// part of a key combination.
pub fn lookup_bindable(name: &str) -> Option<u32> {
    lookup(name).filter(|keysym| !is_modifier_keysym(*keysym))
}

/// The keysym of a *single-character* key name, or `None` for anything else.
///
/// The supported range is Latin-1: `keysymdef.h` defines the keysyms 0x20-0x7e
/// and 0xa0-0xff one-to-one for those characters, which is what makes `q` and
/// `Q` different keys (case matters, see [`crate::keys::KeyCombination`]) and
/// `ä` → `XK_adiaeresis` (0xe4) bindable. Anything outside (emoji, CJK, control
/// characters) has no keysym, so a config writing it must be told about that
/// instead of being silently ignored.
fn single_character_keysym(name: &str) -> Option<u32> {
    let mut chars = name.chars();
    let single = match (chars.next(), chars.next()) {
        (Some(single), None) => single,
        _ => return None, // zero or more than one character
    };
    let code = u32::from(single);
    if (0x20..=0x7e).contains(&code) || (0xa0..=0xff).contains(&code) {
        Some(code)
    } else {
        None
    }
}

/// A keybinding whose key name cannot be resolved to a keysym.
/// This is a *warning*, never a validation error: an unknown key name must not
/// invalidate the whole config (and thus must not push a running WM onto its
/// fallback config). The WM skips such a binding and keeps all others.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnresolvableKey {
    /// Index of the keybinding in the config.
    pub index: usize,
    /// The raw `keys` string of that keybinding.
    pub keys: String,
    /// The key name that could not be resolved.
    pub key: String,
}

impl fmt::Display for UnresolvableKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "keybinding #{} ('{}'): unknown key name '{}' — this binding \
             will be skipped at runtime",
            self.index, self.keys, self.key
        )
    }
}

/// Every keybinding of `config` whose key name has no keysym, in file order.
pub fn unresolvable_keys(config: &Config) -> Vec<UnresolvableKey> {
    config
        .keybindings
        .iter()
        .enumerate()
        .filter_map(|(index, binding)| {
            let keys = crate::keys::KeyCombination::parse(&binding.keys).ok()?;
            if lookup(&keys.key).is_some() {
                return None;
            }
            Some(UnresolvableKey {
                index,
                keys: binding.keys.clone(),
                key: keys.key,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Action, BarConfig, Keybinding, Terminal};

    fn config_with_keys(keys: &[&str]) -> Config {
        Config {
            terminal: Terminal::default(),
            layout: Default::default(),
            keybindings: keys
                .iter()
                .map(|keys| Keybinding {
                    keys: (*keys).to_string(),
                    action: Action::Kill,
                })
                .collect(),
            bar: Some(BarConfig::default()),
            appearance: None,
            monitors: None,
            power: None,
        }
    }

    #[test]
    fn single_characters_are_their_own_keysym() {
        assert_eq!(lookup("q"), Some(0x71)); // XK_q
        assert_eq!(lookup("Q"), Some(0x51)); // XK_Q — case matters
        assert_eq!(lookup("1"), Some(0x31));
        // A lone space is XK_space, so it is a legal keysym too.
        assert_eq!(lookup(" "), Some(0x20));
    }

    #[test]
    fn latin1_supplement_characters_are_their_own_keysym() {
        // keysymdef.h maps the whole Latin-1 block 1:1, so German umlauts are
        // real keysyms (and a layout that produces them can be bound).
        assert_eq!(lookup("ä"), Some(0xe4)); // XK_adiaeresis
        assert_eq!(lookup("ö"), Some(0xf6)); // XK_odiaeresis
        assert_eq!(lookup("ü"), Some(0xfc)); // XK_udiaeresis
        assert_eq!(lookup("ß"), Some(0xdf)); // XK_ssharp
        assert_eq!(lookup("\u{00a0}"), Some(0xa0)); // XK_nobreakspace
    }

    #[test]
    fn characters_outside_latin1_have_no_keysym() {
        // Not an X keysym: X only has Latin-1 (and special) keysyms.
        // ("ä" is Latin-1 and DOES resolve — see the test above.)
        assert_eq!(lookup("€"), None);
        assert_eq!(lookup("🎉"), None);
        assert_eq!(lookup("日"), None);
    }

    #[test]
    fn whitespace_around_a_name_is_ignored() {
        // Padding is noise; the padded single character behaves like the bare
        // one — while a *lone* space stays XK_space (rule 1 runs first).
        assert_eq!(lookup(" q "), lookup("q"));
        assert_eq!(lookup(" ä "), lookup("ä"));
        assert_eq!(lookup("  Return  "), lookup("Return"));
        assert_eq!(lookup("   "), None, "only whitespace is not a name");
    }

    #[test]
    fn uppercase_and_lowercase_keys_stay_distinct() {
        assert_ne!(lookup("q"), lookup("Q"), "q and Q are different keysyms");
    }

    #[test]
    fn canonical_names_resolve() {
        assert_eq!(lookup("Return"), Some(0xff0d));
        assert_eq!(lookup("space"), Some(0x20));
        assert_eq!(lookup("Left"), Some(0xff51));
        assert_eq!(lookup("Escape"), Some(0xff1b));
        assert_eq!(lookup("KP_Enter"), Some(0xff8d));
        assert_eq!(lookup("F12"), Some(0xffc9));
        assert_eq!(lookup("XF86AudioMute"), Some(0x1008ff12));
        assert_eq!(lookup("minus"), Some(0x2d));
    }

    #[test]
    fn aliases_resolve_to_their_canonical_keysym() {
        assert_eq!(lookup("Enter"), Some(0xff0d));
        assert_eq!(lookup("Esc"), Some(0xff1b));
        assert_eq!(lookup("Super"), lookup("Super_L"), "Super == Super_L");
        assert_eq!(lookup("Alt"), lookup("Alt_L"), "Alt == Alt_L");
    }

    #[test]
    fn names_are_case_insensitive() {
        assert_eq!(lookup("return"), lookup("Return"));
        assert_eq!(lookup("RETURN"), lookup("Return"));
        assert_eq!(lookup("XF86AUDIOMUTE"), lookup("XF86AudioMute"));
    }

    #[test]
    fn bindable_lookup_rejects_modifier_and_lock_keys() {
        assert_eq!(lookup_bindable("Return"), Some(0xff0d));
        assert_eq!(lookup_bindable("q"), Some(0x71));

        for name in [
            "Shift_L",
            "Control_L",
            "Alt_L",
            "Super_L",
            "Meta_L",
            "Hyper_L",
            "Caps_Lock",
            "Shift_Lock",
            "Num_Lock",
            "Scroll_Lock",
            "ISO_Lock",
            "Mode_switch",
        ] {
            assert_eq!(
                lookup_bindable(name),
                None,
                "'{name}' is not a bindable key"
            );
        }
    }

    #[test]
    fn unknown_names_have_no_keysym() {
        assert_eq!(lookup("Frobnicate"), None);
        assert_eq!(lookup("Mod4"), None, "a modifier is not a key name");
        assert_eq!(lookup(""), None);
        assert_eq!(lookup("   "), None);
    }

    #[test]
    fn the_two_newly_added_lock_names_resolve_like_the_wm_does() {
        // The lock keysym family was incomplete here and drifted from the wm's
        // table; these two names must resolve exactly as X11 spells them.
        assert_eq!(lookup("Shift_Lock"), Some(0xffe6));
        assert_eq!(lookup("ISO_Lock"), Some(0xfe01));
    }

    #[test]
    fn table_names_are_unambiguous_case_insensitively() {
        // Two different names that differ only in case must not map to
        // different keysyms — that would make resolution depend on casing in a
        // way that surprises the user.
        for (name, keysym) in NAMES.iter().chain(ALIASES) {
            for (other, other_keysym) in NAMES.iter().chain(ALIASES) {
                if name != other && name.eq_ignore_ascii_case(other) {
                    assert_eq!(
                        keysym, other_keysym,
                        "'{name}' and '{other}' differ only in case but map to \
                         different keysyms"
                    );
                }
            }
        }
    }

    #[test]
    fn no_name_collides_between_canonical_and_alias() {
        // A canonical name must never be shadowed by an alias with the same
        // spelling: the lookup always prefers the canonical entry.
        for (alias, _) in ALIASES {
            assert!(
                NAMES.iter().all(|(name, _)| name != alias),
                "alias '{alias}' collides with a canonical keysym name"
            );
        }
    }

    #[test]
    fn unresolvable_keys_reports_every_bad_binding() {
        let config = config_with_keys(&[
            "Mod4+Return",     // fine
            "Mod4+Frobnicate", // unknown key name
            "Mod4+q",          // fine (single character)
            "Ctrl+Whatever",   // unknown key name
        ]);
        let unresolvable = unresolvable_keys(&config);
        assert_eq!(unresolvable.len(), 2);
        assert_eq!(unresolvable[0].index, 1);
        assert_eq!(unresolvable[0].key, "Frobnicate");
        assert_eq!(unresolvable[1].index, 3);
        assert_eq!(unresolvable[1].key, "Whatever");
        assert!(unresolvable[0].to_string().contains("keybinding #1"));
    }

    #[test]
    fn a_config_of_known_keys_has_no_warnings() {
        let config = config_with_keys(&["Mod4+Return", "Mod4+space", "Mod4+Left", "Mod4+Q"]);
        assert!(unresolvable_keys(&config).is_empty());
    }

    #[test]
    fn a_malformed_keys_string_is_not_reported_twice() {
        // Validation owns malformed `keys` strings; this module only warns
        // about names it cannot resolve, and must not panic on either.
        let config = config_with_keys(&["Mod4+", "no-modifier"]);
        assert!(unresolvable_keys(&config).is_empty());
    }
}
