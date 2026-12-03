//! Text and named keys as USB HID keyboard usages (US layout).
//!
//! The phone's hardware-keyboard layout must be a Latin one for this to type
//! what it says; a Chinese or Japanese input method turns letters into
//! candidates first.

pub const MOD_CTRL: u8 = 0x01;
pub const MOD_SHIFT: u8 = 0x02;
pub const MOD_ALT: u8 = 0x04;
pub const MOD_GUI: u8 = 0x08;

/// `(modifiers, usage)` for one printable ASCII character or `\n` / `\t`.
pub fn for_char(c: char) -> Option<(u8, u8)> {
    let plain = |u: u8| Some((0, u));
    let shift = |u: u8| Some((MOD_SHIFT, u));
    match c {
        'a'..='z' => plain(0x04 + (c as u8 - b'a')),
        'A'..='Z' => shift(0x04 + (c as u8 - b'A')),
        '1'..='9' => plain(0x1E + (c as u8 - b'1')),
        '0' => plain(0x27),
        '\n' => plain(0x28),
        '\t' => plain(0x2B),
        ' ' => plain(0x2C),
        '-' => plain(0x2D),
        '=' => plain(0x2E),
        '[' => plain(0x2F),
        ']' => plain(0x30),
        '\\' => plain(0x31),
        ';' => plain(0x33),
        '\'' => plain(0x34),
        '`' => plain(0x35),
        ',' => plain(0x36),
        '.' => plain(0x37),
        '/' => plain(0x38),
        '!' => shift(0x1E),
        '@' => shift(0x1F),
        '#' => shift(0x20),
        '$' => shift(0x21),
        '%' => shift(0x22),
        '^' => shift(0x23),
        '&' => shift(0x24),
        '*' => shift(0x25),
        '(' => shift(0x26),
        ')' => shift(0x27),
        '_' => shift(0x2D),
        '+' => shift(0x2E),
        '{' => shift(0x2F),
        '}' => shift(0x30),
        '|' => shift(0x31),
        ':' => shift(0x33),
        '"' => shift(0x34),
        '~' => shift(0x35),
        '<' => shift(0x36),
        '>' => shift(0x37),
        '?' => shift(0x38),
        _ => None,
    }
}

/// A named key or chord: `return`, `escape`, `backspace`, `tab`, `space`,
/// `up`/`down`/`left`/`right`, `home` (⌘H), `spotlight` (⌘Space),
/// `app-switcher` (⌘Tab), or `cmd+<char>` style chords.
pub fn named(name: &str) -> Option<(u8, u8)> {
    let lower = name.to_ascii_lowercase();
    let simple = match lower.as_str() {
        "return" | "enter" => Some((0, 0x28)),
        "escape" | "esc" => Some((0, 0x29)),
        "backspace" | "delete" => Some((0, 0x2A)),
        "tab" => Some((0, 0x2B)),
        "space" => Some((0, 0x2C)),
        "right" => Some((0, 0x4F)),
        "left" => Some((0, 0x50)),
        "down" => Some((0, 0x51)),
        "up" => Some((0, 0x52)),
        "home" => Some((MOD_GUI, 0x0B)),
        "spotlight" => Some((MOD_GUI, 0x2C)),
        "app-switcher" => Some((MOD_GUI, 0x2B)),
        _ => None,
    };
    if simple.is_some() {
        return simple;
    }
    // Chords: cmd+h, ctrl+shift+a, …; the last part is a character or a name.
    let mut parts: Vec<&str> = lower.split('+').collect();
    let last = parts.pop()?;
    if parts.is_empty() {
        let mut chars = last.chars();
        return match (chars.next(), chars.next()) {
            (Some(c), None) => for_char(c),
            _ => None,
        };
    }
    let mut mods = 0u8;
    for part in parts {
        mods |= match part {
            "cmd" | "command" | "gui" | "meta" => MOD_GUI,
            "ctrl" | "control" => MOD_CTRL,
            "alt" | "option" | "opt" => MOD_ALT,
            "shift" => MOD_SHIFT,
            _ => return None,
        };
    }
    let (m, usage) = named(last)?;
    Some((mods | m, usage))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_digits_and_shifted_symbols() {
        assert_eq!(for_char('a'), Some((0, 0x04)));
        assert_eq!(for_char('Z'), Some((MOD_SHIFT, 0x1D)));
        assert_eq!(for_char('0'), Some((0, 0x27)));
        assert_eq!(for_char('@'), Some((MOD_SHIFT, 0x1F)));
        assert_eq!(for_char('é'), None);
    }

    #[test]
    fn names_and_chords() {
        assert_eq!(named("Return"), Some((0, 0x28)));
        assert_eq!(named("home"), Some((MOD_GUI, 0x0B)));
        assert_eq!(named("cmd+shift+a"), Some((MOD_GUI | MOD_SHIFT, 0x04)));
        assert_eq!(named("ctrl+left"), Some((MOD_CTRL, 0x50)));
        assert_eq!(named("hyper+a"), None);
    }
}
