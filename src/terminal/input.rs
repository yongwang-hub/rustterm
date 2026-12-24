use slint::private_unstable_api::re_exports::{Key, KeyboardModifiers};

#[derive(Debug, Clone)]
pub struct KeyInput {
    pub text: String,
    pub modifiers: KeyboardModifiers,
}

impl KeyInput {
    pub fn encode(&self, application_cursor: bool, _bracketed_paste: bool) -> Option<Vec<u8>> {
        let text = &self.text;
        if text.is_empty() || is_modifier_key(text) {
            return None;
        }

        let control = self.modifiers.control;
        let alt = self.modifiers.alt;
        let bytes = text.as_bytes();

        if control && !self.modifiers.meta {
            if let Some(encoded) = control_key(text) {
                return Some(with_alt(encoded, alt));
            }
        }

        let special = match single_char(text) {
            Some(char) if chars_eq(char, Key::Escape) => {
                return Some(with_alt(b"\x1b".to_vec(), alt));
            }
            Some(char) if chars_eq(char, Key::Backspace) => b"\x7f".to_vec(),
            Some(char) if chars_eq(char, Key::Tab) => b"\t".to_vec(),
            Some(char) if chars_eq(char, Key::Backtab) => b"\x1b[Z".to_vec(),
            Some(char) if chars_eq(char, Key::Return) => b"\r".to_vec(),
            Some(char) if chars_eq(char, Key::Delete) => b"\x1b[3~".to_vec(),
            Some(char) if chars_eq(char, Key::Insert) => b"\x1b[2~".to_vec(),
            Some(char) if chars_eq(char, Key::Home) => b"\x1b[H".to_vec(),
            Some(char) if chars_eq(char, Key::End) => b"\x1b[F".to_vec(),
            Some(char) if chars_eq(char, Key::PageUp) => b"\x1b[5~".to_vec(),
            Some(char) if chars_eq(char, Key::PageDown) => b"\x1b[6~".to_vec(),
            Some(char) if chars_eq(char, Key::UpArrow) => cursor_sequence(b'A', application_cursor),
            Some(char) if chars_eq(char, Key::DownArrow) => {
                cursor_sequence(b'B', application_cursor)
            }
            Some(char) if chars_eq(char, Key::RightArrow) => {
                cursor_sequence(b'C', application_cursor)
            }
            Some(char) if chars_eq(char, Key::LeftArrow) => {
                cursor_sequence(b'D', application_cursor)
            }
            Some(char) if is_function_key(char) => function_key(char)?,
            _ => {
                let mut output = Vec::with_capacity(bytes.len() + usize::from(alt));
                if alt {
                    output.push(0x1b);
                }
                output.extend_from_slice(bytes);
                return Some(output);
            }
        };

        Some(with_alt(special, alt))
    }
}

fn is_modifier_key(text: &str) -> bool {
    matches!(
        single_char(text),
        Some(
            '\u{0010}'
                | '\u{0011}'
                | '\u{0012}'
                | '\u{0013}'
                | '\u{0014}'
                | '\u{0015}'
                | '\u{0016}'
                | '\u{0017}'
                | '\u{0018}'
        )
    )
}

fn control_key(text: &str) -> Option<Vec<u8>> {
    let mut chars = text.chars();
    let character = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    let lower = character.to_ascii_lowercase();
    match lower {
        '@' | ' ' => Some(vec![0x00]),
        'a'..='z' => Some(vec![lower as u8 - b'a' + 1]),
        '[' | '3' => Some(vec![0x1b]),
        '\\' | '4' => Some(vec![0x1c]),
        ']' | '5' => Some(vec![0x1d]),
        '^' | '6' => Some(vec![0x1e]),
        '_' | '/' | '7' => Some(vec![0x1f]),
        '?' | '8' => Some(vec![0x7f]),
        _ => None,
    }
}

fn with_alt(mut sequence: Vec<u8>, alt: bool) -> Vec<u8> {
    if alt {
        sequence.insert(0, 0x1b);
    }
    sequence
}

fn cursor_sequence(final_byte: u8, application: bool) -> Vec<u8> {
    if application {
        vec![0x1b, b'O', final_byte]
    } else {
        vec![0x1b, b'[', final_byte]
    }
}

fn single_char(text: &str) -> Option<char> {
    let mut chars = text.chars();
    let value = chars.next()?;
    if chars.next().is_none() {
        Some(value)
    } else {
        None
    }
}

fn chars_eq(value: char, key: Key) -> bool {
    char::from(key) == value
}

fn is_function_key(value: char) -> bool {
    let code = value as u32;
    code >= 0xf704 && code <= 0xf70f
}

fn function_key(value: char) -> Option<Vec<u8>> {
    let index = value as u32 - 0xf704 + 1;
    let sequence = match index {
        1 => "\x1bOP",
        2 => "\x1bOQ",
        3 => "\x1bOR",
        4 => "\x1bOS",
        5 => "\x1b[15~",
        6 => "\x1b[17~",
        7 => "\x1b[18~",
        8 => "\x1b[19~",
        9 => "\x1b[20~",
        10 => "\x1b[21~",
        11 => "\x1b[23~",
        12 => "\x1b[24~",
        _ => return None,
    };
    Some(sequence.as_bytes().to_vec())
}

pub fn paste_bytes(text: &str, bracketed: bool) -> Vec<u8> {
    let normalized = text.replace("\r\n", "\r").replace('\n', "\r");
    if bracketed {
        let mut output = Vec::with_capacity(normalized.len() + 12);
        output.extend_from_slice(b"\x1b[200~");
        output.extend_from_slice(normalized.as_bytes());
        output.extend_from_slice(b"\x1b[201~");
        output
    } else {
        normalized.into_bytes()
    }
}
