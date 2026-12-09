//! Parsing of `keys` strings like `Mod4+Return` into modifiers + key.

use std::fmt;

use crate::model::Modifier;

/// A parsed key combination: a set of modifiers plus a key name.
///
/// The canonical form is used for duplicate detection: modifiers are sorted,
/// aliases are normalized (`Alt` → `Mod1`, `Super` → `Mod4`, `Ctrl` →
/// `Control`), and the key name is trimmed.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct KeyCombination {
    /// Modifiers, sorted and deduplicated. Empty only if no modifier was given
    /// (validation rejects that — a WM needs at least one modifier).
    pub modifiers: Vec<Modifier>,
    /// The key name as written (e.g. `Return`, `q`, `space`).
    pub key: String,
}

impl KeyCombination {
    /// Parse a `keys` string.
    ///
    /// Rules:
    /// - parts are separated by `+`
    /// - every part except the last must be a known modifier
    /// - at least one modifier is required
    /// - the last part is the key name (non-empty, no `+`)
    /// - modifiers are case-insensitive; the key name is kept as written
    ///   (case matters for keys like `q` vs `Q`)
    pub fn parse(raw: &str) -> Result<Self, String> {
        let raw = raw.trim();
        if raw.is_empty() {
            return Err("empty key string".to_string());
        }

        let parts: Vec<&str> = raw.split('+').map(str::trim).collect();
        if parts.iter().any(|p| p.is_empty()) {
            return Err(format!("empty part in key string '{raw}'"));
        }
        if parts.len() < 2 {
            return Err(format!(
                "key string '{raw}' has no modifier; at least one modifier is required"
            ));
        }

        let (mod_parts, key_part) = parts.split_at(parts.len() - 1);
        let key = key_part[0];
        if key.is_empty() {
            return Err("missing key name".to_string());
        }

        let mut modifiers = Vec::with_capacity(mod_parts.len());
        for part in mod_parts {
            modifiers.push(parse_modifier(part)?);
        }
        modifiers.sort();
        modifiers.dedup();

        Ok(KeyCombination {
            modifiers,
            key: key.to_string(),
        })
    }

    /// True if this combination presses any modifier.
    pub fn has_modifier(&self) -> bool {
        !self.modifiers.is_empty()
    }
}

impl fmt::Display for KeyCombination {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut parts: Vec<&str> = Vec::with_capacity(self.modifiers.len() + 1);
        for m in &self.modifiers {
            parts.push(match m {
                Modifier::Mod1 => "Mod1",
                Modifier::Mod2 => "Mod2",
                Modifier::Mod3 => "Mod3",
                Modifier::Mod4 => "Mod4",
                Modifier::Control => "Ctrl",
                Modifier::Shift => "Shift",
            });
        }
        parts.push(self.key.as_str());
        write!(f, "{}", parts.join("+"))
    }
}

fn parse_modifier(raw: &str) -> Result<Modifier, String> {
    // Case-insensitive matching; aliases map to their X11 canonical modifier.
    match raw.to_lowercase().as_str() {
        "mod1" => Ok(Modifier::Mod1),
        "mod2" => Ok(Modifier::Mod2),
        "mod3" => Ok(Modifier::Mod3),
        "mod4" => Ok(Modifier::Mod4),
        "ctrl" | "control" => Ok(Modifier::Control),
        "shift" => Ok(Modifier::Shift),
        "alt" => Ok(Modifier::Mod1), // X11: Alt is Mod1
        "super" | "win" | "windows" => Ok(Modifier::Mod4), // X11: Super is Mod4
        other => Err(format!("unknown modifier '{other}'")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_simple_combination() {
        let kc = KeyCombination::parse("Mod4+Return").expect("valid");
        assert_eq!(kc.modifiers, vec![Modifier::Mod4]);
        assert_eq!(kc.key, "Return");
        assert!(kc.has_modifier());
    }

    #[test]
    fn parses_multiple_modifiers_sorted() {
        let kc = KeyCombination::parse("Shift+Mod4+q").expect("valid");
        // Shift > Mod4 in the derived Ord? Order is declaration order:
        // Mod1, Mod2, Mod3, Mod4, Control, Shift
        assert_eq!(
            kc.modifiers,
            vec![Modifier::Mod4, Modifier::Shift],
            "modifiers must be sorted canonically"
        );
    }

    #[test]
    fn aliases_are_normalized() {
        let a = KeyCombination::parse("Alt+x").expect("valid");
        let b = KeyCombination::parse("Mod1+x").expect("valid");
        assert_eq!(a, b);

        let a = KeyCombination::parse("Super+x").expect("valid");
        let b = KeyCombination::parse("Mod4+x").expect("valid");
        assert_eq!(a, b);

        let a = KeyCombination::parse("Ctrl+x").expect("valid");
        let b = KeyCombination::parse("Control+x").expect("valid");
        assert_eq!(a, b);
    }

    #[test]
    fn duplicate_modifiers_collapse() {
        let kc = KeyCombination::parse("Mod4+Mod4+q").expect("valid");
        assert_eq!(kc.modifiers, vec![Modifier::Mod4]);
    }

    #[test]
    fn case_insensitive_modifiers() {
        let a = KeyCombination::parse("MOD4+q").expect("valid");
        let b = KeyCombination::parse("mod4+q").expect("valid");
        assert_eq!(a, b);
    }

    #[test]
    fn key_case_is_preserved() {
        let kc = KeyCombination::parse("Mod4+Q").expect("valid");
        assert_eq!(kc.key, "Q");
    }

    #[test]
    fn rejects_no_modifier() {
        let err = KeyCombination::parse("q").unwrap_err();
        assert!(err.contains("modifier"));
    }

    #[test]
    fn rejects_unknown_modifier() {
        let err = KeyCombination::parse("Mod9+q").unwrap_err();
        assert!(err.contains("unknown modifier 'mod9'"));
    }

    #[test]
    fn rejects_empty_parts() {
        assert!(KeyCombination::parse("Mod4++q").is_err());
        assert!(KeyCombination::parse("+Mod4+q").is_err());
        assert!(KeyCombination::parse("Mod4+").is_err());
    }

    #[test]
    fn rejects_empty_string() {
        assert!(KeyCombination::parse("").is_err());
        assert!(KeyCombination::parse("   ").is_err());
    }

    #[test]
    fn display_roundtrips_through_parse() {
        for raw in ["Mod4+Return", "Shift+Mod4+q", "Ctrl+Mod1+F1"] {
            let kc = KeyCombination::parse(raw).expect("valid");
            let displayed = kc.to_string();
            let reparsed = KeyCombination::parse(&displayed).expect("reparse");
            assert_eq!(kc, reparsed, "display '{displayed}' must reparse equal");
        }
    }

    #[test]
    fn trims_whitespace() {
        let kc = KeyCombination::parse("  Mod4 + Return  ").expect("valid");
        assert_eq!(kc.modifiers, vec![Modifier::Mod4]);
        assert_eq!(kc.key, "Return");
    }
}
