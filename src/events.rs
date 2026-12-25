use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind};
use std::io::Result;

use crate::app::App;
use crate::editor::{AppView, UIState};
use crate::global;
use crate::hex;
use crate::text;
use crate::{commands, header};

/// Maps a column inside the hex dump to the byte index within its row.
///
/// The previous inline version hardcoded the 16-bytes-per-line geometry
/// (`rel_x < 23`, `rel_x == 23`, `8 + (rel_x - 24) / 3`), so clicking was wrong
/// for any other `:set byteline` value. These expressions reduce to exactly the
/// same numbers when bpl is 16.
fn hex_column_to_byte(rel_x: usize, bpl: usize) -> usize {
    let group1 = bpl.min(8);
    let group1_width = group1 * 3 - 1; // 23 when bpl >= 8
    let idx = if rel_x < group1_width {
        rel_x / 3
    } else if rel_x == group1_width {
        group1 - 1
    } else {
        group1 + (rel_x - group1_width - 1) / 3
    };
    idx.min(bpl - 1)
}

/// Byte index within a row and editing target for a mouse click at absolute column `col_idx`.
fn mouse_column_to_byte(
    app: &App,
    col_idx: usize,
    addr_width: usize,
    bpl: usize,
) -> (usize, crate::editor::EditingTarget) {
    let hex_width = (bpl * 3).saturating_sub(1);
    let hex_start = addr_width + 1;
    let enc1_start = hex_start + hex_width + 1;
    let enc1_name_len = app.text_view.table.name().len() + 2;
    let enc1_width = bpl.max(enc1_name_len);
    let enc2_start = enc1_start + enc1_width + 1;

    if col_idx >= hex_start && col_idx < hex_start + hex_width {
        (
            hex_column_to_byte(col_idx - hex_start, bpl),
            crate::editor::EditingTarget::Hex,
        )
    } else if app.hex_view.enc2_table.is_some() && col_idx >= enc2_start {
        (
            (col_idx - enc2_start).min(bpl.saturating_sub(1)),
            crate::editor::EditingTarget::Enc2,
        )
    } else if col_idx >= enc1_start && col_idx < enc1_start + enc1_width {
        (
            (col_idx - enc1_start).min(bpl.saturating_sub(1)),
            crate::editor::EditingTarget::Enc1,
        )
    } else {
        (0, crate::editor::EditingTarget::Hex)
    }
}

/// File offset of the instruction drawn on `target_row` of the disassembly view.
///
/// The scan window is sized from the requested row instead of the old hardcoded
/// 500 bytes, which made rows past roughly row 100 unclickable.
fn disasm_offset_at_row(
    app: &App,
    page_start: usize,
    _initial_va: u64,
    _bitness: u32,
    filesize: usize,
    target_row: usize,
) -> usize {
    let mut current_offset = page_start;
    let mut found_ofs = page_start;
    for row_count in 0..=target_row {
        found_ofs = current_offset;
        if row_count == target_row || current_offset >= filesize {
            break;
        }
        let len = crate::disasm::nav::instruction_len(app, current_offset).unwrap_or(1);
        current_offset = (current_offset + len).min(filesize);
    }
    found_ofs
}

#[allow(dead_code)]
pub fn handle_dialog_error_events(app: &mut App, key: KeyEvent) -> Result<bool> {
    match key.code {
        KeyCode::Esc | KeyCode::Enter => {
            app.dialog_renderer = None;
            app.state = UIState::Normal;
        }
        _ => {}
    }
    Ok(false)
}

/// Reads and dispatches one batch of input.
///
/// Returns whether anything was actually handled, which is what the main loop uses
/// to decide whether a repaint is needed: redrawing on every poll timeout meant a
/// full-screen write 20 times a second while idle.
pub fn handle_events(app: &mut App) -> Result<bool> {
    if !event::poll(std::time::Duration::from_millis(50))? {
        return Ok(false);
    }
    let event = event::read()?;
    dispatch_event(app, event)
}

/// Routes one already-read event.
///
/// Split from the reading so a test can feed an event in: mouse geometry in
/// particular is arithmetic against the screen size, and checking it by hand is how
/// the Header view ended up with no mouse handling at all.
pub fn dispatch_event(app: &mut App, event: Event) -> Result<bool> {
    match event {
        Event::Key(key) if key.kind == KeyEventKind::Press => {
            // A refusal message stays on the command bar until the user presses
            // something else; cleared here so the handlers below are free to set a
            // new one for this very key.
            app.status_error = None;
            app.status_info = None;
            app.status_bar_selection = None;
            app.status_bar_dragging = false;
            if app.state == UIState::Error {
                app.dialog_renderer = None;
                app.state = UIState::Normal;
            }
            if app.editor_view != AppView::Diff
                && key.code == KeyCode::Right
                && key.modifiers.contains(ratatui::crossterm::event::KeyModifiers::ALT)
                && let Some((view, offset)) = app.result_return.take()
            {
                app.state = UIState::Normal;
                app.dialog_renderer = None;
                app.dialog_2nd_renderer = None;
                app.editor_view = view;
                app.goto(offset);
                app.align_page_for_view();
                return Ok(true);
            }
            match app.state {
                UIState::Normal | UIState::Error => {
                    if app.editor_view == AppView::Diff {
                        crate::diff::events::diff_normal_events(app, key)?;
                    } else if app.editor_view == AppView::Header && key.code == KeyCode::Enter {
                        // In Header view, Enter is handled by the header handler (jump to offset)
                        header::events::header_view_events(app, key)?;
                    } else {
                        let view_before = app.editor_view;
                        let state_before = app.state;
                        let consumed = global::events::handle_global_events(app, key)?;
                        // If global handler consumed the key, switched view, or opened a dialog,
                        // do not also forward the same key to the active view handler.
                        if !consumed
                            && app.state == state_before
                            && app.editor_view == view_before
                        {
                            match app.editor_view {
                                AppView::Hex => { hex::events::hex_mode_events(app, key)?; },
                                AppView::Text => { text::events::text_mode_events(app, key)?; },
                                AppView::Header => { header::events::header_view_events(app, key)?; },
                                AppView::Disasm => { crate::disasm::events::disasm_mode_events(app, key)?; },
                                AppView::Diff => {}
                            }
                        }
                    }
                }
                UIState::DialogAbout => { global::about::dialog_about_events(app, key)?; },
                UIState::DialogConfirmReload => { global::events::dialog_confirm_reload_events(app, key)?; },
                UIState::DialogConfirmDeleteSection => {
                    crate::header::formats::pe::section_tools::dialog_confirm_delete_section_events(app, key)?;
                },
                UIState::DialogAssemble => { crate::disasm::assemble::dialog_assemble_events(app, &event)?; },
                UIState::DialogHelp => { hex::help::dialog_help_events(app, key)?; },
                UIState::DialogEncoding => { text::dialog_encoding::dialog_encoding_events(app, key)?; },
                UIState::DialogEncoding2 => { text::dialog_encoding::dialog_encoding2_events(app, key)?; },
                UIState::DialogDisasmEncoding => { crate::disasm::events::dialog_disasm_encoding_events(app, key)?; },
                UIState::DialogEditData => { hex::edit_dialog::dialog_edit_events(app, &event)?; },
                UIState::DialogModifyBlock => { hex::modify_dialog::dialog_modify_events(app, &event)?; },
                UIState::DialogReplacePattern => { handle_replace_pattern_events(app, &event)?; },
                UIState::DialogFindPattern => { hex::find_dialog::dialog_find_events(app, &event)?; },
                UIState::DialogSectionSize => {
                    crate::header::formats::pe::section_tools::dialog_section_size_events(app, &event)?;
                },
                UIState::DialogDumpSection => {
                    crate::header::formats::pe::section_tools::dialog_dump_section_events(app, &event)?;
                },
                UIState::DialogGoto => { crate::goto_dialog::dialog_goto_events(app, &event)?; },
                UIState::DialogHeaderEdit => { header::edit_dialog::handle_dialog_header_edit_events(app, &event)?; },
                UIState::Command => { commands::command_events(app, &event)?; },
                UIState::HexEditing => {
                    if app.editor_view == AppView::Diff {
                        crate::diff::events::diff_edit_events(app, key)?;
                    } else {
                        hex::edit::edit_events(app, key)?;
                    }
                },
                UIState::HexSelection => {
                    if app.editor_view == AppView::Diff {
                        crate::diff::events::diff_normal_events(app, key)?;
                    } else {
                        // Global shortcuts (Ctrl+G, Ctrl+H, ':', F-keys, ...) work
                        // even while a selection is live, so a selection never
                        // silently eats a shortcut the user expects to work.
                        let state_before = app.state;
                        global::events::handle_global_events(app, key)?;
                        if app.state == state_before {
                            hex::selection::select_events(app, key)?;
                        }
                    }
                },
                UIState::DialogStrings => { hex::strings::dialog_strings_events(app, &event)?; },
                UIState::DialogStringEdit => { hex::strings::dialog_string_edit_events(app, &event)?; },
                UIState::DialogLog => { global::log::dialog_log_events(app, key)?; },
                UIState::Matrix => { global::matrix::events(app, key)?; },
                UIState::DialogSettings => { global::settings::dialog_settings_events(app, key)?; },
                UIState::DialogComment => { hex::comment::dialog_comment_events(app, &event)?; },
                UIState::DialogBase => { global::base::dialog_base_events(app, &event)?; },
                UIState::DialogSaveFile => { global::save::dialog_save_events(app, &event)?; },
                UIState::DialogNames => { hex::names::dialog_names_events(app, &event)?; },
                UIState::DialogNamesRegex => { hex::names::dialog_names_regex_events(app, &event)?; },
                UIState::DialogBookmarks => { hex::bookmark::dialog_bookmarks_events(app, &event)?; },
                UIState::DialogBookmarkInput => { hex::bookmark::dialog_bookmark_input_events(app, &event)?; },
                UIState::DialogPatches => { hex::patches_dialog::dialog_patches_events(app, &event)?; },
                UIState::DialogCalculator => {
                    global::calculator::dialog_calculator_events(app, &event)?;
                }
                UIState::DialogXref => {
                    crate::disasm::xref_dialog::dialog_xref_events(app, &event)?;
                }
                UIState::DialogStringRef => {
                    crate::disasm::string_ref_dialog::dialog_string_ref_events(app, &event)?;
                }
                UIState::DialogFileDialog => {
                    crate::file_dialog::dialog_file_events(app, &event)?;
                }
                UIState::DialogDriveSelect => {
                    crate::file_dialog::dialog_drive_events(app, key)?;
                }
            };
        }
        Event::Resize(width, _height) if app.config.hex_mode_bytes_per_line_auto => {
            // Dragging the terminal narrower used to underflow twice here
            // (`width - 9` on a u16, then `max - 1` when max was 0) and abort.
            let addr_w = app.get_addr_col_width();
            let dual_enc = app.hex_view.enc2_table.is_some();
            let scrollbar = app.config.scrollbar;
            app.config.hex_mode_bytes_per_line = crate::util::max_bytes_per_line_for(width, addr_w, dual_enc, scrollbar);
        }
        // Any dialog (help, search, calculator, etc.) owns the mouse while it is
        // open. Without this guard, a wheel scroll while a dialog was showing
        // fell through to the hex/disasm scroll handling below, which forces
        // `app.state = UIState::Normal` - leaving the dialog rendered (its
        // `dialog_renderer` was never cleared) but with a state that routes Esc
        // to the underlying view instead of the dialog's own close handler, so
        // the dialog became stuck on screen.
        Event::Mouse(_)
            if matches!(app.state, UIState::DialogStrings) =>
        {
            hex::strings::dialog_strings_events(app, &event)?;
            return Ok(true);
        }
        Event::Mouse(_)
            if matches!(app.state, UIState::DialogBookmarks) =>
        {
            hex::bookmark::dialog_bookmarks_events(app, &event)?;
            return Ok(true);
        }
        Event::Mouse(_)
            if matches!(app.state, UIState::DialogStringRef) =>
        {
            crate::disasm::string_ref_dialog::dialog_string_ref_events(app, &event)?;
            return Ok(true);
        }
        Event::Mouse(_)
            if matches!(app.state, UIState::DialogPatches) =>
        {
            crate::hex::patches_dialog::dialog_patches_events(app, &event)?;
            return Ok(true);
        }
        Event::Mouse(_)
            if !(matches!(app.state, UIState::Normal | UIState::HexSelection | UIState::Error)
                || (app.editor_view == AppView::Diff && app.state == UIState::HexEditing)) =>
        {
            return Ok(false);
        }
        Event::Mouse(mouse) => {
            if matches!(mouse.kind, ratatui::crossterm::event::MouseEventKind::Moved) {
                return Ok(false);
            }
            if app.state == UIState::Error {
                app.dialog_renderer = None;
                app.state = UIState::Normal;
            }
            // Scrollbar mouse interaction (left-click jump and drag)
            if app.config.scrollbar
                && app.scrollbar_area.width > 0
                && app.scrollbar_area.height > 0
            {
                let on_scrollbar = mouse.column >= app.scrollbar_area.x
                    && mouse.column < app.scrollbar_area.x + app.scrollbar_area.width
                    && mouse.row >= app.scrollbar_area.y
                    && mouse.row < app.scrollbar_area.y + app.scrollbar_area.height;

                match mouse.kind {
                    ratatui::crossterm::event::MouseEventKind::Down(
                        ratatui::crossterm::event::MouseButton::Left,
                    ) if on_scrollbar => {
                        app.scrollbar_dragging = true;
                        crate::scrollbar::handle_mouse_click(app, mouse.row);
                        return Ok(true);
                    }
                    ratatui::crossterm::event::MouseEventKind::Drag(
                        ratatui::crossterm::event::MouseButton::Left,
                    ) if app.scrollbar_dragging => {
                        crate::scrollbar::handle_mouse_click(app, mouse.row);
                        return Ok(true);
                    }
                    ratatui::crossterm::event::MouseEventKind::Up(
                        ratatui::crossterm::event::MouseButton::Left,
                    ) if app.scrollbar_dragging => {
                        app.scrollbar_dragging = false;
                        return Ok(true);
                    }
                    _ => {}
                }
            }

            // Status bar mouse drag selection & copy
            if mouse.row == app.command_area.y || app.status_bar_dragging {
                if let Some(text) = app.status_info.clone().or_else(|| app.status_error.clone()) {
                    let rel_col = mouse.column.saturating_sub(app.command_area.x);
                    let char_count = text.chars().count() as u16;
                    match mouse.kind {
                        ratatui::crossterm::event::MouseEventKind::Down(ratatui::crossterm::event::MouseButton::Left)
                            if mouse.row == app.command_area.y =>
                        {
                            let now = std::time::Instant::now();
                            let is_double_click = if let Some((last_time, last_row, last_col)) = app.last_left_click {
                                now.duration_since(last_time).as_millis() < 400
                                    && last_row == mouse.row
                                    && (mouse.column as i32 - last_col as i32).abs() <= 2
                            } else {
                                false
                            };

                            if is_double_click {
                                app.last_left_click = None;
                                app.status_bar_dragging = false;
                                app.status_bar_selection = Some((0, char_count));
                                if let Ok(clip) = &mut app.clipboard {
                                    let _ = clip.set_text(text.clone());
                                    let log_msg = crate::i18n::fill(crate::i18n::M::CopiedFromStatusBar.tr(app.config.lang), &[&text]);
                                    App::log(app, log_msg);
                                }
                            } else {
                                app.last_left_click = Some((now, mouse.row, mouse.column));
                                let clamped_col = rel_col.min(char_count);
                                app.status_bar_selection = Some((clamped_col, clamped_col));
                                app.status_bar_dragging = true;
                            }
                            return Ok(true);
                        }
                        ratatui::crossterm::event::MouseEventKind::Drag(ratatui::crossterm::event::MouseButton::Left) => {
                            if app.status_bar_dragging
                                && let Some((start_col, _)) = app.status_bar_selection
                            {
                                let clamped_col = rel_col.min(char_count);
                                app.status_bar_selection = Some((start_col, clamped_col));
                                return Ok(true);
                            }
                        }
                        ratatui::crossterm::event::MouseEventKind::Up(ratatui::crossterm::event::MouseButton::Left)
                            if app.status_bar_dragging =>
                        {
                            app.status_bar_dragging = false;
                            if let Some((start_col, end_col)) = app.status_bar_selection {
                                let min_c = start_col.min(end_col) as usize;
                                let max_c = (start_col.max(end_col) as usize).min(char_count as usize);
                                if min_c < max_c {
                                    let chars: Vec<char> = text.chars().collect();
                                    let selected: String = chars[min_c..max_c].iter().collect();
                                    if !selected.is_empty()
                                        && let Ok(clip) = &mut app.clipboard
                                    {
                                        let _ = clip.set_text(selected.clone());
                                        let log_msg = crate::i18n::fill(crate::i18n::M::CopiedFromStatusBar.tr(app.config.lang), &[&selected]);
                                        App::log(app, log_msg);
                                    }
                                } else {
                                    app.status_bar_selection = None;
                                }
                            }
                            return Ok(true);
                        }
                        _ => {}
                    }
                } else if app.status_bar_dragging {
                    app.status_bar_dragging = false;
                    app.status_bar_selection = None;
                }
            }

            // The Header view has its own geometry - a sidebar and a table of rows -
            // and used to fall through to the hex branch below, which silently moved
            // the hex cursor instead. Clicking a row did nothing visible, which is
            // why the Section Tools actions looked unclickable.
            if app.editor_view == crate::editor::AppView::Header {
                header_mouse(app, &mouse);
                return Ok(true);
            }

            if app.editor_view == crate::editor::AppView::Diff {
                let bpl = app.config.hex_mode_bytes_per_line.max(1);
                let addr_width = app.get_addr_col_width();
                let ctrl = mouse.modifiers.contains(ratatui::crossterm::event::KeyModifiers::CONTROL);
                let alt = mouse.modifiers.contains(ratatui::crossterm::event::KeyModifiers::ALT);
                let pane_areas = app
                    .diff_view
                    .as_ref()
                    .map(|d| (d.top_content_area, d.bottom_content_area));
                match mouse.kind {
                    ratatui::crossterm::event::MouseEventKind::Down(
                        ratatui::crossterm::event::MouseButton::Left,
                    ) => {
                        let (byte_in_row, target) =
                            mouse_column_to_byte(app, mouse.column as usize, addr_width, bpl);
                        if let Some((top_a, bot_a)) = pane_areas {
                            if mouse.row >= top_a.y && mouse.row < top_a.y + top_a.height {
                                let row = (mouse.row - top_a.y) as usize;
                                app.diff_click_cell(
                                    crate::diff::DiffPaneId::Top,
                                    target,
                                    row,
                                    byte_in_row,
                                    false,
                                );
                            } else if mouse.row >= bot_a.y && mouse.row < bot_a.y + bot_a.height {
                                let row = (mouse.row - bot_a.y) as usize;
                                app.diff_click_cell(
                                    crate::diff::DiffPaneId::Bottom,
                                    target,
                                    row,
                                    byte_in_row,
                                    false,
                                );
                            }
                        }
                    }
                    ratatui::crossterm::event::MouseEventKind::Drag(
                        ratatui::crossterm::event::MouseButton::Left,
                    ) => {
                        let (byte_in_row, target) =
                            mouse_column_to_byte(app, mouse.column as usize, addr_width, bpl);
                        if let Some((top_a, bot_a)) = pane_areas {
                            if mouse.row >= top_a.y && mouse.row < top_a.y + top_a.height {
                                let row = (mouse.row - top_a.y) as usize;
                                app.diff_click_cell(
                                    crate::diff::DiffPaneId::Top,
                                    target,
                                    row,
                                    byte_in_row,
                                    true,
                                );
                            } else if mouse.row >= bot_a.y && mouse.row < bot_a.y + bot_a.height {
                                let row = (mouse.row - bot_a.y) as usize;
                                app.diff_click_cell(
                                    crate::diff::DiffPaneId::Bottom,
                                    target,
                                    row,
                                    byte_in_row,
                                    true,
                                );
                            }
                        }
                    }
                    ratatui::crossterm::event::MouseEventKind::Up(
                        ratatui::crossterm::event::MouseButton::Left,
                    ) => {
                        if app.state == UIState::HexSelection {
                            app.state = UIState::Normal;
                        }
                    }
                    ratatui::crossterm::event::MouseEventKind::ScrollUp => {
                        let step = -(3 * bpl as isize);
                        if ctrl && !alt {
                            app.diff_scroll_pane(crate::diff::DiffPaneId::Bottom, step);
                        } else if alt && !ctrl {
                            app.diff_scroll_pane(crate::diff::DiffPaneId::Top, step);
                        } else {
                            app.diff_move_synced(step, false);
                        }
                    }
                    ratatui::crossterm::event::MouseEventKind::ScrollDown => {
                        let step = 3 * bpl as isize;
                        if ctrl && !alt {
                            app.diff_scroll_pane(crate::diff::DiffPaneId::Bottom, step);
                        } else if alt && !ctrl {
                            app.diff_scroll_pane(crate::diff::DiffPaneId::Top, step);
                        } else {
                            app.diff_move_synced(step, false);
                        }
                    }
                    _ => {}
                }
                return Ok(true);
            }

            let bpl = app.config.hex_mode_bytes_per_line.max(1);
            let addr_width = app.get_addr_col_width();
            let page_start = app.reader.page_start;

            if app.editor_view == crate::editor::AppView::Disasm {
                let bitness = app.bitness();
                let filesize = app.file_info.size;
                let initial_va = app.get_va(page_start);

                let in_rows =
                    mouse.row >= 1 && (mouse.row as usize) < (app.screen.height as usize).saturating_sub(2);

                match mouse.kind {
                    ratatui::crossterm::event::MouseEventKind::Down(ratatui::crossterm::event::MouseButton::Left)
                        if in_rows =>
                    {
                        let target_row = (mouse.row - 1) as usize;
                        let found_ofs =
                            disasm_offset_at_row(app, page_start, initial_va, bitness, filesize, target_row);

                        let now = std::time::Instant::now();
                        let is_double_click = if let Some((last_time, last_row, _)) = app.last_left_click {
                            now.duration_since(last_time).as_millis() < 400 && last_row == mouse.row
                        } else {
                            false
                        };

                        app.hex_view.offset = found_ofs;
                        app.disasm_selection_anchor = None;

                        if is_double_click {
                            app.last_left_click = None;
                            crate::disasm::events::open_assemble_dialog(app);
                        } else {
                            app.last_left_click = Some((now, mouse.row, mouse.column));
                        }
                        return Ok(true);
                    }
                    ratatui::crossterm::event::MouseEventKind::Drag(ratatui::crossterm::event::MouseButton::Left)
                        if in_rows =>
                    {
                        let target_row = (mouse.row - 1) as usize;
                        let found_ofs =
                            disasm_offset_at_row(app, page_start, initial_va, bitness, filesize, target_row);
                        if app.disasm_selection_anchor.is_none() {
                            app.disasm_selection_anchor = Some(app.hex_view.offset);
                        }
                        app.hex_view.offset = found_ofs;
                        return Ok(true);
                    }
                    ratatui::crossterm::event::MouseEventKind::ScrollUp => {
                        let curr_ofs = crate::disasm::nav::retreat(app, page_start, 3);
                        app.reader.page_start = curr_ofs;
                        app.hex_view.offset = curr_ofs;
                        app.disasm_selection_anchor = None;
                        return Ok(true);
                    }
                    ratatui::crossterm::event::MouseEventKind::ScrollDown => {
                        let curr_ofs = crate::disasm::nav::advance(app, page_start, 3);
                        app.reader.page_start = curr_ofs;
                        app.hex_view.offset = curr_ofs;
                        app.disasm_selection_anchor = None;
                        return Ok(true);
                    }
                    _ => {}
                }
                return Ok(false);
            }

            if app.editor_view == crate::editor::AppView::Text {
                let in_rows = (mouse.row as usize) < (app.screen.height as usize).saturating_sub(2);
                match mouse.kind {
                    ratatui::crossterm::event::MouseEventKind::Down(ratatui::crossterm::event::MouseButton::Left)
                        if in_rows =>
                    {
                        let click_line = (mouse.row as usize).saturating_add(app.text_view.scroll_offset.0 as usize);
                        let click_col = ((mouse.column as usize).saturating_sub(1)).saturating_add(app.text_view.scroll_offset.1 as usize);
                        let max_l = app.text_view.lines_to_show.saturating_sub(1);
                        app.text_view.cursor = (click_line.min(max_l), click_col);
                        app.text_view.selection_anchor = None;
                        return Ok(true);
                    }
                    ratatui::crossterm::event::MouseEventKind::Drag(ratatui::crossterm::event::MouseButton::Left)
                        if in_rows =>
                    {
                        if app.text_view.selection_anchor.is_none() {
                            app.text_view.selection_anchor = Some(app.text_view.cursor);
                        }
                        let drag_line = (mouse.row as usize).saturating_add(app.text_view.scroll_offset.0 as usize);
                        let drag_col = ((mouse.column as usize).saturating_sub(1)).saturating_add(app.text_view.scroll_offset.1 as usize);
                        let max_l = app.text_view.lines_to_show.saturating_sub(1);
                        app.text_view.cursor = (drag_line.min(max_l), drag_col);
                        return Ok(true);
                    }
                    ratatui::crossterm::event::MouseEventKind::ScrollUp => {
                        crate::text::events::scroll_window(app, 3, false);
                        return Ok(true);
                    }
                    ratatui::crossterm::event::MouseEventKind::ScrollDown => {
                        crate::text::events::scroll_window(app, 3, true);
                        return Ok(true);
                    }
                    _ => {}
                }
                return Ok(false);
            }

            match mouse.kind {
                ratatui::crossterm::event::MouseEventKind::Down(ratatui::crossterm::event::MouseButton::Left) => {
                    if mouse.row >= 1 && (mouse.row as usize) < (app.screen.height as usize).saturating_sub(2) {
                        let row_idx = (mouse.row - 1) as usize;
                        let col_idx = mouse.column as usize;

                        let (byte_in_row, target) = mouse_column_to_byte(app, col_idx, addr_width, bpl);

                        let offset = (page_start + row_idx * bpl + byte_in_row).min(app.file_info.size.saturating_sub(1));

                        let now = std::time::Instant::now();
                        let is_double_click = if let Some((last_time, last_row, last_col)) = app.last_left_click {
                            now.duration_since(last_time).as_millis() < 400 && last_row == mouse.row && last_col == mouse.column
                        } else {
                            false
                        };

                        app.hex_view.editing_target = target;
                        app.hex_view.selection_target = target;
                        app.hex_view.offset = offset;
                        app.hex_view.cursor.y = row_idx;
                        app.hex_view.cursor.x = byte_in_row;

                        app.hex_view.shift_anchor = Some(offset);
                        app.hex_view.selection.start = offset;
                        app.hex_view.selection.end = offset;
                        app.hex_view.selection.direction = None;
                        app.hex_view.selection.is_mouse = false;
                        app.state = UIState::Normal;

                        if is_double_click {
                            app.last_left_click = None;
                            app.state = UIState::DialogEditData;
                            crate::hex::edit_dialog::open_edit_dialog(app);
                        } else {
                            app.last_left_click = Some((now, mouse.row, mouse.column));
                        }
                    }
                }
                ratatui::crossterm::event::MouseEventKind::Drag(ratatui::crossterm::event::MouseButton::Left) => {
                    if mouse.row >= 1 && (mouse.row as usize) < (app.screen.height as usize).saturating_sub(2) {
                        let row_idx = (mouse.row - 1) as usize;
                        let col_idx = mouse.column as usize;

                        let (byte_in_row, target) = mouse_column_to_byte(app, col_idx, addr_width, bpl);

                        let offset = (page_start + row_idx * bpl + byte_in_row).min(app.file_info.size.saturating_sub(1));
                        let anchor = app.hex_view.shift_anchor.unwrap_or(app.hex_view.selection.start);
                        app.hex_view.selection.start = anchor.min(offset);
                        app.hex_view.selection.end = anchor.max(offset);
                        app.hex_view.selection.is_mouse = true;
                        app.hex_view.selection_target = target;
                        app.hex_view.editing_target = target;
                        app.hex_view.offset = offset;
                        app.hex_view.cursor.y = row_idx;
                        app.hex_view.cursor.x = byte_in_row;
                        app.state = UIState::HexSelection;
                    }
                }
                ratatui::crossterm::event::MouseEventKind::Up(ratatui::crossterm::event::MouseButton::Left) => {}
                ratatui::crossterm::event::MouseEventKind::ScrollUp => {
                    let step = bpl * 3;
                    let new_offset = app.reader.page_start.saturating_sub(step);
                    let aligned = (new_offset / bpl) * bpl;
                    app.reader.page_start = aligned;
                    app.hex_view.offset = aligned;
                    app.hex_view.cursor.y = 0;
                    app.hex_view.cursor.x = 0;
                    app.hex_view.selection.start = 0;
                    app.hex_view.selection.end = 0;
                    app.state = UIState::Normal;
                }
                ratatui::crossterm::event::MouseEventKind::ScrollDown => {
                    let step = bpl * 3;
                    let max_page_start = if app.file_info.size > 0 {
                        (app.file_info.size.saturating_sub(1) / bpl) * bpl
                    } else {
                        0
                    };
                    let new_offset = (app.reader.page_start + step).min(max_page_start);
                    let aligned = (new_offset / bpl) * bpl;
                    app.reader.page_start = aligned;
                    app.hex_view.offset = aligned;
                    app.hex_view.cursor.y = 0;
                    app.hex_view.cursor.x = 0;
                    app.hex_view.selection.start = 0;
                    app.hex_view.selection.end = 0;
                    app.state = UIState::Normal;
                }
                _ => {}
            }
        }
        Event::Key(_) => return Ok(false),
        _ => return Ok(false),
    }
    Ok(true)
}

/// Click and wheel handling for the Header view.
///
/// The layout is the one `header/formats/pe/draw.rs` builds: a 25% sidebar on the
/// left, the detail table on the right, each inside a bordered box whose first
/// inner row is the column header.
fn header_mouse(app: &mut App, mouse: &ratatui::crossterm::event::MouseEvent) {
    if app.header_view.pe.is_none() {
        return;
    }
    use crate::header::header_view::HeaderPane;
    use ratatui::crossterm::event::{MouseButton, MouseEventKind};

    let sidebar_width = app.screen.width / 4;
    let in_sidebar = mouse.column < sidebar_width;

    match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            // Row 0 is the box's top border; the detail table spends its first inner
            // row on column headings, the sidebar list does not.
            let Some(row) = mouse.row.checked_sub(1) else { return };

            let now = std::time::Instant::now();
            let is_double_click = if let Some((last_time, last_row, last_col)) = app.last_left_click {
                now.duration_since(last_time).as_millis() < 400 && last_row == mouse.row && last_col == mouse.column
            } else {
                false
            };

            if in_sidebar {
                app.last_left_click = Some((now, mouse.row, mouse.column));
                app.header_view.active_pane = HeaderPane::Sidebar;
                let max = crate::header::formats::pe::events::SIDEBAR_CATEGORIES - 1;
                let picked = (row as usize).min(max);
                if picked != app.header_view.sidebar_index {
                    app.header_view.sidebar_index = picked;
                    app.header_view.detail_index = 0;
                    app.header_view.detail_col_index = 0;
                }
                return;
            }

            app.header_view.active_pane = HeaderPane::Detail;
            if app.header_view.sidebar_index == 4 {
                let sec_count = app.header_view.pe.as_ref().map(|p| p.sections.len()).unwrap_or(0);
                // 6 tool rows + 2 borders + 1 footer/message row
                let tools_needed = 6 + 2 + 1;
                let total_h = app.screen.height.saturating_sub(2);
                let tools_h = (tools_needed as u16).min(total_h.saturating_sub(6)).max(4);
                let tools_top_y = total_h.saturating_sub(tools_h);

                if mouse.row > tools_top_y && mouse.row < total_h.saturating_sub(1) {
                    let Some(tool_row) = mouse.row.checked_sub(tools_top_y + 1) else {
                        return;
                    };
                    let tool_row = tool_row as usize;
                    if tool_row < 6 {
                        app.header_view.detail_index = sec_count + tool_row;
                        crate::header::formats::pe::events::run_section_tool(app, tool_row);
                        app.last_left_click = Some((now, mouse.row, mouse.column));
                        return;
                    }
                } else if mouse.row < tools_top_y {
                    let Some(table_row) = mouse.row.checked_sub(2) else { return };
                    let sel_table_idx = if app.header_view.detail_index < sec_count {
                        app.header_view.detail_index
                    } else {
                        app.header_view.tools_section_index.min(sec_count.saturating_sub(1))
                    };
                    let table_h = total_h.saturating_sub(tools_h);
                    let visible_rows = (table_h as usize).saturating_sub(3);
                    let (start_idx, _) = crate::header::formats::pe::fields::visible_window(
                        sec_count,
                        sel_table_idx,
                        visible_rows,
                    );
                    let picked = start_idx + table_row as usize;
                    if picked < sec_count {
                        app.header_view.detail_index = picked;
                        app.header_view.tools_section_index = picked;
                    }
                    if is_double_click {
                        app.last_left_click = None;
                        let key = ratatui::crossterm::event::KeyEvent::new(
                            ratatui::crossterm::event::KeyCode::Enter,
                            ratatui::crossterm::event::KeyModifiers::NONE,
                        );
                        let _ = crate::header::formats::pe::events::view_header_pe_events(app, key);
                        return;
                    }
                    app.last_left_click = Some((now, mouse.row, mouse.column));
                    return;
                }
            }

            let Some(row) = row.checked_sub(1) else { return }; // column headings
            let max = crate::header::formats::pe::events::max_detail_index_for_mouse(app);
            let total = max + 1;
            let visible_rows = if app.header_view.last_detail_rows > 0 {
                app.header_view.last_detail_rows
            } else {
                (app.screen.height as usize).saturating_sub(5)
            };
            let (start_idx, _) = crate::header::formats::pe::fields::visible_window(
                total,
                app.header_view.detail_index,
                visible_rows,
            );
            let picked = (start_idx + row as usize).min(max);
            app.header_view.detail_index = picked;

            if is_double_click {
                app.last_left_click = None;
                let key = ratatui::crossterm::event::KeyEvent::new(
                    ratatui::crossterm::event::KeyCode::Enter,
                    ratatui::crossterm::event::KeyModifiers::NONE,
                );
                let _ = crate::header::formats::pe::events::view_header_pe_events(app, key);
                return;
            }

            app.last_left_click = Some((now, mouse.row, mouse.column));
        }
        MouseEventKind::ScrollDown => {
            let max = crate::header::formats::pe::events::max_detail_index_for_mouse(app);
            app.header_view.detail_index = (app.header_view.detail_index + 3).min(max);
        }
        MouseEventKind::ScrollUp => {
            app.header_view.detail_index = app.header_view.detail_index.saturating_sub(3);
        }
        _ => {}
    }
}

pub fn handle_replace_pattern_events(app: &mut App, event: &Event) -> Result<bool> {
    use ratatui::crossterm::event::KeyModifiers;

    if let Event::Key(key) = event {
        if key.kind != KeyEventKind::Press {
            return Ok(false);
        }

        match key.code {
            KeyCode::Esc => {
                app.hex_view.replace_dialog.reset();
                app.state = UIState::Normal;
                return Ok(false);
            }
            // Ctrl+B in Replace dialog -> Switch to Find dialog (Ctrl+B)
            KeyCode::Char('b') | KeyCode::Char('B') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                let current_text = app.hex_view.replace_dialog.search_input.value().to_string();
                app.hex_view.replace_dialog.reset();
                app.state = UIState::DialogFindPattern;
                app.hex_view.find_dialog.reset();
                app.dialog_renderer = Some(crate::hex::find_dialog::draw_find_dialog);
                if !current_text.is_empty() {
                    app.hex_view.find_dialog.input_hex = tui_input::Input::new(current_text);
                    app.hex_view.find_dialog.focus = crate::hex::edit_dialog::EditDialogFocus::Hex;
                    let enc1 = app.text_view.table;
                    app.hex_view.find_dialog.sync_from_focus(enc1);
                }
                return Ok(false);
            }
            // Changing field drops the block: it belonged to the field being left.
            KeyCode::BackTab | KeyCode::Up => {
                app.hex_view.replace_dialog.active_field =
                    (app.hex_view.replace_dialog.active_field + 2 - 1) % 2;
                app.hex_view.replace_dialog.anchor = None;
                return Ok(false);
            }
            KeyCode::Tab | KeyCode::Down => {
                app.hex_view.replace_dialog.active_field =
                    (app.hex_view.replace_dialog.active_field + 1) % 2;
                app.hex_view.replace_dialog.anchor = None;
                return Ok(false);
            }
            // Find Next (Enter / F3), Find Previous (Shift+Enter / Shift+F3)
            KeyCode::Enter | KeyCode::F(3) => {
                let forward = !key.modifiers.contains(KeyModifiers::SHIFT);
                execute_find(app, forward);
                return Ok(false);
            }
            // Replace 1 match (Alt+R)
            KeyCode::Char('r') | KeyCode::Char('R') if key.modifiers.contains(KeyModifiers::ALT) => {
                execute_replace_one(app);
                return Ok(false);
            }
            // Replace All (Alt+A)
            KeyCode::Char('a') | KeyCode::Char('A') if key.modifiers.contains(KeyModifiers::ALT) => {
                execute_replace_all(app);
                return Ok(false);
            }
            _ => {}
        }
    }

    // Shift+arrows, Shift+Home/End and Ctrl+C/X/V over the block.
    crate::text_field::handle_key(app, replace_field, event);

    Ok(false)
}

/// The focused field of the Replace dialog, and the dialog's selection anchor.
fn replace_field(app: &mut App) -> (&mut tui_input::Input, &mut Option<usize>) {
    let dialog = &mut app.hex_view.replace_dialog;
    let input = if dialog.active_field == 0 {
        &mut dialog.search_input
    } else {
        &mut dialog.replace_input
    };
    (input, &mut dialog.anchor)
}

fn execute_find(app: &mut App, forward: bool) -> bool {
    use crate::hex::pattern_engine::{HexPattern, HexReplacer};

    let search_str = app.hex_view.replace_dialog.search_input.value().to_string();
    let replace_str = app.hex_view.replace_dialog.replace_input.value().to_string();

    let search_pat = match HexPattern::parse(&search_str) {
        Ok(p) => p,
        Err(e) => {
            app.hex_view.replace_dialog.error_message = Some(e.to_string());
            app.hex_view.replace_dialog.status_message = None;
            return false;
        }
    };

    let replace_pat = match HexPattern::parse(&replace_str) {
        Ok(p) => p,
        Err(e) => {
            app.hex_view.replace_dialog.error_message = Some(e.to_string());
            app.hex_view.replace_dialog.status_message = None;
            return false;
        }
    };

    // Direction picks the neighbouring hit out of the list collected below.
    // Searched against the buffer with pending edits applied, matching what the
    // hex view shows and what `hex/search.rs` does. Reading the raw mmap here
    // meant Find Next in this dialog matched the bytes on disk while the screen
    // showed something else.
    let cursor = app.hex_view.offset;
    let wrap = app.config.search_wrap;
    let outcome = app.with_effective_buffer(|buffer| {
        let replacer = match HexReplacer::new(search_pat, replace_pat, buffer) {
            Ok(r) => r,
            Err(e) => return Err(e.to_string()),
        };
        // The whole hit list, not just the next one: the status row reports "which
        // of how many", the view paints every hit, and stepping backwards becomes a
        // lookup in the list instead of a second scan.
        let all = replacer.find_all(buffer);
        // `all` is in scan order, so the neighbour in either direction is one
        // partition point away.
        let hit = if forward {
            let idx = all.partition_point(|&ofs| ofs <= cursor);
            all.get(idx).copied().or(if wrap { all.first().copied() } else { None })
        } else {
            let idx = all.partition_point(|&ofs| ofs < cursor);
            if idx > 0 {
                Some(all[idx - 1])
            } else if wrap {
                all.last().copied()
            } else {
                None
            }
        };
        Ok(hit.map(|h| (h, replacer.pattern_len(), all)))
    });

    let hit = match outcome {
        Ok(hit) => hit,
        Err(message) => {
            app.hex_view.replace_dialog.error_message = Some(message);
            app.hex_view.replace_dialog.status_message = None;
            return false;
        }
    };

    if let Some((hit, pattern_len, all)) = hit {
        // Scroll the view to the match and keep it clear of the dialog. This used
        // to set `offset` and the cursor coordinates by hand without touching
        // `page_start`, so the page never moved: the match counter changed and
        // nothing else did.
        // Same label widths the dialog draws with, so the rect matches what is on
        // screen in any interface language.
        let lang = app.config.lang;
        let labels = [
            crate::i18n::M::LblSearch.tr(lang),
            crate::i18n::M::LblReplace.tr(lang),
        ];
        let label_width = crate::hex::field_box::label_width(&labels);
        let dialog = crate::hex::field_box::dialog_rect(app, label_width, 2, 2);
        crate::hex::field_box::reveal_behind_dialog(app, hit, dialog);
        app.hex_view.selection.start = hit;
        // Clamp to EOF: an unclamped end feeds Selection::contains in the draw
        // loops with offsets past the end of the file.
        let buf_limit = app.file_info.buffer_len().saturating_sub(1);
        app.hex_view.selection.end = hit
            .saturating_add(pattern_len.saturating_sub(1))
            .min(buf_limit)
            .max(hit);
        // Which match this is, so repeated Enter presses read as progress through
        // the file rather than as an unlabelled jump.
        let index = all.iter().position(|&o| o == hit).map(|i| i + 1).unwrap_or(1);

        // Hand the hits to the shared search state: the view paints every one of
        // them, the status bar shows the counter, and F3 / Shift+F3 can step
        // through them after the dialog is closed.
        app.hex_view.search.matches = all.clone();
        app.hex_view.search.match_index = Some(index - 1);
        app.hex_view.search.match_len = pattern_len;
        app.hex_view.replace_dialog.error_message = None;
        // Same wording as the Find dialog and F3: "Match (1341/2063) offset : 0x2290".
        app.hex_view.replace_dialog.status_message =
            Some(crate::hex::search::match_position_message(app, hit));
        true
    } else {
        app.hex_view.replace_dialog.error_message = None;
        app.hex_view.replace_dialog.status_message =
            Some(crate::i18n::M::FindNoMatch.tr(app.config.lang).to_string());
        false
    }
}

fn execute_replace_one(app: &mut App) {
    use crate::hex::pattern_engine::{HexPattern, HexReplacer};

    let search_str = app.hex_view.replace_dialog.search_input.value().to_string();
    let replace_str = app.hex_view.replace_dialog.replace_input.value().to_string();

    let search_pat = match HexPattern::parse(&search_str) { Ok(p) => p, Err(e) => { app.hex_view.replace_dialog.error_message = Some(e.to_string()); return; } };
    let replace_pat = match HexPattern::parse(&replace_str) { Ok(p) => p, Err(e) => { app.hex_view.replace_dialog.error_message = Some(e.to_string()); return; } };

    // Read only the local window around cursor with pending edits applied,
    // avoiding whole-file heap cloning.
    let len = search_pat.len();
    let offset = app.hex_view.offset;
    let mut window = Vec::with_capacity(len);
    for i in 0..len {
        let pos = offset + i;
        let b = app.hex_view.changed_bytes.get(&pos).copied()
            .or_else(|| app.read_u8(pos));
        match b {
            Some(byte) => window.push(byte),
            None => {
                app.hex_view.replace_dialog.error_message = None;
                app.hex_view.replace_dialog.status_message =
                    Some(crate::i18n::M::NotAtAMatch.tr(app.config.lang).to_string());
                return;
            }
        }
    }

    let replacer = match HexReplacer::new(search_pat, replace_pat, &window) {
        Ok(r) => r,
        Err(e) => { app.hex_view.replace_dialog.error_message = Some(e.to_string()); return; }
    };

    if replacer.replace_at(&mut window, 0) {
        replacer.replace_pattern().for_each_literal(|rel_idx, b| {
            crate::hex::edit::record_edit(app, offset + rel_idx, b);
        });
        app.hex_view.replace_dialog.error_message = None;
        let message = crate::i18n::fill(
            crate::i18n::M::ReplacedAt.tr(app.config.lang),
            &[&format!("{:X}", offset)],
        );
        // `execute_find_next` overwrites the status with the next match and its
        // count, which is the more useful of the two, so this is only what shows
        // when there is no next match.
        let saved_status = message.clone();
        app.hex_view.replace_dialog.status_message = Some(message);
        if !execute_find(app, true) {
            app.hex_view.replace_dialog.status_message = Some(saved_status);
        }
    } else {
        app.hex_view.replace_dialog.error_message = None;
        app.hex_view.replace_dialog.status_message =
            Some(crate::i18n::M::NotAtAMatch.tr(app.config.lang).to_string());
    }
}

fn execute_replace_all(app: &mut App) {
    use crate::hex::pattern_engine::{HexPattern, HexReplacer};

    let search_str = app.hex_view.replace_dialog.search_input.value().to_string();
    let replace_str = app.hex_view.replace_dialog.replace_input.value().to_string();

    let search_pat = match HexPattern::parse(&search_str) { Ok(p) => p, Err(e) => { app.hex_view.replace_dialog.error_message = Some(e.to_string()); return; } };
    let replace_pat = match HexPattern::parse(&replace_str) { Ok(p) => p, Err(e) => { app.hex_view.replace_dialog.error_message = Some(e.to_string()); return; } };

    // Find matches directly in effective buffer without cloning entire file to heap
    let (replacer, hits) = match app.with_effective_buffer(|buffer| {
        let replacer = HexReplacer::new(search_pat, replace_pat, buffer)?;
        let hits = replacer.find_all(buffer);
        Ok::<_, crate::hex::pattern_engine::PatternError>((replacer, hits))
    }) {
        Ok(pair) => pair,
        Err(e) => {
            app.hex_view.replace_dialog.error_message = Some(e.to_string());
            return;
        }
    };

    let count = hits.len();

    // The pattern no longer matches anything, so the highlight has to go with it -
    // otherwise the old hits stay painted over bytes that have already changed.
    app.hex_view.search.matches.clear();
    app.hex_view.search.match_index = None;
    app.hex_view.search.match_len = 0;

    for &start in &hits {
        replacer.replace_pattern().for_each_literal(|rel_idx, b| {
            crate::hex::edit::record_edit(app, start + rel_idx, b);
        });
    }

    app.hex_view.replace_dialog.error_message = None;
    app.hex_view.replace_dialog.status_message = Some(crate::i18n::fill(
        crate::i18n::M::ReplacedCount.tr(app.config.lang),
        &[&count.to_string()],
    ));
}

#[cfg(test)]
mod replace_dialog_tests {
    use crate::app::App;

    fn scratch(name: &str, bytes: &[u8]) -> (std::path::PathBuf, String) {
        let dir = std::env::temp_dir().join(format!("dz6_replace_{}", name));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("sample.bin");
        std::fs::write(&path, bytes).expect("write");
        let s = path.to_str().expect("utf-8").to_string();
        (dir, s)
    }

    fn app_with(bytes: &[u8], name: &str) -> (std::path::PathBuf, App) {
        let (dir, path) = scratch(name, bytes);
        let mut app = App::new();
        app.config.database = false;
        app.load_file(&path, 0, true).expect("open");
        (dir, app)
    }

    fn set_patterns(app: &mut App, find: &str, replace: &str) {
        app.hex_view.replace_dialog.search_input = tui_input::Input::new(find.to_string());
        app.hex_view.replace_dialog.replace_input = tui_input::Input::new(replace.to_string());
    }

    /// Find Next must match what the screen shows, i.e. the buffer with pending
    /// edits applied - not the bytes on disk.
    ///
    /// The pattern below exists only *after* an edit, so with the old raw-buffer
    /// search there was nothing to find.
    #[test]
    fn find_next_sees_pending_edits() {
        let (dir, mut app) = app_with(&[0x00; 0x40], "find_edits");

        // Create `AA BB` at offset 0x10 as an unsaved edit.
        app.hex_view.changed_bytes.insert(0x10, 0xAA);
        app.hex_view.changed_bytes.insert(0x11, 0xBB);

        set_patterns(&mut app, "AA BB", "CC DD");
        super::execute_find(&mut app, true);

        let status = app.hex_view.replace_dialog.status_message.clone();
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(
            app.hex_view.offset, 0x10,
            "the edited pattern should have been found at 0x10; status was {:?}",
            status
        );
    }

    /// Replace must not resurrect on-disk bytes over an existing edit.
    ///
    /// Offset 0x11 is edited to 0xBB. Replacing a wildcard pattern at 0x10 used to
    /// read the raw buffer, so the byte written back for the wildcard position was
    /// the on-disk 0x00 - silently discarding the edit.
    #[test]
    fn replace_one_preserves_earlier_edits_under_a_wildcard() {
        let (dir, mut app) = app_with(&[0x00; 0x40], "replace_wildcard");

        app.hex_view.changed_bytes.insert(0x10, 0x11);
        app.hex_view.changed_bytes.insert(0x11, 0xBB);
        app.hex_view.offset = 0x10;

        // Match the edited 0x11 and leave the next byte alone.
        set_patterns(&mut app, "11 ??", "22 ??");
        super::execute_replace_one(&mut app);

        let at_10 = app.hex_view.changed_bytes.get(&0x10).copied();
        let at_11 = app.hex_view.changed_bytes.get(&0x11).copied();
        let status = app.hex_view.replace_dialog.status_message.clone();
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(at_10, Some(0x22), "status was {:?}", status);
        assert_eq!(
            at_11,
            Some(0xBB),
            "the wildcard position must keep the pending edit, not revert to the on-disk byte"
        );
    }

    /// Replace All goes through the same buffer.
    #[test]
    fn replace_all_sees_pending_edits() {
        let (dir, mut app) = app_with(&[0x00; 0x40], "replace_all_edits");

        app.hex_view.changed_bytes.insert(0x20, 0x77);

        set_patterns(&mut app, "77", "88");
        super::execute_replace_all(&mut app);

        let at_20 = app.hex_view.changed_bytes.get(&0x20).copied();
        let status = app.hex_view.replace_dialog.status_message.clone();
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(
            at_20,
            Some(0x88),
            "the edited byte should have been matched and replaced; status was {:?}",
            status
        );
    }

    /// A clean file still works, so the change didn't only fix the edited case.
    #[test]
    fn replace_works_without_any_edits() {
        let mut bytes = vec![0x00; 0x40];
        bytes[0x08] = 0x99;
        let (dir, mut app) = app_with(&bytes, "replace_clean");
        app.hex_view.offset = 0x08;

        set_patterns(&mut app, "99", "5A");
        super::execute_replace_one(&mut app);

        let at_8 = app.hex_view.changed_bytes.get(&0x08).copied();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(at_8, Some(0x5A));
    }
}

#[cfg(test)]
mod modified_fkey_tests {
    use super::*;
    use crate::app::App;
    use crate::editor::{AppView, UIState};
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers};
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    fn app_with_file() -> App {
        let dir = std::env::temp_dir().join("dz6_modified_fkeys");
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join(format!("f_{}.bin", SEQ.fetch_add(1, Ordering::Relaxed)));
        std::fs::write(&path, vec![0x90u8; 0x200]).expect("write fixture");

        let mut app = App::new();
        app.config.database = false;
        // Writable, so nothing is refused for being read-only.
        app.load_file(path.to_str().expect("path"), 0, false).expect("open");
        app.file_info.is_read_only = false;
        app.editor_view = AppView::Hex;
        app.state = UIState::Normal;
        app
    }

    /// Dispatches the way `handle_events` does for a view: global first, then the
    /// view - but only if the global handler did not change the state.
    fn press(app: &mut App, code: KeyCode, modifiers: KeyModifiers) {
        let key = KeyEvent {
            code,
            modifiers,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        };
        let state_before = app.state;
        let _ = crate::global::events::handle_global_events(app, key);
        if app.state == state_before {
            match app.editor_view {
                AppView::Hex => {
                    let _ = crate::hex::events::hex_mode_events(app, key);
                }
                AppView::Disasm => {
                    let _ = crate::disasm::events::disasm_mode_events(app, key);
                }
                AppView::Text => {
                    let _ = crate::text::events::text_mode_events(app, key);
                }
                AppView::Header => {
                    let _ = crate::header::events::header_view_events(app, key);
                }
                AppView::Diff => {
                    let _ = crate::diff::events::diff_normal_events(app, key);
                }
            }
        }
    }

    /// Alt+F2 toggles the address column and nothing else.
    ///
    /// The global handler for it does not change the state, so the key went on to
    /// the Hex view as well - where a bare `F(2)` arm dropped into edit mode. Every
    /// modified F-key needs the plain arm to exclude the modifier.
    #[test]
    fn alt_f2_only_toggles_the_address_column() {
        let mut app = app_with_file();
        let before = app.hex_view.show_va;

        press(&mut app, KeyCode::F(2), KeyModifiers::ALT);

        assert_eq!(app.hex_view.show_va, !before, "the toggle must happen");
        assert!(
            app.state == UIState::Normal,
            "Alt+F2 must not enter edit mode"
        );
    }

    /// Plain F2 still enters edit mode.
    #[test]
    fn plain_f2_still_enters_edit_mode() {
        let mut app = app_with_file();
        press(&mut app, KeyCode::F(2), KeyModifiers::NONE);
        assert!(app.state == UIState::HexEditing);
    }

    /// Alt+F6 opens the image-base dialog instead of the strings list, and Alt+F7
    /// cycles the decoding width without the view seeing the key.
    #[test]
    fn other_modified_fkeys_do_not_fall_through() {
        let mut app = app_with_file();
        press(&mut app, KeyCode::F(6), KeyModifiers::ALT);
        assert!(
            app.state == UIState::DialogBase,
            "Alt+F6 should open the base dialog, not the strings list"
        );

        let mut app = app_with_file();
        press(&mut app, KeyCode::F(7), KeyModifiers::ALT);
        assert!(
            app.state == UIState::Normal && app.editor_view == AppView::Hex,
            "Alt+F7 must not switch to the Text view"
        );
    }

    #[test]
    fn key_press_clears_status_info_and_error() {
        let mut app = app_with_file();
        app.status_info = Some("Saved".to_string());
        app.status_error = Some("Error".to_string());

        let key = KeyEvent {
            code: KeyCode::Down,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        };
        let _ = dispatch_event(&mut app, Event::Key(key));

        assert!(app.status_info.is_none(), "status_info must be cleared on key press");
        assert!(app.status_error.is_none(), "status_error must be cleared on key press");
        assert!(app.status_bar_selection.is_none(), "status_bar_selection must be cleared on key press");
        assert!(!app.status_bar_dragging, "status_bar_dragging must be false on key press");
    }

    #[test]
    fn test_status_bar_mouse_drag_and_copy() {
        let mut app = app_with_file();
        app.command_area = ratatui::layout::Rect {
            x: 0,
            y: 20,
            width: 80,
            height: 1,
        };
        app.status_info = Some("HEX: 0x30  DEC: 48".to_string());

        // 1. Mouse Down on col 5
        let down_event = Event::Mouse(ratatui::crossterm::event::MouseEvent {
            kind: ratatui::crossterm::event::MouseEventKind::Down(ratatui::crossterm::event::MouseButton::Left),
            column: 5,
            row: 20,
            modifiers: KeyModifiers::NONE,
        });
        let _ = dispatch_event(&mut app, down_event);
        assert_eq!(app.status_bar_selection, Some((5, 5)));
        assert!(app.status_bar_dragging);

        // 2. Mouse Drag to col 9 ("0x30")
        let drag_event = Event::Mouse(ratatui::crossterm::event::MouseEvent {
            kind: ratatui::crossterm::event::MouseEventKind::Drag(ratatui::crossterm::event::MouseButton::Left),
            column: 9,
            row: 20,
            modifiers: KeyModifiers::NONE,
        });
        let _ = dispatch_event(&mut app, drag_event);
        assert_eq!(app.status_bar_selection, Some((5, 9)));
        assert!(app.status_bar_dragging);

        // 3. Mouse Up on col 9 -> copies "0x30" to clipboard
        let up_event = Event::Mouse(ratatui::crossterm::event::MouseEvent {
            kind: ratatui::crossterm::event::MouseEventKind::Up(ratatui::crossterm::event::MouseButton::Left),
            column: 9,
            row: 20,
            modifiers: KeyModifiers::NONE,
        });
        let _ = dispatch_event(&mut app, up_event);
        assert!(!app.status_bar_dragging);
        assert_eq!(app.status_bar_selection, Some((5, 9)));

        // Verify clipboard if available
        if let Ok(clip) = &mut app.clipboard
            && let Ok(text) = clip.get_text()
        {
            assert_eq!(text, "0x30");
        }

        // 4. Double click copies full string
        app.last_left_click = None;
        let click1 = Event::Mouse(ratatui::crossterm::event::MouseEvent {
            kind: ratatui::crossterm::event::MouseEventKind::Down(ratatui::crossterm::event::MouseButton::Left),
            column: 2,
            row: 20,
            modifiers: KeyModifiers::NONE,
        });
        let _ = dispatch_event(&mut app, click1);

        let click2 = Event::Mouse(ratatui::crossterm::event::MouseEvent {
            kind: ratatui::crossterm::event::MouseEventKind::Down(ratatui::crossterm::event::MouseButton::Left),
            column: 2,
            row: 20,
            modifiers: KeyModifiers::NONE,
        });
        let _ = dispatch_event(&mut app, click2);
        assert_eq!(app.status_bar_selection, Some((0, 18))); // "HEX: 0x30  DEC: 48" length is 18
        if let Ok(clip) = &mut app.clipboard
            && let Ok(text) = clip.get_text()
        {
            assert_eq!(text, "HEX: 0x30  DEC: 48");
        }
    }

    #[test]
    fn hex_mouse_column_matches_draw_layout() {
        let app = App::new();
        let addr_width = 8;
        let bpl = 16;
        let hex_start = addr_width + 1; // 9
        let (byte, target) = mouse_column_to_byte(&app, hex_start, addr_width, bpl);
        assert_eq!(byte, 0);
        assert_eq!(target, crate::editor::EditingTarget::Hex);

        // 15th byte in hex view: hex_start + 15 * 3 = 9 + 45 = 54
        let (byte15, target15) = mouse_column_to_byte(&app, hex_start + 45, addr_width, bpl);
        assert_eq!(byte15, 15);
        assert_eq!(target15, crate::editor::EditingTarget::Hex);

        // Enc1 start: hex_start + (16 * 3 - 1) + 1 = 9 + 47 + 1 = 57
        let enc1_start = hex_start + (bpl * 3 - 1) + 1;
        let (byte_enc, target_enc) = mouse_column_to_byte(&app, enc1_start, addr_width, bpl);
        assert_eq!(byte_enc, 0);
        assert_eq!(target_enc, crate::editor::EditingTarget::Enc1);
    }
}


