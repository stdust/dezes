use std::io::Result;
use std::path::{Path, PathBuf};

use ratatui::{
    Frame,
    crossterm::event::{Event, KeyCode, KeyEventKind},
    layout::{Alignment, Rect},
    text::{Line, Span},
    widgets::{Block, BorderType, Clear, Paragraph},
};
use unicode_width::UnicodeWidthStr;

use crate::{app::App, editor::UIState, i18n::M, util::center_widget};

fn save_field(app: &mut App) -> (&mut tui_input::Input, &mut Option<usize>) {
    (&mut app.save_input, &mut app.save_anchor)
}

/// Opens the Save File dialog (Ctrl+S), pre-filled with the current file path
/// and the cursor positioned at the end.
pub fn open_save_dialog(app: &mut App) {
    if app.file_info.path.is_empty() {
        crate::beep!();
        app.error(M::ErrFilenameRequired.tr(app.config.lang).to_string());
        return;
    }

    let path = app.file_info.path.clone();
    let cursor = path.chars().count();
    app.save_input = tui_input::Input::new(path).with_cursor(cursor);
    app.save_anchor = None;
    app.hex_view.nibble_pending = None;
    app.state = UIState::DialogSaveFile;
    app.dialog_renderer = Some(dialog_save_draw);
}

/// Resolves a user-entered target path against the current file's parent
/// directory when relative, matching `:w <path>` behavior.
pub fn resolve_save_target(current_path: &str, input_text: &str) -> Option<PathBuf> {
    let trimmed = input_text.trim();
    if trimmed.is_empty() {
        return None;
    }

    let path_input = Path::new(trimmed);
    if path_input.is_absolute() {
        return Some(path_input.to_path_buf());
    }

    let current = Path::new(current_path);
    if let Some(parent) = current.parent()
        && !parent.as_os_str().is_empty()
    {
        return Some(parent.join(path_input));
    }

    Some(path_input.to_path_buf())
}

/// Saves to the current file if `input_text` resolves to the same path, or
/// performs Save As otherwise.
pub fn execute_save(app: &mut App, input_text: &str) -> std::result::Result<(), String> {
    let lang = app.config.lang;
    let Some(target_path) = resolve_save_target(&app.file_info.path, input_text) else {
        return Err(M::ErrFilenameRequired.tr(lang).to_string());
    };

    let orig_path = Path::new(&app.file_info.path);
    let same_file = target_path == orig_path
        || (orig_path.exists()
            && orig_path
                .canonicalize()
                .ok()
                .zip(target_path.canonicalize().ok())
                .is_some_and(|(a, b)| a == b));

    let res = if same_file {
        app.write_to_file()
    } else {
        app.write_to_file_as(&target_path)
    };

    match res {
        Ok(()) => {
            app.persist_annotations();
            Ok(())
        }
        Err(e) => Err(crate::i18n::fill(
            M::ErrSaveError.tr(lang),
            &[&e.to_string()],
        )),
    }
}

pub fn dialog_save_draw(app: &mut App, frame: &mut Frame) {
    let screen = frame.area();
    if screen.width == 0 || screen.height == 0 {
        return;
    }

    let lang = app.config.lang;
    let title_text = M::SaveFileTitle.tr(lang);
    let hint_text = M::SaveFileHint.tr(lang);
    let text_w = UnicodeWidthStr::width(app.save_input.value()) as u16;
    let hint_w = UnicodeWidthStr::width(hint_text) as u16 + 6;
    let desired = (text_w + 8).max(hint_w).max(52);
    let max_w = screen.width.saturating_sub(4).max(24);
    let width = desired.min(max_w).min(screen.width);
    let height = 6u16.min(screen.height);
    let mut area = center_widget(width, height, screen);
    area.y = area.y.saturating_sub(3);

    let dialog_style = app.config.theme.dialog;
    let mut hint_style = dialog_style.patch(app.config.theme.dimmed);
    hint_style.bg = dialog_style.bg;

    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .title(format!(" {} ", title_text))
        .title_alignment(Alignment::Left)
        .style(dialog_style);

    frame.render_widget(Clear, area);
    frame.render_widget(block, area);

    if area.width >= 8 && area.height >= 6 {
        let inner_w = area.width.saturating_sub(2);
        let field_w = (area.width as usize).saturating_sub(6).max(1);
        let cursor_col = app.save_input.visual_cursor();
        let total_w = UnicodeWidthStr::width(app.save_input.value());
        let at_end = cursor_col >= total_w;
        let take = if at_end {
            field_w.saturating_sub(1).max(1)
        } else {
            field_w
        };
        let skip = if cursor_col >= take {
            cursor_col.saturating_sub(take) + usize::from(!at_end)
        } else {
            0
        };

        let window_line = crate::text_field::render_window(
            &app.save_input,
            app.save_anchor,
            skip,
            take,
            dialog_style,
            app.config.theme.highlight,
        );

        let mut spans = Vec::with_capacity(window_line.spans.len() + 3);
        spans.push(Span::styled(" [", dialog_style));
        spans.extend(window_line.spans);
        if at_end && field_w > 1 {
            spans.push(Span::styled(" ", dialog_style));
        }
        spans.push(Span::styled("]", dialog_style));

        frame.render_widget(
            Paragraph::new(Line::from(spans)).style(dialog_style),
            Rect::new(area.x + 1, area.y + 2, inner_w, 1),
        );

        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!("  {}", hint_text),
                hint_style,
            )))
            .style(dialog_style),
            Rect::new(area.x + 1, area.y + 4, inner_w, 1),
        );

        let max_cursor_x = area.x + area.width.saturating_sub(2);
        let cursor_x = (area.x + 3 + cursor_col.saturating_sub(skip) as u16).min(max_cursor_x);
        frame.set_cursor_position((cursor_x, area.y + 2));
    }
}

pub fn dialog_save_events(app: &mut App, event: &Event) -> Result<bool> {
    if let Event::Key(key) = event {
        if key.kind != KeyEventKind::Press {
            return Ok(false);
        }

        match key.code {
            KeyCode::Esc => {
                app.save_anchor = None;
                app.state = UIState::Normal;
                app.dialog_renderer = None;
            }
            KeyCode::Enter => {
                let text = app.save_input.value().to_string();
                match execute_save(app, &text) {
                    Ok(()) => {
                        app.save_anchor = None;
                        app.state = UIState::Normal;
                        app.dialog_renderer = None;
                    }
                    Err(msg) => {
                        crate::beep!();
                        app.error(msg);
                    }
                }
            }
            _ => {
                crate::text_field::handle_key(app, save_field, event);
            }
        }
    }
    Ok(false)
}

#[cfg(test)]
mod save_dialog_tests {
    use super::*;
    use ratatui::crossterm::event::{KeyEvent, KeyModifiers};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn make_temp_file(label: &str, bytes: &[u8]) -> (PathBuf, PathBuf) {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "dezes_save_dialog_{}_{}_{}",
            label,
            std::process::id(),
            id
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let file = dir.join("sample.bin");
        std::fs::write(&file, bytes).expect("write temp file");
        (dir, file)
    }

    fn key_event(code: KeyCode, modifiers: KeyModifiers) -> Event {
        Event::Key(KeyEvent::new(code, modifiers))
    }

    #[test]
    fn ctrl_s_opens_dialog_with_current_file_path_and_cursor_at_end() {
        let (dir, file) = make_temp_file("open", b"ABCD");
        let mut app = App::new();
        app.config.database = false;
        app.load_file(file.to_str().unwrap(), 0, false).unwrap();

        let _ = crate::events::dispatch_event(
            &mut app,
            key_event(KeyCode::Char('s'), KeyModifiers::CONTROL),
        );

        assert_eq!(app.state, UIState::DialogSaveFile);
        assert_eq!(app.save_input.value(), file.to_str().unwrap());
        assert_eq!(app.save_input.cursor(), file.to_str().unwrap().chars().count());
        assert!(app.dialog_renderer.is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn enter_without_change_saves_in_place_and_closes() {
        let (dir, file) = make_temp_file("inplace", b"ABCD");
        let mut app = App::new();
        app.config.database = false;
        app.load_file(file.to_str().unwrap(), 0, false).unwrap();
        crate::hex::edit::record_edit(&mut app, 0, b'Z');

        open_save_dialog(&mut app);
        let _ = dialog_save_events(&mut app, &key_event(KeyCode::Enter, KeyModifiers::NONE));

        assert_eq!(app.state, UIState::Normal);
        assert!(app.dialog_renderer.is_none());
        assert_eq!(std::fs::read(&file).unwrap(), b"ZBCD");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn enter_with_new_relative_filename_saves_as_in_same_dir() {
        let (dir, file) = make_temp_file("saveas", b"ABCD");
        let mut app = App::new();
        app.config.database = false;
        app.load_file(file.to_str().unwrap(), 0, false).unwrap();
        crate::hex::edit::record_edit(&mut app, 1, b'X');

        open_save_dialog(&mut app);
        app.save_input = tui_input::Input::new("copy.bin".to_string()).with_cursor(8);
        let _ = dialog_save_events(&mut app, &key_event(KeyCode::Enter, KeyModifiers::NONE));

        assert_eq!(app.state, UIState::Normal);
        assert_eq!(std::fs::read(&file).unwrap(), b"ABCD");
        assert_eq!(std::fs::read(dir.join("copy.bin")).unwrap(), b"AXCD");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn esc_cancels_without_writing_to_disk() {
        let (dir, file) = make_temp_file("cancel", b"ABCD");
        let mut app = App::new();
        app.config.database = false;
        app.load_file(file.to_str().unwrap(), 0, false).unwrap();
        crate::hex::edit::record_edit(&mut app, 0, b'Q');

        open_save_dialog(&mut app);
        let _ = dialog_save_events(&mut app, &key_event(KeyCode::Esc, KeyModifiers::NONE));

        assert_eq!(app.state, UIState::Normal);
        assert!(app.dialog_renderer.is_none());
        assert_eq!(std::fs::read(&file).unwrap(), b"ABCD");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_input_reports_error_and_stays_open() {
        let (dir, file) = make_temp_file("empty", b"ABCD");
        let mut app = App::new();
        app.config.database = false;
        app.load_file(file.to_str().unwrap(), 0, false).unwrap();

        open_save_dialog(&mut app);
        app.save_input = tui_input::Input::new("   ".to_string());
        let _ = dialog_save_events(&mut app, &key_event(KeyCode::Enter, KeyModifiers::NONE));

        assert_eq!(app.state, UIState::DialogSaveFile);
        assert!(app.dialog_renderer.is_some());
        assert!(app.status_error.is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
