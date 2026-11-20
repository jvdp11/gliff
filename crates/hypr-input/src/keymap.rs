//! xkb keymap construction and the per-session key state.

use xkbcommon::xkb;

use crate::{Error, Result};

#[derive(Debug, Clone, Default)]
pub struct KeymapNames {
    pub rules: String,
    pub model: String,
    pub layout: String,
    pub variant: String,
    pub options: Option<String>,
}

/// Compile a keymap from RMLVO names and return its text (format v1).
pub fn keymap_from_names(names: &KeymapNames) -> Result<String> {
    let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
    let keymap = xkb::Keymap::new_from_names(
        &ctx,
        &names.rules,
        &names.model,
        &names.layout,
        &names.variant,
        names.options.clone(),
        xkb::KEYMAP_COMPILE_NO_FLAGS,
    )
    .ok_or_else(|| Error::Xkb(format!("cannot compile keymap {names:?}")))?;
    Ok(keymap.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1))
}

/// Name of the keysym `evdev_code` gives on its first level in the first
/// layout, e.g. `Control_L`.
pub fn key_name(text: &str, evdev_code: u32) -> Result<String> {
    let keymap = KeyState::from_text(text)?.keymap;
    let syms = keymap.key_get_syms_by_level(xkb::Keycode::new(evdev_code + 8), 0, 0);
    Ok(syms
        .first()
        .map_or_else(String::new, |s| xkb::keysym_get_name(*s)))
}

/// The highest evdev key or button code (`KEY_MAX`).
pub const KEY_MAX: u32 = 0x2ff;

/// A set of evdev key or button codes up to [`KEY_MAX`], as a bitmap:
/// keeping one or looking a code up allocates nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KeySet([u64; (KEY_MAX as usize + 1) / 64]);

impl KeySet {
    /// Add `code`. False when it was in the set already, or is no code.
    pub fn insert(&mut self, code: u32) -> bool {
        let new = code <= KEY_MAX && !self.contains(code);
        if new {
            self.0[code as usize / 64] |= 1 << (code % 64);
        }
        new
    }

    /// Take `code` out. False when it was not in the set.
    pub fn remove(&mut self, code: u32) -> bool {
        let found = self.contains(code);
        if found {
            self.0[code as usize / 64] &= !(1 << (code % 64));
        }
        found
    }

    pub fn contains(&self, code: u32) -> bool {
        code <= KEY_MAX && self.0[code as usize / 64] & (1 << (code % 64)) != 0
    }

    pub fn is_empty(&self) -> bool {
        self.0 == [0; (KEY_MAX as usize + 1) / 64]
    }

    /// The codes in the set, lowest first.
    pub fn iter(&self) -> impl Iterator<Item = u32> + '_ {
        (0..=KEY_MAX).filter(|code| self.contains(*code))
    }
}

/// The keys that act as Super in the keymap `text`, or in the default `us`
/// keymap when it is empty (as the input thread does): keys with a Super or
/// Hyper symbol, and keys that set, latch or lock the Super (Mod4)
/// modifier, in any layout and on any level. Options such as `caps:super`
/// or `altwin:swap_alt_win` move Super onto other keys. Worked out once per
/// keymap, so that asking about a key press costs a bit test.
pub fn super_keys(text: &str) -> Result<KeySet> {
    use xkb::keysyms::{KEY_Hyper_L, KEY_Hyper_R, KEY_Super_L, KEY_Super_R};
    let keymap = if text.is_empty() {
        KeyState::default_us()?.keymap
    } else {
        KeyState::from_text(text)?.keymap
    };
    let logo = keymap.mod_get_index(xkb::MOD_NAME_LOGO);
    let logo = (logo != xkb::MOD_INVALID).then(|| 1 << logo);
    let mut keys = KeySet::default();
    keymap.key_for_each(|keymap, key| {
        let found = (0..keymap.num_layouts_for_key(key)).any(|layout| {
            (0..keymap.num_levels_for_key(key, layout)).any(|level| {
                let named = keymap
                    .key_get_syms_by_level(key, layout, level)
                    .iter()
                    .any(|sym| {
                        [KEY_Super_L, KEY_Super_R, KEY_Hyper_L, KEY_Hyper_R].contains(&sym.raw())
                    });
                named || logo.is_some_and(|logo| turns_on(keymap, key, layout, level, logo))
            })
        });
        if let (true, Some(code)) = (found, key.raw().checked_sub(8)) {
            keys.insert(code);
        }
    });
    Ok(keys)
}

/// Whether pressing `key` on `level` of `layout` turns the modifier `wanted`
/// on.
fn turns_on(
    keymap: &xkb::Keymap,
    key: xkb::Keycode,
    layout: xkb::LayoutIndex,
    level: xkb::LevelIndex,
    wanted: xkb::ModMask,
) -> bool {
    // The modifiers that put the key on this level; any one set will do,
    // without the wanted modifier in it.
    let mut held = [0; 16];
    let n = keymap.key_get_mods_for_level(key, layout, level, &mut held);
    let Some(held) = held[..n].iter().find(|held| *held & wanted == 0) else {
        return false;
    };
    let mut state = xkb::State::new(keymap);
    state.update_mask(*held, 0, 0, 0, 0, layout);
    state.update_key(key, xkb::KeyDirection::Down);
    // Effective, so a key that latches or locks the modifier counts too.
    state.serialize_mods(xkb::STATE_MODS_EFFECTIVE) & wanted != 0
}

/// Tracks modifier state for the virtual keyboard from raw key events.
pub struct KeyState {
    pub keymap: xkb::Keymap,
    state: xkb::State,
    pub text: String,
    last_mods: (u32, u32, u32, u32),
}

impl KeyState {
    pub fn from_text(text: &str) -> Result<Self> {
        let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = xkb::Keymap::new_from_string(
            &ctx,
            text.to_owned(),
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .ok_or_else(|| Error::Xkb("cannot compile keymap text".into()))?;
        let state = xkb::State::new(&keymap);
        Ok(Self {
            keymap,
            state,
            text: text.to_owned(),
            last_mods: (0, 0, 0, 0),
        })
    }

    pub fn default_us() -> Result<Self> {
        let text = keymap_from_names(&KeymapNames {
            layout: "us".into(),
            ..Default::default()
        })?;
        Self::from_text(&text)
    }

    /// Apply a key event. Returns the new `(depressed, latched, locked, group)`
    /// when it changed.
    pub fn update(&mut self, evdev_code: u32, pressed: bool) -> Option<(u32, u32, u32, u32)> {
        let dir = if pressed {
            xkb::KeyDirection::Down
        } else {
            xkb::KeyDirection::Up
        };
        self.state
            .update_key(xkb::Keycode::new(evdev_code.saturating_add(8)), dir);
        let mods = self.mods();
        if mods != self.last_mods {
            self.last_mods = mods;
            Some(mods)
        } else {
            None
        }
    }

    /// Take over the state of `old`, a different keymap: its locked layout,
    /// the keys still `held`, then its locked modifiers (matched by name).
    /// Returns the resulting `(depressed, latched, locked, group)`.
    pub fn carry_over(
        &mut self,
        old: &KeyState,
        held: impl IntoIterator<Item = u32>,
    ) -> (u32, u32, u32, u32) {
        let layout = old.state.serialize_layout(xkb::STATE_LAYOUT_LOCKED);
        let layout = if layout < self.keymap.num_layouts() {
            layout
        } else {
            0
        };
        // Held keys are replayed in the carried layout, and before the
        // locked modifiers are set, so a held lock key does not count them
        // as its own and clear them on release.
        self.state.update_mask(0, 0, 0, 0, 0, layout);
        for code in held {
            self.state.update_key(
                xkb::Keycode::new(code.saturating_add(8)),
                xkb::KeyDirection::Down,
            );
        }
        let old_locked = old.state.serialize_mods(xkb::STATE_MODS_LOCKED);
        let mut locked = 0;
        for i in 0..old.keymap.num_mods() {
            if old_locked & (1 << i) == 0 {
                continue;
            }
            let index = self.keymap.mod_get_index(old.keymap.mod_get_name(i));
            if index != xkb::MOD_INVALID {
                locked |= 1 << index;
            }
        }
        self.state.update_mask(
            self.state.serialize_mods(xkb::STATE_MODS_DEPRESSED),
            self.state.serialize_mods(xkb::STATE_MODS_LATCHED),
            locked,
            self.state.serialize_layout(xkb::STATE_LAYOUT_DEPRESSED),
            self.state.serialize_layout(xkb::STATE_LAYOUT_LATCHED),
            layout,
        );
        self.last_mods = self.mods();
        self.last_mods
    }

    fn mods(&self) -> (u32, u32, u32, u32) {
        (
            self.state.serialize_mods(xkb::STATE_MODS_DEPRESSED),
            self.state.serialize_mods(xkb::STATE_MODS_LATCHED),
            self.state.serialize_mods(xkb::STATE_MODS_LOCKED),
            self.state.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE),
        )
    }

    pub fn reset(&mut self) {
        self.state = xkb::State::new(&self.keymap);
        self.last_mods = (0, 0, 0, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_us_keymap_text() {
        let text = keymap_from_names(&KeymapNames {
            layout: "us".into(),
            ..Default::default()
        })
        .unwrap();
        assert!(text.contains("xkb_keymap"));
        assert!(text.contains("xkb_symbols"));
    }

    #[test]
    fn a_key_set_holds_evdev_codes_only() {
        let mut set = KeySet::default();
        assert!(set.is_empty());
        assert!(set.insert(0) && set.insert(125) && set.insert(KEY_MAX));
        assert!(!set.insert(125), "already there");
        assert!(!set.insert(KEY_MAX + 1) && !set.insert(u32::MAX));
        assert!(set.contains(125) && !set.contains(126) && !set.contains(u32::MAX));
        assert_eq!(set.iter().collect::<Vec<_>>(), [0, 125, KEY_MAX]);
        assert!(set.remove(125) && !set.remove(125) && !set.remove(u32::MAX));
        assert!(set.remove(0) && set.remove(KEY_MAX));
        assert!(set.is_empty());
    }

    #[test]
    fn super_follows_the_keymap_options() {
        const KEY_LEFTALT: u32 = 56;
        const KEY_CAPSLOCK: u32 = 58;
        const KEY_LEFTMETA: u32 = 125;
        const KEY_RIGHTMETA: u32 = 126;
        let with = |options: &str| {
            let text = keymap_from_names(&KeymapNames {
                layout: "us".into(),
                options: Some(options.into()),
                ..Default::default()
            })
            .unwrap();
            super_keys(&text).unwrap()
        };
        let us = super_keys("").unwrap();
        assert!(us.contains(KEY_LEFTMETA) && us.contains(KEY_RIGHTMETA));
        assert!(!us.contains(KEY_CAPSLOCK) && !us.contains(KEY_LEFTALT));
        assert!(with("caps:super").contains(KEY_CAPSLOCK));
        let swapped = with("altwin:swap_alt_win");
        assert!(swapped.contains(KEY_LEFTALT));
        assert!(!swapped.contains(KEY_LEFTMETA));
    }

    #[test]
    fn a_key_that_is_super_on_another_level_or_layout_counts() {
        const KEY_A: u32 = 30;
        const KEY_CAPSLOCK: u32 = 58;
        let us = keymap_from_names(&KeymapNames {
            layout: "us,de".into(),
            ..Default::default()
        })
        .unwrap();
        // Replace one key's definition in the compiled keymap.
        let with = |key: &str, definition: &str| {
            let start = us.find(&format!("key {key}")).unwrap();
            let end = start + us[start..].find("};").unwrap() + 2;
            let text = format!(
                "{}key {key} {{ {definition} }};{}",
                &us[..start],
                &us[end..]
            );
            super_keys(&text).unwrap()
        };
        // With Shift only, under a symbol that does not name Super.
        let shifted = with(
            "<CAPS>",
            "type= \"TWO_LEVEL\", symbols[Group1]= [ Caps_Lock, VoidSymbol ], \
             actions[Group1]= [ LockMods(modifiers=Lock), SetMods(modifiers=Mod4) ]",
        );
        assert!(shifted.contains(KEY_CAPSLOCK));
        // In the second layout only, and by latching.
        let second = with(
            "<AC01>",
            "type= \"ONE_LEVEL\", symbols[Group1]= [ a ], symbols[Group2]= [ VoidSymbol ], \
             actions[Group1]= [ NoAction() ], actions[Group2]= [ LatchMods(modifiers=Mod4) ]",
        );
        assert!(second.contains(KEY_A));
        assert!(!second.contains(KEY_CAPSLOCK));
        assert!(!super_keys(&us).unwrap().contains(KEY_A));
    }

    #[test]
    fn shift_changes_modifiers() {
        let mut ks = KeyState::default_us().unwrap();
        const KEY_LEFTSHIFT: u32 = 42;
        let mods = ks
            .update(KEY_LEFTSHIFT, true)
            .expect("shift press changes mods");
        assert_ne!(mods.0, 0);
        assert!(ks.update(35, true).is_none());
        assert!(ks.update(35, false).is_none());
        let mods = ks
            .update(KEY_LEFTSHIFT, false)
            .expect("shift release changes mods");
        assert_eq!(mods.0, 0);
    }

    #[test]
    fn uploaded_keymap_options_apply() {
        let text = keymap_from_names(&KeymapNames {
            layout: "us".into(),
            options: Some("ctrl:nocaps".into()),
            ..Default::default()
        })
        .unwrap();
        let mut ks = KeyState::from_text(&text).unwrap();
        let control = 1 << ks.keymap.mod_get_index(xkb::MOD_NAME_CTRL);
        const KEY_CAPSLOCK: u32 = 58;
        let mods = ks
            .update(KEY_CAPSLOCK, true)
            .expect("caps press changes mods");
        assert_eq!(mods.0, control);
        assert_eq!(mods.2, 0);
    }

    #[test]
    fn carry_over_keeps_locks_and_held_keys() {
        const KEY_CAPSLOCK: u32 = 58;
        const KEY_LEFTCTRL: u32 = 29;
        let mut old = KeyState::default_us().unwrap();
        old.update(KEY_CAPSLOCK, true);
        old.update(KEY_CAPSLOCK, false);
        old.update(KEY_LEFTCTRL, true);
        let text = keymap_from_names(&KeymapNames {
            layout: "us,de".into(),
            ..Default::default()
        })
        .unwrap();
        let mut new = KeyState::from_text(&text).unwrap();
        let (depressed, _, locked, _) = new.carry_over(&old, [KEY_LEFTCTRL]);
        let lock = 1 << new.keymap.mod_get_index(xkb::MOD_NAME_CAPS);
        let control = 1 << new.keymap.mod_get_index(xkb::MOD_NAME_CTRL);
        assert_eq!(locked, lock);
        assert_eq!(depressed, control);
        let mods = new.update(KEY_LEFTCTRL, false).expect("ctrl release");
        assert_eq!((mods.0, mods.2), (0, lock));
    }

    #[test]
    fn carry_over_replays_held_keys_in_the_locked_layout() {
        const KEY_RIGHTALT: u32 = 100;
        let text = keymap_from_names(&KeymapNames {
            layout: "us,de".into(),
            ..Default::default()
        })
        .unwrap();
        let mut old = KeyState::from_text(&text).unwrap();
        old.state.update_mask(0, 0, 0, 0, 0, 1);
        old.update(KEY_RIGHTALT, true);
        let mut new = KeyState::from_text(&text).unwrap();
        let (depressed, _, _, group) = new.carry_over(&old, [KEY_RIGHTALT]);
        let level3 = 1 << new.keymap.mod_get_index("Mod5");
        assert_eq!(group, 1);
        assert_eq!(depressed, level3);
    }

    #[test]
    fn carry_over_keeps_the_lock_of_a_held_lock_key() {
        const KEY_CAPSLOCK: u32 = 58;
        let mut old = KeyState::default_us().unwrap();
        old.update(KEY_CAPSLOCK, true);
        let mut new = KeyState::default_us().unwrap();
        let lock = 1 << new.keymap.mod_get_index(xkb::MOD_NAME_CAPS);
        assert_eq!(new.carry_over(&old, [KEY_CAPSLOCK]).2, lock);
        new.update(KEY_CAPSLOCK, false);
        assert_eq!(new.mods().2, lock);
    }
}
