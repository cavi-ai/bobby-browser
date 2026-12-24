//! The key table both engines use to press a [`Key`].

use types::{ClickModifier, Key};

/// One key as the engines send it: DOM key and code, Windows key code, the
/// text it types, and its WebDriver value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyStroke {
    pub key: String,
    pub code: String,
    pub key_code: i64,
    pub text: Option<String>,
    pub webdriver: String,
}

impl KeyStroke {
    fn new(key: &str, code: &str, key_code: i64, text: Option<&str>, webdriver: &str) -> Self {
        Self {
            key: key.to_owned(),
            code: code.to_owned(),
            key_code,
            text: text.map(str::to_owned),
            webdriver: webdriver.to_owned(),
        }
    }
}

/// The stroke for `key`. A chord with ctrl, alt or meta types no text.
pub fn key_stroke(key: &Key, modifiers: &[ClickModifier]) -> KeyStroke {
    let mut stroke = match key.as_str() {
        "Space" => KeyStroke::new(" ", "Space", 32, Some(" "), "\u{e00d}"),
        "Enter" => KeyStroke::new("Enter", "Enter", 13, Some("\r"), "\u{e007}"),
        name if key.is_named() => {
            let (key_code, webdriver) = named_key(name);
            KeyStroke::new(name, name, key_code, None, webdriver)
        }
        character => {
            let (code, key_code) = chromiumoxide::keys::get_key_definition(character)
                .map_or(("", 0), |definition| (definition.code, definition.key_code));
            KeyStroke::new(character, code, key_code, Some(character), character)
        }
    };
    if modifiers
        .iter()
        .any(|modifier| *modifier != ClickModifier::Shift)
    {
        stroke.text = None;
    }
    stroke
}

/// Key code and WebDriver value of a named key that types no text.
fn named_key(name: &str) -> (i64, &'static str) {
    match name {
        "Tab" => (9, "\u{e004}"),
        "Escape" => (27, "\u{e00c}"),
        "Backspace" => (8, "\u{e003}"),
        "Delete" => (46, "\u{e017}"),
        "ArrowLeft" => (37, "\u{e012}"),
        "ArrowUp" => (38, "\u{e013}"),
        "ArrowRight" => (39, "\u{e014}"),
        "ArrowDown" => (40, "\u{e015}"),
        "Home" => (36, "\u{e011}"),
        "End" => (35, "\u{e010}"),
        "PageUp" => (33, "\u{e00e}"),
        "PageDown" => (34, "\u{e00f}"),
        "Insert" => (45, "\u{e016}"),
        "F1" => (112, "\u{e031}"),
        "F2" => (113, "\u{e032}"),
        "F3" => (114, "\u{e033}"),
        "F4" => (115, "\u{e034}"),
        "F5" => (116, "\u{e035}"),
        "F6" => (117, "\u{e036}"),
        "F7" => (118, "\u{e037}"),
        "F8" => (119, "\u{e038}"),
        "F9" => (120, "\u{e039}"),
        "F10" => (121, "\u{e03a}"),
        "F11" => (122, "\u{e03b}"),
        "F12" => (123, "\u{e03c}"),
        _ => unreachable!("every name in Key::NAMED has a stroke"),
    }
}

pub fn modifier_stroke(modifier: ClickModifier) -> KeyStroke {
    match modifier {
        ClickModifier::Shift => KeyStroke::new("Shift", "ShiftLeft", 16, None, "\u{e008}"),
        ClickModifier::Ctrl => KeyStroke::new("Control", "ControlLeft", 17, None, "\u{e009}"),
        ClickModifier::Alt => KeyStroke::new("Alt", "AltLeft", 18, None, "\u{e00a}"),
        ClickModifier::Meta => KeyStroke::new("Meta", "MetaLeft", 91, None, "\u{e03d}"),
    }
}

/// The CDP modifier bits of the held modifiers.
pub fn modifier_mask(modifiers: &[ClickModifier]) -> i64 {
    modifiers.iter().fold(0, |mask, modifier| {
        mask | match modifier {
            ClickModifier::Alt => 1,
            ClickModifier::Ctrl => 2,
            ClickModifier::Meta => 4,
            ClickModifier::Shift => 8,
        }
    })
}

/// Each held modifier once, in the order the engines press them.
pub fn ordered_modifiers(modifiers: &[ClickModifier]) -> Vec<ClickModifier> {
    [
        ClickModifier::Shift,
        ClickModifier::Ctrl,
        ClickModifier::Alt,
        ClickModifier::Meta,
    ]
    .into_iter()
    .filter(|modifier| modifiers.contains(modifier))
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stroke(key: &str, modifiers: &[ClickModifier]) -> KeyStroke {
        key_stroke(&Key::parse(key).unwrap(), modifiers)
    }

    #[test]
    fn modifier_mask_combines_the_held_modifiers() {
        assert_eq!(modifier_mask(&[]), 0);
        assert_eq!(modifier_mask(&[ClickModifier::Alt]), 1);
        assert_eq!(modifier_mask(&[ClickModifier::Ctrl]), 2);
        assert_eq!(modifier_mask(&[ClickModifier::Meta]), 4);
        assert_eq!(modifier_mask(&[ClickModifier::Shift]), 8);
        assert_eq!(
            modifier_mask(&[
                ClickModifier::Shift,
                ClickModifier::Ctrl,
                ClickModifier::Shift
            ]),
            10
        );
    }

    #[test]
    fn modifiers_are_pressed_once_each_in_a_fixed_order() {
        assert_eq!(
            ordered_modifiers(&[
                ClickModifier::Meta,
                ClickModifier::Alt,
                ClickModifier::Shift,
                ClickModifier::Ctrl,
                ClickModifier::Alt,
            ]),
            [
                ClickModifier::Shift,
                ClickModifier::Ctrl,
                ClickModifier::Alt,
                ClickModifier::Meta,
            ]
        );
    }

    #[test]
    fn named_keys_and_characters_have_their_strokes() {
        assert_eq!(
            stroke("Tab", &[ClickModifier::Shift]),
            KeyStroke::new("Tab", "Tab", 9, None, "\u{e004}")
        );
        assert_eq!(
            stroke("Enter", &[]),
            KeyStroke::new("Enter", "Enter", 13, Some("\r"), "\u{e007}")
        );
        assert_eq!(
            stroke("Space", &[]),
            KeyStroke::new(" ", "Space", 32, Some(" "), "\u{e00d}")
        );
        assert_eq!(
            stroke("a", &[]),
            KeyStroke::new("a", "KeyA", 65, Some("a"), "a")
        );
        assert_eq!(
            stroke("a", &[ClickModifier::Ctrl]),
            KeyStroke::new("a", "KeyA", 65, None, "a")
        );
        assert_eq!(stroke("é", &[]), KeyStroke::new("é", "", 0, Some("é"), "é"));
    }

    #[test]
    fn every_named_key_has_a_stroke() {
        for name in Key::NAMED {
            assert!(stroke(name, &[]).key_code > 0, "{name}");
        }
    }
}
