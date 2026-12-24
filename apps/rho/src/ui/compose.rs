//! Moving and deleting in the composer by word and by line, as macOS text fields and opencode do: Alt (Option) with ←→
//! moves by word, Cmd with ←→ to the line's start or end and with ↑↓ to the message's, Shift with any of them selects,
//! and Backspace or Delete with Alt or Ctrl take a word, with Cmd the line before the cursor. The textarea's own keys
//! (Ctrl-←→, Alt-B/F, Ctrl-A/E, Home/End, Ctrl-W, Alt-D) keep working; Cmd arrives only from terminals that report
//! it, and others send Home/End or Ctrl-A/E for Cmd-←→ themselves.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui_textarea::{CursorMove, TextArea};

/// Applies `key` to `input` when it is one of these; `false` leaves it to the textarea and the app.
pub(super) fn edit(input: &mut TextArea<'_>, key: KeyEvent) -> bool {
    if key.kind == KeyEventKind::Release {
        return false;
    }
    let m = key.modifiers;
    let shift = m.contains(KeyModifiers::SHIFT);
    let alt = m.contains(KeyModifiers::ALT);
    let ctrl = m.contains(KeyModifiers::CONTROL);
    let cmd = m.contains(KeyModifiers::SUPER);
    // An image's mark goes as one.
    if key.code == KeyCode::Backspace && !cmd && !input.is_selecting() {
        let ratatui_textarea::DataCursor(row, column) = input.cursor();
        let before: String = input.lines()[row].chars().take(column).collect();
        if let Some(length) = crate::agent::media::mark_at_end(&before) {
            for _ in 0..length {
                input.delete_char();
            }
            return true;
        }
    }
    let to = match key.code {
        KeyCode::Left if cmd => CursorMove::Head,
        KeyCode::Right if cmd => CursorMove::End,
        KeyCode::Up if cmd => CursorMove::Top,
        KeyCode::Down if cmd => CursorMove::Bottom,
        KeyCode::Left if alt || ctrl => CursorMove::WordBack,
        KeyCode::Right if alt || ctrl => CursorMove::WordForward,
        KeyCode::Backspace if cmd => {
            input.delete_line_by_head();
            return true;
        }
        KeyCode::Backspace if alt || ctrl => {
            input.delete_word();
            return true;
        }
        KeyCode::Delete if alt || ctrl => {
            input.delete_next_word();
            return true;
        }
        _ => return false,
    };
    if shift {
        if !input.is_selecting() {
            input.start_selection();
        }
    } else {
        input.cancel_selection();
    }
    input.move_cursor(to);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(input: &mut TextArea<'_>, code: KeyCode, modifiers: KeyModifiers) -> bool {
        edit(input, KeyEvent::new(code, modifiers))
    }

    fn text(input: &TextArea<'_>) -> String {
        input.lines().join("\n")
    }

    #[test]
    fn alt_and_ctrl_arrows_move_by_word_and_shift_selects() {
        let mut input = TextArea::from(["fix the parser now"]);
        input.move_cursor(CursorMove::End);
        assert!(press(&mut input, KeyCode::Left, KeyModifiers::ALT));
        assert_eq!(input.cursor(), (0, 15));
        assert!(press(&mut input, KeyCode::Left, KeyModifiers::CONTROL));
        assert_eq!(input.cursor(), (0, 8));
        assert!(press(&mut input, KeyCode::Right, KeyModifiers::ALT));
        assert_eq!(input.cursor(), (0, 15));
        // Shift selects as it moves, and what is selected goes as one.
        press(
            &mut input,
            KeyCode::Left,
            KeyModifiers::ALT | KeyModifiers::SHIFT,
        );
        press(
            &mut input,
            KeyCode::Left,
            KeyModifiers::ALT | KeyModifiers::SHIFT,
        );
        assert!(input.is_selecting());
        input.cut();
        assert_eq!(text(&input), "fix now");
        // A plain arrow is the textarea's own.
        assert!(!press(&mut input, KeyCode::Left, KeyModifiers::NONE));
    }

    #[test]
    fn cmd_arrows_go_to_the_line_and_message_ends() {
        let mut input = TextArea::from(["first line", "second line"]);
        input.move_cursor(CursorMove::Jump(1, 3));
        press(&mut input, KeyCode::Left, KeyModifiers::SUPER);
        assert_eq!(input.cursor(), (1, 0));
        press(&mut input, KeyCode::Right, KeyModifiers::SUPER);
        assert_eq!(input.cursor(), (1, 11));
        press(&mut input, KeyCode::Up, KeyModifiers::SUPER);
        assert_eq!(input.cursor().0, 0);
        press(&mut input, KeyCode::Down, KeyModifiers::SUPER);
        assert_eq!(input.cursor().0, 1);
        // Shift with Cmd selects to the start of the line.
        press(
            &mut input,
            KeyCode::Left,
            KeyModifiers::SUPER | KeyModifiers::SHIFT,
        );
        assert!(input.is_selecting());
    }

    #[test]
    fn backspace_takes_an_images_mark_whole() {
        let mut input = TextArea::from(["é [Image #12] x"]);
        input.move_cursor(CursorMove::Jump(0, 13));
        assert!(press(&mut input, KeyCode::Backspace, KeyModifiers::NONE));
        assert_eq!(text(&input), "é  x");
        assert!(!press(&mut input, KeyCode::Backspace, KeyModifiers::NONE));
    }

    #[test]
    fn backspace_and_delete_take_a_word_or_the_line() {
        let mut input = TextArea::from(["fix the parser now"]);
        input.move_cursor(CursorMove::Jump(0, 14));
        press(&mut input, KeyCode::Backspace, KeyModifiers::ALT);
        assert_eq!(text(&input), "fix the  now");
        press(&mut input, KeyCode::Delete, KeyModifiers::CONTROL);
        assert_eq!(text(&input), "fix the ");
        press(&mut input, KeyCode::Backspace, KeyModifiers::CONTROL);
        assert_eq!(text(&input), "fix ");
        press(&mut input, KeyCode::Backspace, KeyModifiers::SUPER);
        assert_eq!(text(&input), "");
    }
}
