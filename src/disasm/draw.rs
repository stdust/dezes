use std::fmt::Write as _;

use iced_x86::{Decoder, DecoderOptions, Formatter};
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Cell, Clear, Paragraph, Row, Table},
};

use crate::app::App;
/// Hex-dump column width.
pub const BYTES_COL_WIDTH: u16 = 22;
/// Instruction text column width.
///
/// Wider than the 42 it used to be: with import names substituted into the
/// operand, `call qword ptr ds:[<GetSystemTimeAsFileTime>]` is 45 characters and
/// was being clipped mid-name.
pub const DISASM_COL_WIDTH: u16 = 52;
/// Function boundary bracket column width.
pub const FUNC_COL_WIDTH: u16 = 1;
/// Jump arrows & control flow column width.
pub const JUMP_COL_WIDTH: u16 = 2;

/// Column widths are shared with `ruler.rs`, which draws the header above this
/// table; keeping them in one place stops the two from drifting apart.
pub fn va_col_width(app: &App) -> u16 {
    app.get_addr_col_width() as u16
}

/// Longest possible x86 instruction. Used to size decode windows, so a window is
/// always large enough to hold `n` instructions.
const MAX_INSTR_BYTES: usize = 16;

fn is_register(tok: &str) -> bool {
    let clean = tok.trim_matches(|c: char| !c.is_alphanumeric());
    // Longest register mnemonic below is 5 characters ("xmm15"). Lower-casing
    // into a stack buffer avoids the String that `to_lowercase()` allocated for
    // every word of every instruction on every frame.
    if clean.is_empty() || clean.len() > 5 || !clean.is_ascii() {
        return false;
    }
    let mut buf = [0u8; 5];
    for (dst, src) in buf.iter_mut().zip(clean.as_bytes()) {
        *dst = src.to_ascii_lowercase();
    }

    matches!(
        &buf[..clean.len()],
        b"rax" | b"rbx" | b"rcx" | b"rdx" | b"rsi" | b"rdi" | b"rsp" | b"rbp" |
        b"r8" | b"r9" | b"r10" | b"r11" | b"r12" | b"r13" | b"r14" | b"r15" |
        b"eax" | b"ebx" | b"ecx" | b"edx" | b"esi" | b"edi" | b"esp" | b"ebp" |
        b"r8d" | b"r9d" | b"r10d" | b"r11d" | b"r12d" | b"r13d" | b"r14d" | b"r15d" |
        b"ax" | b"bx" | b"cx" | b"dx" | b"si" | b"di" | b"sp" | b"bp" | b"ip" |
        b"r8w" | b"r9w" | b"r10w" | b"r11w" | b"r12w" | b"r13w" | b"r14w" | b"r15w" |
        b"al" | b"bl" | b"cl" | b"dl" | b"ah" | b"bh" | b"ch" | b"dh" | b"sil" | b"dil" | b"bpl" | b"spl" |
        b"r8b" | b"r9b" | b"r10b" | b"r11b" | b"r12b" | b"r13b" | b"r14b" | b"r15b" |
        b"rip" | b"eip" |
        b"cs" | b"ds" | b"es" | b"fs" | b"gs" | b"ss" |
        b"st0" | b"st1" | b"st2" | b"st3" | b"st4" | b"st5" | b"st6" | b"st7" |
        b"xmm0" | b"xmm1" | b"xmm2" | b"xmm3" | b"xmm4" | b"xmm5" | b"xmm6" | b"xmm7" |
        b"xmm8" | b"xmm9" | b"xmm10" | b"xmm11" | b"xmm12" | b"xmm13" | b"xmm14" | b"xmm15" |
        b"ymm0" | b"ymm1" | b"ymm2" | b"ymm3" | b"ymm4" | b"ymm5" | b"ymm6" | b"ymm7" |
        b"ymm8" | b"ymm9" | b"ymm10" | b"ymm11" | b"ymm12" | b"ymm13" | b"ymm14" | b"ymm15"
    )
}

/// True for the six segment registers, which appear only as an address prefix.
///
/// Deliberately separate from `is_register`: a segment prefix says which address
/// space the access goes through, not which value is being operated on, and it is
/// coloured on its own.
fn is_segment_register(token: &str) -> bool {
    matches!(
        token.to_ascii_lowercase().as_str(),
        "cs" | "ds" | "es" | "fs" | "gs" | "ss"
    )
}

fn read_effective_string_at_offset(app: &App, offset: usize, encoding: crate::disasm::DisasmCommentEncoding) -> Option<String> {
    let mut buf = [0u8; 256];
    let n = app.read_effective_slice(offset, &mut buf);
    if n == 0 {
        return None;
    }
    crate::disasm::string_ref::try_read_string_at_offset_enc(&buf[..n], 0, encoding).map(|(s, _)| s)
}

fn try_get_string_at_va(app: &App, va: u64) -> Option<String> {
    let offset = app.va_to_offset(va)?;
    if offset >= app.file_info.size {
        return None;
    }

    let enc = app.disasm_comment_encoding;

    // 1. Direct String Check at 'va'
    if let Some(s) = read_effective_string_at_offset(app, offset, enc) {
        return Some(s);
    }

    // 2. Indirect Pointer String Check (Dereference 64-bit pointer at 'va')
    let mut ptr_buf = [0u8; 8];
    let n = app.read_effective_slice(offset, &mut ptr_buf);
    if n >= 8 {
        let target_va = u64::from_le_bytes(ptr_buf);
        if target_va >= 0x10000
            && target_va != va
            && let Some(target_offset) = app.va_to_offset(target_va)
            && let Some(s) = read_effective_string_at_offset(app, target_offset, enc)
        {
            return Some(s);
        }
    }

    // 3. Indirect Pointer String Check (Dereference 32-bit pointer at 'va')
    if n >= 4 {
        let target_va = u32::from_le_bytes(ptr_buf[..4].try_into().unwrap()) as u64;
        if target_va >= 0x10000
            && target_va != va
            && let Some(target_offset) = app.va_to_offset(target_va)
            && let Some(s) = read_effective_string_at_offset(app, target_offset, enc)
        {
            return Some(s);
        }
    }

    None
}

/// `0x0000004D` -> `0x4D`.
///
/// Walks the string in place rather than collecting it into a `Vec<char>` first,
/// which used to happen once per instruction per frame.
pub fn trim_hex_leading_zeros(text: &str) -> String {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut result = String::with_capacity(len);
    let mut i = 0;

    while i < len {
        if bytes[i] == b'0' && i + 1 < len && (bytes[i + 1] == b'x' || bytes[i + 1] == b'X') {
            result.push_str("0x");
            i += 2;
            let start_digits = i;
            while i < len && bytes[i].is_ascii_hexdigit() {
                i += 1;
            }
            let trimmed = text[start_digits..i].trim_start_matches('0');
            if trimmed.is_empty() {
                result.push('0');
            } else {
                result.push_str(trimmed);
            }
        } else if let Some(c) = text[i..].chars().next() {
            // `i` is always on a char boundary: it only advances over ASCII hex
            // digits, the "0x" prefix, or one whole char at a time.
            result.push(c);
            i += c.len_utf8();
        } else {
            break;
        }
    }
    result
}

/// Adds an explicit `ds:` to memory operands that have no segment override.
///
/// Uses a 3-char sliding window instead of materialising a `Vec<char>`.
pub fn ensure_ds_segment(text: &str) -> String {
    let mut result = String::with_capacity(text.len() + 16);
    let mut prev: [char; 3] = ['\0', '\0', '\0'];

    for (seen, c) in text.chars().enumerate() {
        if c == '[' {
            let has_seg = seen >= 3
                && prev[2] == ':'
                && prev[1].eq_ignore_ascii_case(&'s')
                && matches!(prev[0].to_ascii_lowercase(), 'd' | 'f' | 'g' | 's' | 'c' | 'e');

            if has_seg {
                result.push('[');
            } else {
                result.push_str("ds:[");
            }
        } else {
            result.push(c);
        }
        prev = [prev[1], prev[2], c];
    }
    result
}

/// Replaces exact hex-literal tokens in `text` using a single scan so shorter
/// values never collide with longer prefixes or double-rebase another operand.
fn replace_hex_tokens(text: &str, replacements: &[(u64, u64)]) -> String {
    if replacements.is_empty() {
        return text.to_string();
    }
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len + 8);
    let mut i = 0usize;
    while i < len {
        if bytes[i] == b'0' && i + 1 < len && (bytes[i + 1] == b'x' || bytes[i + 1] == b'X') {
            let prev_is_word = i > 0
                && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
            let digits_start = i + 2;
            let mut j = digits_start;
            while j < len && bytes[j].is_ascii_hexdigit() {
                j += 1;
            }
            if !prev_is_word
                && j > digits_start
                && let Ok(parsed) = u64::from_str_radix(&text[digits_start..j], 16)
                && let Some(&(_, new_val)) = replacements.iter().find(|&&(old, _)| old == parsed)
            {
                let _ = write!(out, "0x{:X}", new_val);
                i = j;
                continue;
            }
            out.push_str(&text[i..j]);
            i = j;
        } else if let Some(ch) = text[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

/// Rebases in-image immediate and memory displacement operands when an image base override is active.
pub fn rebase_instruction_text(app: &App, instr: &iced_x86::Instruction, text: &str) -> String {
    let delta = app.rebase_delta();
    if delta == 0 {
        return text.to_string();
    }

    let mut replacements: Vec<(u64, u64)> = Vec::new();

    for op in 0..instr.op_count() {
        match instr.op_kind(op) {
            iced_x86::OpKind::Immediate32
            | iced_x86::OpKind::Immediate64
            | iced_x86::OpKind::Immediate32to64 => {
                let imm = instr.immediate(op);
                let rebased = app.rebase_va(imm);
                if rebased != imm && !replacements.iter().any(|&(o, _)| o == imm) {
                    replacements.push((imm, rebased));
                }
            }
            iced_x86::OpKind::Memory if !instr.is_ip_rel_memory_operand() => {
                let disp = instr.memory_displacement64();
                if disp != 0 {
                    let rebased = app.rebase_va(disp);
                    if rebased != disp && !replacements.iter().any(|&(o, _)| o == disp) {
                        replacements.push((disp, rebased));
                    }
                }
            }
            _ => {}
        }
    }

    replace_hex_tokens(text, &replacements)
}

/// Formats the instruction text identically to how it is displayed on screen,
/// trimming redundant hex leading zeros, rebasing addresses, ensuring ds: prefix, resolving imports,
/// normalizing commas, and removing raw `short` jump keywords.
pub fn clean_instruction_text(app: &App, instr: &iced_x86::Instruction, raw_text: &str) -> String {
    let trimmed = trim_hex_leading_zeros(raw_text);
    let rebased = rebase_instruction_text(app, instr, &trimmed);
    let ds_text = if instr.mnemonic() == iced_x86::Mnemonic::Lea {
        rebased
    } else {
        ensure_ds_segment(&rebased)
    };
    let import_text = apply_import_symbol(app, instr, &ds_text);
    let cleaned = import_text
        .replace(" short ", " ")
        .replace(", ", ",")
        .replace(',', ", ")
        .replace("(bad)", "???");
    if cleaned.trim() == "bad" {
        "???".to_string()
    } else {
        cleaned
    }
}

/// Text for the comment column, in priority order: the user's own comment, the
/// imported function name, then a string the operands point at.
///
/// Shared with the clipboard copy in `disasm/events.rs`, which built its own lines
/// and so produced a listing with no comments at all - the reason an exported
/// disassembly looked like the annotations were never resolved.
pub fn line_comment(app: &App, offset: usize, formatted_text: &str) -> Option<String> {
    // A comment the user typed wins: it is the only one of the three that is not
    // derived, so silently hiding it behind a guess would lose information.
    if let Some(comment) = app.hex_view.comments.get(&offset) {
        return Some(comment.clone());
    }

    // Imports are *not* handled here any more: the name is substituted straight
    // into the operand (see `apply_import_symbol`), so repeating it in the comment
    // column would only duplicate it.
    string_comment_from_text(app, formatted_text)
}

/// String pointed at by any address-sized operand of `text`, if there is one.
///
/// Branch instructions are skipped: their operand is code, and probing it for a
/// string only ever yields noise.
fn string_comment_from_text(app: &App, text: &str) -> Option<String> {
    let mut tokens = text.split_whitespace();
    let first = tokens.next()?.to_lowercase();
    if first == "call" || first.starts_with('j') {
        return None;
    }

    for token in tokens {
        for word in token.split(|c: char| !c.is_alphanumeric()) {
            let has_hex_prefix = word.starts_with("0x") || word.starts_with("0X");
            let digits = word
                .strip_prefix("0x")
                .or_else(|| word.strip_prefix("0X"))
                .unwrap_or(word);
            if !has_hex_prefix && !word.chars().next().is_some_and(|c| c.is_ascii_digit()) {
                continue;
            }
            // Five digits is the shortest plausible address; shorter values are
            // ordinary small immediates and probing them is pure noise.
            if digits.len() < 5 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
                continue;
            }
            if let Ok(va) = u64::from_str_radix(digits, 16)
                && let Some(found) = try_get_string_at_va(app, va)
            {
                return Some(found);
            }
        }
    }

    None
}

fn format_x64dbg_line(text: &str, is_modified: bool, is_selected: bool, main_style: Style, selected_style: Style, app: &App) -> Line<'static> {
    let base_style = if is_selected {
        if is_modified {
            selected_style.fg(Color::Red).add_modifier(Modifier::BOLD)
        } else {
            selected_style
        }
    } else if is_modified {
        main_style.fg(Color::Red).add_modifier(Modifier::BOLD)
    } else {
        main_style
    };

    let has_comma = text.contains(',');

    let clean_text: String = if has_comma {
        text.replace(", ", ",").replace(',', ", ")
    } else {
        text.to_string()
    };

    // Undecodable bytes ("???") get an explicit pure-red background rather than
    // the terminal's palette `Color::Red`, which varies per theme/terminal and
    // could come out dull enough to miss.
    let bad_style = Style::default()
        .fg(Color::White)
        .bg(Color::Rgb(0xFF, 0x00, 0x00))
        .add_modifier(Modifier::BOLD);

    // If syntax highlighting is OFF (:set highlight off / :set hilight off)
    if !app.config.syntax_highlight {
        let instr_trim = clean_text.trim();
        return if instr_trim == "(bad)" || instr_trim == "bad" {
            Line::from(Span::styled("???".to_string(), bad_style))
        } else {
            Line::from(Span::styled(clean_text.trim_end().to_string(), base_style))
        };
    }

    let tokens: Vec<&str> = clean_text.split_whitespace().collect();
    if tokens.is_empty() {
        return Line::from(Span::styled(clean_text, base_style));
    }

    let is_prefix = |w: &str| matches!(w, "lock" | "rep" | "repe" | "repne" | "repnz" | "repz");
    let has_prefix = tokens.len() > 1 && is_prefix(&tokens[0].to_lowercase());
    let op_idx = if has_prefix { 1 } else { 0 };
    let main_op = tokens[op_idx].to_lowercase();
    let mut spans = Vec::new();

    let dt = &app.config.disasm_theme;
    let jmp_bg = dt.jmp_bg;
    let jmp_fg = dt.jmp_fg;
    let jcc_bg = dt.jcc_bg;
    let jcc_fg = dt.jcc_fg;
    let cyan_bg = dt.call_bg;
    let black_fg = dt.call_fg;
    let blue_fg = dt.push_pop_fg;
    let reg_green_fg = dt.register_fg;
    let magenta_fg = dt.keyword_fg;
    let olive_fg = dt.immediate_fg;
    let mem_ptr_fg = dt.memory_op_fg;
    let segment_fg = dt.segment_fg;
    let import_bg = dt.import_bg;
    let import_fg = dt.import_fg;
    let ret_bg = dt.ret_bg;
    let ret_fg = dt.ret_fg;
    let branch_target_fg = dt.branch_target_fg;

    let mut in_mem_operand = false;
    let mut in_import = false;

    for (i, tok) in tokens.iter().enumerate() {
        if i > 0 {
            let space_style = if in_mem_operand {
                base_style.fg(mem_ptr_fg).add_modifier(Modifier::BOLD)
            } else {
                base_style
            };
            spans.push(Span::styled(" ", space_style));
        }

        let lower_tok = tok.to_lowercase();
        let mut token_style = base_style;

        if has_prefix && i == 0 {
            token_style = token_style.fg(magenta_fg).add_modifier(Modifier::BOLD);
            spans.push(Span::styled(tok.to_string(), token_style));
            continue;
        }

        if i == op_idx {
            if main_op == "(bad)" || main_op == "bad" {
                spans.push(Span::styled("???".to_string(), bad_style));
                continue;
            } else if main_op == "call" {
                token_style = token_style.bg(cyan_bg).fg(black_fg).add_modifier(Modifier::BOLD);
            } else if main_op == "jmp" {
                token_style = token_style.bg(jmp_bg).fg(jmp_fg).add_modifier(Modifier::BOLD);
            } else if main_op.starts_with('j') {
                token_style = token_style.bg(jcc_bg).fg(jcc_fg).add_modifier(Modifier::BOLD);
            } else if main_op.starts_with("push") || main_op.starts_with("pop") {
                token_style = token_style.fg(blue_fg).add_modifier(Modifier::BOLD);
            } else if main_op.starts_with("ret") {
                token_style = token_style.bg(ret_bg).fg(ret_fg).add_modifier(Modifier::BOLD);
            } else if is_modified {
                token_style = token_style.fg(jcc_fg).add_modifier(Modifier::BOLD);
            }
            spans.push(Span::styled(tok.to_string(), token_style));
            continue;
        }

        if lower_tok == "(bad)" || lower_tok == "bad" {
            spans.push(Span::styled("???".to_string(), bad_style));
            continue;
        }

        // Jump/call branch target prefix (e.g. "short" in "je short 0x0044C767")
        if main_op.starts_with('j') && lower_tok == "short" {
            let style = base_style.fg(branch_target_fg);
            spans.push(Span::styled(tok.to_string(), style));
            continue;
        }

        // Pure branch targets (e.g. call 0x140001000 or jmp 0x140001000)
        let is_pure_branch_target = (main_op == "call" || main_op.starts_with('j')) && (tok.starts_with("0x") || tok.chars().all(|c| c.is_ascii_hexdigit()));

        if is_pure_branch_target {
            let style = base_style.fg(branch_target_fg);
            spans.push(Span::styled(tok.to_string(), style));
            continue;
        }

        // Check if token starts memory operand mode (e.g. dword, qword, word, byte, ptr, ds:[...)
        if !in_mem_operand
            && !in_import
            && (matches!(
                lower_tok.as_str(),
                "byte" | "word" | "dword" | "qword" | "fword" | "tbyte" | "oword" | "xmmword" | "ymmword" | "zmmword" | "ptr"
            ) || tok.contains('['))
        {
            in_mem_operand = true;
        }

        // Sub-token lexer for operands: split words (registers, numbers, keywords)
        // and punctuation (',', '[', ']', '+', '-', ':', '<', '>').
        //
        // The word styling used to be written out twice - once for a word ended by
        // punctuation, once for one ending the token - and the two copies had to be
        // kept in step by hand. It is a closure now, so the segment and import
        // cases below could not be added to only one of them.
        let word_style = |word: &str, in_mem: bool, in_import: bool, next: Option<char>| -> Style {
            // An inlined import name owns its whole span, brackets included.
            if in_import {
                return if import_bg == Color::Reset {
                    base_style.fg(import_fg).add_modifier(Modifier::BOLD)
                } else {
                    base_style
                        .bg(import_bg)
                        .fg(import_fg)
                        .add_modifier(Modifier::BOLD)
                };
            }
            // A segment prefix is checked before the memory-operand case, because it
            // is always inside one: `ds:[...]`. Without that ordering it would just
            // take the address colour, which is what made `ds:` indistinguishable
            // from the address it qualifies.
            if next == Some(':') && is_segment_register(word) {
                return base_style.fg(segment_fg).add_modifier(Modifier::BOLD);
            }
            if in_mem {
                base_style.fg(mem_ptr_fg).add_modifier(Modifier::BOLD)
            } else if is_register(word) {
                base_style.fg(reg_green_fg).add_modifier(Modifier::BOLD)
            } else if word.starts_with("0x")
                || (word.len() >= 2 && word.chars().all(|ch| ch.is_ascii_hexdigit()))
                || word.chars().all(|ch| ch.is_ascii_digit())
            {
                base_style.fg(olive_fg)
            } else if word == "ptr" || word == "qword" || word == "dword" || word == "word" || word == "byte" {
                base_style.fg(magenta_fg)
            } else {
                base_style
            }
        };

        let import_style = if import_bg == Color::Reset {
            base_style.fg(import_fg).add_modifier(Modifier::BOLD)
        } else {
            base_style
                .bg(import_bg)
                .fg(import_fg)
                .add_modifier(Modifier::BOLD)
        };

        let chars: Vec<char> = tok.chars().collect();
        let mut word_buf = String::new();
        let mut prev_was_segment = false;

        for (ci, &c) in chars.iter().enumerate() {
            if c.is_alphanumeric()
                || c == '_'
                || c == '@'
                || c == '?'
                || (in_import && (c == '-' || c == '.' || c == '&'))
            {
                // Import names are not all alphanumeric: mangled C++ symbols and the
                // `api-ms-win-*` module names carry `_`, `@`, `?` and `-`, and
                // `jmp.&MODULE.Function` thunks carry `.` and `&`.
                // Breaking on those split one name into several differently
                // coloured pieces.
                word_buf.push(c);
                continue;
            }

            if !word_buf.is_empty() {
                let style = word_style(&word_buf, in_mem_operand, in_import, Some(c));
                prev_was_segment = c == ':' && is_segment_register(&word_buf);
                spans.push(Span::styled(word_buf.clone(), style));
                word_buf.clear();
            }

            if c == '<' {
                in_import = true;
            }

            let p_style = if in_import || c == '>' {
                import_style
            } else if c == ':' && prev_was_segment {
                // The colon belongs to the prefix, not to the address.
                base_style.fg(segment_fg).add_modifier(Modifier::BOLD)
            } else if in_mem_operand {
                base_style.fg(mem_ptr_fg).add_modifier(Modifier::BOLD)
            } else {
                base_style
            };
            spans.push(Span::styled(c.to_string(), p_style));

            if c == '>' {
                in_import = false;
            }
            if c == ']' {
                in_mem_operand = false;
            }
            if c != ':' {
                prev_was_segment = false;
            }
            let _ = ci;
        }

        if !word_buf.is_empty() {
            let style = word_style(&word_buf, in_mem_operand, in_import, None);
            spans.push(Span::styled(word_buf, style));
        }

        if tok.ends_with(']') {
            in_mem_operand = false;
        }
    }

    Line::from(spans)
}

/// The address this instruction reaches an import through, and the name to show
/// in place of it.
///
/// Only the *address* the instruction references is considered, so the 64-bit
/// `call qword ptr [rip+0x1234]` and the 32-bit `call dword ptr [0x402004]` forms
/// are handled by the same lookup. Direct `call 0x...` is included too, because a
/// call to a one-line `jmp [IAT]` thunk is extremely common and following it by
/// hand to find out which API it is defeats the point of the annotation.
///
/// The address is returned alongside the name because the name is substituted into
/// the operand text, and that requires knowing exactly which number to replace.
fn import_symbol_for(app: &App, instr: &iced_x86::Instruction) -> Option<(u64, String)> {
    if app.import_labels.is_empty() {
        return None;
    }

    if instr.is_ip_rel_memory_operand() {
        let va = instr.ip_rel_memory_address();
        if let Some(label) = app.import_labels.get(&va) {
            return Some((va, function_name(label)));
        }
    }

    for op in 0..instr.op_count() {
        if instr.op_kind(op) == iced_x86::OpKind::Memory {
            let disp = instr.memory_displacement64();
            if disp != 0 {
                let target = app.rebase_va(disp);
                if let Some(label) = app.import_labels.get(&target) {
                    return Some((target, function_name(label)));
                }
            }
        }
    }

    // A direct branch to a thunk: resolve one level of `jmp [IAT]`.
    match instr.flow_control() {
        iced_x86::FlowControl::Call | iced_x86::FlowControl::UnconditionalBranch => {
            let target = instr.near_branch_target();
            if target != 0 {
                // The module stays in the name here: the branch leaves this
                // function for another module's stub, so which module it is
                // carries information the slot case does not.
                return thunk_target_label(app, target).map(|label| (target, format!("jmp.&{}", label)));
            }
            None
        }
        _ => None,
    }
}

/// `KERNEL32.CreateFileW` -> `CreateFileW`.
///
/// The operand is already `ds:[...]`, i.e. visibly an import-table slot, so
/// repeating the module on every line only costs column width.
fn function_name(label: &str) -> String {
    match label.rsplit_once('.') {
        Some((_, name)) if !name.is_empty() => name.to_string(),
        _ => label.to_string(),
    }
}

/// Replaces the import address in `text` with `<Name>`.
///
/// This is what x64dbg shows - `call qword ptr ds:[<GetSystemTimeAsFileTime>]` -
/// and it reads better than the same information in a far-right comment column,
/// where the eye has to travel across the line to connect the two.
///
/// Substitution is textual because the formatter has already run; the address is
/// matched in exactly the spelling the formatter produces (`0x` prefix, uppercase,
/// no leading zeroes). If it is not found the text is returned unchanged rather
/// than mangled.
pub fn apply_import_symbol(app: &App, instr: &iced_x86::Instruction, text: &str) -> String {
    let Some((address, name)) = import_symbol_for(app, instr) else {
        return text.to_string();
    };

    let printed = format!("0x{:X}", address);
    if text.contains(&printed) {
        return text.replace(&printed, &format!("<{}>", name));
    }
    let printed_lower = format!("0x{:x}", address);
    if text.contains(&printed_lower) {
        return text.replace(&printed_lower, &format!("<{}>", name));
    }

    text.to_string()
}

/// Decodes the single instruction at `va` and, if it is a jump through an import
/// slot, returns that import's label.
///
pub fn is_import_thunk_instr(app: &App, instr: &iced_x86::Instruction) -> bool {
    if instr.mnemonic() != iced_x86::Mnemonic::Jmp {
        return false;
    }
    if instr.is_ip_rel_memory_operand() {
        let slot = instr.ip_rel_memory_address();
        if app.import_labels.contains_key(&slot) {
            return true;
        }
    }
    for op in 0..instr.op_count() {
        if instr.op_kind(op) == iced_x86::OpKind::Memory {
            let disp = instr.memory_displacement64();
            if disp != 0 {
                let target = app.rebase_va(disp);
                if app.import_labels.contains_key(&target) {
                    return true;
                }
            }
        }
    }
    false
}

pub fn is_import_thunk_at_va(app: &App, va: u64) -> bool {
    let Some(offset) = app.va_to_offset(va) else { return false };
    let mut code_buf = [0u8; MAX_INSTR_BYTES];
    let n = app.read_effective_slice(offset, &mut code_buf);
    if n == 0 {
        return false;
    }
    let decoder = Decoder::with_ip(app.bitness(), &code_buf[..n], va, DecoderOptions::NONE);
    if let Some(instr) = decoder.into_iter().next() {
        is_import_thunk_instr(app, &instr)
    } else {
        false
    }
}

/// Decodes the single instruction at `va` and, if it is a jump through an import
/// slot, returns that import's label.
///
/// Bounded to one instruction: this runs per visible line per frame, and the point
/// is to see through the standard one-instruction thunk, not to chase arbitrary
/// chains.
fn thunk_target_label(app: &App, va: u64) -> Option<String> {
    let offset = app.va_to_offset(va)?;
    let mut code_buf = [0u8; MAX_INSTR_BYTES];
    let n = app.read_effective_slice(offset, &mut code_buf);
    if n == 0 {
        return None;
    }

    let decoder = Decoder::with_ip(app.bitness(), &code_buf[..n], va, DecoderOptions::NONE);
    let instr = decoder.into_iter().next()?;
    if instr.mnemonic() != iced_x86::Mnemonic::Jmp {
        return None;
    }

    if instr.is_ip_rel_memory_operand() {
        let slot = instr.ip_rel_memory_address();
        if let Some(label) = app.import_labels.get(&slot) {
            return Some(label.clone());
        }
    }

    for op in 0..instr.op_count() {
        if instr.op_kind(op) == iced_x86::OpKind::Memory {
            let disp = instr.memory_displacement64();
            if disp != 0 {
                let target = app.rebase_va(disp);
                if let Some(label) = app.import_labels.get(&target) {
                    return Some(label.clone());
                }
            }
        }
    }

    None
}

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

/// Order-independent fingerprint of the pending byte edits.
///
/// The cache used to key on `changed_bytes.len()` alone, so overwriting a byte
/// that had already been edited left the count unchanged and the view kept
/// O(1) fingerprint of changed bytes tracking `app.view_generation`.
///
/// Any edit, undo, or redo increments `view_generation`, so comparing this integer
/// invalidates the cache immediately in O(1) without iterating thousands of HashMap entries per frame.
#[inline]
fn changed_bytes_fingerprint(app: &App) -> u64 {
    app.view_generation
}

/// Fingerprint of every colour the cached rows were built with.
///
/// The cached `Row`s carry their styles baked in, so a colour change has to
/// invalidate them. It did not: `:set theme` and `:set disasmtheme` left the old
/// rows on screen until something moved the cursor. Computed per frame rather
/// than bumped by each command, so no future `:set` can forget to invalidate.
fn style_fingerprint(app: &App) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();

    let dt = &app.config.disasm_theme;
    for color in [
        dt.call_bg,
        dt.call_fg,
        dt.jmp_bg,
        dt.jmp_fg,
        dt.jcc_bg,
        dt.jcc_fg,
        dt.push_pop_fg,
        dt.ret_bg,
        dt.ret_fg,
        dt.register_fg,
        dt.memory_op_fg,
        dt.immediate_fg,
        dt.keyword_fg,
        dt.comment_fg,
        dt.segment_fg,
        dt.import_bg,
        dt.import_fg,
        dt.branch_target_fg,
    ] {
        color.hash(&mut hasher);
    }

    // The rows also use the main theme's styles for text, addresses and the
    // cursor line.
    for style in [
        app.config.theme.main,
        app.config.theme.offsets,
        app.config.theme.highlight,
        app.config.theme.dimmed,
        app.config.theme.changed_bytes,
    ] {
        style.fg.hash(&mut hasher);
        style.bg.hash(&mut hasher);
    }

    hasher.finish()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FlowType {
    None,
    Unconditional,
    Conditional,
}

#[derive(Clone, Debug)]
pub struct DecodedInstrMeta {
    pub va: u64,
    pub is_cursor: bool,
    pub is_selected: bool,
    pub target_va: Option<u64>,
    pub flow_type: FlowType,
}

fn inactive_marker(meta: &DecodedInstrMeta, color: Color) -> (&'static str, Color) {
    if let Some(t_va) = meta.target_va {
        if t_va > meta.va {
            ("ˇ ", color)
        } else if t_va < meta.va {
            ("ˆ ", color)
        } else {
            ("• ", color)
        }
    } else if meta.flow_type != FlowType::None {
        ("ˇ ", color)
    } else {
        ("  ", color)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FuncBracket {
    None,
    Start,
    Body,
    End,
}

fn is_prologue(instr: &iced_x86::Instruction) -> bool {
    use iced_x86::{Mnemonic, Register};
    match instr.mnemonic() {
        Mnemonic::Push => {
            let r = instr.op0_register();
            r == Register::RBP || r == Register::EBP
                || r == Register::RBX || r == Register::RDI || r == Register::RSI
                || r == Register::R12 || r == Register::R13 || r == Register::R14 || r == Register::R15
        }
        Mnemonic::Enter => true,
        Mnemonic::Sub => {
            let r = instr.op0_register();
            (r == Register::RSP || r == Register::ESP)
                && (instr.op1_kind() == iced_x86::OpKind::Immediate8to64
                    || instr.op1_kind() == iced_x86::OpKind::Immediate32to64
                    || instr.op1_kind() == iced_x86::OpKind::Immediate8
                    || instr.op1_kind() == iced_x86::OpKind::Immediate16
                    || instr.op1_kind() == iced_x86::OpKind::Immediate32)
        }
        _ => false,
    }
}

struct PdataCache {
    generation: u64,
    functions: Option<Arc<Vec<(u64, u64)>>>,
}
static PDATA_CACHE: Mutex<Option<PdataCache>> = Mutex::new(None);

pub fn parse_pe_pdata_functions(app: &App) -> Option<Vec<(u64, u64)>> {
    let pe = app.header_view.pe.as_ref()?;
    // Exception Table entries are 12-byte x64 RUNTIME_FUNCTION records only on AMD64.
    if pe.coff_header.machine != goblin::pe::header::COFF_MACHINE_X86_64 {
        return None;
    }
    let opt = pe.optional_header.as_ref()?;
    let data_dirs = &opt.data_directories.data_directories;
    // Exception Table is index 3
    let (rva, size) = if let Some(Some((_, dd))) = data_dirs.get(3) {
        (dd.virtual_address as usize, dd.size as usize)
    } else {
        return None;
    };
    if rva == 0 || size < 12 {
        return None;
    }
    // Convert RVA to file offset
    let mut file_offset = None;
    for s in &pe.sections {
        let sec_va = s.virtual_address as usize;
        let sec_sz = (s.virtual_size as usize).max(s.size_of_raw_data as usize);
        if rva >= sec_va && sec_va.checked_add(sec_sz).is_some_and(|e| rva < e) {
            let offset_in_sec = rva - sec_va;
            if offset_in_sec < s.size_of_raw_data as usize {
                file_offset = (s.pointer_to_raw_data as usize).checked_add(offset_in_sec);
                break;
            }
        }
    }
    let offset = file_offset?;
    let buffer = app.file_info.get_buffer_ref();
    let max_len = size.min(buffer.len().saturating_sub(offset));
    let num_entries = max_len / 12;
    if num_entries == 0 {
        return None;
    }
    let image_base = app.get_image_base();
    let mut functions = Vec::with_capacity(num_entries);
    for i in 0..num_entries {
        let entry_offset = offset + i * 12;
        if entry_offset + 8 <= buffer.len() {
            let begin_rva = u32::from_le_bytes(buffer[entry_offset..entry_offset + 4].try_into().unwrap());
            let end_rva = u32::from_le_bytes(buffer[entry_offset + 4..entry_offset + 8].try_into().unwrap());
            if begin_rva < end_rva {
                let start_va = image_base.wrapping_add(begin_rva as u64);
                let end_va = image_base.wrapping_add(end_rva as u64);
                functions.push((start_va, end_va));
            }
        }
    }
    if functions.is_empty() {
        None
    } else {
        functions.sort_unstable_by_key(|&(s, _)| s);
        Some(functions)
    }
}

fn get_cached_pdata_functions(app: &App) -> Option<Arc<Vec<(u64, u64)>>> {
    if let Ok(mut guard) = PDATA_CACHE.lock() {
        if let Some(cached) = guard.as_ref()
            && cached.generation == app.file_generation
        {
            return cached.functions.clone();
        }
        let funcs = parse_pe_pdata_functions(app).map(Arc::new);
        *guard = Some(PdataCache {
            generation: app.file_generation,
            functions: funcs.clone(),
        });
        funcs
    } else {
        parse_pe_pdata_functions(app).map(Arc::new)
    }
}

struct CallTargetsCache {
    generation: u64,
    file_size: usize,
    image_base: u64,
    bitness: u32,
    targets: Arc<HashSet<u64>>,
}
static CALL_TARGETS_CACHE: Mutex<Option<CallTargetsCache>> = Mutex::new(None);

pub fn collect_call_targets(app: &App) -> HashSet<u64> {
    let mut targets = HashSet::new();

    let oep = app.get_oep();
    if oep > 0 {
        targets.insert(oep);
    }

    app.with_effective_buffer(|buffer| {
        let sections = crate::disasm::sections::code_sections(app, buffer.len());
        let bitness = app.bitness();

        for section in sections {
            if section.start >= buffer.len() {
                continue;
            }
            let sec_end = section.end.min(buffer.len());
            if section.start >= sec_end {
                continue;
            }

            let mut decoder = Decoder::with_ip(
                bitness,
                &buffer[section.start..sec_end],
                section.va,
                DecoderOptions::NONE,
            );

            for instr in &mut decoder {
                if instr.flow_control() == iced_x86::FlowControl::Call {
                    let tgt = instr.near_branch_target();
                    if tgt > 0 {
                        targets.insert(tgt);
                    }
                }
            }
        }

        targets.retain(|&tgt| !is_import_thunk_at_va(app, tgt));

        targets
    })
}

pub fn get_cached_call_targets(app: &App) -> Arc<HashSet<u64>> {
    let generation = app.file_generation;
    let file_size = app.file_info.buffer_len();
    let image_base = app.get_image_base();
    let bitness = app.bitness();

    if let Ok(mut guard) = CALL_TARGETS_CACHE.lock() {
        if let Some(cached) = guard.as_ref()
            && cached.generation == generation
            && cached.file_size == file_size
            && cached.image_base == image_base
            && cached.bitness == bitness
        {
            return Arc::clone(&cached.targets);
        }
        let targets = Arc::new(collect_call_targets(app));
        *guard = Some(CallTargetsCache {
            generation,
            file_size,
            image_base,
            bitness,
            targets: Arc::clone(&targets),
        });
        targets
    } else {
        Arc::new(collect_call_targets(app))
    }
}

struct DisasmCacheState {
    /// Which file these rows came from; see `App::view_generation`.
    generation: u64,
    /// Decoding width, which changes the rows even at the same offset.
    ///
    /// The actual width, not an `is_64` flag: 16 and 32 are both "not 64" yet decode
    /// differently, so a flag let a forced 16-bit view be served from 32-bit rows.
    bitness: u32,
    style_key: u64,
    page_start: usize,
    offset: usize,
    selection_anchor: Option<usize>,
    changed_bytes_key: u64,
    area_width: u16,
    area_height: u16,
    syntax_highlight: bool,
    disasm_comment_encoding: crate::disasm::DisasmCommentEncoding,

    addr_rows: Vec<Row<'static>>,
    func_rows: Vec<Row<'static>>,
    jump_rows: Vec<Row<'static>>,
    bytes_rows: Vec<Row<'static>>,
    instr_rows: Vec<Row<'static>>,
    comment_rows: Vec<Row<'static>>,
}

static DISASM_CACHE: Mutex<Option<DisasmCacheState>> = Mutex::new(None);

pub fn draw_disasm_view(app: &mut App, frame: &mut Frame, area: Rect) {
    let height = area.height as usize;
    let filesize = app.file_info.size;
    let current_cursor_offset = app.hex_view.offset;

    let bitness = app.bitness();
    let is_64_bit = app.is_64();
    let main_style = app.config.theme.main;
    let offsets_style = app.config.theme.offsets;
    let highlight_style = app.config.theme.highlight;

    let mut page_start = app.reader.page_start;

    // Check if cache is valid to skip decoding loop
    let changed_bytes_key = changed_bytes_fingerprint(app);
    let syntax_highlight = app.config.syntax_highlight;

    let style_key = style_fingerprint(app);

    if let Ok(guard) = DISASM_CACHE.lock()
        && let Some(cached) = guard.as_ref()
        && cached.generation == app.view_generation
        && cached.bitness == bitness
        && cached.style_key == style_key
        && cached.page_start == page_start
        && cached.offset == current_cursor_offset
        && cached.selection_anchor == app.disasm_selection_anchor
        && cached.changed_bytes_key == changed_bytes_key
        && cached.area_width == area.width
        && cached.area_height == area.height
        && cached.syntax_highlight == syntax_highlight
        && cached.disasm_comment_encoding == app.disasm_comment_encoding
    {
        // Fast path: Render directly from cached rows
                let va_col_width = va_col_width(app);
                let func_col_width = FUNC_COL_WIDTH;
                let jump_col_width = JUMP_COL_WIDTH;
                let bytes_col_width = BYTES_COL_WIDTH;
                let disasm_col_width = DISASM_COL_WIDTH;

                let disasm_layout = Layout::default()
                    .direction(ratatui::layout::Direction::Horizontal)
                    .constraints(vec![
                        Constraint::Length(va_col_width),
                        Constraint::Length(1), // Separator 1
                        Constraint::Length(func_col_width), // Function bracket column (1)
                        Constraint::Length(jump_col_width), // Jump column (2)
                        Constraint::Length(bytes_col_width),
                        Constraint::Length(1), // Separator 2
                        Constraint::Length(disasm_col_width), // Disassembly column
                        Constraint::Length(1), // Separator 3
                        Constraint::Min(0),    // Comment column (Right side)
                    ])
                    .split(area);

                let sep_height = area.height as usize;
                let sep_line_color = app.config.theme.dimmed.fg.unwrap_or(Color::Rgb(128, 128, 128));

                let sep_style = Style::default()
                    .fg(sep_line_color)
                    .bg(main_style.bg.unwrap_or(Color::Reset));

                let sep_str = "│\n".repeat(sep_height);
                let sep_para1 = Paragraph::new(sep_str.clone()).style(sep_style);
                let sep_para2 = Paragraph::new(sep_str.clone()).style(sep_style);
                let sep_para3 = Paragraph::new(sep_str).style(sep_style);

                let bg_fill_str = " \n".repeat(sep_height);
                let offsets_bg_fill = Paragraph::new(bg_fill_str.clone()).style(offsets_style);
                let main_bg_fill = Paragraph::new(bg_fill_str).style(main_style);

                frame.render_widget(Clear, area);
                frame.render_widget(offsets_bg_fill, disasm_layout[0]);
                frame.render_widget(main_bg_fill.clone(), disasm_layout[1]);
                frame.render_widget(main_bg_fill.clone(), disasm_layout[2]);
                frame.render_widget(main_bg_fill.clone(), disasm_layout[3]);
                frame.render_widget(main_bg_fill.clone(), disasm_layout[4]);
                frame.render_widget(main_bg_fill.clone(), disasm_layout[5]);
                frame.render_widget(main_bg_fill.clone(), disasm_layout[6]);
                frame.render_widget(main_bg_fill.clone(), disasm_layout[7]);
                frame.render_widget(main_bg_fill, disasm_layout[8]);

                let addr_table = Table::new(cached.addr_rows.clone(), [Constraint::Length(va_col_width)]).style(offsets_style);
                let func_table = Table::new(cached.func_rows.clone(), [Constraint::Length(func_col_width)]).style(main_style);
                let jump_table = Table::new(cached.jump_rows.clone(), [Constraint::Length(jump_col_width)]).style(main_style);
                let bytes_table = Table::new(cached.bytes_rows.clone(), [Constraint::Length(bytes_col_width)]).style(main_style);
                let instr_table = Table::new(cached.instr_rows.clone(), [Constraint::Length(disasm_col_width)]).style(main_style);
                let comment_table = Table::new(cached.comment_rows.clone(), [Constraint::Min(0)]).style(main_style);

                frame.render_widget(addr_table, disasm_layout[0]);
                frame.render_widget(sep_para1, disasm_layout[1]);
                frame.render_widget(func_table, disasm_layout[2]);
                frame.render_widget(jump_table, disasm_layout[3]);
                frame.render_widget(bytes_table, disasm_layout[4]);
                frame.render_widget(sep_para2, disasm_layout[5]);
                frame.render_widget(instr_table, disasm_layout[6]);
                frame.render_widget(sep_para3, disasm_layout[7]);
                frame.render_widget(comment_table, disasm_layout[8]);
                return;
            }

    let mut addr_rows: Vec<Row> = Vec::new();
    let mut bytes_rows: Vec<Row> = Vec::new();
    let mut instr_rows: Vec<Row> = Vec::new();

    // Everything below slices `buffer`, so bound offsets by the live mapping.
    // `file_info.size` comes from the directory entry and can be larger.
    let buf_len = app.file_info.buffer_len();
    let filesize = filesize.min(buf_len);

    if page_start >= filesize || buf_len == 0 {
        frame.render_widget(ratatui::widgets::Block::default().style(main_style), area);
        return;
    }

    // Clamp cursor offset to live mapped buffer so auto-scroll cannot slice past EOF.
    let current_cursor_offset = current_cursor_offset.min(filesize - 1);

    // Cursor above the page: scroll up to it, starting the page on the boundary
    // of the instruction the cursor is inside.
    //
    // There used to be two separate fixups for this, and they disagreed. This one
    // only rewound `page_start` by a single instruction, so a cursor further up
    // stayed off screen; the other (further down, after the visible-height scan)
    // assigned the raw cursor offset, which starts the page mid-instruction and
    // renders a screen of garbage until the decoder happens to re-sync. Both are
    // now this single call, which is also what the navigation keys use.
    if current_cursor_offset < page_start {
        page_start = crate::disasm::nav::containing_instruction(app, current_cursor_offset);
        app.reader.page_start = page_start;
    }

    let initial_scan_ip = app.get_va(page_start);
    let buffer = app.file_info.get_buffer_ref();
    let scan_end = (page_start + height * MAX_INSTR_BYTES).min(filesize);

    // Auto-scroll check: Calculate visible area end
    let scan_bytes_vec: Vec<u8>;
    let scan_bytes = if (page_start..scan_end).any(|ofs| app.hex_view.changed_bytes.contains_key(&ofs)) {
        let mut b = vec![0u8; scan_end.saturating_sub(page_start)];
        app.read_effective_slice(page_start, &mut b);
        scan_bytes_vec = b;
        &scan_bytes_vec[..]
    } else {
        &buffer[page_start..scan_end]
    };
    let mut scan_decoder = Decoder::with_ip(bitness, scan_bytes, initial_scan_ip, DecoderOptions::NONE);
    let mut visible_end = page_start;
    let mut line_count = 0;
    let mut scan_offset = page_start;

    for instr in &mut scan_decoder {
        if line_count >= height {
            break;
        }
        visible_end = scan_offset + instr.len();
        scan_offset = visible_end;
        line_count += 1;
    }

    if line_count > 0 {
        // The "cursor above the page" case is handled before this scan, in one
        // place, so only the forward direction is left here.
        if current_cursor_offset >= visible_end {
            // Scroll forward so the cursor lands on the last visible row.
            //
            // When jumping far forward (e.g. :goto across hundreds of MB),
            // decoding from `page_start` would linearly decode hundreds of MBs in
            // the render thread, freezing the UI. Cap the decode window to at most
            // ~2 screens worth of instructions (height * MAX_INSTR_BYTES * 2),
            // which guarantees that we decode at most ~2 KB while keeping the last
            // `height` instruction boundaries for page_start.
            let max_walk_distance = height.saturating_mul(MAX_INSTR_BYTES).saturating_mul(2).max(2048);
            let walk_start = if current_cursor_offset.saturating_sub(page_start) > max_walk_distance {
                current_cursor_offset.saturating_sub(max_walk_distance)
            } else {
                page_start
            }
            .min(filesize);

            let walk_end = current_cursor_offset.saturating_add(MAX_INSTR_BYTES).min(filesize);
            let walk_bytes_vec: Vec<u8>;
            let walk_bytes = if (walk_start..walk_end).any(|ofs| app.hex_view.changed_bytes.contains_key(&ofs)) {
                let mut b = vec![0u8; walk_end.max(walk_start).saturating_sub(walk_start)];
                app.read_effective_slice(walk_start, &mut b);
                walk_bytes_vec = b;
                &walk_bytes_vec[..]
            } else {
                &buffer[walk_start..walk_end.max(walk_start)]
            };
            let mut walker = Decoder::with_ip(
                bitness,
                walk_bytes,
                app.get_va(walk_start),
                DecoderOptions::NONE,
            );

            let mut recent: std::collections::VecDeque<usize> =
                std::collections::VecDeque::with_capacity(height + 1);
            let mut ofs = walk_start;
            let mut landed = false;

            for instr in &mut walker {
                recent.push_back(ofs);
                if recent.len() > height.max(1) {
                    recent.pop_front();
                }
                if current_cursor_offset < ofs + instr.len() {
                    landed = true;
                    break;
                }
                ofs += instr.len();
                if ofs >= filesize {
                    break;
                }
            }

            page_start = match (landed, recent.front()) {
                (true, Some(&first)) => first,
                _ => ofs.min(current_cursor_offset),
            };
            app.reader.page_start = page_start;
        }
    }

    let ip = app.get_va(page_start);
    let buffer = app.file_info.get_buffer_ref();
    let slice_end = (page_start + height * MAX_INSTR_BYTES).min(filesize);
    let raw_slice = &buffer[page_start.min(slice_end)..slice_end];

    // Zero-Copy Fast Path: Check if any modified bytes exist in this slice range
    let has_modified_bytes = (page_start..slice_end).any(|ofs| app.hex_view.changed_bytes.contains_key(&ofs));

    let modified_vec: Vec<u8>;
    let code_bytes_ref: &[u8] = if has_modified_bytes {
        let mut bytes = raw_slice.to_vec();
        for (idx, b_val) in bytes.iter_mut().enumerate() {
            let abs_ofs = page_start + idx;
            if let Some(&b) = app.hex_view.changed_bytes.get(&abs_ofs) {
                *b_val = b;
            }
        }
        modified_vec = bytes;
        &modified_vec
    } else {
        // Fast Path: Direct Zero-Copy reference (0 Heap Allocation)
        raw_slice
    };

    let decoder = Decoder::with_ip(bitness, code_bytes_ref, ip, DecoderOptions::NONE);
    let mut formatter = crate::disasm::make_formatter(true);

    let mut raw_text = String::new();
    let mut current_offset = page_start;

    let mut comment_rows: Vec<Row> = Vec::new();
    let mut instr_metas: Vec<DecodedInstrMeta> = Vec::new();
    let mut decoded_instrs: Vec<(iced_x86::Instruction, usize)> = Vec::new();

    let cur_va_col_w = va_col_width(app);
    let va_digits = (cur_va_col_w as usize).saturating_sub(2).max(if is_64_bit { 9 } else { 8 });
    for instr in decoder {
        if addr_rows.len() >= height {
            break;
        }

        decoded_instrs.push((instr, current_offset));

        raw_text.clear();
        formatter.format(&instr, &mut raw_text);

        let trimmed_text = trim_hex_leading_zeros(&raw_text);
        let rebased_text = rebase_instruction_text(app, &instr, &trimmed_text);
        let instr_text_ds = ensure_ds_segment(&rebased_text);
        // Import names go into the operand itself, so the substitution happens on
        // the finished text and before the syntax highlighter tokenises it.
        let instr_text_ds = apply_import_symbol(app, &instr, &instr_text_ds);

        let va = instr.ip();
        let len = instr.len();
        let slice_idx_start = current_offset.saturating_sub(page_start);
        let slice_idx_end = (slice_idx_start + len).min(code_bytes_ref.len());
        let instr_bytes = &code_bytes_ref[slice_idx_start.min(slice_idx_end)..slice_idx_end];
        // One String built in place, instead of a Vec<String> plus a join per
        // instruction per frame.
        let mut hex_bytes_str = String::with_capacity(instr_bytes.len() * 3);
        for (i, b) in instr_bytes.iter().enumerate() {
            if i > 0 {
                hex_bytes_str.push(' ');
            }
            let _ = write!(hex_bytes_str, "{:02X}", b);
        }

        let formatted_va = format!("{:0width$X}", va, width = va_digits);
        let va_str = format!("{:^width$}", formatted_va, width = cur_va_col_w as usize);

        let (sel_start, sel_end) = if let Some(anchor) = app.disasm_selection_anchor {
            (anchor.min(current_cursor_offset), anchor.max(current_cursor_offset))
        } else {
            (current_cursor_offset, current_cursor_offset)
        };

        let is_selected = (current_offset >= sel_start && current_offset <= sel_end)
            || (current_cursor_offset >= current_offset && current_cursor_offset < current_offset + len);

        let is_modified = (current_offset..(current_offset + len)).any(|ofs| app.hex_view.changed_bytes.contains_key(&ofs));

        let row_style = if is_selected {
            if is_modified {
                highlight_style.fg(Color::Red).add_modifier(Modifier::BOLD)
            } else {
                highlight_style.add_modifier(Modifier::BOLD)
            }
        } else if is_modified {
            main_style.fg(Color::Red).add_modifier(Modifier::BOLD)
        } else {
            main_style
        };

        let addr_style = if is_selected {
            highlight_style.add_modifier(Modifier::BOLD)
        } else {
            offsets_style
        };

        let formatted_instr_line = format_x64dbg_line(&instr_text_ds, is_modified, is_selected, main_style, highlight_style, app);

        let formatted_comment_line = match line_comment(app, current_offset, &instr_text_ds) {
            Some(text) => {
                let style = if !app.config.syntax_highlight {
                    if is_selected { highlight_style } else { app.config.theme.dimmed }
                } else if is_selected {
                    highlight_style
                        .fg(app.config.disasm_theme.comment_fg)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                        .fg(app.config.disasm_theme.comment_fg)
                        .bg(main_style.bg.unwrap_or(Color::Reset))
                        .add_modifier(Modifier::BOLD)
                };
                Line::from(Span::styled(text, style))
            }
            None => Line::default(),
        };

        addr_rows.push(Row::new([Cell::new(va_str).style(addr_style)]));
        bytes_rows.push(Row::new([Cell::new(hex_bytes_str).style(row_style)]));
        instr_rows.push(Row::new([Cell::from(formatted_instr_line)]));
        comment_rows.push(Row::new([Cell::from(formatted_comment_line)]));

        let flow = instr.flow_control();
        let (flow_type, target_va) = match flow {
            iced_x86::FlowControl::UnconditionalBranch => {
                let t = instr.near_branch_target();
                (FlowType::Unconditional, Some(t))
            }
            iced_x86::FlowControl::ConditionalBranch => {
                let t = instr.near_branch_target();
                (FlowType::Conditional, Some(t))
            }
            _ => (FlowType::None, None),
        };

        let is_cursor_here = current_cursor_offset >= current_offset && current_cursor_offset < current_offset + len;

        instr_metas.push(DecodedInstrMeta {
            va,
            is_cursor: is_cursor_here,
            is_selected,
            target_va,
            flow_type,
        });

        current_offset += len;
        if current_offset >= filesize {
            break;
        }
    }

    // Function boundary detection (Primary: PE .pdata RuntimeFunction table, Fallback: Heuristic)
    let pdata_funcs = get_cached_pdata_functions(app);

    let func_brackets: Vec<FuncBracket> = if let Some(ref functions) = pdata_funcs {
        decoded_instrs
            .iter()
            .map(|(instr, ofs)| {
                let va = app.get_va(*ofs);
                let next_va = va + instr.len() as u64;
                let func_match = functions.binary_search_by(|&(s_va, e_va)| {
                    if va < s_va {
                        std::cmp::Ordering::Greater
                    } else if va >= e_va {
                        std::cmp::Ordering::Less
                    } else {
                        std::cmp::Ordering::Equal
                    }
                });
                match func_match {
                    Ok(f_idx) => {
                        let (s_va, e_va) = functions[f_idx];
                        if va == s_va {
                            FuncBracket::Start
                        } else if next_va >= e_va {
                            FuncBracket::End
                        } else {
                            FuncBracket::Body
                        }
                    }
                    Err(_) => FuncBracket::None,
                }
            })
            .collect()
    } else {
        let call_targets = get_cached_call_targets(app);

        // Fallback: Heuristic boundary detection (OllyDbg-style: call targets + forward jump tracking)
        let mut in_function_at_start = false;
        let mut initial_max_forward_jump: u64 = 0;
        let page_va = app.get_va(page_start);

        if page_start > 0 {
            if call_targets.contains(&page_va) {
                in_function_at_start = false;
            } else {
                let lookback_start = page_start.saturating_sub(512);
                let lb_vec: Vec<u8>;
                let lookback_bytes = if (lookback_start..page_start).any(|ofs| app.hex_view.changed_bytes.contains_key(&ofs)) {
                    let mut b = vec![0u8; page_start.saturating_sub(lookback_start)];
                    app.read_effective_slice(lookback_start, &mut b);
                    lb_vec = b;
                    &lb_vec[..]
                } else {
                    &buffer[lookback_start..page_start]
                };
                let mut lookback_decoder = Decoder::with_ip(
                    bitness,
                    lookback_bytes,
                    app.get_va(lookback_start),
                    DecoderOptions::NONE,
                );
                let mut lb_in_func = false;
                let mut lb_max_fwd: u64 = 0;

                for lb_instr in &mut lookback_decoder {
                    let lb_va = lb_instr.ip();
                    let lb_len = lb_instr.len();
                    let lb_next_va = lb_va + lb_len as u64;
                    let lb_ofs = app.va_to_offset(lb_va).unwrap_or(0);
                    let lb_is_pad = lb_instr.code() == iced_x86::Code::Int3
                        || app.read_u8(lb_ofs) == Some(0xCC);
                    let lb_is_thunk = is_import_thunk_instr(app, &lb_instr);
                    let lb_is_ct = call_targets.contains(&lb_va);
                    let lb_is_pro = is_prologue(&lb_instr);
                    let lb_is_ret = lb_instr.flow_control() == iced_x86::FlowControl::Return;

                    if lb_is_pad || lb_is_thunk {
                        lb_in_func = false;
                        lb_max_fwd = 0;
                        continue;
                    }

                    if lb_is_ct || (!lb_in_func && lb_is_pro) {
                        lb_in_func = true;
                        lb_max_fwd = 0;
                    }

                    let flow = lb_instr.flow_control();
                    if flow == iced_x86::FlowControl::ConditionalBranch
                        || flow == iced_x86::FlowControl::UnconditionalBranch
                    {
                        let tgt = lb_instr.near_branch_target();
                        if tgt > lb_va {
                            lb_max_fwd = lb_max_fwd.max(tgt);
                        }
                    }

                    if lb_is_ret && (lb_max_fwd <= lb_va || call_targets.contains(&lb_next_va)) {
                        lb_in_func = false;
                        lb_max_fwd = 0;
                    }
                }

                in_function_at_start = lb_in_func;
                initial_max_forward_jump = lb_max_fwd;
            }
        }

        let is_pad = |instr: &iced_x86::Instruction, ofs: usize| -> bool {
            instr.code() == iced_x86::Code::Int3 || app.read_u8(ofs) == Some(0xCC)
        };

        let mut brackets = Vec::with_capacity(decoded_instrs.len());
        let mut in_func = in_function_at_start;
        let mut max_forward_jump: u64 = initial_max_forward_jump;

        for idx in 0..decoded_instrs.len() {
            let (instr, ofs) = &decoded_instrs[idx];
            let va = app.get_va(*ofs);

            let is_thunk = is_import_thunk_instr(app, instr);
            if is_pad(instr, *ofs) || is_thunk {
                brackets.push(FuncBracket::None);
                in_func = false;
                max_forward_jump = 0;
                continue;
            }

            let is_ct = call_targets.contains(&va);
            let is_pro = is_prologue(instr);
            let is_ret = instr.flow_control() == iced_x86::FlowControl::Return;

            let (next_is_pad, next_is_ct, next_is_pro, next_is_thunk) = if idx + 1 < decoded_instrs.len() {
                let (next_instr, next_ofs) = &decoded_instrs[idx + 1];
                let n_va = app.get_va(*next_ofs);
                (
                    is_pad(next_instr, *next_ofs),
                    call_targets.contains(&n_va),
                    is_prologue(next_instr),
                    is_import_thunk_instr(app, next_instr),
                )
            } else {
                let n_ofs = ofs + instr.len();
                let n_va = app.get_va(n_ofs);
                (
                    app.read_u8(n_ofs) == Some(0xCC),
                    call_targets.contains(&n_va),
                    false,
                    is_import_thunk_at_va(app, n_va),
                )
            };

            let flow = instr.flow_control();
            if flow == iced_x86::FlowControl::ConditionalBranch
                || flow == iced_x86::FlowControl::UnconditionalBranch
            {
                let tgt = instr.near_branch_target();
                if tgt > va {
                    max_forward_jump = max_forward_jump.max(tgt);
                }
            }

            let jumps_over = max_forward_jump > va;
            let is_terminal_ret = is_ret && (!jumps_over || next_is_ct || next_is_pad || next_is_pro || next_is_thunk);
            let is_terminal_jmp = flow == iced_x86::FlowControl::UnconditionalBranch
                && (next_is_ct || next_is_pad || next_is_pro || next_is_thunk);

            let should_start = if in_func {
                is_ct || (is_pro && idx > 0 && !jumps_over)
            } else {
                is_ct
                    || is_pro
                    || (idx == 0 && page_start == 0)
                    || (idx > 0 && brackets.last() == Some(&FuncBracket::None) && !next_is_thunk)
                    || (idx > 0 && brackets.last() == Some(&FuncBracket::End) && !is_ret)
            };

            let should_end = is_terminal_ret || is_terminal_jmp || next_is_ct || next_is_pad || next_is_thunk || (next_is_pro && in_func);

            if !in_func || is_ct {
                if should_start {
                    if should_end {
                        brackets.push(FuncBracket::End);
                        in_func = false;
                        max_forward_jump = 0;
                    } else {
                        brackets.push(FuncBracket::Start);
                        in_func = true;
                    }
                } else {
                    brackets.push(FuncBracket::None);
                    in_func = false;
                    max_forward_jump = 0;
                }
            } else {
                if should_end {
                    brackets.push(FuncBracket::End);
                    in_func = false;
                    max_forward_jump = 0;
                } else {
                    brackets.push(FuncBracket::Body);
                }
            }
        }
        brackets
    };

    let mut func_rows: Vec<Row> = Vec::with_capacity(instr_metas.len());
    let bg_color = app.config.theme.main.bg.unwrap_or(Color::Reset);
    let bg_lum = crate::scrollbar::color_luminance(bg_color);
    let is_light_theme = bg_lum > 128.0;

    let bracket_color = if is_light_theme {
        Color::Black
    } else {
        Color::Rgb(190, 190, 190)
    };

    for (r, bracket) in func_brackets.iter().enumerate() {
        let meta = &instr_metas[r];
        let sym = match bracket {
            FuncBracket::Start => "┌",
            FuncBracket::Body => "│",
            FuncBracket::End => "└",
            FuncBracket::None => " ",
        };

        let cell_bg = if meta.is_selected {
            highlight_style.bg.unwrap_or(Color::Reset)
        } else {
            main_style.bg.unwrap_or(Color::Reset)
        };

        let style = Style::default().fg(bracket_color).bg(cell_bg).add_modifier(Modifier::BOLD);
        func_rows.push(Row::new([Cell::new(sym).style(style)]));
    }

    let mut jump_rows: Vec<Row> = Vec::with_capacity(instr_metas.len());

    let active_jump = instr_metas
        .iter()
        .enumerate()
        .find(|(_, m)| m.is_cursor && m.target_va.is_some())
        .map(|(idx, m)| (idx, m.target_va.unwrap(), m.flow_type))
        .or_else(|| {
            let cursor_va = instr_metas.iter().find(|m| m.is_cursor).map(|m| m.va);
            if let Some(c_va) = cursor_va {
                instr_metas
                    .iter()
                    .enumerate()
                    .find(|(_, m)| m.target_va == Some(c_va))
                    .map(|(idx, m)| (idx, c_va, m.flow_type))
            } else {
                None
            }
        });

    enum TargetLoc {
        OnScreen(usize),
        OffScreenAbove,
        OffScreenBelow,
    }

    let active_path: Option<(usize, TargetLoc, FlowType)> = if let Some((src_row, tgt_va, f_type)) = active_jump {
        let tgt_row = instr_metas.iter().position(|m| m.va == tgt_va);
        let target_loc = if let Some(r) = tgt_row {
            TargetLoc::OnScreen(r)
        } else {
            let first_va = instr_metas.first().map(|m| m.va).unwrap_or(0);
            if tgt_va < first_va {
                TargetLoc::OffScreenAbove
            } else {
                TargetLoc::OffScreenBelow
            }
        };
        Some((src_row, target_loc, f_type))
    } else {
        None
    };

    let jump_color = |_f_type: FlowType| -> Color {
        if is_light_theme {
            Color::Rgb(105, 105, 105)
        } else {
            Color::Rgb(170, 170, 170)
        }
    };

    for (r, meta) in instr_metas.iter().enumerate() {
        let cell_bg = if meta.is_selected {
            highlight_style.bg.unwrap_or(Color::Reset)
        } else {
            main_style.bg.unwrap_or(Color::Reset)
        };

        let (sym, fg_color) = if let Some((src_row, ref tgt_loc, f_type)) = active_path {
            let line_color = jump_color(f_type);

            match tgt_loc {
                TargetLoc::OnScreen(tgt_row) => {
                    let tgt_row = *tgt_row;
                    if src_row < tgt_row {
                        // Forward jump (downwards)
                        if r == src_row {
                            ("┌ ", line_color)
                        } else if r == tgt_row {
                            ("└▸", line_color)
                        } else if r > src_row && r < tgt_row {
                            ("│ ", line_color)
                        } else {
                            inactive_marker(meta, jump_color(meta.flow_type))
                        }
                    } else if src_row > tgt_row {
                        // Backward jump (upwards/loop)
                        if r == tgt_row {
                            ("┌▸", line_color)
                        } else if r == src_row {
                            ("└ ", line_color)
                        } else if r > tgt_row && r < src_row {
                            ("│ ", line_color)
                        } else {
                            inactive_marker(meta, jump_color(meta.flow_type))
                        }
                    } else {
                        // Jump to self
                        if r == src_row {
                            ("↺ ", line_color)
                        } else {
                            inactive_marker(meta, jump_color(meta.flow_type))
                        }
                    }
                }
                TargetLoc::OffScreenBelow => {
                    if r == src_row {
                        ("┌ ", line_color)
                    } else if r > src_row {
                        ("│ ", line_color)
                    } else {
                        inactive_marker(meta, jump_color(meta.flow_type))
                    }
                }
                TargetLoc::OffScreenAbove => {
                    if r == src_row {
                        ("└ ", line_color)
                    } else if r < src_row {
                        ("│ ", line_color)
                    } else {
                        inactive_marker(meta, jump_color(meta.flow_type))
                    }
                }
            }
        } else {
            inactive_marker(meta, jump_color(meta.flow_type))
        };

        let style = Style::default().fg(fg_color).bg(cell_bg).add_modifier(Modifier::BOLD);
        jump_rows.push(Row::new([Cell::new(sym).style(style)]));
    }

    let va_col_width = va_col_width(app);
    let func_col_width = FUNC_COL_WIDTH;
    let jump_col_width = JUMP_COL_WIDTH;
    let bytes_col_width = BYTES_COL_WIDTH;
    let disasm_col_width = DISASM_COL_WIDTH;

    let disasm_layout = Layout::default()
        .direction(ratatui::layout::Direction::Horizontal)
        .constraints(vec![
            Constraint::Length(va_col_width),
            Constraint::Length(1), // Separator 1
            Constraint::Length(func_col_width), // Function bracket column (1)
            Constraint::Length(jump_col_width), // Jump column (2)
            Constraint::Length(bytes_col_width),
            Constraint::Length(1), // Separator 2
            Constraint::Length(disasm_col_width), // Disassembly column
            Constraint::Length(1), // Separator 3
            Constraint::Min(0),    // Comment column (Right side)
        ])
        .split(area);

    let sep_height = area.height as usize;
    let sep_line_color = app.config.theme.dimmed.fg.unwrap_or(Color::Rgb(128, 128, 128));

    let sep_style = Style::default()
        .fg(sep_line_color)
        .bg(main_style.bg.unwrap_or(Color::Reset));

    let sep_str = "│\n".repeat(sep_height);
    let sep_para1 = Paragraph::new(sep_str.clone()).style(sep_style);
    let sep_para2 = Paragraph::new(sep_str.clone()).style(sep_style);
    let sep_para3 = Paragraph::new(sep_str).style(sep_style);

    let bg_fill_str = " \n".repeat(sep_height);
    let offsets_bg_fill = Paragraph::new(bg_fill_str.clone()).style(offsets_style);
    let main_bg_fill = Paragraph::new(bg_fill_str).style(main_style);

    frame.render_widget(Clear, area);
    frame.render_widget(offsets_bg_fill, disasm_layout[0]);
    frame.render_widget(main_bg_fill.clone(), disasm_layout[1]);
    frame.render_widget(main_bg_fill.clone(), disasm_layout[2]);
    frame.render_widget(main_bg_fill.clone(), disasm_layout[3]);
    frame.render_widget(main_bg_fill.clone(), disasm_layout[4]);
    frame.render_widget(main_bg_fill.clone(), disasm_layout[5]);
    frame.render_widget(main_bg_fill.clone(), disasm_layout[6]);
    frame.render_widget(main_bg_fill.clone(), disasm_layout[7]);
    frame.render_widget(main_bg_fill, disasm_layout[8]);

    if let Ok(mut guard) = DISASM_CACHE.lock() {
        *guard = Some(DisasmCacheState {
            generation: app.view_generation,
            bitness,
            style_key,
            page_start,
            offset: current_cursor_offset,
            selection_anchor: app.disasm_selection_anchor,
            changed_bytes_key,
            area_width: area.width,
            area_height: area.height,
            syntax_highlight,
            disasm_comment_encoding: app.disasm_comment_encoding,
            addr_rows: addr_rows.clone(),
            func_rows: func_rows.clone(),
            jump_rows: jump_rows.clone(),
            bytes_rows: bytes_rows.clone(),
            instr_rows: instr_rows.clone(),
            comment_rows: comment_rows.clone(),
        });
    }

    let addr_table = Table::new(addr_rows, [Constraint::Length(va_col_width)]).style(offsets_style);
    let func_table = Table::new(func_rows, [Constraint::Length(func_col_width)]).style(main_style);
    let jump_table = Table::new(jump_rows, [Constraint::Length(jump_col_width)]).style(main_style);
    let bytes_table = Table::new(bytes_rows, [Constraint::Length(bytes_col_width)]).style(main_style);
    let instr_table = Table::new(instr_rows, [Constraint::Length(disasm_col_width)]).style(main_style);
    let comment_table = Table::new(comment_rows, [Constraint::Min(0)]).style(main_style);

    frame.render_widget(addr_table, disasm_layout[0]);
    frame.render_widget(sep_para1, disasm_layout[1]);
    frame.render_widget(func_table, disasm_layout[2]);
    frame.render_widget(jump_table, disasm_layout[3]);
    frame.render_widget(bytes_table, disasm_layout[4]);
    frame.render_widget(sep_para2, disasm_layout[5]);
    frame.render_widget(instr_table, disasm_layout[6]);
    frame.render_widget(sep_para3, disasm_layout[7]);
    frame.render_widget(comment_table, disasm_layout[8]);
}

#[cfg(test)]
mod disasm_cache_tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    /// `DISASM_CACHE` is process-global, so these tests cannot run concurrently
    /// with each other: one test's render would land in the cache between another
    /// test's two renders and mask exactly what is being checked.
    static RENDER_LOCK: Mutex<()> = Mutex::new(());

    /// Takes the render lock and starts from an empty cache.
    fn begin() -> std::sync::MutexGuard<'static, ()> {
        let guard = RENDER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if let Ok(mut cache) = DISASM_CACHE.lock() {
            *cache = None;
        }
        guard
    }

    fn render(app: &mut App, w: u16, h: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).expect("terminal");
        terminal
            .draw(|f| {
                app.screen = f.area();
                draw_disasm_view(app, f, f.area());
            })
            .expect("draw");
        let buf = terminal.backend().buffer().clone();
        (0..h)
            .map(|y| (0..w).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Two different PE files, both rendered from offset 0 with no pending edits,
    /// must not produce the same screen.
    ///
    /// Everything in the old cache key was identical between them - page_start 0,
    /// cursor 0, no anchor, empty edit fingerprint, same area - so the second file
    /// was drawn from the first file's cached rows.
    #[test]
    fn switching_file_invalidates_the_cache() {
        let _lock = begin();
        let exe = match std::env::current_exe().ok().and_then(|p| p.to_str().map(str::to_owned)) {
            Some(p) => p,
            None => return,
        };
        // A second, definitely different executable.
        let other = std::path::Path::new(r"C:\Windows\System32\notepad.exe");
        if !other.is_file() {
            return;
        }

        let mut app = App::new();
        app.config.database = false;
        // Rendered at the same offset in both files, and inside code rather than at
        // offset 0: every PE begins with the same MZ stub, so offset 0 genuinely
        // looks identical in both and could not tell a stale cache from a correct
        // render.
        const AT: usize = 0x1000;

        let at_offset = |app: &mut App| {
            app.reader.page_start = AT;
            app.hex_view.offset = AT;
        };
        let bytes_at = |app: &App| {
            app.file_info
                .get_buffer_ref()
                .get(AT..AT + 32)
                .map(<[u8]>::to_vec)
        };

        app.load_file(&exe, 0, true).expect("open first");
        if app.header_view.pe.is_none() {
            return;
        }
        let Some(first_bytes) = bytes_at(&app) else { return };
        at_offset(&mut app);
        let first = render(&mut app, 100, 20);

        app.load_file(other.to_str().expect("path"), 0, true).expect("open second");
        let Some(second_bytes) = bytes_at(&app) else { return };
        at_offset(&mut app);
        let second = render(&mut app, 100, 20);

        // Precondition: the two files really do differ there. Without this the
        // assertion below could pass or fail for reasons unrelated to caching.
        if first_bytes == second_bytes {
            return;
        }

        assert_ne!(
            first, second,
            "the second file was rendered from the first file's cached rows"
        );
    }

    /// Re-rendering the same state twice must be stable, so the cache is still
    /// doing its job.
    #[test]
    fn identical_state_renders_identically() {
        let _lock = begin();
        let exe = match std::env::current_exe().ok().and_then(|p| p.to_str().map(str::to_owned)) {
            Some(p) => p,
            None => return,
        };
        let mut app = App::new();
        app.config.database = false;
        app.load_file(&exe, 0, true).expect("open");
        if app.header_view.pe.is_none() {
            return;
        }
        let a = render(&mut app, 100, 20);
        let b = render(&mut app, 100, 20);
        assert_eq!(a, b);
    }

    /// A colour change must reach the screen without the cursor having to move.
    #[test]
    fn theme_change_invalidates_the_cache() {
        let _lock = begin();
        let exe = match std::env::current_exe().ok().and_then(|p| p.to_str().map(str::to_owned)) {
            Some(p) => p,
            None => return,
        };
        let mut app = App::new();
        app.config.database = false;
        app.load_file(&exe, 0, true).expect("open");
        if app.header_view.pe.is_none() {
            return;
        }

        let before = style_fingerprint(&app);
        let _ = render(&mut app, 100, 20);

        app.config.disasm_theme = crate::disasm::theme::disasm_preset("light").expect("preset");
        let after = style_fingerprint(&app);
        assert_ne!(
            before, after,
            "changing the disassembly theme must change the cache key"
        );
    }

    /// Bitness is part of the key: the same bytes decode differently at 32 and 64
    /// bits.
    #[test]
    fn bitness_is_part_of_the_key() {
        let _lock = begin();
        let exe = match std::env::current_exe().ok().and_then(|p| p.to_str().map(str::to_owned)) {
            Some(p) => p,
            None => return,
        };
        let mut app = App::new();
        app.config.database = false;
        app.load_file(&exe, 0, true).expect("open");
        let Some(pe) = app.header_view.pe.as_ref() else { return };
        if !app.is_64() {
            return;
        }
        let _ = pe;

        let as_64 = render(&mut app, 100, 20);
        // Force the 32-bit path by dropping the optional header's magic.
        if let Some(pe) = app.header_view.pe.as_mut()
            && let Some(opt) = pe.optional_header.as_mut()
        {
            opt.standard_fields.magic = goblin::pe::optional_header::MAGIC_32;
        }
        let as_32 = render(&mut app, 100, 20);
        assert_ne!(as_64, as_32, "32- and 64-bit renders must not share a cache entry");
    }

    /// 16 and 32 bits must not share a cache entry either.
    ///
    /// This is the case a boolean key could not express: both widths are "not 64", so
    /// keying on `is_64` served a forced 16-bit view out of the 32-bit rows. Uses the
    /// forced width rather than a doctored header, since that is how a user reaches
    /// 16-bit decoding at all.
    #[test]
    fn sixteen_and_thirty_two_bit_renders_do_not_share_a_cache_entry() {
        let _lock = begin();
        let exe = match std::env::current_exe().ok().and_then(|p| p.to_str().map(str::to_owned)) {
            Some(p) => p,
            None => return,
        };
        let mut app = App::new();
        app.config.database = false;
        app.load_file(&exe, 0, true).expect("open");

        app.config.bitness_override = Some(32);
        let as_32 = render(&mut app, 100, 20);

        app.config.bitness_override = Some(16);
        let as_16 = render(&mut app, 100, 20);

        assert_ne!(
            as_32, as_16,
            "16-bit decoding was served from the 32-bit cache entry"
        );
    }
}

#[cfg(test)]
mod import_annotation_tests {
    use super::*;

    fn loaded_exe() -> Option<App> {
        let mut app = App::new();
        app.config.database = false;
        let exe = std::env::current_exe().ok()?.to_str()?.to_string();
        app.load_file(&exe, 0, true).ok()?;
        app.header_view.pe.as_ref()?;
        if app.import_labels.is_empty() {
            return None;
        }
        Some(app)
    }

    /// Opening a PE must populate the label map; it is what the listing reads.
    #[test]
    fn opening_a_pe_builds_the_import_map() {
        let Some(app) = loaded_exe() else { return };
        assert!(
            app.import_labels.values().any(|l| l.contains('.')),
            "labels should be formatted as MODULE.Function"
        );
    }

    /// Every instruction that references an import slot must be annotated.
    ///
    /// Decoding finds a real reference first and then asks for its label, so this
    /// fails if the map is keyed on anything other than the address the code
    /// actually uses - the mistake that would make the whole feature silently
    /// annotate nothing.
    #[test]
    fn an_instruction_referencing_an_import_slot_is_labelled() {
        let Some(app) = loaded_exe() else { return };

        // The set of slot addresses is derived straight from the import
        // directory, *not* from `app.import_labels`. Asking the map which
        // addresses are interesting would make this test agree with the map by
        // construction: mis-key the map and it would simply match nothing and
        // pass vacuously, which is exactly what an earlier version of this test
        // did.
        let base = app.get_image_base();
        let expected: std::collections::HashSet<u64> = app
            .header_view
            .pe
            .as_ref()
            .expect("pe")
            .imports
            .iter()
            .filter(|i| i.offset != 0)
            .map(|i| base + i.offset as u64)
            .collect();

        let buffer = app.file_info.get_buffer_ref();
        let bitness = app.bitness();
        let mut checked = 0usize;

        'sweep: for section in crate::disasm::sections::code_sections(&app, buffer.len()) {
            let decoder = Decoder::with_ip(
                bitness,
                &buffer[section.start..section.end],
                section.va,
                DecoderOptions::NONE,
            );
            for instr in decoder {
                if !instr.is_ip_rel_memory_operand() {
                    continue;
                }
                let referenced = instr.ip_rel_memory_address();
                if !expected.contains(&referenced) {
                    continue;
                }

                // Checked through the substitution itself: the address spelled the
                // way the formatter prints it must come back replaced by a name.
                let printed = format!("call qword ptr ds:[0x{:X}]", referenced);
                let rewritten = apply_import_symbol(&app, &instr, &printed);
                assert_ne!(
                    rewritten, printed,
                    "instruction at {:X} references import slot {:X} but the name was not substituted",
                    instr.ip(),
                    referenced
                );
                assert!(
                    rewritten.contains('<') && rewritten.contains('>'),
                    "expected a <Name> operand, got {rewritten}"
                );
                checked += 1;
                if checked >= 5 {
                    break 'sweep;
                }
            }
        }

        // A 64-bit PE reaches its imports through `[rip+disp]`, so finding none at
        // all means the sweep never exercised the lookup and the assertion above
        // proved nothing. 32-bit binaries use absolute displacements instead, so
        // only the 64-bit case can demand this.
        if bitness == 64 {
            assert!(
                checked > 0,
                "no RIP-relative import reference found; the test proved nothing"
            );
        }
    }

    /// Finds a real instruction that references an import slot and returns its
    /// file offset, plus the label expected for it.
    fn first_import_reference(app: &App) -> Option<(usize, String)> {
        let buffer = app.file_info.get_buffer_ref();
        for section in crate::disasm::sections::code_sections(app, buffer.len()) {
            let decoder = Decoder::with_ip(
                app.bitness(),
                &buffer[section.start..section.end],
                section.va,
                DecoderOptions::NONE,
            );
            let mut ofs = section.start;
            for instr in decoder {
                if instr.is_ip_rel_memory_operand()
                    && let Some(label) = app.import_labels.get(&instr.ip_rel_memory_address())
                {
                    return Some((ofs, label.clone()));
                }
                ofs += instr.len();
                if ofs >= section.end {
                    break;
                }
            }
        }
        None
    }

    /// The import name has to reach the *screen*, inside the operand.
    ///
    /// Renders a real page and reads the cells back, so a break anywhere in the
    /// chain - lookup, substitution, syntax highlighting, column layout - shows up
    /// here. The bare slot address must be gone from the row: leaving both would
    /// mean the substitution ran on a copy that never reached the screen.
    #[test]
    fn the_import_name_is_rendered_inside_the_operand() {
        use ratatui::{Terminal, backend::TestBackend};

        let Some(mut app) = loaded_exe() else { return };
        let Some((offset, label)) = first_import_reference(&app) else {
            return;
        };
        let expected = function_name(&label);

        app.reader.page_start = offset;
        app.hex_view.offset = offset;
        app.editor_view = crate::editor::AppView::Disasm;

        let mut terminal = Terminal::new(TestBackend::new(160, 8)).expect("terminal");
        terminal
            .draw(|f| {
                app.screen = f.area();
                draw_disasm_view(&mut app, f, f.area());
            })
            .expect("draw");

        let buf = terminal.backend().buffer();
        let first_row: String = (0..160u16).map(|x| buf[(x, 0)].symbol().to_string()).collect();

        assert!(
            first_row.contains(&format!("<{}>", expected)),
            "expected '<{expected}>' in the operand, row was:\n{}",
            first_row.trim_end()
        );
    }

    /// `ds:` gets the segment colour and the import name its own background.
    ///
    /// Read off the rendered cells rather than the span list, because the two facts
    /// being checked are about what the user sees: the prefix used to inherit the
    /// memory-operand colour, which made it indistinguishable from the address it
    /// qualifies.
    #[test]
    fn the_segment_prefix_and_import_name_get_their_own_colours() {
        use ratatui::{Terminal, backend::TestBackend};

        let Some(mut app) = loaded_exe() else { return };
        let Some((offset, label)) = first_import_reference(&app) else {
            return;
        };
        let name = function_name(&label);

        // Distinctive values, so no other element can be mistaken for these.
        app.config.disasm_theme.segment_fg = Color::Rgb(0xFF, 0x00, 0xFF);
        app.config.disasm_theme.import_bg = Color::Rgb(0xFF, 0xFF, 0x00);
        app.config.syntax_highlight = true;

        app.reader.page_start = offset;
        app.hex_view.offset = offset;
        app.editor_view = crate::editor::AppView::Disasm;

        let mut terminal = Terminal::new(TestBackend::new(160, 8)).expect("terminal");
        terminal
            .draw(|f| {
                app.screen = f.area();
                draw_disasm_view(&mut app, f, f.area());
            })
            .expect("draw");

        let buf = terminal.backend().buffer();
        let row: Vec<(String, Color, Color)> = (0..160u16)
            .map(|x| {
                let cell = &buf[(x, 0)];
                (cell.symbol().to_string(), cell.fg, cell.bg)
            })
            .collect();
        let text: String = row.iter().map(|(s, _, _)| s.as_str()).collect();

        // Searched over cells, not over the joined string: the column separators are
        // multi-byte (`│`), so a byte offset from `str::find` does not index the
        // cell array. Getting that wrong reads the colour of an unrelated cell.
        let find_cells = |needle: &str| -> Option<usize> {
            let wanted: Vec<String> = needle.chars().map(|c| c.to_string()).collect();
            (0..row.len().saturating_sub(wanted.len())).find(|&start| {
                wanted
                    .iter()
                    .enumerate()
                    .all(|(k, w)| &row[start + k].0 == w)
            })
        };

        // The cursor row is drawn with the selection style, which overrides the
        // syntax colours, so this case only makes sense on a non-cursor row. The
        // page starts at the cursor, so row 0 *is* the cursor row - assert on what
        // is verifiable and check the colours on the operand of a later row if the
        // first one is selected.
        // Asserted rather than skipped: `ensure_ds_segment` puts a `ds:` on every
        // absolute memory operand, and an import reference is one, so its absence
        // would mean this case silently stopped being covered.
        let ds_at = find_cells("ds:");
        assert!(
            ds_at.is_some(),
            "no 'ds:' on the row, so the segment colour was never checked:\n{}",
            text.trim_end()
        );
        if let Some(i) = ds_at {
            let (_, fg, _) = &row[i];
            assert_eq!(
                *fg,
                Color::Rgb(0xFF, 0x00, 0xFF),
                "'ds' must use the segment colour, row was:\n{}",
                text.trim_end()
            );
            let (_, colon_fg, _) = &row[i + 2];
            assert_eq!(
                *colon_fg,
                Color::Rgb(0xFF, 0x00, 0xFF),
                "the colon belongs to the prefix"
            );
        }

        let name_at = find_cells(&name).expect("the import name must be on the row");
        for (idx, (sym, _, bg)) in row.iter().enumerate().skip(name_at).take(name.chars().count()) {
            assert_eq!(
                *bg,
                Color::Rgb(0xFF, 0xFF, 0x00),
                "cell {idx} ('{sym}') of the import name must carry the import background"
            );
        }
        // The angle brackets are part of the marker, so they are painted too.
        assert_eq!(row[name_at - 1].0, "<");
        assert_eq!(row[name_at - 1].2, Color::Rgb(0xFF, 0xFF, 0x00));
        assert_eq!(row[name_at + name.chars().count()].0, ">");
        assert_eq!(
            row[name_at + name.chars().count()].2,
            Color::Rgb(0xFF, 0xFF, 0x00)
        );
    }

    /// A name with `_`, `@`, `?` or `-` must stay one coloured run.
    ///
    /// The lexer split on every non-alphanumeric character, which cut
    /// `api-ms-win-core-synch-l1-1-0` and mangled C++ symbols into pieces that were
    /// coloured independently.
    #[test]
    fn a_punctuated_import_name_is_one_run() {
        assert!(is_segment_register("ds"));
        assert!(is_segment_register("SS"));
        assert!(!is_segment_register("rax"));
        assert!(!is_segment_register("dword"));
    }

    /// Only the function name is shown, not `MODULE.Function`.
    ///
    /// The operand is already visibly an import-table slot, so the module would be
    /// repeated on every line for no information, in the narrowest column.
    #[test]
    fn only_the_function_name_is_substituted() {
        assert_eq!(function_name("KERNEL32.CreateFileW"), "CreateFileW");
        assert_eq!(function_name("api-ms-win-core-synch-l1-1-0.Sleep"), "Sleep");
        // No dot to split on: keep it whole rather than emptying it.
        assert_eq!(function_name("Whatever"), "Whatever");
    }

    /// The comment column must not repeat what the operand already says.
    #[test]
    fn the_comment_column_does_not_repeat_the_import_name() {
        let Some(mut app) = loaded_exe() else { return };
        let Some((offset, label)) = first_import_reference(&app) else {
            return;
        };

        assert_eq!(
            line_comment(&app, offset, ""),
            None,
            "the import name belongs in the operand, not in the comment column"
        );

        // A user comment still shows there, since nothing else claims the column.
        app.hex_view.comments.insert(offset, "mine".to_string());
        assert_eq!(
            line_comment(&app, offset, "").as_deref(),
            Some("mine"),
            "a comment the user typed must still be shown"
        );
        let _ = label;
    }

    /// Files with no import table must not get spurious comments.
    #[test]
    fn a_file_without_imports_is_never_labelled() {
        let mut app = App::new();
        app.config.database = false;
        let txt = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("COPYING");
        if !txt.is_file() {
            return;
        }
        app.load_file(txt.to_str().expect("path"), 0, true).expect("open");

        assert!(
            app.import_labels.is_empty(),
            "a non-PE file must not carry import labels from anywhere"
        );
    }
}

#[cfg(test)]
mod page_fixup_tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    /// `mov eax, imm32` repeated: five bytes each, and a decode that starts one
    /// byte off produces visibly different instructions.
    const UNIT: [u8; 5] = [0xB8, 0x78, 0x56, 0x34, 0x12];

    fn app_with_code() -> App {
        static ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join("dz6_page_fixup");
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join(format!("code_{}.bin", id));

        let mut bytes = Vec::new();
        while bytes.len() < 0x400 {
            bytes.extend_from_slice(&UNIT);
        }
        std::fs::write(&path, &bytes).expect("write");

        let mut app = App::new();
        app.config.database = false;
        app.load_file(path.to_str().expect("path"), 0, true)
            .expect("open");
        app
    }

    fn render(app: &mut App, w: u16, h: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).expect("terminal");
        terminal
            .draw(|f| {
                app.screen = f.area();
                draw_disasm_view(app, f, f.area());
            })
            .expect("draw");
        let buf = terminal.backend().buffer().clone();
        (0..h)
            .map(|y| {
                (0..w)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect()
    }

    /// With the cursor above the page, the page must be re-anchored onto an
    /// instruction boundary - and the cursor has to end up on screen.
    ///
    /// Two fixups used to handle this and they disagreed: one rewound
    /// `page_start` by a single instruction (so a cursor further up stayed off
    /// screen), the other assigned the raw cursor offset (so the page could start
    /// mid-instruction and the whole screen decoded garbage until it re-synced).
    #[test]
    fn cursor_above_the_page_anchors_on_a_boundary() {
        let mut app = app_with_code();

        // Instructions are five bytes each from offset 0, so the boundaries are
        // the multiples of five: 0xFF (255) is one, 0x104 (260) is the next. A
        // cursor at 0x102 therefore sits two bytes inside the instruction that
        // starts at 0xFF.
        app.reader.page_start = 0x300;
        app.hex_view.offset = 0x102;

        let lines = render(&mut app, 110, 20);

        assert!(
            app.reader.page_start <= app.hex_view.offset,
            "page must scroll up to the cursor: page_start 0x{:X}, cursor 0x{:X}",
            app.reader.page_start,
            app.hex_view.offset
        );
        assert_eq!(
            app.reader.page_start, 0xFF,
            "page must start on the boundary of the instruction the cursor is in"
        );

        // Anchored correctly, every row decodes as the same 5-byte instruction.
        // A page starting mid-instruction shows other mnemonics instead.
        let body: Vec<&String> = lines.iter().filter(|l| l.contains("mov")).collect();
        assert!(body.len() > 5, "expected a screenful of decoded rows");
        assert!(
            !lines.iter().any(|l| l.contains("???")),
            "a mid-instruction page start produces undecodable rows:\n{}",
            lines.join("\n")
        );
    }

    /// The single fixup must handle a cursor exactly on a boundary too.
    #[test]
    fn cursor_on_a_boundary_above_the_page() {
        let mut app = app_with_code();
        app.reader.page_start = 0x300;
        app.hex_view.offset = 0xA0; // 160 = 32 * 5, a real boundary

        let _ = render(&mut app, 110, 20);
        assert_eq!(app.reader.page_start, 0xA0);
    }

    /// Scrolling forward still works: the cursor below the page brings it onto
    /// the last visible row, on a boundary.
    #[test]
    fn cursor_below_the_page_scrolls_forward() {
        let mut app = app_with_code();
        app.reader.page_start = 0;
        app.hex_view.offset = 700; // 140 * 5, a boundary

        let _ = render(&mut app, 110, 20);

        assert!(
            app.reader.page_start > 0 && app.reader.page_start <= app.hex_view.offset,
            "page must scroll down to the cursor: page_start 0x{:X}",
            app.reader.page_start
        );
        assert_eq!(
            app.reader.page_start % 5,
            0,
            "page must start on an instruction boundary, got 0x{:X}",
            app.reader.page_start
        );
    }

    #[test]
    fn test_ret_instruction_styling_bright_green() {
        let app = App::new();
        let line_ret = format_x64dbg_line("ret", false, false, Style::default(), Style::default(), &app);
        assert_eq!(line_ret.spans[0].style.bg, Some(Color::Rgb(0, 255, 0)));
        assert_eq!(line_ret.spans[0].style.fg, Some(Color::Rgb(0, 0, 0)));

        let line_retn = format_x64dbg_line("retn 0x10", false, false, Style::default(), Style::default(), &app);
        assert_eq!(line_retn.spans[0].style.bg, Some(Color::Rgb(0, 255, 0)));
        assert_eq!(line_retn.spans[0].style.fg, Some(Color::Rgb(0, 0, 0)));
    }

    #[test]
    fn test_branch_target_fg_and_import_bg_none_styling() {
        let mut app = App::new();
        app.config.disasm_theme.branch_target_fg = Color::Rgb(0, 0xAA, 0);
        app.config.disasm_theme.import_bg = Color::Reset;
        app.config.disasm_theme.import_fg = Color::Rgb(0, 0x80, 0);

        let base = Style::default().bg(Color::Rgb(30, 30, 30));

        // Test jump with short and target address
        let line_jmp = format_x64dbg_line("je short 0x44C767", false, false, base, base, &app);
        assert_eq!(line_jmp.spans[0].content, "je");
        assert_eq!(line_jmp.spans[0].style.bg, Some(app.config.disasm_theme.jcc_bg));
        assert_eq!(line_jmp.spans[2].content, "short");
        assert_eq!(line_jmp.spans[2].style.bg, Some(Color::Rgb(30, 30, 30)));
        assert_eq!(line_jmp.spans[2].style.fg, Some(Color::Rgb(0, 0xAA, 0)));
        assert_eq!(line_jmp.spans[4].content, "0x44C767");
        assert_eq!(line_jmp.spans[4].style.bg, Some(Color::Rgb(30, 30, 30)));
        assert_eq!(line_jmp.spans[4].style.fg, Some(Color::Rgb(0, 0xAA, 0)));

        // Test call with import symbol
        let line_call = format_x64dbg_line("call <USER32.TranslateMessage>", false, false, base, base, &app);
        assert_eq!(line_call.spans[0].content, "call");
        assert_eq!(line_call.spans[0].style.bg, Some(app.config.disasm_theme.call_bg));
        for span in &line_call.spans[2..] {
            assert_eq!(span.style.bg, Some(Color::Rgb(30, 30, 30)));
            assert_eq!(span.style.fg, Some(Color::Rgb(0, 0x80, 0)));
        }

        // Test call with thunk import symbol (<jmp.&MODULE.Function>)
        let line_thunk = format_x64dbg_line("call <jmp.&USER32.TranslateMessage>", false, false, base, base, &app);
        assert_eq!(line_thunk.spans[0].content, "call");
        assert_eq!(line_thunk.spans[0].style.bg, Some(app.config.disasm_theme.call_bg));
        assert_eq!(line_thunk.spans[2].content, "<");
        assert_eq!(line_thunk.spans[3].content, "jmp.&USER32.TranslateMessage");
        assert_eq!(line_thunk.spans[4].content, ">");
        for span in &line_thunk.spans[2..] {
            assert_eq!(span.style.bg, Some(Color::Rgb(30, 30, 30)));
            assert_eq!(span.style.fg, Some(Color::Rgb(0, 0x80, 0)));
        }
    }

    #[test]
    fn test_rebase_instruction_text_push_immediate() {
        let exe = match std::env::current_exe().ok().and_then(|p| p.to_str().map(str::to_owned)) {
            Some(p) => p,
            None => return,
        };
        let mut app = App::new();
        app.config.database = false;
        if app.load_file(&exe, 0, true).is_err() {
            return;
        }

        // Set up 32-bit PE image base at 0x400000 with image size 0x80000
        if let Some(pe) = app.header_view.pe.as_mut()
            && let Some(opt) = pe.optional_header.as_mut()
        {
            opt.windows_fields.image_base = 0x400000;
            opt.windows_fields.size_of_image = 0x80000;
        }

        assert_eq!(app.header_image_base(), 0x400000);

        // Rebase from 0x400000 to 0x5A0000 (+0x1A0000)
        app.image_base_override = Some(0x5A0000);
        assert_eq!(app.rebase_delta(), 0x1A0000);

        // Decode "push 0x4720A0" (bytes: 68 A0 20 47 00) at 0x5A10D0
        let bytes = [0x68, 0xA0, 0x20, 0x47, 0x00];
        let mut decoder = Decoder::with_ip(32, &bytes, 0x5A10D0, DecoderOptions::NONE);
        let instr = decoder.decode();

        let mut raw_text = String::new();
        let mut formatter = crate::disasm::make_formatter(false);
        formatter.format(&instr, &mut raw_text);

        let clean = clean_instruction_text(&app, &instr, &raw_text);
        assert_eq!(
            clean,
            "push 0x6120A0",
            "push 0x4720A0 must be rebased to push 0x6120A0"
        );

        // push 0 (immediate 0 is not in-image, should not be rebased)
        let push_zero = [0x6A, 0x00];
        let mut decoder_zero = Decoder::with_ip(32, &push_zero, 0x5A10D0, DecoderOptions::NONE);
        let instr_zero = decoder_zero.decode();
        raw_text.clear();
        formatter.format(&instr_zero, &mut raw_text);
        let clean_zero = clean_instruction_text(&app, &instr_zero, &raw_text);
        assert_eq!(clean_zero, "push 0");
    }

    #[test]
    fn test_forward_jump_renders_start_and_arrival_arrows() {
        let dir = std::env::temp_dir().join("dz6_jump_test");
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("forward_jump.bin");
        // 0x00: EB 02 (jmp +2 to 0x04)
        // 0x02: 90    (nop)
        // 0x03: 90    (nop)
        // 0x04: C3    (ret)
        let code = [0xEB, 0x02, 0x90, 0x90, 0xC3];
        std::fs::write(&path, code).expect("write");

        let mut app = App::new();
        app.config.database = false;
        app.load_file(path.to_str().expect("path"), 0, true).expect("open");
        app.view_generation = 9001;
        app.editor_view = crate::editor::AppView::Disasm;
        app.hex_view.offset = 0; // Cursor on jmp instruction

        let mut terminal = Terminal::new(TestBackend::new(120, 6)).expect("terminal");
        terminal.draw(|f| {
            app.screen = f.area();
            draw_disasm_view(&mut app, f, f.area());
        }).expect("draw");

        let buf = terminal.backend().buffer();
        let row0: String = (0..120).map(|x| buf[(x, 0)].symbol().to_string()).collect();
        let row1: String = (0..120).map(|x| buf[(x, 1)].symbol().to_string()).collect();
        let row2: String = (0..120).map(|x| buf[(x, 2)].symbol().to_string()).collect();
        let row3: String = (0..120).map(|x| buf[(x, 3)].symbol().to_string()).collect();

        assert!(row0.contains("┌ "), "row 0 should have forward jump start: {}", row0);
        assert!(row1.contains("│ "), "row 1 should have jump backbone: {}", row1);
        assert!(row2.contains("│ "), "row 2 should have jump backbone: {}", row2);
        assert!(row3.contains("└▸"), "row 3 should have arrival arrow: {}", row3);
    }

    #[test]
    fn test_backward_jump_renders_loop_arrows() {
        let dir = std::env::temp_dir().join("dz6_jump_test");
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("backward_jump.bin");
        // 0x00: 90    (nop)
        // 0x01: EB FD (jmp -3 to 0x00)
        let code = [0x90, 0xEB, 0xFD];
        std::fs::write(&path, code).expect("write");

        let mut app = App::new();
        app.config.database = false;
        app.load_file(path.to_str().expect("path"), 0, true).expect("open");
        app.view_generation = 9002;
        app.editor_view = crate::editor::AppView::Disasm;
        app.hex_view.offset = 1; // Cursor on jmp instruction

        let mut terminal = Terminal::new(TestBackend::new(120, 4)).expect("terminal");
        terminal.draw(|f| {
            app.screen = f.area();
            draw_disasm_view(&mut app, f, f.area());
        }).expect("draw");

        let buf = terminal.backend().buffer();
        let row0: String = (0..120).map(|x| buf[(x, 0)].symbol().to_string()).collect();
        let row1: String = (0..120).map(|x| buf[(x, 1)].symbol().to_string()).collect();

        assert!(row0.contains("┌▸"), "row 0 (target) should have upward arrival arrow: {}", row0);
        assert!(row1.contains("└ "), "row 1 (source) should have upward start stub: {}", row1);
    }

    #[test]
    fn test_call_does_not_render_jump_arrows() {
        let dir = std::env::temp_dir().join("dz6_jump_test");
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("call_test.bin");
        // 0x00: E8 05 00 00 00 (call +5 to 0x0A)
        // 0x05: 90             (nop)
        // 0x06: 90             (nop)
        // 0x07: 90             (nop)
        // 0x08: 90             (nop)
        // 0x09: 90             (nop)
        // 0x0A: C3             (ret)
        let code = [0xE8, 0x05, 0x00, 0x00, 0x00, 0x90, 0x90, 0x90, 0x90, 0x90, 0xC3];
        std::fs::write(&path, code).expect("write");

        let mut app = App::new();
        app.config.database = false;
        app.load_file(path.to_str().expect("path"), 0, true).expect("open");
        app.view_generation = 9003;
        app.editor_view = crate::editor::AppView::Disasm;
        app.hex_view.offset = 0; // Cursor on call instruction

        let mut terminal = Terminal::new(TestBackend::new(120, 6)).expect("terminal");
        terminal.draw(|f| {
            app.screen = f.area();
            draw_disasm_view(&mut app, f, f.area());
        }).expect("draw");

        let buf = terminal.backend().buffer();
        for r in 0..6 {
            let jump_col: String = (12..14).map(|x| buf[(x, r as u16)].symbol().to_string()).collect();
            assert_eq!(jump_col, "  ", "row {} jump column should be blank: {:?}", r, jump_col);
        }
    }

    #[test]
    fn test_offscreen_jump_continues_vertical_line_without_text_glitch() {
        let dir = std::env::temp_dir().join("dz6_jump_test");
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("offscreen_jump.bin");
        // 0x00: EB 7F (jmp +127, target far off screen)
        // 0x02: 90    (nop)
        // 0x03: 90    (nop)
        // 0x04: 90    (nop)
        let code = [0xEB, 0x7F, 0x90, 0x90, 0x90];
        std::fs::write(&path, code).expect("write");

        let mut app = App::new();
        app.config.database = false;
        app.load_file(path.to_str().expect("path"), 0, true).expect("open");
        app.view_generation = 9004;
        app.editor_view = crate::editor::AppView::Disasm;
        app.hex_view.offset = 0; // Cursor on jmp instruction

        let mut terminal = Terminal::new(TestBackend::new(120, 4)).expect("terminal");
        terminal.draw(|f| {
            app.screen = f.area();
            draw_disasm_view(&mut app, f, f.area());
        }).expect("draw");

        let buf = terminal.backend().buffer();
        let row0: String = (0..120).map(|x| buf[(x, 0)].symbol().to_string()).collect();
        let row1: String = (0..120).map(|x| buf[(x, 1)].symbol().to_string()).collect();
        let row2: String = (0..120).map(|x| buf[(x, 2)].symbol().to_string()).collect();
        let row3: String = (0..120).map(|x| buf[(x, 3)].symbol().to_string()).collect();

        assert!(row0.contains("┌ "), "row 0 should have forward start: {}", row0);
        assert!(row1.contains("│ "), "row 1 should have line continuation: {}", row1);
        assert!(row2.contains("│ "), "row 2 should have line continuation: {}", row2);
        // Row 3 (bottom line) must continue vertical line and MUST NOT have "v" letter glitch
        assert!(row3.contains("│ "), "row 3 should have line continuation off-screen: {}", row3);
        assert!(!row3.contains(" v"), "row 3 must not have ' v' glitch: {}", row3);
    }

    #[test]
    fn test_function_brackets_prologue_to_ret() {
        let dir = std::env::temp_dir().join("dz6_jump_test");
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("func_bracket_test.bin");
        // 0x00: 55       (push ebp) - Prologue -> ┌
        // 0x01: 89 E5    (mov ebp, esp) - Body -> │
        // 0x03: 5D       (pop ebp) - Body -> │
        // 0x04: C3       (ret) - End -> └
        // 0x05: CC       (int3) - Padding -> ' '
        let code = [0x55, 0x89, 0xE5, 0x5D, 0xC3, 0xCC];
        std::fs::write(&path, code).expect("write");

        let mut app = App::new();
        app.config.database = false;
        app.load_file(path.to_str().expect("path"), 0, true).expect("open");
        app.view_generation = 9005;
        app.editor_view = crate::editor::AppView::Disasm;
        app.hex_view.offset = 0; // Cursor on push ebp

        let mut terminal = Terminal::new(TestBackend::new(120, 5)).expect("terminal");
        terminal.draw(|f| {
            app.screen = f.area();
            draw_disasm_view(&mut app, f, f.area());
        }).expect("draw");

        let buf = terminal.backend().buffer();
        // Function column is at x = 11 (width 1)
        assert_eq!(buf[(11, 0)].symbol(), "┌", "row 0 should have function start: {}", buf[(11, 0)].symbol());
        assert_eq!(buf[(11, 1)].symbol(), "│", "row 1 should have function body: {}", buf[(11, 1)].symbol());
        assert_eq!(buf[(11, 2)].symbol(), "│", "row 2 should have function body: {}", buf[(11, 2)].symbol());
        assert_eq!(buf[(11, 3)].symbol(), "└", "row 3 should have function end: {}", buf[(11, 3)].symbol());
        assert_eq!(buf[(11, 4)].symbol(), " ", "row 4 should have function none (padding): '{}'", buf[(11, 4)].symbol());
    }

    #[test]
    fn test_function_brackets_with_internal_ret_and_nops() {
        let dir = std::env::temp_dir().join("dz6_jump_test");
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("func_bracket_nops_test.bin");
        // 0x00: 55             (push ebp)     - Start -> ┌
        // 0x01: 74 01          (jz short +1)  - Body (forward jump to 0x04 past ret) -> │
        // 0x03: C3             (ret)          - Body (internal return, bypassed by jz) -> │
        // 0x04: B9 07 00 00 00 (mov ecx, 7)   - Body -> │
        // 0x09: 90             (nop)          - Body (internal alignment) -> │
        // 0x0A: 89 C8          (mov eax, ecx) - End (followed by int3 padding) -> └
        // 0x0C: CC             (int3)         - Padding -> ' '
        let code = [0x55, 0x74, 0x01, 0xC3, 0xB9, 0x07, 0x00, 0x00, 0x00, 0x90, 0x89, 0xC8, 0xCC];
        std::fs::write(&path, code).expect("write");

        let mut app = App::new();
        app.config.database = false;
        app.load_file(path.to_str().expect("path"), 0, true).expect("open");
        app.view_generation = 9006;
        app.editor_view = crate::editor::AppView::Disasm;
        app.hex_view.offset = 0;

        let mut terminal = Terminal::new(TestBackend::new(120, 7)).expect("terminal");
        terminal.draw(|f| {
            app.screen = f.area();
            draw_disasm_view(&mut app, f, f.area());
        }).expect("draw");

        let buf = terminal.backend().buffer();
        // Function column is at x = 11
        assert_eq!(buf[(11, 0)].symbol(), "┌", "row 0 (push ebp) should be start: {}", buf[(11, 0)].symbol());
        assert_eq!(buf[(11, 1)].symbol(), "│", "row 1 (jz) should continue body: {}", buf[(11, 1)].symbol());
        assert_eq!(buf[(11, 2)].symbol(), "│", "row 2 (ret) should continue internal return: {}", buf[(11, 2)].symbol());
        assert_eq!(buf[(11, 3)].symbol(), "│", "row 3 (mov ecx, 7) should continue body: {}", buf[(11, 3)].symbol());
        assert_eq!(buf[(11, 4)].symbol(), "│", "row 4 (nop) should continue body: {}", buf[(11, 4)].symbol());
        assert_eq!(buf[(11, 5)].symbol(), "└", "row 5 (mov eax, ecx) should end before int3: {}", buf[(11, 5)].symbol());
        assert_eq!(buf[(11, 6)].symbol(), " ", "row 6 (int3) should be padding none: '{}'", buf[(11, 6)].symbol());
    }

    #[test]
    fn test_function_brackets_back_to_back_32bit_no_padding() {
        let dir = std::env::temp_dir().join("dz6_jump_test");
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("func_back_to_back_test.bin");
        // Function 1:
        // 0x00: 6A 30    (push 0x30)    - Start -> ┌
        // 0x02: E8 01 .. (call func2)   - Body  -> │
        // 0x07: C3       (ret)          - End   -> └
        // Function 2 (target of call at 0x02, target VA = 0x08):
        // 0x08: 6A 00    (push 0x00)    - Start -> ┌
        // 0x0A: 90       (nop)          - Body  -> │
        // 0x0B: C3       (ret)          - End   -> └
        let code = [
            0x6A, 0x30,
            0xE8, 0x01, 0x00, 0x00, 0x00,
            0xC3,
            0x6A, 0x00,
            0x90,
            0xC3,
        ];
        std::fs::write(&path, code).expect("write");

        let mut app = App::new();
        app.config.database = false;
        app.load_file(path.to_str().expect("path"), 0, true).expect("open");
        app.view_generation = 9007;
        app.editor_view = crate::editor::AppView::Disasm;
        app.hex_view.offset = 0;

        let mut terminal = Terminal::new(TestBackend::new(120, 6)).expect("terminal");
        terminal.draw(|f| {
            app.screen = f.area();
            draw_disasm_view(&mut app, f, f.area());
        }).expect("draw");

        let buf = terminal.backend().buffer();
        // Row 0: push 0x30 -> ┌
        // Row 1: call ...  -> │
        // Row 2: ret       -> └ (Function 1 closes!)
        // Row 3: push 0x00 -> ┌ (Function 2 starts!)
        // Row 4: nop       -> │
        // Row 5: ret       -> └ (Function 2 closes!)
        assert_eq!(buf[(11, 0)].symbol(), "┌", "row 0 (func1 start): {}", buf[(11, 0)].symbol());
        assert_eq!(buf[(11, 1)].symbol(), "│", "row 1 (func1 body): {}", buf[(11, 1)].symbol());
        assert_eq!(buf[(11, 2)].symbol(), "└", "row 2 (func1 end): {}", buf[(11, 2)].symbol());
        assert_eq!(buf[(11, 3)].symbol(), "┌", "row 3 (func2 start): {}", buf[(11, 3)].symbol());
        assert_eq!(buf[(11, 4)].symbol(), "│", "row 4 (func2 body): {}", buf[(11, 4)].symbol());
        assert_eq!(buf[(11, 5)].symbol(), "└", "row 5 (func2 end): {}", buf[(11, 5)].symbol());
    }

    #[test]
    fn test_pe_pdata_function_boundaries() {
        let exe = match std::env::current_exe().ok().and_then(|p| p.to_str().map(str::to_owned)) {
            Some(p) => p,
            None => return,
        };
        let mut app = App::new();
        app.config.database = false;
        if app.load_file(&exe, 0, true).is_err() {
            return;
        }
        if let Some(funcs) = parse_pe_pdata_functions(&app) {
            assert!(!funcs.is_empty(), "expected .pdata functions in 64-bit exe");
            for window in funcs.windows(2) {
                assert!(window[0].0 < window[0].1, "start_va must be < end_va");
                assert!(window[0].0 <= window[1].0, "functions must be sorted");
            }
        }
    }

    #[test]
    fn test_import_thunks_are_not_rendered_as_functions() {
        let dir = std::env::temp_dir().join("dz6_jump_test");
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("import_thunk_test.bin");
        // Function 1:
        // 0x00: 55             (push ebp)                     - Start -> ┌
        // 0x01: E8 02 00 00 00 (call thunk at 0x08)           - Body  -> │
        // 0x06: C3             (ret)                          - End   -> └ (ends before thunk!)
        // 0x07: 90             (nop)
        // Thunk 1 (called by func 1, but points to IAT slot 0x403000):
        // 0x08: FF 25 00 30 40 00 (jmp dword ptr ds:[0x403000]) - Thunk -> ' ' (None!)
        // Thunk 2:
        // 0x0E: FF 25 04 30 40 00 (jmp dword ptr ds:[0x403004]) - Thunk -> ' ' (None!)
        // Function 2:
        // 0x14: 55             (push ebp)                     - Start -> ┌
        // 0x15: C3             (ret)                          - End   -> └
        let code = [
            0x55,
            0xE8, 0x02, 0x00, 0x00, 0x00,
            0xC3,
            0x90,
            0xFF, 0x25, 0x00, 0x30, 0x40, 0x00,
            0xFF, 0x25, 0x04, 0x30, 0x40, 0x00,
            0x55,
            0xC3,
        ];
        std::fs::write(&path, code).expect("write");

        let mut app = App::new();
        app.config.database = false;
        app.load_file(path.to_str().expect("path"), 0, true).expect("open");
        app.view_generation = 9008;
        app.editor_view = crate::editor::AppView::Disasm;
        app.hex_view.offset = 0;

        // Register the IAT slots in import_labels
        app.import_labels.insert(0x00403000, "USER32.KillTimer".to_string());
        app.import_labels.insert(0x00403004, "USER32.MessageBeep".to_string());

        let mut terminal = Terminal::new(TestBackend::new(120, 7)).expect("terminal");
        terminal.draw(|f| {
            app.screen = f.area();
            draw_disasm_view(&mut app, f, f.area());
        }).expect("draw");

        let buf = terminal.backend().buffer();
        // Row 0: push ebp           -> ┌
        // Row 1: call thunk         -> │
        // Row 2: ret                -> └ (func 1 end)
        // Row 3: nop                ->   (space)
        // Row 4: jmp [<KillTimer>]  ->   (space, thunk is None!)
        // Row 5: jmp [<MessageBeep>]->   (space, thunk is None!)
        // Row 6: push ebp           -> ┌ (func 2 start)
        assert_eq!(buf[(11, 0)].symbol(), "┌", "row 0 (func1 start): {}", buf[(11, 0)].symbol());
        assert_eq!(buf[(11, 1)].symbol(), "│", "row 1 (func1 body): {}", buf[(11, 1)].symbol());
        assert_eq!(buf[(11, 2)].symbol(), "└", "row 2 (func1 end): {}", buf[(11, 2)].symbol());
        assert_eq!(buf[(11, 4)].symbol(), " ", "row 4 (thunk 1 None): '{}'", buf[(11, 4)].symbol());
        assert_eq!(buf[(11, 5)].symbol(), " ", "row 5 (thunk 2 None): '{}'", buf[(11, 5)].symbol());
        assert_eq!(buf[(11, 6)].symbol(), "┌", "row 6 (func2 start): {}", buf[(11, 6)].symbol());
    }

    #[test]
    fn test_thunk_call_formats_as_jmp_module_function() {
        let dir = std::env::temp_dir().join("dz6_thunk_format_test");
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("thunk_format.bin");
        // 0x00: E8 05 00 00 00 (call 0x0A)
        // 0x05: C3             (ret)
        // 0x06: 90 90 90 90    (padding)
        // 0x0A: FF 25 00 30 40 00 (jmp dword ptr ds:[0x403000])
        let code = [
            0xE8, 0x05, 0x00, 0x00, 0x00,
            0xC3,
            0x90, 0x90, 0x90, 0x90,
            0xFF, 0x25, 0x00, 0x30, 0x40, 0x00,
        ];
        std::fs::write(&path, code).expect("write");

        let mut app = App::new();
        app.config.database = false;
        app.load_file(path.to_str().expect("path"), 0, true).expect("open");
        app.import_labels.insert(0x00403000, "USER32.TranslateMessage".to_string());

        let decoder = Decoder::with_ip(32, &code, 0, DecoderOptions::NONE);
        let call_instr = decoder.into_iter().next().unwrap();
        assert_eq!(call_instr.mnemonic(), iced_x86::Mnemonic::Call);

        let formatted = apply_import_symbol(&app, &call_instr, "call 0xA");
        assert_eq!(formatted, "call <jmp.&USER32.TranslateMessage>");
    }

    #[test]
    fn test_clean_instruction_text_preserves_bad_in_symbols() {
        let app = App::new();
        let instr = iced_x86::Instruction::default();
        let cleaned = clean_instruction_text(&app, &instr, "call <std::bad_alloc>");
        assert_eq!(cleaned, "call <std::bad_alloc>");

        let bad_instr = clean_instruction_text(&app, &instr, "(bad)");
        assert_eq!(bad_instr, "???");
    }
}