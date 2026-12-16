//! Key names, modifier masks, and the grab plan for the configured bindings.
//!
//! This module contains **no X11 calls**: it turns the config's key strings
//! into plain data (keysyms, keycodes, modifier masks) and matches incoming
//! key presses against them. Everything here is a pure function over values the
//! X11 backend reads from the server once ([`KeyboardFacts`]), so all of it is
//! unit-testable on every platform — including the developer box that has no X
//! server at all.
//!
//! What the X11 backend (`x11.rs`) reads from the server at runtime:
//!
//! - `GetKeyboardMapping` → which keycode produces which keysym. Key codes are
//!   *never* hard-coded: they depend on the keyboard layout and can change at
//!   any time (`MappingNotify`).
//! - `GetModifierMapping` → which modifier slot holds a lock key (Caps Lock,
//!   Num Lock). Num Lock is *not* assumed to be Mod2; it is whatever the server
//!   says it is.
//!
//! Design decision — key *names*: the name → keysym table lives in
//! `i3neu_config::keysym` and is resolved from here through
//! [`keysym_from_name`]. There is deliberately no second table in this crate:
//! two tables drift apart, and then `i3neu config --check` would accept names
//! the running WM never grabs (that exact bug happened once). The values
//! themselves are `u32`; the `xkeysym` crate (a generated mirror of X11's
//! `keysymdef.h`) supplies the *constants* used here and in the tests, plus the
//! modifier-key classification that a keysym→name table cannot express.

use i3neu_config::{KeyCombination, Modifier};
use xkeysym::key;

/// An X11 keysym: the symbolic name of a key, independent of its key code.
pub type Keysym = u32;

/// X11 modifier mask bits, straight from the core protocol.
///
/// The first three slots are fixed by the protocol (Shift, Lock, Control);
/// `Mod1`-`Mod5` are the layout-dependent ones (Alt, NumLock, …).
pub mod mask {
    pub const SHIFT: u16 = 1 << 0;
    pub const LOCK: u16 = 1 << 1;
    pub const CONTROL: u16 = 1 << 2;
    pub const MOD1: u16 = 1 << 3;
    pub const MOD2: u16 = 1 << 4;
    pub const MOD3: u16 = 1 << 5;
    pub const MOD4: u16 = 1 << 6;
    pub const MOD5: u16 = 1 << 7;
    /// `AnyModifier`: every modifier combination.
    pub const ANY: u16 = 1 << 15;
}

/// The X11 modifier mask for one config modifier.
pub fn modifier_mask(modifier: Modifier) -> u16 {
    match modifier {
        Modifier::Mod1 => mask::MOD1,
        Modifier::Mod2 => mask::MOD2,
        Modifier::Mod3 => mask::MOD3,
        Modifier::Mod4 => mask::MOD4,
        Modifier::Control => mask::CONTROL,
        Modifier::Shift => mask::SHIFT,
    }
}

/// The X11 modifier mask for a set of config modifiers (as one bit mask).
///
/// Lock bits are deliberately *not* part of the result: a config never binds a
/// lock modifier explicitly, so a binding is grabbed once and re-grabbed for
/// every lock combination (see [`grab_variants`]).
pub fn modifier_mask_set(modifiers: &[Modifier]) -> u16 {
    modifiers.iter().fold(0, |mask, m| mask | modifier_mask(*m))
}

/// The mask of the modifier slot with this index (0 = Shift, 1 = Lock,
/// 2 = Control, 3-7 = Mod1..Mod5). Anything else yields 0.
pub fn modifier_slot_mask(index: usize) -> u16 {
    if index < 8 { 1 << index } else { 0 }
}

/// Resolve a key name from the config to an X11 keysym; `None` when unknown.
///
/// Delegates the whole name → keysym step to the X11-free table of the config
/// crate (see [`i3neu_config::keysym::lookup`] for the resolution order:
/// named keys, then a single Latin-1 character, case preserved).
///
/// One rule is added *on top* of it, and it is this crate's: a **modifier key**
/// is not accepted as the key of a combination. `Super_L`, `Alt_L`, `Ctrl`,
/// `Caps_Lock`, `Num_Lock`, … all bound would grab combinations nobody can
/// meaningfully press, so they are reported as an unknown key name instead —
/// the same reporting a typo gets, which keeps the behavior in one place.
///
/// An unknown name is *not* an error for the caller: the backend logs a
/// warning, skips that one binding, and keeps every other binding working.
pub fn keysym_from_name(name: &str) -> Option<Keysym> {
    let keysym = i3neu_config::lookup_keysym(name)?;
    if xkeysym::Keysym::from(keysym).is_modifier_key() || is_lock_keysym(keysym) {
        return None;
    }
    Some(keysym)
}

/// Whether this keysym denotes a *lock* modifier key (Caps/Num/Scroll/Shift
/// Lock). Such keys toggle a modifier bit, so a grab has to cover both of its
/// states — see [`grab_variants`].
pub fn is_lock_keysym(keysym: Keysym) -> bool {
    matches!(
        keysym,
        key::Caps_Lock | key::Shift_Lock | key::Num_Lock | key::Scroll_Lock | key::ISO_Lock
    )
}

/// The keyboard facts the backend reads from the X server.
///
/// Plain data, so the resolver and its tests can build one by hand.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeyboardFacts {
    /// Keysyms per keycode, straight from the `GetKeyboardMapping` reply.
    pub keysyms_per_keycode: u8,
    /// The first keycode the keysym table starts at.
    pub first_keycode: u8,
    /// The flat keysym table: `keysyms_per_keycode` entries per keycode,
    /// starting at `first_keycode` (column 0 = unshifted, column 1 = shifted).
    pub keysyms: Vec<Keysym>,
    /// The modifier mapping: the keycodes of each of the 8 modifier slots
    /// (Shift, Lock, Control, Mod1..Mod5), from `GetModifierMapping`.
    pub modifier_slots: Vec<Vec<u8>>,
}

impl KeyboardFacts {
    /// The keysyms of one keycode, in column order (empty if unknown).
    pub fn keysyms_of(&self, keycode: u8) -> &[Keysym] {
        let per = usize::from(self.keysyms_per_keycode);
        if per == 0 || keycode < self.first_keycode {
            return &[];
        }
        let start = usize::from(keycode - self.first_keycode) * per;
        self.keysyms.get(start..start + per).unwrap_or(&[])
    }

    /// The keysym of one keycode in the given column, if any.
    pub fn keysym_of(&self, keycode: u8, column: usize) -> Option<Keysym> {
        self.keysyms_of(keycode).get(column).copied()
    }

    /// Every keycode that produces `keysym` in *any* column.
    ///
    /// All columns, because that is what the server produces when Shift is
    /// held: `Mod4+Q` looks up the shifted keysym 0x51, which lives in column
    /// 1 of the same physical key as `q` (0x71).
    pub fn keycodes_for_keysym(&self, keysym: Keysym) -> Vec<u8> {
        let per = usize::from(self.keysyms_per_keycode);
        if per == 0 {
            return Vec::new();
        }
        self.keysyms
            .chunks(per)
            .enumerate()
            .filter(|(_, chunk)| chunk.contains(&keysym))
            .map(|(index, _)| self.first_keycode.saturating_add(index as u8))
            .collect()
    }

    /// The modifier bits that belong to a *lock* key (Caps Lock, Num Lock).
    ///
    /// `ModMask::LOCK` is always included — it is the protocol's fixed Caps
    /// Lock slot — plus every modifier slot the `GetModifierMapping` reply
    /// lists under a lock keysym. Num Lock is found that way, so it does not
    /// matter whether it is Mod2 (the common case) or somewhere else.
    pub fn lock_bits(&self) -> u16 {
        lock_bits(&self.modifier_slots, |keycode| self.keysym_of(keycode, 0))
    }
}

/// Which modifier slots carry a lock key, as one mask.
///
/// Pure: the slots come from the server, the keysym from the mapping table.
pub fn lock_bits(slots: &[Vec<u8>], keysym_of: impl Fn(u8) -> Option<Keysym>) -> u16 {
    let mut bits = mask::LOCK;
    for (index, keycodes) in slots.iter().enumerate().take(8) {
        let slot_mask = modifier_slot_mask(index);
        if slot_mask == 0 {
            continue;
        }
        if keycodes
            .iter()
            .any(|keycode| keysym_of(*keycode).is_some_and(is_lock_keysym))
        {
            bits |= slot_mask;
        }
    }
    bits
}

/// Every modifier combination a grab needs for `mask`, including the lock
/// variants.
///
/// A grab with exactly `Mod4` does not fire while Num Lock is on, because the
/// server reports the key press with the extra lock bit and no grab matches.
/// Grabbing every combination of the lock bits fixes that; the matching side
/// then masks those bits back out ([`strip_locks`]).
pub fn grab_variants(mask: u16, lock_bits: u16) -> Vec<u16> {
    let mut variants = vec![mask];
    let mut remaining = lock_bits;
    while remaining != 0 {
        // Use the compatibility shim for `isolate_lowest_one` (stabilized in Rust 1.79)
        let bit = isolate_lowest_one_compat(remaining);
        remaining ^= bit;
        let extended: Vec<u16> = variants.iter().map(|variant| variant | bit).collect();
        variants.extend(extended);
    }
    variants
}

/// Compatibility shim for `u16::isolate_lowest_one()` which was stabilized in Rust 1.79.
/// This provides the same functionality for older Rust versions.
#[allow(dead_code)]
#[allow(clippy::manual_isolate_lowest_one)]
fn isolate_lowest_one_compat(x: u16) -> u16 {
    x & x.wrapping_neg()
}

/// Remove the lock bits from a key press state, so that `Mod4+q` also matches
/// when the event reports `Mod4+NumLock+q`.
pub fn strip_locks(state: u16, lock_bits: u16) -> u16 {
    state & !lock_bits
}

/// One keybinding resolved against the running keyboard: the key codes that
/// produce its key, and the modifier mask it needs.
///
/// An unresolvable key name yields an empty `keycodes` list — the binding is
/// skipped (and warned about) instead of breaking the rest of the config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedBinding {
    /// Index of the binding inside the config.
    pub index: usize,
    /// The modifier mask without lock bits (the lock variants are added by
    /// [`plan_grabs`]).
    pub modifiers: u16,
    /// Key codes that produce the binding's keysym, in any column.
    pub keycodes: Vec<u8>,
}

impl ResolvedBinding {
    /// Whether the key name could be resolved against this keyboard.
    pub fn is_resolved(&self) -> bool {
        !self.keycodes.is_empty()
    }
}

/// A single `GrabKey` request to issue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Grab {
    /// The key code to grab.
    pub keycode: u8,
    /// The full modifier mask, including one lock variant.
    pub modifiers: u16,
    /// Index of the binding this grab belongs to.
    pub binding: usize,
}

/// All grabs for a config, plus the table that matches a key press back to its
/// binding.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GrabPlan {
    /// Every `GrabKey` request the backend must issue, in a stable order.
    pub grabs: Vec<Grab>,
    /// `(keycode, modifiers without lock bits)` → binding index.
    matches: std::collections::HashMap<(u8, u16), usize>,
}

impl GrabPlan {
    /// The binding a key press belongs to, or `None` when no binding matches.
    ///
    /// `state` is the raw modifier state of the event; the lock bits are
    /// masked out before the lookup, so Num Lock/Caps Lock never hide a
    /// binding.
    pub fn matching(&self, keycode: u8, state: u16, lock_bits: u16) -> Option<usize> {
        self.matches
            .get(&(keycode, strip_locks(state, lock_bits)))
            .copied()
    }
}

/// Resolve every config binding against the running keyboard and plan the
/// grabs. Pure: everything it needs is passed in.
pub fn plan_grabs(bindings: &[ResolvedBinding], lock_bits: u16) -> GrabPlan {
    let mut grabs = Vec::new();
    let mut matches = std::collections::HashMap::new();

    for binding in bindings {
        if !binding.is_resolved() {
            continue; // unknown key name: the backend logs and skips it
        }
        for variant in grab_variants(binding.modifiers, lock_bits) {
            for keycode in &binding.keycodes {
                grabs.push(Grab {
                    keycode: *keycode,
                    modifiers: variant,
                    binding: binding.index,
                });
            }
        }
        // First binding wins if two of them resolve to the same key. Config
        // validation rejects exact duplicates, so this only guards the
        // `q`/`Q`-style corner cases a layout may make collide.
        matches
            .entry((binding.keycodes[0], binding.modifiers))
            .or_insert(binding.index);
    }

    GrabPlan { grabs, matches }
}

/// Resolve every keybinding of a config against the running keyboard.
///
/// Returns one [`ResolvedBinding`] per config entry, in config order, with the
/// key codes found on this keyboard. Bindings whose key name is unknown keep
/// their position but carry no key codes, so the caller can warn about them by
/// index.
pub fn resolve_bindings(
    config: &i3neu_config::Config,
    facts: &KeyboardFacts,
) -> Vec<ResolvedBinding> {
    config
        .keybindings
        .iter()
        .enumerate()
        .map(|(index, binding)| {
            let parsed = KeyCombination::parse(&binding.keys).ok();
            let keycodes = parsed
                .as_ref()
                .and_then(|combination| keysym_from_name(&combination.key))
                .map(|keysym| facts.keycodes_for_keysym(keysym))
                .unwrap_or_default();
            ResolvedBinding {
                index,
                modifiers: parsed
                    .as_ref()
                    .map(|combination| modifier_mask_set(&combination.modifiers))
                    .unwrap_or(0),
                keycodes,
            }
        })
        .collect()
}

/// The key name to log for a keysym (for diagnostics only).
///
/// `xkeysym` reports names with the `XK_` prefix (`XK_Return`); the config
/// language writes them without it, so the prefix is stripped for logs.
pub fn keysym_name(keysym: Keysym) -> String {
    xkeysym::Keysym::new(keysym)
        .name()
        .map(|name| name.strip_prefix("XK_").unwrap_or(name).to_owned())
        .unwrap_or_else(|| format!("{keysym:#x}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts() -> KeyboardFacts {
        // A small, hand-built keyboard: four keys, two keysyms each.
        KeyboardFacts {
            keysyms_per_keycode: 2,
            first_keycode: 8,
            keysyms: vec![
                key::q,
                key::Q, // 8
                key::a,
                key::A, // 9
                key::Num_Lock,
                0, // 10: column 1 unused
                key::Caps_Lock,
                0, // 11
            ],
            // Slot 0: Shift, 1: Lock (Caps_Lock), 2: Control, 4: Mod2 (Num_Lock).
            modifier_slots: vec![
                vec![50], // shift
                vec![11], // lock -> Caps_Lock
                vec![37], // control
                vec![],   // mod1
                vec![10], // mod2 -> Num_Lock
                vec![],   // mod3
                vec![],   // mod4
                vec![],   // mod5
            ],
        }
    }

    #[test]
    fn named_keys_resolve() {
        assert_eq!(keysym_from_name("Return"), Some(key::Return));
        assert_eq!(keysym_from_name("Enter"), Some(key::Return));
        assert_eq!(keysym_from_name("return"), Some(key::Return));
        assert_eq!(keysym_from_name("RETURN"), Some(key::Return));
        assert_eq!(keysym_from_name("Left"), Some(key::Left));
        assert_eq!(keysym_from_name("Page_Down"), Some(key::Page_Down));
        assert_eq!(keysym_from_name("  Tab  "), Some(key::Tab));
    }

    #[test]
    fn function_keys_resolve() {
        assert_eq!(keysym_from_name("F1"), Some(key::F1));
        assert_eq!(keysym_from_name("F12"), Some(key::F12));
        assert_eq!(keysym_from_name("F35"), Some(key::F35));
        assert_eq!(keysym_from_name("f4"), Some(key::F4));
        // Out of range and malformed: unknown, not a panic.
        assert_eq!(keysym_from_name("F36"), None);
        assert_eq!(keysym_from_name("F0"), None);
        assert_eq!(keysym_from_name("Fx"), None);
    }

    #[test]
    fn single_characters_resolve_with_case_preserved() {
        assert_eq!(keysym_from_name("q"), Some(key::q));
        assert_eq!(keysym_from_name("Q"), Some(key::Q));
        assert_ne!(keysym_from_name("q"), keysym_from_name("Q"));
        assert_eq!(keysym_from_name("1"), Some(key::_1));
        assert_eq!(keysym_from_name("/"), Some(key::slash));
        // A bare space resolves to XK_space (0x20) — the shared config table
        // treats a single character as its own keysym, and 0x20 is a real one.
        // In a real `keys` string a bare space is not spellable (`Mod4+ ` is
        // rejected by the parser), so `space` stays the documented spelling;
        // both now resolve to the same keysym.
        assert_eq!(keysym_from_name(" "), Some(key::space));
        assert_eq!(keysym_from_name("space"), Some(key::space));
    }

    #[test]
    fn modifier_keys_are_rejected_as_the_key_of_a_combination() {
        // The shared table knows these names; this crate refuses them as
        // binding keys, because a combination whose *key* is a modifier is
        // meaningless. The rejection is this crate's rule, so it is tested here
        // (and it is what `i3neu config --check` reports for them).
        for name in [
            "Super_L",
            "Super_R",
            "Alt_L",
            "Alt_R",
            "Control_L",
            "Control_R",
            "Shift_L",
            "Shift_R",
            "Hyper_L",
            "Hyper_R",
            "Meta_L",
            "Meta_R",
            "ISO_Level3_Shift",
            "Mode_switch",
            "Caps_Lock",
            "Num_Lock",
            "Scroll_Lock",
            "ISO_Lock",
            // The modifier *aliases* of the shared table resolve to modifier
            // keysyms, so they end up rejected here too.
            "Super",
            "Win",
            "Alt",
            "Ctrl",
            "Control",
            "Shift",
        ] {
            assert_eq!(
                keysym_from_name(name),
                None,
                "'{name}' is a modifier key and must not be bindable"
            );
        }
    }

    #[test]
    fn the_shared_table_widens_what_is_bindable() {
        // Names the previous wm-local table did not know. They resolve because
        // there is exactly one table now — the config crate's — and the running
        // WM grabs whatever that table spells and the keyboard produces.
        assert_eq!(keysym_from_name("F20"), Some(key::F20));
        assert_eq!(keysym_from_name("KP_0"), Some(key::KP_0));
        assert_eq!(keysym_from_name("KP_Enter"), Some(key::KP_Enter));
        assert_eq!(keysym_from_name("XF86AudioMute"), Some(key::XF86_AudioMute));
        // Punctuation by its classic X11 name resolves to the same keysym as
        // the bare character.
        assert_eq!(keysym_from_name("minus"), Some(key::minus));
        assert_eq!(keysym_from_name("-"), Some(key::minus));
        // Latin-1 supplement: bindable on a layout that produces the keysym.
        assert_eq!(keysym_from_name("ä"), Some(key::adiaeresis));
    }

    #[test]
    fn unknown_names_are_none_not_a_panic() {
        assert_eq!(keysym_from_name(""), None);
        assert_eq!(keysym_from_name("   "), None);
        assert_eq!(keysym_from_name("Bogus"), None);
        assert_eq!(keysym_from_name("Super_L"), None);
        assert_eq!(keysym_from_name("Mod4"), None);
        assert_eq!(keysym_from_name("qq"), None);
    }

    #[test]
    fn modifier_masks_match_the_protocol() {
        assert_eq!(modifier_mask(Modifier::Shift), mask::SHIFT);
        assert_eq!(modifier_mask(Modifier::Control), mask::CONTROL);
        assert_eq!(modifier_mask(Modifier::Mod1), mask::MOD1);
        assert_eq!(modifier_mask(Modifier::Mod4), mask::MOD4);
        assert_eq!(
            modifier_mask_set(&[Modifier::Mod4, Modifier::Shift]),
            mask::MOD4 | mask::SHIFT
        );
        assert_eq!(modifier_mask_set(&[]), 0);
    }

    #[test]
    fn modifier_slot_masks_are_the_protocol_slots() {
        assert_eq!(modifier_slot_mask(0), mask::SHIFT);
        assert_eq!(modifier_slot_mask(1), mask::LOCK);
        assert_eq!(modifier_slot_mask(2), mask::CONTROL);
        assert_eq!(modifier_slot_mask(4), mask::MOD2);
        assert_eq!(modifier_slot_mask(7), mask::MOD5);
        assert_eq!(modifier_slot_mask(8), 0);
    }

    #[test]
    fn lock_keysyms_are_detected() {
        assert!(is_lock_keysym(key::Caps_Lock));
        assert!(is_lock_keysym(key::Num_Lock));
        assert!(is_lock_keysym(key::Scroll_Lock));
        assert!(!is_lock_keysym(key::q));
        assert!(!is_lock_keysym(key::Super_L));
    }

    #[test]
    fn lock_bits_come_from_the_server_not_from_a_hardcoded_mod2() {
        let facts = facts();
        // Caps Lock on the protocol's lock slot, Num Lock on Mod2.
        assert_eq!(facts.lock_bits(), mask::LOCK | mask::MOD2);

        // Move Num Lock to Mod5: the mask must follow, not be assumed.
        let mut moved = facts.clone();
        moved.modifier_slots[4] = Vec::new();
        moved.modifier_slots[7] = vec![10];
        assert_eq!(moved.lock_bits(), mask::LOCK | mask::MOD5);

        // No lock keys mapped at all: only the fixed Lock slot is ignored.
        let mut none = facts.clone();
        none.modifier_slots[1] = Vec::new();
        none.modifier_slots[4] = Vec::new();
        assert_eq!(none.lock_bits(), mask::LOCK);
    }

    #[test]
    fn grab_variants_cover_every_lock_combination() {
        let base = mask::MOD4;
        let locks = mask::LOCK | mask::MOD2;
        let variants = grab_variants(base, locks);
        assert_eq!(variants.len(), 4);
        for expected in [
            base,
            base | mask::LOCK,
            base | mask::MOD2,
            base | mask::LOCK | mask::MOD2,
        ] {
            assert!(variants.contains(&expected), "{expected:#x} missing");
        }

        // No locks: exactly one variant.
        assert_eq!(grab_variants(base, 0), vec![base]);
    }

    #[test]
    fn strip_locks_removes_exactly_the_lock_bits() {
        let locks = mask::LOCK | mask::MOD2;
        assert_eq!(
            strip_locks(mask::MOD4 | mask::LOCK | mask::MOD2, locks),
            mask::MOD4
        );
        assert_eq!(strip_locks(mask::MOD4, locks), mask::MOD4);
        // Non-lock modifiers survive.
        assert_eq!(
            strip_locks(mask::MOD4 | mask::SHIFT | mask::LOCK, locks),
            mask::MOD4 | mask::SHIFT
        );
    }

    #[test]
    fn keycodes_are_found_in_every_column() {
        let facts = facts();
        assert_eq!(facts.keycodes_for_keysym(key::q), vec![8u8]);
        // The shifted keysym lives in column 1 of the same key.
        assert_eq!(facts.keycodes_for_keysym(key::Q), vec![8u8]);
        assert_eq!(facts.keycodes_for_keysym(key::Return), Vec::<u8>::new());
        // An empty mapping breaks nothing.
        assert_eq!(
            KeyboardFacts::default().keycodes_for_keysym(key::q),
            Vec::<u8>::new()
        );
        assert_eq!(facts.keysym_of(8, 0), Some(key::q));
        assert_eq!(facts.keysym_of(8, 1), Some(key::Q));
        assert_eq!(facts.keysym_of(8, 5), None);
        assert_eq!(facts.keysym_of(7, 0), None); // below first_keycode
    }

    #[test]
    fn plan_grabs_issues_every_lock_variant_per_keycode() {
        let bindings = vec![ResolvedBinding {
            index: 0,
            modifiers: mask::MOD4,
            keycodes: vec![8],
        }];
        let plan = plan_grabs(&bindings, mask::LOCK | mask::MOD2);
        assert_eq!(plan.grabs.len(), 4);
        assert!(plan.grabs.iter().all(|grab| grab.keycode == 8));
        assert_eq!(plan.grabs[0].binding, 0);
    }

    #[test]
    fn matching_ignores_lock_bits_and_needs_the_right_modifiers() {
        let bindings = vec![
            ResolvedBinding {
                index: 0,
                modifiers: mask::MOD4,
                keycodes: vec![8],
            },
            ResolvedBinding {
                index: 1,
                modifiers: mask::MOD4 | mask::SHIFT,
                keycodes: vec![8], // 'Q' shares the physical key with 'q'
            },
        ];
        let locks = mask::LOCK | mask::MOD2;
        let plan = plan_grabs(&bindings, locks);

        assert_eq!(plan.matching(8, mask::MOD4, locks), Some(0));
        assert_eq!(plan.matching(8, mask::MOD4 | mask::LOCK, locks), Some(0));
        assert_eq!(
            plan.matching(8, mask::MOD4 | mask::MOD2 | mask::LOCK, locks),
            Some(0)
        );
        assert_eq!(plan.matching(8, mask::MOD4 | mask::SHIFT, locks), Some(1));
        // Wrong modifier, wrong key, or nothing pressed: no match.
        assert_eq!(plan.matching(9, mask::MOD4, locks), None);
        assert_eq!(plan.matching(8, mask::CONTROL, locks), None);
        assert_eq!(plan.matching(8, 0, locks), None);
    }

    #[test]
    fn unresolved_bindings_are_planned_away_without_breaking_others() {
        let bindings = vec![
            ResolvedBinding {
                index: 0,
                modifiers: mask::MOD4,
                keycodes: vec![], // unknown key name
            },
            ResolvedBinding {
                index: 1,
                modifiers: mask::MOD4,
                keycodes: vec![8],
            },
        ];
        let plan = plan_grabs(&bindings, mask::LOCK);
        assert_eq!(plan.grabs.len(), 2); // only binding 1, two lock variants
        assert!(plan.grabs.iter().all(|grab| grab.binding == 1));
        assert_eq!(plan.matching(8, mask::MOD4, mask::LOCK), Some(1));
    }

    #[test]
    fn resolve_bindings_uses_the_config_keys_and_the_live_mapping() {
        use i3neu_config::{Action, Config, Keybinding, model::BarConfig};

        let config = Config {
            terminal: Default::default(),
            layout: Default::default(),
            keybindings: vec![
                Keybinding {
                    keys: "Mod4+q".to_owned(),
                    action: Action::Kill,
                },
                Keybinding {
                    keys: "Mod4+Nope".to_owned(),
                    action: Action::Kill,
                },
            ],
            bar: Some(BarConfig::default()),
            appearance: None,
            monitors: None,
            power: None,
        };
        let resolved = resolve_bindings(&config, &facts());
        assert_eq!(resolved.len(), 2);
        assert!(resolved[0].is_resolved());
        assert_eq!(resolved[0].keycodes, vec![8]);
        assert_eq!(resolved[0].modifiers, mask::MOD4);
        // Unknown key name: position kept, no key codes, so the caller can warn.
        assert!(!resolved[1].is_resolved());
        assert_eq!(resolved[1].index, 1);
    }

    #[test]
    fn keysym_name_reports_something_readable() {
        assert_eq!(keysym_name(key::Return), "Return".to_owned());
        assert!(keysym_name(0x12345678).starts_with("0x"));
    }
}
