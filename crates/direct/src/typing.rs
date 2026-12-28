//! Text and named keys. Text goes in by the clipboard, so that Chinese works
//! and an input method on the phone cannot change what is typed.

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Typed {
    Paste(String),
    /// Keys held together, as usages of the HID keyboard page.
    Keys(Vec<u16>),
}

pub const COMMAND: u16 = 0xE3;
pub const KEY_A: u16 = 0x04;
pub const KEY_V: u16 = 0x19;
pub const BACKSPACE: u16 = 0x2A;

/// The key behind a control character or a WebDriver key code.
fn named(character: char) -> Option<u16> {
    Some(match character {
        '\n' | '\r' | '\u{E006}' | '\u{E007}' => 0x28,
        '\u{E00C}' | '\u{1B}' => 0x29,
        '\u{8}' | '\u{7F}' | '\u{E003}' => BACKSPACE,
        '\t' | '\u{E004}' => 0x2B,
        '\u{E00D}' => 0x2C,
        '\u{E017}' => 0x4C,
        '\u{E014}' => 0x4F,
        '\u{E012}' => 0x50,
        '\u{E015}' => 0x51,
        '\u{E013}' => 0x52,
        _ => return None,
    })
}

pub fn read(text: &str) -> Result<Vec<Typed>, String> {
    let mut typed = Vec::new();
    for character in text.replace("\r\n", "\n").chars() {
        if let Some(key) = named(character) {
            typed.push(Typed::Keys(vec![key]));
        } else if character.is_control() || ('\u{E000}'..='\u{E05D}').contains(&character) {
            return Err(format!("no key for U+{:04X}", u32::from(character)));
        } else if let Some(Typed::Paste(text)) = typed.last_mut() {
            text.push(character);
        } else {
            typed.push(Typed::Paste(character.into()));
        }
    }
    Ok(typed)
}

/// Selects everything in the field and deletes it.
pub fn clear() -> Vec<Typed> {
    vec![Typed::Keys(vec![COMMAND, KEY_A]), Typed::Keys(vec![BACKSPACE])]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_pasted_and_control_characters_are_keys() {
        let paste = |text: &str| Typed::Paste(text.into());
        let key = |key| Typed::Keys(vec![key]);
        assert_eq!(read("你好 a\r\nb").unwrap(), [paste("你好 a"), key(0x28), paste("b")]);
        assert_eq!(read("\u{E007}\u{8}").unwrap(), [key(0x28), key(BACKSPACE)]);
        assert_eq!(read("").unwrap(), []);
        assert!(read("a\u{E031}").is_err() && read("\u{1}").is_err());
    }
}
