use std::io::Result;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::{
    app::App,
    beep,
    commands::{self, Commands},
    diff::DiffPaneId,
    editor::{EditingTarget, UIState},
    global,
    hex,
    i18n::M,
};

fn open_diff_goto(app: &mut App) {
    let hex_has_selection = app.hex_view.selection.start != app.hex_view.selection.end;
    let addr_str = if hex_has_selection {
        let start = app.hex_view.selection.start.min(app.hex_view.selection.end);
        let end = app.hex_view.selection.start.max(app.hex_view.selection.end);
        let len = end.saturating_add(1).saturating_sub(start).min(8);
        let mut val: u64 = 0;
        for i in 0..len {
            if let Some(b) = app.read_u8(start + i) {
                val |= (b as u64) << (i * 8);
            }
        }
        format!("{:X}", val)
    } else {
        format!("{:X}", app.hex_view.offset)
    };
    app.state = UIState::DialogGoto;
    app.goto_input = tui_input::Input::new(addr_str);
    app.goto_selection_all = true;
    app.goto_selection_anchor = None;
    app.goto_history.reset_nav();
    app.dialog_renderer = Some(crate::goto_dialog::dialog_goto_draw);
}

fn perform_undo(app: &mut App) {
    if app.hex_view.selection.start != app.hex_view.selection.end {
        let count = hex::edit::revert_range(
            app,
            app.hex_view.selection.start,
            app.hex_view.selection.end,
        );
        if count > 0 {
            App::log(app, format!("Reverted {} changed byte(s) in selected block", count));
        } else {
            beep!();
        }
    } else {
        let mut undid = false;
        while let Some(ofs) = app.hex_view.changed_history.pop() {
            if let Some(val) = app.hex_view.changed_bytes.remove(&ofs) {
                app.hex_view.redo_history.push((ofs, val));
                app.view_generation = app.view_generation.wrapping_add(1);
                App::log(app, format!("Undid change at offset 0x{:X}", ofs));
                undid = true;
                break;
            }
        }
        if !undid {
            beep!();
        }
    }
}

fn perform_redo(app: &mut App) {
    if let Some((ofs, val)) = app.hex_view.redo_history.pop() {
        hex::edit::record_edit_redo(app, ofs, val);
        App::log(app, format!("Redid change at offset 0x{:X}", ofs));
    } else {
        beep!();
    }
}

fn copy_selection_or_byte(app: &mut App) {
    if app.hex_view.selection.start == app.hex_view.selection.end {
        let ofs = app.hex_view.offset;
        if let Some(b) = app.read_u8(ofs) {
            let (text, what) = match app.hex_view.editing_target {
                EditingTarget::Hex => (format!("{:02X}", b), "1 hex byte".to_string()),
                EditingTarget::Enc1 => {
                    let ch = if b.is_ascii_graphic() || b == b' ' {
                        (b as char).to_string()
                    } else {
                        format!("{:02X}", b)
                    };
                    (ch, format!("1 byte as {}", app.text_view.table.name()))
                }
                EditingTarget::Enc2 => {
                    let ch = if b.is_ascii_graphic() || b == b' ' {
                        (b as char).to_string()
                    } else {
                        format!("{:02X}", b)
                    };
                    (ch, format!("1 byte as {}", app.hex_view.get_enc2_table().name()))
                }
            };
            app.copy_to_clipboard(text, what);
        } else {
            beep!();
        }
        return;
    }

    let s = hex::selection::format_selection_for_target(app);
    let what = match app.hex_view.selection_target {
        EditingTarget::Hex => "hex bytes".to_string(),
        EditingTarget::Enc1 => format!("{} text", app.text_view.table.name()),
        EditingTarget::Enc2 => format!("{} text", app.hex_view.get_enc2_table().name()),
    };
    app.copy_to_clipboard(s, format!("selection as {}", what));
}

fn paste_clipboard_bytes(app: &mut App) {
    let Some(text) = app
        .clipboard
        .as_mut()
        .ok()
        .and_then(|c| c.get_text().ok())
    else {
        beep!();
        return;
    };

    let bytes = match app.hex_view.editing_target {
        EditingTarget::Enc1 => crate::util::encode_text(&text, app.text_view.table),
        EditingTarget::Enc2 => crate::util::encode_text(&text, app.hex_view.get_enc2_table()),
        EditingTarget::Hex => hex::events::parse_hex_or_text_bytes(&text, app.text_view.table),
    };
    if bytes.is_empty() {
        beep!();
        return;
    }

    let start_ofs = app.hex_view.offset;
    let filesize = app.file_info.buffer_len();
    let mut count = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        let target_ofs = start_ofs + i;
        if target_ofs >= filesize {
            break;
        }
        hex::edit::record_edit(app, target_ofs, b);
        count += 1;
    }

    if count > 0 {
        app.diff_move_synced(count as isize, false);
        App::log(app, format!("Pasted {} byte(s) from clipboard at 0x{:X}", count, start_ofs));
    } else {
        beep!();
    }
}

/// Handles keys common to Normal, HexSelection, and Edit modes in Diff View.
/// Returns `Ok(true)` if the key was consumed.
fn handle_common_diff_keys(app: &mut App, key: KeyEvent) -> Result<bool> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let bpl = app.config.hex_mode_bytes_per_line.max(1);
    let lang = app.config.lang;

    // Tab / Shift+Tab: cycle focus Top Hex -> Top Enc1 [-> Top Enc2] -> Bottom Hex -> Bottom Enc1 [-> Bottom Enc2]
    if matches!(key.code, KeyCode::Tab | KeyCode::BackTab) {
        let forward = key.code == KeyCode::Tab && !shift;
        app.diff_cycle_focus(forward);
        if app.state == UIState::HexSelection {
            app.state = UIState::Normal;
        }
        if let Some(diff) = app.diff_view.as_ref() {
            let pane_name = match diff.active_pane {
                DiffPaneId::Top => "TOP",
                DiffPaneId::Bottom => "BOT",
            };
            let target_name = match app.hex_view.editing_target {
                EditingTarget::Hex => "HEX",
                EditingTarget::Enc1 => app.text_view.table.name(),
                EditingTarget::Enc2 => app.hex_view.get_enc2_table().name(),
            };
            App::log(app, format!("Diff focus: {} [{}]", pane_name, target_name));
        }
        return Ok(true);
    }

    // Ctrl+U: Swap Top <-> Bottom panes
    if ctrl && !alt && matches!(key.code, KeyCode::Char('u') | KeyCode::Char('U')) {
        app.diff_swap_panes();
        let msg = M::DiffSwapped.tr(lang).to_string();
        App::log(app, msg.clone());
        app.info(msg);
        return Ok(true);
    }

    // Ctrl+[: Close Top pane -> single-pane Hex View with Bottom file
    // Also accept Ctrl+Esc for VT terminals that emit 0x1B with CONTROL modifier.
    if ctrl && !alt && matches!(key.code, KeyCode::Char('[') | KeyCode::Esc) {
        app.diff_close_pane(DiffPaneId::Top);
        return Ok(true);
    }

    // Ctrl+]: Close Bottom pane -> single-pane Hex View with Top file
    if ctrl && !alt && key.code == KeyCode::Char(']') {
        app.diff_close_pane(DiffPaneId::Bottom);
        return Ok(true);
    }

    // Ctrl+S: Open Save File dialog (pre-filled with active pane path;
    // unchanged path saves all modified panes, changed path saves active pane as new file)
    if ctrl && !alt && matches!(key.code, KeyCode::Char('s') | KeyCode::Char('S')) {
        global::save::open_save_dialog(app);
        return Ok(true);
    }

    // Ctrl+F3 / Ctrl+Shift+F3: Next / Previous Find Pattern match in active pane
    if key.code == KeyCode::F(3) && ctrl && !alt {
        crate::hex::search::goto_adjacent_match(app, !shift);
        return Ok(true);
    }

    // F3 / Shift+F3: Jump to next / previous difference (Alt+F3 is revert byte)
    if key.code == KeyCode::F(3) && !alt && !ctrl {
        let found = if shift {
            app.diff_find_prev_diff()
        } else {
            app.diff_find_next_diff()
        };
        if found.is_none() {
            let msg = if shift {
                M::DiffNoPrev.tr(lang).to_string()
            } else {
                M::DiffNoNext.tr(lang).to_string()
            };
            app.info(msg);
            beep!();
        }
        return Ok(true);
    }

    // Alt+F3: Revert byte under cursor in active pane
    if key.code == KeyCode::F(3) && alt {
        let ofs = app.hex_view.offset;
        if let Some(val) = app.hex_view.changed_bytes.remove(&ofs) {
            app.hex_view.changed_history.retain(|&o| o != ofs);
            app.hex_view.redo_history.push((ofs, val));
            app.view_generation = app.view_generation.wrapping_add(1);
            app.diff_move_synced(1, false);
            App::log(app, format!("Reverted byte at offset 0x{:X} to its original value", ofs));
        } else {
            beep!();
        }
        return Ok(true);
    }

    // Ctrl+Arrow / Ctrl+PageUp/PageDown: scroll BOTTOM pane only (Top stays fixed)
    if ctrl && !alt {
        let page_bytes = app
            .diff_view
            .as_ref()
            .map(|d| d.pane_rows.max(1) * bpl)
            .unwrap_or(bpl);
        let delta = match key.code {
            KeyCode::Down => Some(bpl as isize),
            KeyCode::Up => Some(-(bpl as isize)),
            KeyCode::Right => Some(1),
            KeyCode::Left => Some(-1),
            KeyCode::PageDown => Some(page_bytes as isize),
            KeyCode::PageUp => Some(-(page_bytes as isize)),
            _ => None,
        };
        if let Some(d) = delta {
            app.diff_scroll_pane(DiffPaneId::Bottom, d);
            return Ok(true);
        }
    }

    // Alt+Arrow / Alt+PageUp/PageDown: scroll TOP pane only (Bottom stays fixed)
    if alt && !ctrl {
        let page_bytes = app
            .diff_view
            .as_ref()
            .map(|d| d.pane_rows.max(1) * bpl)
            .unwrap_or(bpl);
        let delta = match key.code {
            KeyCode::Down => Some(bpl as isize),
            KeyCode::Up => Some(-(bpl as isize)),
            KeyCode::Right => Some(1),
            KeyCode::Left => Some(-1),
            KeyCode::PageDown => Some(page_bytes as isize),
            KeyCode::PageUp => Some(-(page_bytes as isize)),
            _ => None,
        };
        if let Some(d) = delta {
            app.diff_scroll_pane(DiffPaneId::Top, d);
            return Ok(true);
        }
    }

    // Synchronized movement keys (Shift extends block selection on active pane!)
    if !alt {
        let page_bytes = app
            .diff_view
            .as_ref()
            .map(|d| d.pane_rows.max(1) * bpl)
            .unwrap_or(bpl);
        match key.code {
            KeyCode::Left if !ctrl => {
                app.diff_move_synced(-1, shift);
                return Ok(true);
            }
            KeyCode::Right if !ctrl => {
                app.diff_move_synced(1, shift);
                return Ok(true);
            }
            KeyCode::Up if !ctrl => {
                app.diff_move_synced(-(bpl as isize), shift);
                return Ok(true);
            }
            KeyCode::Down if !ctrl => {
                app.diff_move_synced(bpl as isize, shift);
                return Ok(true);
            }
            KeyCode::PageUp if !ctrl => {
                app.diff_move_synced(-(page_bytes as isize), shift);
                return Ok(true);
            }
            KeyCode::PageDown if !ctrl => {
                app.diff_move_synced(page_bytes as isize, shift);
                return Ok(true);
            }
            KeyCode::Home => {
                if ctrl {
                    app.diff_goto_start(shift);
                } else {
                    app.diff_move_to_line_boundary(false, shift);
                }
                return Ok(true);
            }
            KeyCode::End => {
                if ctrl {
                    app.diff_goto_end(shift);
                } else {
                    app.diff_move_to_line_boundary(true, shift);
                }
                return Ok(true);
            }
            _ => {}
        }
    }

    // Ctrl+Z: Undo / revert selection on active pane
    if ctrl && !alt && matches!(key.code, KeyCode::Char('z') | KeyCode::Char('Z')) {
        perform_undo(app);
        return Ok(true);
    }

    // Ctrl+Y: Redo on active pane
    if ctrl && !alt && matches!(key.code, KeyCode::Char('y') | KeyCode::Char('Y')) {
        perform_redo(app);
        return Ok(true);
    }

    // Ctrl+E: Edit Data dialog (works in Normal, Selection, and Edit modes)
    if ctrl && !alt && matches!(key.code, KeyCode::Char('e') | KeyCode::Char('E')) {
        hex::edit_dialog::open_edit_dialog(app);
        return Ok(true);
    }

    // Ctrl+K: Modify Block dialog
    if ctrl && !alt && matches!(key.code, KeyCode::Char('k') | KeyCode::Char('K')) {
        app.state = UIState::DialogModifyBlock;
        app.dialog_renderer = Some(hex::modify_dialog::draw_modify_dialog);
        app.hex_view.modify_dialog.reset();
        return Ok(true);
    }

    // Ctrl+B: Find Pattern dialog
    if ctrl && !alt && matches!(key.code, KeyCode::Char('b') | KeyCode::Char('B')) {
        app.state = UIState::DialogFindPattern;
        app.hex_view.find_dialog.reset();
        app.dialog_renderer = Some(hex::find_dialog::draw_find_dialog);
        return Ok(true);
    }

    // Ctrl+H: Replace Pattern dialog
    if ctrl && !alt && matches!(key.code, KeyCode::Char('h') | KeyCode::Char('H')) {
        app.state = UIState::DialogReplacePattern;
        app.hex_view.replace_dialog = hex::replace_dialog::ReplaceDialog::new();
        return Ok(true);
    }

    // Ctrl+P: Patches dialog
    if ctrl && !alt && matches!(key.code, KeyCode::Char('p') | KeyCode::Char('P')) {
        hex::patches_dialog::open_patches_dialog(app);
        return Ok(true);
    }

    // Ctrl+D: Quick add bookmark at cursor
    if ctrl && !alt && matches!(key.code, KeyCode::Char('d') | KeyCode::Char('D')) {
        hex::bookmark::open_add_bookmark_dialog(app, app.hex_view.offset);
        return Ok(true);
    }

    // Ctrl+X: Copy active pane offset to clipboard
    if ctrl && !alt && matches!(key.code, KeyCode::Char('x') | KeyCode::Char('X')) {
        let addr_hex = format!("{:X}", app.hex_view.offset);
        app.copy_to_clipboard(addr_hex.clone(), format!("address 0x{}", addr_hex));
        return Ok(true);
    }

    // F6: Strings list (and in-place string editing via F4) on active pane
    if key.code == KeyCode::F(6) && !alt {
        Commands::strings(app);
        return Ok(true);
    }

    // F12: Save all modified files and quit
    if key.code == KeyCode::F(12) && !alt {
        match app.write_to_file() {
            Ok(()) => {
                app.running = false;
            }
            Err(e) => {
                let message = crate::i18n::fill(
                    M::ErrSaveFailedQuit.tr(lang),
                    &[&e.to_string()],
                );
                app.error(message);
            }
        }
        return Ok(true);
    }

    // F1 / Alt+F1
    if key.code == KeyCode::F(1) {
        if alt {
            app.open_drive_dialog();
        } else {
            app.state = UIState::DialogHelp;
            app.dialog_renderer = Some(hex::help::dialog_help_draw);
        }
        return Ok(true);
    }

    // F8: Reload both files
    if key.code == KeyCode::F(8) && !alt {
        if app.diff_has_unsaved_edits() {
            app.state = UIState::DialogConfirmReload;
            app.dialog_renderer = Some(global::events::dialog_confirm_reload_draw);
        } else if let Err(e) = app.reload_file() {
            app.error(format!("Failed to reload: {}", e));
        }
        return Ok(true);
    }

    // Ctrl+F9: Open Compare File dialog (replace inactive pane with selected file)
    if key.code == KeyCode::F(9) && ctrl {
        app.open_compare_file_dialog();
        return Ok(true);
    }

    // F9 / Ctrl+O: Open file dialog
    if key.code == KeyCode::F(9) || (ctrl && matches!(key.code, KeyCode::Char('o') | KeyCode::Char('O'))) {
        app.open_file_dialog();
        return Ok(true);
    }

    // F10: About dialog
    if key.code == KeyCode::F(10) {
        app.open_about_dialog();
        return Ok(true);
    }

    // Ctrl+G: Goto offset
    if ctrl && !alt && matches!(key.code, KeyCode::Char('g') | KeyCode::Char('G')) {
        open_diff_goto(app);
        return Ok(true);
    }

    // Alt+E / Alt+Shift+E: Encoding 1 / Encoding 2 selector
    if alt && matches!(key.code, KeyCode::Char('e') | KeyCode::Char('E')) {
        if shift || key.code == KeyCode::Char('E') {
            crate::text::dialog_encoding::open_encoding2_dialog(app);
        } else {
            crate::text::dialog_encoding::open_encoding_dialog(app);
        }
        return Ok(true);
    }

    // Alt+L: Log window
    if alt && matches!(key.code, KeyCode::Char('l') | KeyCode::Char('L')) {
        global::log::open_log_dialog(app);
        return Ok(true);
    }

    // Alt+B: Bookmarks dialog
    if alt && matches!(key.code, KeyCode::Char('b') | KeyCode::Char('B')) {
        hex::bookmark::open_bookmarks_dialog(app);
        return Ok(true);
    }

    // Alt+N: Names / Comments dialog
    if alt && matches!(key.code, KeyCode::Char('n') | KeyCode::Char('N')) {
        app.state = UIState::DialogNames;
        app.dialog_renderer = Some(hex::names::dialog_names_draw);
        if app.hex_view.names_list_state.selected().is_none() {
            app.hex_view.names_list_state.select_first();
        }
        return Ok(true);
    }

    // Alt+H: Toggle byte value highlight
    if alt && matches!(key.code, KeyCode::Char('h') | KeyCode::Char('H')) {
        if let Some(b) = app.read_u8(app.hex_view.offset) {
            if app.hex_view.highlights.contains(&b) {
                app.hex_view.highlights.remove(&b);
            } else {
                app.hex_view.highlights.insert(b);
            }
        }
        return Ok(true);
    }

    // Alt+M: Color selected block (or recolor block at cursor)
    if alt && matches!(key.code, KeyCode::Char('m') | KeyCode::Char('M')) {
        hex::selection::color_block_at_cursor(app);
        app.hex_view.selection.clear();
        app.hex_view.shift_anchor = None;
        if app.state == UIState::HexSelection {
            app.state = UIState::Normal;
        }
        return Ok(true);
    }

    // Alt+Backspace: Undo / revert selection
    if alt && key.code == KeyCode::Backspace {
        perform_undo(app);
        return Ok(true);
    }

    Ok(false)
}

pub fn diff_normal_events(app: &mut App, key: KeyEvent) -> Result<bool> {
    if handle_common_diff_keys(app, key)? {
        return Ok(false);
    }

    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);

    match key.code {
        // F2: Enter Edit Mode on the active pane & column
        KeyCode::F(2) if !alt => {
            if app.hex_view.offset < app.file_info.buffer_len() {
                app.state = UIState::HexEditing;
            } else {
                beep!();
            }
        }
        // ';' comment at cursor
        KeyCode::Char(';') if !ctrl && !alt && app.file_info.buffer_len() > 0 => {
            hex::comment::open_comment_dialog(app);
        }
        // ':' command bar (:w, :wb, :wq, :q, :set theme ..., etc.)
        KeyCode::Char(':') if !ctrl && !alt => {
            app.state = UIState::Command;
            app.dialog_renderer = Some(commands::command_draw);
        }
        // '?' quick calculator
        KeyCode::Char('?') if !ctrl && !alt => {
            app.state = UIState::Command;
            app.dialog_renderer = Some(commands::command_draw);
            app.command_input.input = tui_input::Input::new("? ".to_string());
            app.command_input.cursor_pos = 2;
            app.command_input.selection_anchor = None;
        }
        // '=' calculator dialog
        KeyCode::Char('=') if !ctrl && !alt => {
            app.state = UIState::DialogCalculator;
            app.dialog_renderer = Some(global::calculator::dialog_calculator_draw);
        }
        // '[' / ']': mark block start / end at active pane cursor
        KeyCode::Char('[') if !alt && !ctrl => {
            let ofs = app.hex_view.offset.min(app.file_info.buffer_len().saturating_sub(1));
            app.hex_view.selection.start = ofs;
            if app.hex_view.selection.end < ofs {
                app.hex_view.selection.end = ofs;
            }
            app.hex_view.selection.direction = None;
            app.hex_view.selection.is_mouse = false;
            app.hex_view.selection_target = app.hex_view.editing_target;
            app.hex_view.shift_anchor = None;
            let len = app.hex_view.selection.end.saturating_sub(app.hex_view.selection.start);
            App::log(app, format!("Block start at 0x{:X} ({} byte(s))", ofs, len + 1));
        }
        KeyCode::Char(']') if !alt && !ctrl => {
            let ofs = app.hex_view.offset.min(app.file_info.buffer_len().saturating_sub(1));
            app.hex_view.selection.end = ofs;
            if app.hex_view.selection.start > ofs {
                app.hex_view.selection.start = ofs;
            }
            app.hex_view.selection.direction = None;
            app.hex_view.selection.is_mouse = false;
            app.hex_view.selection_target = app.hex_view.editing_target;
            app.hex_view.shift_anchor = None;
            let len = app.hex_view.selection.end.saturating_sub(app.hex_view.selection.start);
            App::log(app, format!("Block end at 0x{:X} ({} byte(s))", ofs, len + 1));
        }
        // Alt+[ / Alt+]: jump to block start / end (or colored block boundary)
        KeyCode::Char('[') if alt => {
            if app.hex_view.selection.start != app.hex_view.selection.end {
                app.goto(app.hex_view.selection.start);
            } else {
                for b in app.hex_view.blocks.iter().rev() {
                    if b.end < app.hex_view.offset {
                        app.goto(b.end);
                        break;
                    } else if b.start < app.hex_view.offset {
                        app.goto(b.start);
                        break;
                    }
                }
            }
        }
        KeyCode::Char(']') if alt => {
            if app.hex_view.selection.start != app.hex_view.selection.end {
                app.goto(app.hex_view.selection.end);
            } else {
                for b in &app.hex_view.blocks {
                    if b.start > app.hex_view.offset {
                        app.goto(b.start);
                        break;
                    } else if b.end > app.hex_view.offset {
                        app.goto(b.end);
                        break;
                    }
                }
            }
        }
        // Insert -> fill 0x00, Delete -> fill 0x90 (whole block if selected, else cursor byte)
        KeyCode::Insert | KeyCode::Delete => {
            let val = if key.code == KeyCode::Insert { 0x00 } else { 0x90 };
            let has_selection = app.hex_view.selection.start != app.hex_view.selection.end;
            if has_selection {
                hex::selection::fill_selection_with(app, val);
                app.hex_view.selection.clear();
                app.hex_view.shift_anchor = None;
                if app.state == UIState::HexSelection {
                    app.state = UIState::Normal;
                }
            } else if app.hex_view.offset < app.file_info.buffer_len() {
                hex::edit::record_edit(app, app.hex_view.offset, val);
                App::log(
                    app,
                    format!("Filled byte at 0x{:X} with 0x{:02X}", app.hex_view.offset, val),
                );
            } else {
                beep!();
            }
        }
        // '~' flip ASCII case (whole block if selected, else cursor byte)
        KeyCode::Char('~') if !ctrl && !alt => {
            if app.hex_view.selection.start != app.hex_view.selection.end {
                let mut count = 0usize;
                for ofs in app.hex_view.selection {
                    if let Some(b) = app.read_u8(ofs) {
                        let flipped = if b.is_ascii_lowercase() {
                            b.to_ascii_uppercase()
                        } else if b.is_ascii_uppercase() {
                            b.to_ascii_lowercase()
                        } else {
                            continue;
                        };
                        hex::edit::record_edit(app, ofs, flipped);
                        count += 1;
                    }
                }
                App::log(app, format!("Toggled case of {} byte(s) in selection", count));
                app.hex_view.selection.clear();
                app.hex_view.shift_anchor = None;
                if app.state == UIState::HexSelection {
                    app.state = UIState::Normal;
                }
            } else if let Some(b) = app.read_u8(app.hex_view.offset) {
                if b.is_ascii_lowercase() {
                    hex::edit::record_edit(app, app.hex_view.offset, b.to_ascii_uppercase());
                    app.diff_move_synced(1, false);
                } else if b.is_ascii_uppercase() {
                    hex::edit::record_edit(app, app.hex_view.offset, b.to_ascii_lowercase());
                    app.diff_move_synced(1, false);
                } else {
                    beep!();
                }
            } else {
                beep!();
            }
        }
        // Ctrl+C / y / Y: copy selection (or current byte)
        KeyCode::Char('c') | KeyCode::Char('C') if ctrl && !alt => {
            copy_selection_or_byte(app);
        }
        KeyCode::Char('y') | KeyCode::Char('Y') if !ctrl && !alt => {
            copy_selection_or_byte(app);
        }
        // Shift+V: paste clipboard bytes into active pane
        KeyCode::Char('V') if !ctrl && !alt => {
            paste_clipboard_bytes(app);
        }
        // Backspace: jump to last visited offset
        KeyCode::Backspace if !alt && !ctrl => {
            app.goto(app.hex_view.last_visited_offset);
        }
        // Enter in HexSelection confirms selection and returns to Normal
        KeyCode::Enter if app.state == UIState::HexSelection => {
            app.state = UIState::Normal;
        }
        // Esc: clear selection and/or active search matches
        KeyCode::Esc => {
            let had_sel = app.hex_view.selection.start != app.hex_view.selection.end
                || app.state == UIState::HexSelection;
            let had_search = !app.hex_view.search.matches.is_empty();
            app.hex_view.selection.clear();
            app.hex_view.shift_anchor = None;
            if app.state == UIState::HexSelection {
                app.state = UIState::Normal;
            }
            if had_search {
                app.hex_view.search.matches.clear();
                app.hex_view.search.match_index = None;
                app.hex_view.search.match_len = 0;
            }
            if !had_sel && !had_search {
                beep!();
            }
        }
        _ => {}
    }

    Ok(false)
}

pub fn diff_edit_events(app: &mut App, key: KeyEvent) -> Result<bool> {
    // Any non-hex-digit clears half-typed nibble.
    if !matches!(key.code, KeyCode::Char(c) if c.is_ascii_hexdigit()) {
        app.diff_clear_nibble_pending();
    }

    if handle_common_diff_keys(app, key)? {
        return Ok(false);
    }

    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);

    match key.code {
        KeyCode::Esc | KeyCode::Enter => {
            app.diff_clear_nibble_pending();
            app.state = UIState::Normal;
        }
        KeyCode::F(2) if !alt => {
            app.diff_clear_nibble_pending();
            app.state = UIState::Normal;
        }
        KeyCode::Char('c') | KeyCode::Char('C') if ctrl && !alt => {
            copy_selection_or_byte(app);
        }
        KeyCode::Backspace => {
            app.hex_view.selection.clear();
            app.hex_view.shift_anchor = None;
            app.diff_move_synced(-1, false);
        }
        KeyCode::Char(c) if !ctrl && !alt => {
            let target = app.hex_view.editing_target;
            match target {
                EditingTarget::Hex => {
                    if let Some(digit) = c.to_digit(16) {
                        let ofs = app.hex_view.offset;
                        if ofs < app.file_info.buffer_len() {
                            let val = digit as u8;
                            let completing = app.hex_view.nibble_pending == Some(ofs);
                            let cur_byte = hex::edit::displayed_byte(app, ofs);
                            let new_byte = if completing {
                                (cur_byte & 0xF0) | val
                            } else {
                                (val << 4) | (cur_byte & 0x0F)
                            };
                            hex::edit::record_edit(app, ofs, new_byte);
                            if completing {
                                app.hex_view.nibble_pending = None;
                                app.diff_move_synced(1, false);
                            } else {
                                app.hex_view.nibble_pending = Some(ofs);
                            }
                        } else {
                            beep!();
                        }
                    } else if c == '~' {
                        let ofs = app.hex_view.offset;
                        if let Some(b) = app.read_u8(ofs) {
                            if b.is_ascii_lowercase() {
                                hex::edit::record_edit(app, ofs, b.to_ascii_uppercase());
                                app.diff_move_synced(1, false);
                            } else if b.is_ascii_uppercase() {
                                hex::edit::record_edit(app, ofs, b.to_ascii_lowercase());
                                app.diff_move_synced(1, false);
                            } else {
                                app.diff_move_synced(1, false);
                            }
                        } else {
                            beep!();
                        }
                    }
                }
                EditingTarget::Enc1 | EditingTarget::Enc2 => {
                    let encoding = if target == EditingTarget::Enc1 {
                        app.text_view.table
                    } else {
                        app.hex_view.get_enc2_table()
                    };
                    let encoded = crate::util::encode_char(c, encoding);
                    let ofs = app.hex_view.offset;
                    if !encoded.is_empty() && ofs + encoded.len() <= app.file_info.buffer_len() {
                        for (i, &b) in encoded.iter().enumerate() {
                            hex::edit::record_edit(app, ofs + i, b);
                        }
                        app.diff_move_synced(encoded.len() as isize, false);
                    } else {
                        beep!();
                    }
                }
            }
        }
        _ => {}
    }

    Ok(false)
}
