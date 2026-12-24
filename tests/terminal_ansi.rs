mod common;

use common::*;

#[test]
fn prints_text_and_moves_cursor() {
    let mut terminal = terminal(20, 5);
    terminal.process(b"hello");
    let snapshot = terminal.snapshot();
    assert_eq!(snapshot.lines[0].segments[0].text, "hello");
    assert_eq!(snapshot.cursor_column, 5);
}

#[test]
fn parses_colors_and_attributes() {
    let mut terminal = terminal(40, 5);
    terminal.process(b"\x1b[1;3;4;31mred\x1b[0m plain");
    let snapshot = terminal.snapshot();
    let segments = &snapshot.lines[0].segments;
    let red = segments.iter().find(|segment| segment.text == "red");
    assert!(red.is_some());
    if let Some(red) = red {
        assert!(red.bold);
        assert!(red.italic);
        assert!(red.underline);
        assert_eq!(red.foreground & 0xff0000, 0xcc0000);
    }
    assert!(
        segments
            .iter()
            .any(|segment| segment.text.contains("plain") && !segment.bold)
    );
}

#[test]
fn supports_alternate_screen() {
    let mut terminal = terminal(20, 5);
    terminal.process(b"primary\x1b[?1049halternate\x1b[?1049l");
    let snapshot = terminal.snapshot();
    let text = snapshot.lines[0]
        .segments
        .iter()
        .map(|segment| segment.text.as_str())
        .collect::<String>();
    assert!(text.contains("primary"));
}

#[test]
fn retains_ten_thousand_history_lines() {
    let mut terminal = terminal(20, 5);
    for index in 0..10_050_u32 {
        terminal.process(format!("line-{index}\r\n").as_bytes());
    }
    let history_len = terminal.snapshot().history_len;
    assert!(history_len >= 9_990);
    assert!(history_len <= 10_000);
    terminal.scroll_lines(100);
    let snapshot = terminal.snapshot();
    assert_eq!(snapshot.scroll_offset, 100);
    terminal.scroll_to_bottom();
    assert_eq!(terminal.snapshot().scroll_offset, 0);
}

#[test]
fn handles_invalid_utf8_without_panicking() {
    let mut terminal = terminal(20, 5);
    terminal.process(&[0xff, 0xfe, 0x1b, b'[', b'3', b'1', b'm', b'x']);
    let snapshot = terminal.snapshot();
    assert!(!snapshot.lines.is_empty());
}
