use rustterm::terminal::input::{KeyInput, paste_bytes};
use slint::private_unstable_api::re_exports::KeyboardModifiers;

fn input(text: &str, control: bool, alt: bool) -> KeyInput {
    let mut modifiers = KeyboardModifiers::default();
    modifiers.control = control;
    modifiers.alt = alt;
    KeyInput {
        text: text.into(),
        modifiers,
    }
}

#[test]
fn encodes_ctrl_c_and_ctrl_d() {
    assert_eq!(input("c", true, false).encode(false, false), Some(vec![3]));
    assert_eq!(input("d", true, false).encode(false, false), Some(vec![4]));
}

#[test]
fn encodes_arrow_keys_according_to_cursor_mode() {
    assert_eq!(
        input("\u{f702}", false, false).encode(false, false),
        Some(b"\x1b[D".to_vec())
    );
    assert_eq!(
        input("\u{f702}", false, false).encode(true, false),
        Some(b"\x1bOD".to_vec())
    );
}

#[test]
fn converts_paste_newlines_and_brackets_when_requested() {
    assert_eq!(paste_bytes("a\r\nb", false), b"a\rb".to_vec());
    assert_eq!(
        paste_bytes("a\nb", true),
        b"\x1b[200~a\rb\x1b[201~".to_vec()
    );
}
