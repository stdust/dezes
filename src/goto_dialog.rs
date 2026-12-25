use ratatui::{
    Frame,
    crossterm::event::{Event, KeyCode, KeyModifiers},
    layout::Alignment,
    widgets::{Block, Clear, Paragraph},
};
use std::io::Result;
use crate::{app::App, editor::UIState, util::center_widget};

#[derive(Copy, Clone, Debug, PartialEq, Eq, Default)]
pub enum GotoMode {
    #[default]
    Auto,
    Rva,
    Offset,
}

impl GotoMode {
    pub fn next(self) -> Self {
        match self {
            GotoMode::Auto => GotoMode::Rva,
            GotoMode::Rva => GotoMode::Offset,
            GotoMode::Offset => GotoMode::Auto,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            GotoMode::Auto => GotoMode::Offset,
            GotoMode::Rva => GotoMode::Auto,
            GotoMode::Offset => GotoMode::Rva,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            GotoMode::Auto => "Auto",
            GotoMode::Rva => "RVA",
            GotoMode::Offset => "Offset",
        }
    }
}

fn safe_slice_parts(text: &str, start_pos: usize, end_pos: usize) -> (&str, &str, &str) {
    let char_indices: Vec<usize> = text.char_indices().map(|(idx, _)| idx).collect();
    let total_chars = char_indices.len();

    let s = start_pos.min(end_pos).min(total_chars);
    let e = start_pos.max(end_pos).min(total_chars);

    let b_start = if s < total_chars { char_indices[s] } else { text.len() };
    let b_end = if e < total_chars { char_indices[e] } else { text.len() };

    (&text[..b_start], &text[b_start..b_end], &text[b_end..])
}

pub fn dialog_goto_draw(app: &mut App, frame: &mut Frame) {
    let width = 36.min(frame.area().width.saturating_sub(4)).max(28);
    let height = 3;
    let mut dialog_area = center_widget(width, height, frame.area());
    dialog_area.y = dialog_area.y.saturating_sub(4);

    frame.render_widget(Clear, dialog_area);

    let input_text = app.goto_input.value();
    let cursor_pos = app.goto_input.cursor();

    let title = format!(
        " {} [{}] (Tab) ",
        crate::i18n::M::GotoTitle.tr(app.config.lang).trim(),
        app.goto_mode.label()
    );

    let paragraph = if app.goto_selection_all && !input_text.is_empty() {
        use ratatui::text::{Line, Span};
        let line = Line::from(vec![
            Span::styled(input_text.to_string(), app.config.theme.highlight),
        ]);
        Paragraph::new(line)
            .style(app.config.theme.dialog)
            .block(
                Block::bordered()
                    .title(title)
                    .title_alignment(Alignment::Center),
            )
    } else if let Some(anchor) = app.goto_selection_anchor {
        use ratatui::text::{Line, Span};
        let (before, selected, after) = safe_slice_parts(input_text, anchor, cursor_pos);

        let line = Line::from(vec![
            Span::styled(before.to_string(), app.config.theme.dialog),
            Span::styled(selected.to_string(), app.config.theme.highlight),
            Span::styled(after.to_string(), app.config.theme.dialog),
        ]);
        Paragraph::new(line)
            .style(app.config.theme.dialog)
            .block(
                Block::bordered()
                    .title(title)
                    .title_alignment(Alignment::Center),
            )
    } else {
        Paragraph::new(input_text.to_string())
            .style(app.config.theme.dialog)
            .block(
                Block::bordered()
                    .title(title)
                    .title_alignment(Alignment::Center),
            )
    };

    frame.render_widget(paragraph, dialog_area);

    let cursor_x = dialog_area.x + 1 + app.goto_input.visual_cursor() as u16;
    let cursor_y = dialog_area.y + 1;
    if cursor_x < dialog_area.x + dialog_area.width - 1 {
        frame.set_cursor_position((cursor_x, cursor_y));
    }
}

pub fn dialog_goto_events(app: &mut App, event: &Event) -> Result<bool> {
    if let Event::Key(key) = event {
        if key.kind != ratatui::crossterm::event::KeyEventKind::Press {
            return Ok(false);
        }

        let is_shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let is_ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

        // Ctrl+C: Copy selected or full text to clipboard
        if is_ctrl && (key.code == KeyCode::Char('c') || key.code == KeyCode::Char('C')) {
            let input_val = app.goto_input.value();
            let text_to_copy = if app.goto_selection_all {
                input_val.to_string()
            } else if let Some(anchor) = app.goto_selection_anchor {
                let cursor = app.goto_input.cursor();
                let (_, selected, _) = safe_slice_parts(input_val, anchor, cursor);
                selected.to_string()
            } else {
                input_val.to_string()
            };

            if !text_to_copy.is_empty()
                && let Ok(cb) = &mut app.clipboard
            {
                let _ = cb.set_text(text_to_copy);
                App::log(app, "Copied address text to clipboard".to_string());
            }
            return Ok(false);
        }

        // Ctrl+A: Select all text
        if is_ctrl && (key.code == KeyCode::Char('a') || key.code == KeyCode::Char('A')) {
            app.goto_selection_all = true;
            app.goto_selection_anchor = None;
            return Ok(false);
        }

        // Ctrl+V: Paste text from clipboard
        if is_ctrl && (key.code == KeyCode::Char('v') || key.code == KeyCode::Char('V'))
            && let Ok(cb) = &mut app.clipboard
            && let Ok(pasted) = cb.get_text()
        {
            let clean_pasted = pasted.trim().replace(['\n', '\r'], "");
            let pasted_char_cnt = clean_pasted.chars().count();
            if app.goto_selection_all {
                app.goto_selection_all = false;
                app.goto_selection_anchor = None;
                app.goto_input = tui_input::Input::new(clean_pasted);
            } else if let Some(anchor) = app.goto_selection_anchor {
                let cursor = app.goto_input.cursor();
                let val = app.goto_input.value();
                let (before, _, after) = safe_slice_parts(val, anchor, cursor);
                let before_char_cnt = before.chars().count();
                let mut new_val = String::new();
                new_val.push_str(before);
                new_val.push_str(&clean_pasted);
                new_val.push_str(after);
                let new_cursor = before_char_cnt + pasted_char_cnt;
                app.goto_selection_anchor = None;
                app.goto_input = tui_input::Input::new(new_val).with_cursor(new_cursor);
            } else {
                let cursor = app.goto_input.cursor();
                let val = app.goto_input.value();
                let (before, _, after) = safe_slice_parts(val, cursor, cursor);
                let before_char_cnt = before.chars().count();
                let mut new_val = String::new();
                new_val.push_str(before);
                new_val.push_str(&clean_pasted);
                new_val.push_str(after);
                let new_cursor = before_char_cnt + pasted_char_cnt;
                app.goto_input = tui_input::Input::new(new_val).with_cursor(new_cursor);
            }
            return Ok(false);
        }

        // Handle Shift + Left / Right / Home / End selection only (do not clear
        // `goto_selection_all` for shifted characters like A-F, '+', or ':').
        if is_shift
            && matches!(
                key.code,
                KeyCode::Left | KeyCode::Right | KeyCode::Home | KeyCode::End
            )
        {
            let cursor = app.goto_input.cursor();
            let val_char_len = app.goto_input.value().chars().count();
            app.goto_selection_anchor.get_or_insert(cursor);
            app.goto_selection_all = false;

            match key.code {
                KeyCode::Left => {
                    let new_cursor = cursor.saturating_sub(1);
                    app.goto_input = tui_input::Input::new(app.goto_input.value().to_string()).with_cursor(new_cursor);
                    return Ok(false);
                }
                KeyCode::Right => {
                    let new_cursor = (cursor + 1).min(val_char_len);
                    app.goto_input = tui_input::Input::new(app.goto_input.value().to_string()).with_cursor(new_cursor);
                    return Ok(false);
                }
                KeyCode::Home => {
                    app.goto_input = tui_input::Input::new(app.goto_input.value().to_string()).with_cursor(0);
                    return Ok(false);
                }
                KeyCode::End => {
                    app.goto_input = tui_input::Input::new(app.goto_input.value().to_string()).with_cursor(val_char_len);
                    return Ok(false);
                }
                _ => {}
            }
        }

        match key.code {
            KeyCode::Esc => {
                app.goto_selection_all = false;
                app.goto_selection_anchor = None;
                app.goto_history.reset_nav();
                app.state = UIState::Normal;
                app.dialog_renderer = None;
            }
            KeyCode::Up if is_ctrl || key.modifiers.is_empty() => {
                app.goto_selection_all = false;
                app.goto_selection_anchor = None;
                let cur = app.goto_input.value().to_string();
                if let Some(val) = app.goto_history.navigate_up(&cur) {
                    let cur_len = val.chars().count();
                    app.goto_input = tui_input::Input::new(val).with_cursor(cur_len);
                }
                return Ok(false);
            }
            KeyCode::Down if is_ctrl || key.modifiers.is_empty() => {
                app.goto_selection_all = false;
                app.goto_selection_anchor = None;
                let cur = app.goto_input.value().to_string();
                if let Some(val) = app.goto_history.navigate_down(&cur) {
                    let cur_len = val.chars().count();
                    app.goto_input = tui_input::Input::new(val).with_cursor(cur_len);
                }
                return Ok(false);
            }
            KeyCode::Tab => {
                app.goto_mode = app.goto_mode.next();
                return Ok(false);
            }
            KeyCode::BackTab => {
                app.goto_mode = app.goto_mode.prev();
                return Ok(false);
            }
            KeyCode::Enter => {
                app.goto_selection_all = false;
                app.goto_selection_anchor = None;
                let raw_input = app.goto_input.value().trim();
                if raw_input.is_empty() {
                    return Ok(false);
                }
                app.goto_history.push(raw_input.to_string());
                match crate::commands::resolve_goto_target(app, raw_input, app.goto_mode) {
                    Ok((target_offset, desc)) => {
                        app.goto(target_offset);
                        App::log(app, format!("Jumped to {}", desc));
                        app.state = UIState::Normal;
                        app.dialog_renderer = None;
                    }
                    Err(err_msg) => {
                        crate::beep!();
                        app.error(err_msg);
                    }
                }
            }
            KeyCode::Home => {
                app.goto_selection_all = false;
                app.goto_selection_anchor = None;
                app.goto_input = tui_input::Input::new(app.goto_input.value().to_string()).with_cursor(0);
            }
            KeyCode::End => {
                app.goto_selection_all = false;
                app.goto_selection_anchor = None;
                let val_char_len = app.goto_input.value().chars().count();
                app.goto_input = tui_input::Input::new(app.goto_input.value().to_string()).with_cursor(val_char_len);
            }
            KeyCode::Left => {
                app.goto_selection_all = false;
                app.goto_selection_anchor = None;
                tui_input::backend::crossterm::EventHandler::handle_event(&mut app.goto_input, event);
            }
            KeyCode::Right => {
                app.goto_selection_all = false;
                app.goto_selection_anchor = None;
                tui_input::backend::crossterm::EventHandler::handle_event(&mut app.goto_input, event);
            }
            KeyCode::Char(c) if app.goto_selection_all && !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => {
                app.goto_selection_all = false;
                app.goto_selection_anchor = None;
                app.goto_input = tui_input::Input::new(c.to_string());
            }
            KeyCode::Char(c) if app.goto_selection_anchor.is_some() && app.goto_selection_anchor != Some(app.goto_input.cursor()) && !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => {
                if let Some(anchor) = app.goto_selection_anchor {
                    let cursor = app.goto_input.cursor();
                    let val = app.goto_input.value();
                    let (before, _, after) = safe_slice_parts(val, anchor, cursor);
                    let before_char_cnt = before.chars().count();
                    let mut new_val = String::new();
                    new_val.push_str(before);
                    new_val.push(c);
                    new_val.push_str(after);
                    app.goto_selection_anchor = None;
                    app.goto_input = tui_input::Input::new(new_val).with_cursor(before_char_cnt + 1);
                }
            }
            KeyCode::Backspace | KeyCode::Delete if app.goto_selection_all => {
                app.goto_selection_all = false;
                app.goto_selection_anchor = None;
                app.goto_input = tui_input::Input::default();
            }
            KeyCode::Backspace | KeyCode::Delete if app.goto_selection_anchor.is_some() && app.goto_selection_anchor != Some(app.goto_input.cursor()) => {
                if let Some(anchor) = app.goto_selection_anchor {
                    let cursor = app.goto_input.cursor();
                    let val = app.goto_input.value();
                    let (before, _, after) = safe_slice_parts(val, anchor, cursor);
                    let before_char_cnt = before.chars().count();
                    let mut new_val = String::new();
                    new_val.push_str(before);
                    new_val.push_str(after);
                    app.goto_selection_anchor = None;
                    app.goto_input = tui_input::Input::new(new_val).with_cursor(before_char_cnt);
                }
            }
            _ => {
                if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) {
                    if app.goto_selection_all {
                        app.goto_selection_all = false;
                    }
                    if app.goto_selection_anchor.is_some() {
                        app.goto_selection_anchor = None;
                    }
                }
                tui_input::backend::crossterm::EventHandler::handle_event(&mut app.goto_input, event);
            }
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::{KeyEvent, KeyEventKind, KeyEventState};

    fn make_key_event(code: KeyCode) -> Event {
        Event::Key(KeyEvent {
            code,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        })
    }

    #[test]
    fn test_goto_dialog_history_up_down() {
        let mut app = App::new();
        app.goto_history.push("0x1000".to_string());
        app.goto_history.push("0x2000".to_string());

        app.goto_input = tui_input::Input::new("0x3000".to_string());

        // 1st Up: 0x2000 (latest)
        let _ = dialog_goto_events(&mut app, &make_key_event(KeyCode::Up));
        assert_eq!(app.goto_input.value(), "0x2000");

        // 2nd Up: 0x1000 (older)
        let _ = dialog_goto_events(&mut app, &make_key_event(KeyCode::Up));
        assert_eq!(app.goto_input.value(), "0x1000");

        // 1st Down: 0x2000 (newer)
        let _ = dialog_goto_events(&mut app, &make_key_event(KeyCode::Down));
        assert_eq!(app.goto_input.value(), "0x2000");

        // 2nd Down: 0x3000 (draft restored)
        let _ = dialog_goto_events(&mut app, &make_key_event(KeyCode::Down));
        assert_eq!(app.goto_input.value(), "0x3000");

        // Down from draft also brings up latest (0x2000)
        let _ = dialog_goto_events(&mut app, &make_key_event(KeyCode::Down));
        assert_eq!(app.goto_input.value(), "0x2000");

        // Ctrl+Up and Ctrl+Down also navigate history
        let ctrl_up = Event::Key(KeyEvent {
            code: KeyCode::Up,
            modifiers: KeyModifiers::CONTROL,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        });
        let ctrl_down = Event::Key(KeyEvent {
            code: KeyCode::Down,
            modifiers: KeyModifiers::CONTROL,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        });
        let _ = dialog_goto_events(&mut app, &ctrl_up);
        assert_eq!(app.goto_input.value(), "0x1000");
        let _ = dialog_goto_events(&mut app, &ctrl_down);
        assert_eq!(app.goto_input.value(), "0x2000");
    }

    #[test]
    fn test_goto_mode_toggle_tab() {
        let mut app = App::new();
        assert_eq!(app.goto_mode, GotoMode::Auto);

        let tab = Event::Key(KeyEvent {
            code: KeyCode::Tab,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        });
        let backtab = Event::Key(KeyEvent {
            code: KeyCode::BackTab,
            modifiers: KeyModifiers::SHIFT,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        });

        let _ = dialog_goto_events(&mut app, &tab);
        assert_eq!(app.goto_mode, GotoMode::Rva);

        let _ = dialog_goto_events(&mut app, &tab);
        assert_eq!(app.goto_mode, GotoMode::Offset);

        let _ = dialog_goto_events(&mut app, &tab);
        assert_eq!(app.goto_mode, GotoMode::Auto);

        let _ = dialog_goto_events(&mut app, &backtab);
        assert_eq!(app.goto_mode, GotoMode::Offset);
    }
}
