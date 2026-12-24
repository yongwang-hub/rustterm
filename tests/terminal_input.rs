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
fn ignores_caps_lock_and_other_modifier_keys() {
    for key in [
        "\u{0010}", "\u{0011}", "\u{0012}", "\u{0013}", "\u{0014}", "\u{0015}", "\u{0016}",
        "\u{0017}", "\u{0018}",
    ] {
        assert_eq!(input(key, false, false).encode(false, false), None);
    }
    assert_eq!(input("\u{0014}", true, false).encode(false, false), None);
}

#[test]
fn encodes_all_arrow_keys() {
    assert_eq!(
        input("\u{f700}", false, false).encode(false, false),
        Some(b"\x1b[A".to_vec())
    );
    assert_eq!(
        input("\u{f701}", false, false).encode(false, false),
        Some(b"\x1b[B".to_vec())
    );
    assert_eq!(
        input("\u{f702}", false, false).encode(false, false),
        Some(b"\x1b[D".to_vec())
    );
    assert_eq!(
        input("\u{f703}", false, false).encode(false, false),
        Some(b"\x1b[C".to_vec())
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
