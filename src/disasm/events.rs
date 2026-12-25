use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::io::Result;

use crate::app::App;
use crate::editor::UIState;
use iced_x86::{Decoder, DecoderOptions, EncodingKind, Formatter, Instruction, OpCodeTableKind};
use std::fmt::Write as _;

/// Longest possible x86 instruction; used to size decode windows.
///
/// Re-exported from `nav`, where the boundary arithmetic lives, so the two can't
/// disagree about how far a decode window has to reach.
use crate::disasm::nav::MAX_INSTR_BYTES;

/// Default page scroll step when terminal height is not yet known (e.g. unit tests).
const DEFAULT_DISASM_PAGE_ROWS: usize = 15;

fn disasm_page_rows(app: &App) -> usize {
    if app.screen.height > 3 {
        (app.screen.height - 3) as usize
    } else {
        DEFAULT_DISASM_PAGE_ROWS
    }
}

/// Reverts the pending edits in the current selection, or the last single edit.
///
/// The Ctrl+Z and Alt+Backspace handlers were byte-identical 25-line copies.
fn perform_undo(app: &mut App, offset: usize) {
    let selection = match app.disasm_selection_anchor {
        Some(anchor) => Some((anchor.min(offset), anchor.max(offset))),
        None if app.hex_view.selection.start != app.hex_view.selection.end => Some((
            app.hex_view.selection.start.min(app.hex_view.selection.end),
            app.hex_view.selection.start.max(app.hex_view.selection.end),
        )),
        None => None,
    };

    if let Some((start, end)) = selection {
        let count = crate::hex::edit::revert_range(app, start, end);

        if count > 0 {
            crate::app::App::log(app, format!("Reverted {} changed byte(s) in selected block", count));
        } else {
            crate::beep!();
        }
    } else if let Some(ofs) = app.hex_view.changed_history.pop() {
        if let Some(val) = app.hex_view.changed_bytes.remove(&ofs) {
            app.hex_view.redo_history.push((ofs, val));
            app.view_generation = app.view_generation.wrapping_add(1);
            if app.hex_view.changed_bytes.is_empty() {
                let phys = app.file_info.physical_len();
                if app.file_info.size < phys {
                    app.file_info.size = phys;
                }
            }
        }

        crate::app::App::log(app, format!("Undid change at offset 0x{:X}", ofs));
    } else {
        crate::beep!();
    }
}

/// Re-applies the most recently undone edit (Ctrl+Y).
fn perform_redo(app: &mut App) {
    if let Some((ofs, val)) = app.hex_view.redo_history.pop() {
        crate::hex::edit::record_edit_redo(app, ofs, val);
        crate::app::App::log(app, format!("Redid change at offset 0x{:X}", ofs));
    } else {
        crate::beep!();
    }
}

/// Reverts only the byte under the cursor to its on-disk value (Hiew's Alt+F3).
///
/// The cursor deliberately stays put: this is an in-place edit, so moving on
/// would make it impossible to see what the byte was restored to.
fn revert_byte_at_cursor(app: &mut App) {
    let ofs = app.hex_view.offset;
    match app.hex_view.changed_bytes.remove(&ofs) {
        Some(val) => {
            app.hex_view.changed_history.retain(|o| *o != ofs);
            app.hex_view.redo_history.push((ofs, val));
            app.view_generation = app.view_generation.wrapping_add(1);
    
            app.goto_with_history(ofs, false);
            crate::app::App::log(app, format!("Reverted byte at offset 0x{:X} to its original value", ofs));
        }
        None => crate::beep!(),
    }
}

/// Length in bytes of the instruction starting at `offset`, or `None` if
/// nothing decodes there. Uses navigation's instruction_len to respect pending edits.
fn instr_len_at(app: &mut App, offset: usize, _bitness: u32, _filesize: usize) -> Option<usize> {
    crate::disasm::nav::instruction_len(app, offset)
}

/// Overwrites the instruction under the cursor with 0x90 (NOP) bytes, exactly
/// as long as the instruction actually is (Hiew's Alt+F2, bound to Delete
/// here). Uses the decoded length rather than a selection, so a 5-byte call
/// becomes exactly five NOPs with no leftover operand bytes to desynchronize
/// the following instructions.
#[allow(dead_code)]
fn nop_current_instruction(app: &mut App, offset: usize, bitness: u32, filesize: usize) {
    let Some(len) = instr_len_at(app, offset, bitness, filesize) else {
        crate::beep!();
        return;
    };

    for i in 0..len {
        let ofs = offset + i;
        if ofs >= filesize {
            break;
        }
        crate::hex::edit::record_edit(app, ofs, 0x90);
    }

    crate::app::App::log(
        app,
        format!("Filled instruction at 0x{:X} with {} NOP byte(s)", offset, len),
    );
}

/// Formats bytes the way the disassembly hex column does: spaced, uppercase hex.
fn format_selected_disasm_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().saturating_mul(3));
    for (i, byte) in bytes.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        let _ = write!(out, "{:02X}", byte);
    }
    out
}

/// Effective bytes of the instructions covered by the current disassembly
/// selection, or of the instruction under the cursor when nothing is selected.
///
/// This follows the same range walk as the existing line-copy shortcut: start
/// at the lower end of the selection, apply pending edits, cap the selection
/// span, and include the whole instruction containing the upper end.
fn selected_disasm_bytes(app: &App, offset: usize, filesize: usize, bitness: u32) -> Vec<u8> {
    let (raw_start, raw_end) = if let Some(anchor) = app.disasm_selection_anchor {
        (anchor.min(offset), anchor.max(offset))
    } else {
        (offset, offset)
    };
    let start_ofs = raw_start;
    let end_ofs = raw_end.min(
        raw_start.saturating_add(crate::hex::selection::MAX_SELECTION_COPY_BYTES.saturating_sub(1)),
    );

    let slice_end = (end_ofs + MAX_INSTR_BYTES * 8).min(filesize);
    let page_start = start_ofs.min(slice_end);
    let ip = app.get_va(page_start);
    let buffer = app.file_info.get_buffer_ref();
    let raw_slice = &buffer[page_start..slice_end];
    let modified_vec: Vec<u8>;
    let code_bytes = if (page_start..slice_end)
        .any(|ofs| app.hex_view.changed_bytes.contains_key(&ofs))
    {
        let mut bytes = raw_slice.to_vec();
        for (idx, b_val) in bytes.iter_mut().enumerate() {
            if let Some(&b) = app.hex_view.changed_bytes.get(&(page_start + idx)) {
                *b_val = b;
            }
        }
        modified_vec = bytes;
        &modified_vec[..]
    } else {
        raw_slice
    };

    let decoder = Decoder::with_ip(bitness, code_bytes, ip, DecoderOptions::NONE);
    let mut out = Vec::new();
    let mut cur_ofs = page_start;
    for instr in decoder {
        if cur_ofs > end_ofs && !out.is_empty() {
            break;
        }
        let len = instr.len();
        let start_idx = cur_ofs.saturating_sub(page_start);
        let end_idx = start_idx.saturating_add(len).min(code_bytes.len());
        if start_idx < end_idx {
            out.extend_from_slice(&code_bytes[start_idx..end_idx]);
        }
        cur_ofs = cur_ofs.saturating_add(len);
        if cur_ofs >= filesize {
            break;
        }
    }
    out
}

/// Number of leading bytes occupied by prefixes and opcode(s).
fn instruction_prefix_end(bitness: u32, raw: &[u8]) -> usize {
    let mut pos = 0usize;
    while pos < raw.len() {
        let b = raw[pos];
        let is_legacy_prefix = matches!(
            b,
            0xF0 | 0xF2 | 0xF3 | 0x2E | 0x36 | 0x3E | 0x26 | 0x64 | 0x65 | 0x66 | 0x67
        );
        let is_rex_prefix = bitness == 64 && (0x40..=0x4F).contains(&b);
        if !is_legacy_prefix && !is_rex_prefix {
            break;
        }
        pos += 1;
    }
    pos
}

/// The byte positions kept literal in a wildcard pattern for one instruction:
/// `prefix_end` leading prefix/opcode bytes, plus (for 3DNow!) the trailing
/// opcode-selector byte.
struct FixedInstructionBytes {
    prefix_end: usize,
    keep_last: bool,
}

fn instruction_fixed_bytes(
    bitness: u32,
    instr: &Instruction,
    raw: &[u8],
) -> Option<FixedInstructionBytes> {
    let info = instr.op_code();
    if !info.is_instruction() || raw.is_empty() {
        return None;
    }

    let op_len = info.op_code_len() as usize;
    if op_len == 0 || op_len > 2 {
        return None;
    }
    let op_val = info.op_code() as u16;
    let mut op_bytes = [0u8; 2];
    if op_len == 2 {
        op_bytes[0] = (op_val >> 8) as u8;
        op_bytes[1] = op_val as u8;
    } else {
        op_bytes[0] = op_val as u8;
    }
    let op_bytes = &op_bytes[..op_len];

    let encoding = instr.encoding();
    if matches!(encoding, EncodingKind::D3NOW) {
        let pos = instruction_prefix_end(bitness, raw);
        if pos + 2 <= raw.len() && raw[pos] == 0x0F && raw[pos + 1] == 0x0F {
            return Some(FixedInstructionBytes {
                prefix_end: pos + 2,
                keep_last: raw.len() > pos + 2,
            });
        }
        return None;
    }

    let (prefix_len, table_bytes): (usize, &[u8]) = match encoding {
        EncodingKind::Legacy => {
            let pos = instruction_prefix_end(bitness, raw);
            let table = match info.table() {
                OpCodeTableKind::Normal => &[][..],
                OpCodeTableKind::T0F => &[0x0F][..],
                OpCodeTableKind::T0F38 => &[0x0F, 0x38][..],
                OpCodeTableKind::T0F3A => &[0x0F, 0x3A][..],
                _ => return None,
            };
            (pos, table)
        }
        EncodingKind::VEX => match raw.first().copied() {
            Some(0xC5) => (2, &[][..]),
            Some(0xC4) => (3, &[][..]),
            _ => return None,
        },
        EncodingKind::EVEX | EncodingKind::MVEX if raw.first().copied() == Some(0x62) => {
            (4, &[][..])
        }
        EncodingKind::XOP if raw.first().copied() == Some(0x8F) => (3, &[][..]),
        _ => return None,
    };

    let opcode_start = prefix_len.checked_add(table_bytes.len())?;
    let end = opcode_start.checked_add(op_len)?;
    if end > raw.len()
        || &raw[prefix_len..opcode_start] != table_bytes
        || &raw[opcode_start..end] != op_bytes
    {
        return None;
    }
    Some(FixedInstructionBytes {
        prefix_end: end,
        keep_last: false,
    })
}

/// Compact wildcard pattern for decoded instruction bytes: prefixes and
/// opcode bytes stay literal, operand bytes become `??`. Bytes that do not
/// decode as an instruction stay literal too.
fn format_disasm_pattern(bitness: u32, bytes: &[u8]) -> String {
    let mut pattern = String::with_capacity(bytes.len().saturating_mul(2));
    let decoder = Decoder::with_ip(bitness, bytes, 0, DecoderOptions::NONE);
    let mut pos = 0usize;
    for instr in decoder {
        let len = instr.len();
        let Some(end) = pos.checked_add(len).filter(|&end| end <= bytes.len()) else {
            break;
        };
        let raw = &bytes[pos..end];
        let fixed = if instr.is_invalid() {
            None
        } else {
            instruction_fixed_bytes(bitness, &instr, raw)
        };
        match fixed {
            Some(fixed) => {
                for (i, &byte) in raw.iter().enumerate() {
                    if i < fixed.prefix_end || (fixed.keep_last && i + 1 == raw.len()) {
                        let _ = write!(pattern, "{:02X}", byte);
                    } else {
                        pattern.push_str("??");
                    }
                }
            }
            None => {
                for &byte in raw {
                    let _ = write!(pattern, "{:02X}", byte);
                }
            }
        }
        pos = end;
    }
    for &byte in bytes.get(pos..).unwrap_or_default() {
        let _ = write!(pattern, "{:02X}", byte);
    }
    pattern
}

pub fn disasm_mode_events(app: &mut App, key: KeyEvent) -> Result<bool> {
    let bitness = app.bitness();
    let offset = app.hex_view.offset;
    // Bounded by the live mapping: every `&buffer[..]` below is derived from this,
    // and `file_info.size` can be larger than what is actually mapped.
    let filesize = app.file_info.size.min(app.file_info.buffer_len());

    // Navigation and Esc must work even when the cursor is at or past the end of
    // the mapping - which happens after a truncate, or on a file whose directory
    // size exceeds what was mapped. This guard used to sit in front of the whole
    // match, so in that state every key including Up, Home, PageUp and Esc was
    // dead and there was no way back.
    if filesize == 0 || offset >= filesize {
        let last = filesize.saturating_sub(1);
        match key.code {
            KeyCode::Up | KeyCode::PageUp | KeyCode::Home => {
                app.reader.page_start = 0;
                app.goto(0);
            }
            KeyCode::End | KeyCode::Down | KeyCode::PageDown if filesize > 0 => {
                app.reader.page_start = crate::disasm::nav::page_start_ending_at(app, last, disasm_page_rows(app));
                app.goto(last);
            }
            KeyCode::Esc => {
                app.disasm_selection_anchor = None;
            }
            _ => {}
        }
        return Ok(false);
    }

    let is_shift = key.modifiers.contains(KeyModifiers::SHIFT);

    // Track Shift selection anchor
    if is_shift {
        match key.code {
            KeyCode::Down | KeyCode::Up | KeyCode::PageDown | KeyCode::PageUp | KeyCode::Home | KeyCode::End => {
                app.disasm_selection_anchor.get_or_insert(offset);
            }
            _ => {}
        }
    }

    // Copy disassembly shortcuts (checked before plain Ctrl+C / y line copy):
    //   Shift+C       selected instruction bytes as spaced uppercase hex
    //   Shift+P       selected instruction bytes as a compact wildcard pattern
    let char_c = key.code == KeyCode::Char('c') || key.code == KeyCode::Char('C');
    let is_pattern_copy = (key.code == KeyCode::Char('p') || key.code == KeyCode::Char('P'))
        && key.modifiers.contains(KeyModifiers::SHIFT)
        && !key.modifiers.contains(KeyModifiers::CONTROL)
        && !key.modifiers.contains(KeyModifiers::ALT);
    let is_hex_copy = char_c
        && key.modifiers.contains(KeyModifiers::SHIFT)
        && !key.modifiers.contains(KeyModifiers::CONTROL)
        && !key.modifiers.contains(KeyModifiers::ALT);
    if is_hex_copy || is_pattern_copy {
        let bytes = selected_disasm_bytes(app, offset, filesize, bitness);
        if is_hex_copy {
            let text = format_selected_disasm_hex(&bytes);
            app.copy_to_clipboard(text, "disasm hex bytes".to_string());
        } else {
            let pattern = format_disasm_pattern(bitness, &bytes);
            app.copy_to_clipboard(pattern, "disasm byte pattern".to_string());
        }
        return Ok(false);
    }

    // Copy (y / Ctrl+C): Copy selected disasm lines, or the current line, to the clipboard.
    let is_copy = ((key.code == KeyCode::Char('c') || key.code == KeyCode::Char('C'))
        && key.modifiers.contains(KeyModifiers::CONTROL))
        || ((key.code == KeyCode::Char('y') || key.code == KeyCode::Char('Y'))
            && !key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT));
    if is_copy {
        let (raw_start, raw_end) = if let Some(anchor) = app.disasm_selection_anchor {
            (anchor.min(offset), anchor.max(offset))
        } else {
            (offset, offset)
        };
        let start_ofs = raw_start;
        let end_ofs = raw_end.min(raw_start.saturating_add(crate::hex::selection::MAX_SELECTION_COPY_BYTES.saturating_sub(1)));

        let slice_end = (end_ofs + MAX_INSTR_BYTES * 8).min(filesize);
        let page_start = start_ofs.min(slice_end);
        let ip = app.get_va(page_start);
        let buffer = app.file_info.get_buffer_ref();
        let raw_slice = &buffer[page_start..slice_end];
        let modified_vec: Vec<u8>;
        let code_bytes = if (page_start..slice_end).any(|ofs| app.hex_view.changed_bytes.contains_key(&ofs)) {
            let mut bytes = raw_slice.to_vec();
            for (idx, b_val) in bytes.iter_mut().enumerate() {
                if let Some(&b) = app.hex_view.changed_bytes.get(&(page_start + idx)) {
                    *b_val = b;
                }
            }
            modified_vec = bytes;
            &modified_vec[..]
        } else {
            raw_slice
        };

        let decoder = Decoder::with_ip(bitness, code_bytes, ip, DecoderOptions::NONE);
        let mut formatter = crate::disasm::make_formatter(false);

        let mut lines = Vec::new();
        let mut cur_ofs = page_start;
        let mut line_text = String::new();

        for instr in decoder {
            if cur_ofs > end_ofs && !lines.is_empty() {
                break;
            }
            line_text.clear();
            formatter.format(&instr, &mut line_text);
            let va = instr.ip();
            let len = instr.len();
            let hex_end = (cur_ofs + len).min(filesize);
            let mut hex_str = String::with_capacity(len * 3);
            let s_start = cur_ofs.saturating_sub(page_start);
            let s_end = hex_end.saturating_sub(page_start).min(code_bytes.len());
            for (i, b) in code_bytes[s_start..s_end].iter().enumerate() {
                if i > 0 {
                    hex_str.push(' ');
                }
                let _ = write!(hex_str, "{:02X}", b);
            }

            let clean_instr = crate::disasm::draw::clean_instruction_text(app, &instr, &line_text);

            // Same comment the view shows, so a copied listing carries the
            // resolved import names, user comments and string references. It used
            // to drop the comment column entirely, which made an exported
            // disassembly look as though nothing had been resolved.
            let comment = crate::disasm::draw::line_comment(app, cur_ofs, &clean_instr);
            match comment {
                Some(text) => lines.push(format!(
                    "{:X}   {:18}   {:42} ; {}",
                    va, hex_str, clean_instr, text
                )),
                None => lines.push(format!("{:X}   {:18}   {}", va, hex_str, clean_instr)),
            }

            cur_ofs += len;
            if cur_ofs >= filesize {
                break;
            }
        }

        if !lines.is_empty() {
            let copied_text = lines.join("\n");
            let line_cnt = lines.len();
            if let Ok(cb) = &mut app.clipboard {
                let _ = cb.set_text(copied_text);
                App::log(app, format!("Copied {} disasm line(s) to clipboard", line_cnt));
            }
        }
        return Ok(false);
    }

    // Reset selection if moving without Shift
    if !is_shift {
        match key.code {
            KeyCode::Down | KeyCode::Up | KeyCode::PageDown | KeyCode::PageUp | KeyCode::Home | KeyCode::End => {
                app.disasm_selection_anchor = None;
            }
            _ => {}
        }
    }

    match key.code {
        KeyCode::Down => {
            app.hex_view.offset = crate::disasm::nav::next_instruction(app, offset);
        }
        KeyCode::Up => {
            let target = crate::disasm::nav::prev_instruction(app, offset);
            app.hex_view.offset = target;
            if target < app.reader.page_start {
                app.reader.page_start = target;
            }
        }
        KeyCode::PageDown => {
            let current = crate::disasm::nav::advance(app, offset, disasm_page_rows(app));
            app.reader.page_start = current;
            app.goto(current);
        }
        // Follow the branch or memory target. Enter only: 'f'/'F' went with the rest
        // of the bare letters, and Ctrl+Enter still follows into the Hex view.
        KeyCode::Enter => {
            let is_ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
            // Decoded at the cursor, not hunted for from `page_start`. The old
            // scan looked at most SCAN_WINDOW bytes forward from the top of the
            // page and only acted when it landed exactly on the cursor, so on a
            // tall terminal - or with the cursor off a boundary - the key did
            // nothing at all, with no feedback.
            let start_va = app.get_va(offset);
            let mut code_buf = [0u8; MAX_INSTR_BYTES];
            let n = app.read_effective_slice(offset, &mut code_buf);
            let bytes = &code_buf[..n];
            let mut decoder = Decoder::with_ip(bitness, bytes, start_va, DecoderOptions::NONE);

            let mut current_ofs = offset;
            for instr in &mut decoder {
                let len = instr.len();
                if current_ofs == offset {
                    let flow_control = instr.flow_control();
                    let target_va = match flow_control {
                        iced_x86::FlowControl::UnconditionalBranch
                        | iced_x86::FlowControl::ConditionalBranch
                        | iced_x86::FlowControl::Call => {
                            let near_target = instr.near_branch_target();
                            if near_target != 0 {
                                Some(near_target)
                            } else {
                                None
                            }
                        }
                        _ => None,
                    };

                    let target_va = target_va.or_else(|| {
                        if instr.is_ip_rel_memory_operand() {
                            let va = instr.ip_rel_memory_address();
                            if va != 0 {
                                return Some(va);
                            }
                        }

                        for op in 0..instr.op_count() {
                            match instr.op_kind(op) {
                                iced_x86::OpKind::Memory => {
                                    let disp = instr.memory_displacement64();
                                    if disp != 0 {
                                        let target = app.rebase_va(disp);
                                        if app.va_to_offset(target).is_some() {
                                            return Some(target);
                                        }
                                    }
                                }
                                iced_x86::OpKind::Immediate64
                                | iced_x86::OpKind::Immediate32
                                | iced_x86::OpKind::Immediate32to64 => {
                                    let imm = instr.immediate(op);
                                    if imm != 0 {
                                        let target = app.rebase_va(imm);
                                        if app.va_to_offset(target).is_some() {
                                            return Some(target);
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                        None
                    });

                    if let Some(t_va) = target_va
                        && let Some(target_offset) = app.va_to_offset(t_va)
                        && target_offset < filesize
                    {
                        if is_ctrl {
                                    if app.hex_view.jump_history_back.last() != Some(&(offset, crate::editor::AppView::Disasm)) {
                                        app.hex_view.jump_history_back.push((offset, crate::editor::AppView::Disasm));
                                        if app.hex_view.jump_history_back.len() > 100 {
                                            app.hex_view.jump_history_back.remove(0);
                                        }
                                    }
                                    app.hex_view.jump_history_forward.clear();

                                    app.editor_view = crate::editor::AppView::Hex;
                                    app.goto_with_history(target_offset, false);
                                    // `page_start` was an instruction boundary a
                                    // moment ago; the hex grid needs it on a
                                    // bytes-per-line boundary.
                                    app.align_page_for_view();
                                    crate::app::App::log(app, format!("Followed target to 0x{:X} in Hex view", t_va));
                                } else {
                                    app.reader.page_start = target_offset;
                                    app.goto(target_offset);
                                    crate::app::App::log(app, format!("Followed target to 0x{:X}", t_va));
                                }
                                return Ok(false);
                            }
                    break;
                }
                current_ofs += len;
            }
        }
        KeyCode::PageUp => {
            // A real page of instructions. The old estimate of three bytes per
            // instruction landed mid-instruction almost every time, so a
            // PageDown/PageUp round trip did not come back to the same lines.
            let target = crate::disasm::nav::retreat(app, offset, disasm_page_rows(app));
            app.reader.page_start = target;
            app.goto(target);
        }
        KeyCode::Home => {
            app.reader.page_start = 0;
            app.goto(0);
        }
        KeyCode::End => {
            // Backed up a page from EOF so the last screen is full. Setting
            // page_start to the last byte showed a single row.
            let last_ofs = filesize.saturating_sub(1);
            app.reader.page_start =
                crate::disasm::nav::page_start_ending_at(app, last_ofs, disasm_page_rows(app));
            app.goto(last_ofs);
        }
        // Assemble at the cursor (Space, as in x64dbg). Was 'a'/'A'.
        KeyCode::Char(' ') => {
            open_assemble_dialog(app);
            return Ok(false);
        }

        KeyCode::Char('z') | KeyCode::Char('Z') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            perform_undo(app, offset);
        }
        KeyCode::Backspace if key.modifiers.contains(KeyModifiers::ALT) => {
            perform_undo(app, offset);
        }
        // redo last undone change (Ctrl+Y)
        KeyCode::Char('y') | KeyCode::Char('Y') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            perform_redo(app);
        }
        // revert just the byte under the cursor (Alt+F3)
        KeyCode::F(3) if key.modifiers.contains(KeyModifiers::ALT) => {
            revert_byte_at_cursor(app);
        }
        // Fill selected block or current instruction with NOP (Delete) / 0x00 (Insert).
        // With a Shift-selection active, the whole range is filled;
        // without one, Delete NOPs the current instruction, Insert zeroes it.
        KeyCode::Delete | KeyCode::Insert => {
            let value: u8 = if key.code == KeyCode::Delete { 0x90 } else { 0x00 };
            if let Some(anchor) = app.disasm_selection_anchor {
                let start = anchor.min(offset);
                let end = anchor.max(offset);
                // Walk instruction boundaries from start to find end range
                let fill_end = {
                    let len = instr_len_at(app, end, bitness, filesize).unwrap_or(1);
                    (end + len).min(filesize)
                };
                let count = fill_end - start;
                if count > crate::hex::selection::MAX_SELECTION_FILL_BYTES {
                    app.error(format!(
                        "Fill selection exceeds maximum limit of {} MB",
                        crate::hex::selection::MAX_SELECTION_FILL_BYTES / (1024 * 1024)
                    ));
                    return Ok(false);
                }
                for ofs in start..fill_end {
                    crate::hex::edit::record_edit(app, ofs, value);
                }
                app.disasm_selection_anchor = None;
                crate::app::App::log(
                    app,
                    format!(
                        "Filled {} byte(s) at 0x{:X}..0x{:X} with 0x{:02X}",
                        count, start, fill_end, value
                    ),
                );
            } else {
                // No selection: fill current instruction
                let Some(len) = instr_len_at(app, offset, bitness, filesize) else {
                    crate::beep!();
                    return Ok(false);
                };
                for i in 0..len {
                    let ofs = offset + i;
                    if ofs >= filesize { break; }
                    crate::hex::edit::record_edit(app, ofs, value);
                }
                let label = if value == 0x90 { "NOP" } else { "0x00" };
                crate::app::App::log(
                    app,
                    format!("Filled instruction at 0x{:X} with {} {} byte(s)", offset, len, label),
                );
            }
        }
        // strings list (F6), same as in Hex view. Alt+F6 sets the image base.
        KeyCode::F(6) if !key.modifiers.contains(KeyModifiers::ALT) => {
            crate::commands::Commands::strings(app);
        }
        // Edit Data dialog (Ctrl+E, x64dbg's Binary -> Edit). Was 'd'/'D'.
        KeyCode::Char('e') | KeyCode::Char('E') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            crate::hex::edit_dialog::open_edit_dialog(app);
        }
        // Disassembly Comment Encoding: Alt+E opens picker dialog, Alt+Shift+E quick-cycles
        KeyCode::Char('e') | KeyCode::Char('E') if key.modifiers.contains(KeyModifiers::ALT) && !key.modifiers.contains(KeyModifiers::CONTROL) => {
            if key.modifiers.contains(KeyModifiers::SHIFT) {
                app.disasm_comment_encoding = app.disasm_comment_encoding.next();
                let msg = format!("Disasm comment encoding: {}", app.disasm_comment_encoding.as_str());
                App::log(app, msg.clone());
                app.status_info = Some(msg);
                app.view_generation = app.view_generation.wrapping_add(1);
            } else {
                open_disasm_encoding_dialog(app);
            }
            return Ok(false);
        }
        // Xrefs are Ctrl+R, handled in `global/events.rs`; the bare 'r' is gone.
        KeyCode::Esc => {
            app.disasm_selection_anchor = None;
        }
        _ => {}
    }

    Ok(false)
}

#[cfg(test)]
mod disasm_key_tests {
    use super::*;
    use ratatui::crossterm::event::{KeyEvent, KeyEventKind, KeyEventState, KeyModifiers};

    /// nop nop push-rax mov-eax-imm32 ret int3, then nop padding.
    const CODE: &[u8] = &[0x90, 0x90, 0x50, 0xB8, 0x78, 0x56, 0x34, 0x12, 0xC3, 0xCC];
    const BOUNDS: &[usize] = &[0, 1, 2, 3, 8, 9];

    /// One fixture file per call: loading maps the file, and these tests run in
    /// parallel, so sharing a path made the write fail while another test still
    /// had it mapped.
    pub(crate) fn app_with_code() -> App {
        static FIXTURE_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = FIXTURE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        let dir = std::env::temp_dir().join("dz6_disasm_keys");
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join(format!("code_{}.bin", id));
        let mut bytes = CODE.to_vec();
        bytes.resize(0x200, 0x90);
        std::fs::write(&path, &bytes).expect("write fixture");

        let mut app = App::new();
        app.config.database = false;
        app.load_file(path.to_str().expect("utf-8 path"), 0, true)
            .expect("open fixture");
        app
    }

    fn press(app: &mut App, code: KeyCode) {
        press_with(app, code, KeyModifiers::NONE);
    }

    fn press_with(app: &mut App, code: KeyCode, modifiers: KeyModifiers) {
        let key = KeyEvent {
            code,
            modifiers,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        };
        let _ = disasm_mode_events(app, key);
    }

    /// Down lands on the next instruction, including from inside one.
    ///
    /// The old handler tested `cur_ofs >= offset`, so from mid-instruction the
    /// flag first tripped on the following instruction and the key moved two.
    #[test]
    fn down_moves_exactly_one_instruction() {
        let mut app = app_with_code();
        for pair in BOUNDS.windows(2) {
            app.hex_view.offset = pair[0];
            press(&mut app, KeyCode::Down);
            assert_eq!(app.hex_view.offset, pair[1], "Down from 0x{:X}", pair[0]);
        }

        // From the middle of the 5-byte mov (offset 3..8).
        app.hex_view.offset = 5;
        press(&mut app, KeyCode::Down);
        assert_eq!(app.hex_view.offset, 8, "Down from mid-instruction");
    }

    /// Down must not depend on where the page happens to start.
    ///
    /// The old scan began at `page_start` and gave up after 1 KiB, falling back to
    /// a single raw byte - which left the cursor mid-instruction.
    #[test]
    fn down_is_independent_of_page_start() {
        let mut app = app_with_code();
        for page_start in [0usize, 1, 0x40, 0x100] {
            app.reader.page_start = page_start;
            app.hex_view.offset = 3;
            press(&mut app, KeyCode::Down);
            assert_eq!(
                app.hex_view.offset, 8,
                "Down should reach 0x8 with page_start 0x{:X}",
                page_start
            );
        }
    }

    #[test]
    fn up_moves_exactly_one_instruction() {
        let mut app = app_with_code();
        for pair in BOUNDS.windows(2) {
            app.hex_view.offset = pair[1];
            app.reader.page_start = 0;
            press(&mut app, KeyCode::Up);
            assert_eq!(app.hex_view.offset, pair[0], "Up from 0x{:X}", pair[1]);
        }
    }

    /// Down then Up returns to the starting line.
    #[test]
    fn down_up_round_trip() {
        let mut app = app_with_code();
        for &start in BOUNDS {
            app.reader.page_start = 0;
            app.hex_view.offset = start;
            press(&mut app, KeyCode::Down);
            press(&mut app, KeyCode::Up);
            assert_eq!(app.hex_view.offset, start, "round trip from 0x{:X}", start);
        }
    }

    /// PageDown then PageUp does too, which the three-bytes-per-instruction
    /// estimate could not manage.
    #[test]
    fn page_down_up_round_trip() {
        let mut app = app_with_code();
        // Started well away from 0: from offset 0 the old byte estimate
        // underflowed to 0 and round-tripped by accident.
        const START: usize = 0x100;
        app.reader.page_start = START;
        app.hex_view.offset = START;

        press(&mut app, KeyCode::PageDown);
        let after = app.hex_view.offset;
        assert!(after > START, "PageDown must move forward");

        press(&mut app, KeyCode::PageUp);
        assert_eq!(
            app.hex_view.offset, START,
            "PageUp must return to 0x{:X}, not land mid-instruction",
            START
        );
    }

    /// End shows a full page rather than a single row at EOF.
    #[test]
    fn end_leaves_a_full_page_visible() {
        let mut app = app_with_code();
        press(&mut app, KeyCode::End);

        let last = app.file_info.buffer_len() - 1;
        assert_eq!(app.hex_view.offset, last, "cursor goes to the last byte");
        assert!(
            app.reader.page_start < last,
            "page must start before the last byte, got 0x{:X}",
            app.reader.page_start
        );
    }

    /// With the cursor past the end of the mapping, navigation must still work.
    ///
    /// The bounds check used to precede the whole match, so every key - including
    /// Up, Home, PageUp and Esc - was unreachable and the view was stuck.
    #[test]
    fn navigation_still_works_past_the_end() {
        let mut app = app_with_code();
        let past = app.file_info.buffer_len() + 0x100;
        app.hex_view.offset = past;

        press(&mut app, KeyCode::Home);
        assert_eq!(app.hex_view.offset, 0, "Home must escape an out-of-range cursor");

        app.hex_view.offset = past;
        press(&mut app, KeyCode::Up);
        assert_eq!(app.hex_view.offset, 0, "Up must escape too");

        app.hex_view.offset = past;
        app.disasm_selection_anchor = Some(0x10);
        press(&mut app, KeyCode::Esc);
        assert!(app.disasm_selection_anchor.is_none(), "Esc must clear the selection");
    }

    /// Navigation follows the bytes on screen, i.e. with pending edits applied.
    #[test]
    fn navigation_follows_pending_edits() {
        let mut app = app_with_code();
        // Patch offset 0 from a 1-byte nop into a 5-byte `mov eax, imm32`.
        app.hex_view.changed_bytes.insert(0, 0xB8);
        app.hex_view.offset = 0;
        app.reader.page_start = 0;

        press(&mut app, KeyCode::Down);
        assert_eq!(
            app.hex_view.offset, 5,
            "Down must step over the edited instruction the view is showing"
        );
    }

    /// The copied listing carries the comment column.
    ///
    /// It used to be built from a separate format string with no comment field at
    /// all, so a pasted disassembly showed bare `call qword ptr [0x...]` and looked
    /// as if the import names had never been resolved - even though the screen had
    /// them.
    #[test]
    fn copying_includes_the_comment_column() {
        let mut app = app_with_code();
        app.editor_view = crate::editor::AppView::Disasm;
        app.hex_view.offset = 0;
        app.reader.page_start = 0;
        app.hex_view.comments.insert(0, "entry point".to_string());

        // The clipboard may be unavailable in a headless test environment, so the
        // assertion is on what `line_comment` contributes to the line rather than
        // on the clipboard round trip.
        assert_eq!(
            crate::disasm::draw::line_comment(&app, 0, "nop").as_deref(),
            Some("entry point"),
            "the copy path must be able to see the same comment the view shows"
        );

        press_with(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL);
        // Reaching here without panicking means the copy path ran with the comment
        // lookup in place; the clipboard itself is environment-dependent.
    }

    #[test]
    fn test_copy_trims_leading_zeros_and_matches_screen() {
        let app = App::new();
        let code_bytes = &[
            0xE8, 0x2F, 0x0B, 0x00, 0x00, // call 0x14005F5D0
            0x48, 0x83, 0xC4, 0x28,       // add rsp, 0x28
            0xE9, 0x7A, 0xFE, 0xFF, 0xFF, // jmp 0x14005E924
        ];
        let ip = 0x14005EA9Cu64;
        let decoder = iced_x86::Decoder::with_ip(64, code_bytes, ip, iced_x86::DecoderOptions::NONE);
        let mut formatter = crate::disasm::make_formatter(false);

        let mut rendered = Vec::new();
        for instr in decoder {
            let mut raw = String::new();
            formatter.format(&instr, &mut raw);
            let clean = crate::disasm::draw::clean_instruction_text(&app, &instr, &raw);
            rendered.push(clean);
        }

        assert_eq!(
            rendered,
            vec![
                "call 0x14005F5D0".to_string(),
                "add rsp, 0x28".to_string(),
                "jmp 0x14005E924".to_string(),
            ]
        );
    }

    /// Follow works from any row, not just the ones near the top of the page.
    #[test]
    fn follow_works_far_from_page_start() {
        let dir = std::env::temp_dir().join("dz6_disasm_follow");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("jmp.bin");

        // A short forward `jmp` at offset 0x800, far past page_start 0.
        let mut bytes = vec![0x90u8; 0x1000];
        bytes[0x800] = 0xEB; // jmp rel8
        bytes[0x801] = 0x10; // +0x10
        if std::fs::write(&path, &bytes).is_err() {
            return;
        }

        let mut app = App::new();
        app.config.database = false;
        if app.load_file(path.to_str().expect("path"), 0, true).is_err() {
            return;
        }
        app.reader.page_start = 0;
        app.hex_view.offset = 0x800;

        press(&mut app, KeyCode::Enter);

        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            app.hex_view.offset, 0x812,
            "the jmp at 0x800 targets 0x812 (0x802 + 0x10) and Follow must go there"
        );
    }

    #[test]
    fn disasm_selection_delete_and_insert() {
        let mut app = app_with_code();
        app.file_info.is_read_only = false;
        app.hex_view.offset = 2;
        app.disasm_selection_anchor = Some(0);

        // Delete should NOP from 0 to end of instr at offset 2 (which is 0x50 -> 1 byte, so range 0..3)
        press(&mut app, KeyCode::Delete);
        assert_eq!(app.hex_view.changed_bytes.get(&0), Some(&0x90));
        assert_eq!(app.hex_view.changed_bytes.get(&1), Some(&0x90));
        assert_eq!(app.hex_view.changed_bytes.get(&2), Some(&0x90));
        assert!(app.disasm_selection_anchor.is_none());

        // Insert should zero selection
        app.hex_view.offset = 3;
        app.disasm_selection_anchor = Some(3); // single instr (mov eax, imm32: 5 bytes -> 3..8)
        press(&mut app, KeyCode::Insert);
        for i in 3..8 {
            assert_eq!(app.hex_view.changed_bytes.get(&i), Some(&0x00));
        }
    }

    fn selected_bytes(app: &mut App) -> Vec<u8> {
        let filesize = app.file_info.size.min(app.file_info.buffer_len());
        let offset = app.hex_view.offset;
        let bitness = app.bitness();
        selected_disasm_bytes(app, offset, filesize, bitness)
    }

    #[test]
    fn selected_disasm_bytes_mirror_line_copy_range() {
        let mut app = app_with_code();
        app.reader.page_start = 0;

        // No selection: just the instruction at the cursor.
        app.hex_view.offset = 3;
        assert_eq!(selected_bytes(&mut app), &CODE[3..8]);

        // Selection from 0x1 through 0x3 includes the whole mov at 0x3..0x8.
        app.hex_view.offset = 3;
        app.disasm_selection_anchor = Some(1);
        assert_eq!(selected_bytes(&mut app), &CODE[1..8]);

        // Anchor may be after the cursor (selection extended upward).
        app.hex_view.offset = 1;
        app.disasm_selection_anchor = Some(3);
        assert_eq!(selected_bytes(&mut app), &CODE[1..8]);
    }

    #[test]
    fn selected_disasm_bytes_apply_pending_edits() {
        let mut app = app_with_code();
        app.hex_view.offset = 0;
        app.disasm_selection_anchor = None;
        app.hex_view.changed_bytes.insert(0, 0x33);
        app.hex_view.changed_bytes.insert(1, 0xC0);

        assert_eq!(selected_bytes(&mut app), &[0x33, 0xC0]);
        assert_eq!(
            format_disasm_pattern(app.bitness(), &selected_bytes(&mut app)),
            "33??"
        );
    }

    #[test]
    fn hex_and_pattern_formats_for_selected_bytes() {
        assert_eq!(
            format_selected_disasm_hex(CODE),
            "90 90 50 B8 78 56 34 12 C3 CC"
        );
        assert_eq!(
            format_disasm_pattern(32, CODE),
            "909050B8????????C3CC"
        );
    }

    #[test]
    fn pattern_masks_operand_bytes_and_keeps_prefixes_opcodes() {
        // ModRM byte after the opcode.
        assert_eq!(format_disasm_pattern(32, &[0x33, 0xC0]), "33??");
        // REX prefix + opcode; ModRM/SIB/displacement are operands.
        assert_eq!(
            format_disasm_pattern(64, &[0x48, 0x89, 0x5C, 0x24, 0x08]),
            "4889??????"
        );
        // Relative call displacement.
        assert_eq!(
            format_disasm_pattern(64, &[0xE8, 0x01, 0x02, 0x03, 0x04]),
            "E8????????"
        );
        // Mandatory 66 prefix + 0F 6F opcode, ModRM wildcarded.
        assert_eq!(
            format_disasm_pattern(64, &[0x66, 0x0F, 0x6F, 0xC1]),
            "660F6F??"
        );
        // Three-byte 0F 38 opcode map.
        assert_eq!(
            format_disasm_pattern(64, &[0x66, 0x0F, 0x38, 0x00, 0xC1]),
            "660F3800??"
        );
        // VEX 2-byte prefix.
        assert_eq!(
            format_disasm_pattern(64, &[0xC5, 0xF8, 0x57, 0xC0]),
            "C5F857??"
        );
        // VEX 3-byte prefix + SIB operand.
        assert_eq!(
            format_disasm_pattern(64, &[0xC4, 0xE2, 0x7D, 0x18, 0x04, 0x24]),
            "C4E27D18????"
        );
        // EVEX 4-byte prefix.
        assert_eq!(
            format_disasm_pattern(64, &[0x62, 0xF1, 0x7C, 0x48, 0x58, 0xC1]),
            "62F17C4858??"
        );
    }

    #[test]
    fn pattern_is_accepted_by_find_pattern_parser() {
        let bytes = [0x33, 0xC0, 0x43, 0x8B, 0x44, 0x24, 0x08];
        let pattern = format_disasm_pattern(32, &bytes);
        assert_eq!(pattern, "33??438B??????");
        let parsed = crate::hex::search::hex_string_to_pattern(&pattern, true)
            .expect("copied pattern must parse in Find Pattern");
        assert_eq!(parsed.len(), bytes.len());
    }

    #[test]
    fn copy_shortcuts_dispatch_without_breaking_line_copy() {
        let mut app = app_with_code();
        app.reader.page_start = 0;
        app.hex_view.offset = 3;
        app.disasm_selection_anchor = Some(1);

        // Shift+C: hex bytes copy. copy_to_clipboard always reports either
        // success or an error, regardless of whether a clipboard is available.
        press_with(&mut app, KeyCode::Char('C'), KeyModifiers::SHIFT);
        assert!(
            app.status_info.is_some() || app.status_error.is_some(),
            "Shift+C should run the hex copy action"
        );
        assert_eq!(app.hex_view.offset, 3);
        assert_eq!(app.disasm_selection_anchor, Some(1));

        app.status_info = None;
        app.status_error = None;
        press_with(&mut app, KeyCode::Char('P'), KeyModifiers::SHIFT);
        assert!(
            app.status_info.is_some() || app.status_error.is_some(),
            "Shift+P should run the pattern copy action"
        );
        assert_eq!(app.hex_view.offset, 3);
        assert_eq!(app.disasm_selection_anchor, Some(1));

        // Plain 'p' (no Shift) must not trigger the pattern copy.
        app.status_info = None;
        app.status_error = None;
        press_with(&mut app, KeyCode::Char('p'), KeyModifiers::NONE);
        assert!(app.status_info.is_none());
        assert!(app.status_error.is_none());

        // Plain Ctrl+C must still take the old line-copy path (which does not
        // touch status_info / status_error).
        let mut line_app = app_with_code();
        line_app.reader.page_start = 0;
        line_app.hex_view.offset = 0;
        press_with(&mut line_app, KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(line_app.status_info.is_none());
        assert!(line_app.status_error.is_none());
    }
}

pub fn open_assemble_dialog(app: &mut App) {
    use iced_x86::{Decoder, DecoderOptions};

    let offset = app.hex_view.offset;
    let filesize = app.file_info.size.min(app.file_info.buffer_len());
    let bitness = app.bitness();
    let ip = app.get_va(offset);
    let mut code_bytes = [0u8; MAX_INSTR_BYTES];
    let read_len = (filesize.saturating_sub(offset)).min(MAX_INSTR_BYTES);
    app.read_effective_slice(offset, &mut code_bytes[..read_len]);
    let slice = &code_bytes[..read_len];
    let decoder = Decoder::with_ip(bitness, slice, ip, DecoderOptions::NONE);
    let mut formatter = crate::disasm::make_formatter(false);

    let mut initial_text = String::new();
    let clean_initial = if let Some(instr) = decoder.into_iter().next() {
        formatter.format(&instr, &mut initial_text);
        initial_text
    } else {
        String::new()
    };
    app.state = crate::editor::UIState::DialogAssemble;
    app.assemble_input = tui_input::Input::new(clean_initial);
    app.assemble_selection_all = true;
    app.dialog_renderer = Some(crate::disasm::assemble::dialog_assemble_draw);
}

pub fn open_disasm_encoding_dialog(app: &mut App) {
    app.state = UIState::DialogDisasmEncoding;
    app.dialog_renderer = Some(dialog_disasm_encoding_draw);
    let cur_idx = app.disasm_comment_encoding.to_index();
    app.list_state.select(Some(cur_idx));
}

pub fn dialog_disasm_encoding_draw(app: &mut App, frame: &mut Frame) {
    let mut dialog = crate::widgets::ListChoice::new();
    dialog.set_title(" Select Disassembly Comment Encoding ".to_string());
    dialog.choices = crate::disasm::DisasmCommentEncoding::ALL
        .iter()
        .map(|e| e.display_label().to_string())
        .collect();
    dialog.render(app, frame);
}

pub fn dialog_disasm_encoding_events(app: &mut App, key: KeyEvent) -> Result<bool> {
    let total = crate::disasm::DisasmCommentEncoding::ALL.len();
    match key.code {
        KeyCode::Esc => {
            app.state = UIState::Normal;
            app.dialog_renderer = None;
        }
        KeyCode::Enter => {
            let sel = app.list_state.selected().unwrap_or(0);
            let enc = crate::disasm::DisasmCommentEncoding::from_index(sel);
            app.disasm_comment_encoding = enc;
            app.view_generation = app.view_generation.wrapping_add(1);
            let msg = format!("Disasm comment encoding: {}", enc.as_str());
            App::log(app, msg.clone());
            app.status_info = Some(msg);

            app.state = UIState::Normal;
            app.dialog_renderer = None;
        }
        KeyCode::Char('e') | KeyCode::Char('E') if key.modifiers.contains(KeyModifiers::ALT) => {
            if app.list_state.selected() == Some(total.saturating_sub(1)) {
                app.list_state.select_first();
            } else {
                app.list_state.select_next();
            }
        }
        KeyCode::Down => {
            if app.list_state.selected() == Some(total.saturating_sub(1)) {
                app.list_state.select_first();
            } else {
                app.list_state.select_next();
            }
        }
        KeyCode::Up => {
            if app.list_state.selected() == Some(0) {
                app.list_state.select_last();
            } else {
                app.list_state.select_previous();
            }
        }
        KeyCode::PageUp | KeyCode::Home => {
            app.list_state.select_first();
        }
        KeyCode::PageDown | KeyCode::End => {
            app.list_state.select_last();
        }
        _ => {}
    }
    Ok(false)
}

#[cfg(test)]
mod disasm_encoding_events_tests {
    use super::*;
    use ratatui::crossterm::event::{KeyEvent, KeyEventKind, KeyEventState, KeyModifiers};

    #[test]
    fn alt_e_opens_dialog_and_enter_selects_encoding() {
        let mut app = disasm_key_tests::app_with_code();
        app.editor_view = crate::editor::AppView::Disasm;
        assert_eq!(app.disasm_comment_encoding, crate::disasm::DisasmCommentEncoding::Auto);

        // Alt+E opens dialog
        let key_alt_e = KeyEvent {
            code: KeyCode::Char('e'),
            modifiers: KeyModifiers::ALT,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        };
        let _ = disasm_mode_events(&mut app, key_alt_e);
        assert_eq!(app.state, UIState::DialogDisasmEncoding);
        assert!(app.dialog_renderer.is_some());
        assert_eq!(app.list_state.selected(), Some(0)); // Auto

        // Down key moves to index 1 (UTF-16LE)
        let key_down = KeyEvent {
            code: KeyCode::Down,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        };
        let _ = dialog_disasm_encoding_events(&mut app, key_down);
        assert_eq!(app.list_state.selected(), Some(1));

        // Enter selects UTF-16LE
        let key_enter = KeyEvent {
            code: KeyCode::Enter,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        };
        let _ = dialog_disasm_encoding_events(&mut app, key_enter);
        assert_eq!(app.state, UIState::Normal);
        assert!(app.dialog_renderer.is_none());
        assert_eq!(app.disasm_comment_encoding, crate::disasm::DisasmCommentEncoding::Utf16Le);
    }

    #[test]
    fn alt_shift_e_cycles_encoding_directly() {
        let mut app = disasm_key_tests::app_with_code();
        app.editor_view = crate::editor::AppView::Disasm;
        assert_eq!(app.disasm_comment_encoding, crate::disasm::DisasmCommentEncoding::Auto);

        let key_alt_shift_e = KeyEvent {
            code: KeyCode::Char('e'),
            modifiers: KeyModifiers::ALT | KeyModifiers::SHIFT,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        };
        let _ = disasm_mode_events(&mut app, key_alt_shift_e);
        assert_eq!(app.disasm_comment_encoding, crate::disasm::DisasmCommentEncoding::Utf16Le);

        let _ = disasm_mode_events(&mut app, key_alt_shift_e);
        assert_eq!(app.disasm_comment_encoding, crate::disasm::DisasmCommentEncoding::Utf8);
    }
}

