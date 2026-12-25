use iced_x86::{Decoder, DecoderOptions, Formatter, Mnemonic, OpKind};
use crate::app::App;

#[derive(Debug, Clone)]
pub struct StringRefItem {
    /// File offset of the instruction that references the string.
    pub offset: usize,
    /// Virtual address of that instruction - the list's first column.
    pub va: u64,
    /// File offset of the string itself, i.e. what the instruction points at.
    ///
    /// Kept so Ctrl+Enter can open the bytes that are actually worth editing.
    /// Without it the only address on hand was the instruction's, which is the one
    /// place in the file a translator has no use for.
    pub string_offset: usize,
    /// Virtual address of the string.
    pub string_va: u64,
    pub va_str_64: String,
    pub va_str_32: String,
    pub instr_text: String,
    pub string_text: String,
    pub encoding_kind: &'static str,
    pub full_text_str: String,
}

fn try_decode_ascii(text_slice: &[u8]) -> Option<(String, &'static str)> {
    if text_slice.len() >= 3
        && text_slice.iter().all(|&b| b.is_ascii_graphic() || b == b' ' || b == b'\t')
        && let Ok(s) = std::str::from_utf8(text_slice)
    {
        let s_trimmed = s.trim();
        if s_trimmed.len() >= 3 {
            return Some((format!("\"{}\"", s_trimmed), "ASCII"));
        }
    }
    None
}

fn try_decode_utf8(text_slice: &[u8]) -> Option<(String, &'static str)> {
    if text_slice.len() < 4 {
        return None;
    }
    let valid_str = match std::str::from_utf8(text_slice) {
        Ok(s) => s,
        Err(e) => {
            let up_to = e.valid_up_to();
            if up_to < 4 {
                return None;
            }
            std::str::from_utf8(&text_slice[..up_to]).ok()?
        }
    };
    let mut valid_len = valid_str.len();
    for (idx, c) in valid_str.char_indices() {
        if c.is_control() || c == '\u{FFFD}' {
            valid_len = idx;
            break;
        }
    }
    if valid_len >= 4 {
        let s_trimmed = valid_str[..valid_len].trim();
        if s_trimmed.chars().count() >= 2 && s_trimmed.chars().any(|c| c as u32 > 0x7F) {
            return Some((format!("\"{}\"", s_trimmed), "UTF-8"));
        }
    }
    None
}

fn try_decode_utf16le(bytes: &[u8]) -> Option<(String, &'static str)> {
    if bytes.len() >= 4 {
        let mut u16_chars = Vec::new();
        let mut had_nul = false;
        for chunk in bytes.chunks_exact(2) {
            let val = u16::from_le_bytes([chunk[0], chunk[1]]);
            if val == 0 {
                had_nul = true;
                break;
            }
            if let Some(ch) = char::from_u32(val as u32) {
                if !ch.is_control()
                    && (ch.is_ascii_graphic()
                        || ch == ' '
                        || ch == '\t'
                        || ('\u{00A0}'..='\u{024F}').contains(&ch)
                        || ('\u{0370}'..='\u{04FF}').contains(&ch)
                        || ('\u{2000}'..='\u{20BF}').contains(&ch)
                        || ('\u{3000}'..='\u{303F}').contains(&ch)
                        || ('\u{3040}'..='\u{30FF}').contains(&ch)
                        || ('\u{4E00}'..='\u{9FFF}').contains(&ch)
                        || ('\u{3400}'..='\u{4DBF}').contains(&ch)
                        || ('\u{AC00}'..='\u{D7A3}').contains(&ch)
                        || ('\u{1100}'..='\u{11FF}').contains(&ch)
                        || ('\u{3130}'..='\u{318F}').contains(&ch)
                        || ('\u{FF01}'..='\u{FF60}').contains(&ch))
                {
                    u16_chars.push(ch);
                } else {
                    break;
                }
            } else {
                break;
            }
        }

        let has_cjk = u16_chars.iter().any(|&c| c as u32 > 0x7F);
        // If it's a short 2-character CJK string, it must be terminated by a NUL (0x0000)
        // to avoid hijacking CP949/CP936 byte sequences whose trail/lead bytes fall into CJK range.
        let min_len = if has_cjk {
            if had_nul { 2 } else { 4 }
        } else {
            3
        };

        if u16_chars.len() >= min_len {
            let s: String = u16_chars.into_iter().collect();
            let s_trimmed = s.trim();
            if s_trimmed.chars().count() >= min_len {
                return Some((format!("L\"{}\"", s_trimmed), "UTF-16LE"));
            }
        }
    }
    None
}

fn try_decode_cp949(text_slice: &[u8]) -> Option<(String, &'static str)> {
    if text_slice.len() >= 4 {
        let (cow, has_eval) = encoding_rs::EUC_KR.decode_without_bom_handling(text_slice);
        if !has_eval {
            let s = cow.trim();
            if s.chars().count() >= 2 && s.chars().any(|c| ('\u{AC00}'..='\u{D7A3}').contains(&c)) {
                return Some((format!("\"{}\"", s), "CP949"));
            }
        }
    }
    None
}

fn try_decode_cp936(text_slice: &[u8]) -> Option<(String, &'static str)> {
    if text_slice.len() >= 4 {
        let (cow, has_eval) = encoding_rs::GBK.decode_without_bom_handling(text_slice);
        if !has_eval {
            let s = cow.trim();
            if s.chars().count() >= 2 && s.chars().any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c)) {
                return Some((format!("\"{}\"", s), "CP936"));
            }
        }
    }
    None
}

pub fn try_read_string_at_offset_enc(
    buffer: &[u8],
    offset: usize,
    encoding: crate::disasm::DisasmCommentEncoding,
) -> Option<(String, &'static str)> {
    if offset >= buffer.len() {
        return None;
    }

    let bytes = &buffer[offset..offset.saturating_add(256).min(buffer.len())];
    // UTF-16LE terminators are two zero bytes (0x00 0x00). Rejecting on `bytes[0] == 0`
    // alone dropped Korean '가' (U+AC00 = 00 AC), CJK '一' (U+4E00 = 00 4E), etc.
    if bytes.is_empty() || (bytes[0] == 0 && bytes.get(1).copied().unwrap_or(0) == 0) {
        return None;
    }

    // Fast-scan candidate non-zero printable / DBCS byte run directly on slice without allocating
    let mut text_len = 0usize;
    let mut is_pure_ascii = true;
    for &b in bytes {
        if b == 0 {
            break;
        }
        if b.is_ascii_graphic() || b == b' ' || b == b'\t' {
            text_len += 1;
        } else if b >= 0x80 {
            text_len += 1;
            is_pure_ascii = false;
        } else {
            break;
        }
    }

    let text_slice = &bytes[..text_len];

    match encoding {
        crate::disasm::DisasmCommentEncoding::Utf16Le => {
            try_decode_utf16le(bytes)
        }
        crate::disasm::DisasmCommentEncoding::Utf8 => {
            try_decode_ascii(text_slice).or_else(|| try_decode_utf8(text_slice))
        }
        crate::disasm::DisasmCommentEncoding::Cp949 => {
            try_decode_cp949(text_slice).or_else(|| try_decode_ascii(text_slice))
        }
        crate::disasm::DisasmCommentEncoding::Cp936 => {
            try_decode_cp936(text_slice).or_else(|| try_decode_ascii(text_slice))
        }
        crate::disasm::DisasmCommentEncoding::Ascii => {
            try_decode_ascii(text_slice)
        }
        crate::disasm::DisasmCommentEncoding::Auto => {
            // 1. Try ASCII
            if is_pure_ascii
                && let Some(res) = try_decode_ascii(text_slice)
            {
                return Some(res);
            }

            // 2. Try UTF-8
            if let Some(res) = try_decode_utf8(text_slice) {
                return Some(res);
            }

            // 3. Try UTF-16 LE (checked before DBCS to prevent GBK hijacking valid UTF-16LE strings)
            if let Some(res) = try_decode_utf16le(bytes) {
                return Some(res);
            }

            // 4. Try Korean CP949 (EUC-KR)
            if let Some(res) = try_decode_cp949(text_slice) {
                return Some(res);
            }

            // 5. Try Chinese CP936 (GBK)
            if let Some(res) = try_decode_cp936(text_slice) {
                return Some(res);
            }

            // Fallback to ASCII if not pure but has valid graphic ascii run
            try_decode_ascii(text_slice)
        }
    }
}

pub fn try_read_string_at_offset(buffer: &[u8], offset: usize) -> Option<(String, &'static str)> {
    try_read_string_at_offset_enc(buffer, offset, crate::disasm::DisasmCommentEncoding::Auto)
}

/// Upper bound on collected string references.
///
/// Each item holds four owned `String`s, so the scan's memory grew with the
/// number of references in the file - roughly 10,000 in a 5 MB binary, and
/// unbounded in principle. The filter dialog also walks the whole list per
/// keystroke, so a list far longer than this is neither cheap nor usable.
pub const MAX_STRING_REF_ITEMS: usize = 20_000;

/// True when a scan stopped early at [`MAX_STRING_REF_ITEMS`].
pub fn is_truncated(items: &[StringRefItem]) -> bool {
    items.len() >= MAX_STRING_REF_ITEMS
}

pub fn scan_string_references(app: &App) -> Vec<StringRefItem> {
    // Zero-copy when nothing has been edited yet; `get_effective_buffer()` used
    // to copy the entire file onto the heap on every scan.
    app.with_effective_buffer(|buffer| scan_string_references_in(app, buffer))
}

fn scan_string_references_in(app: &App, buffer: &[u8]) -> Vec<StringRefItem> {
    let mut items = Vec::new();
    let filesize = buffer.len();
    if filesize == 0 {
        return items;
    }

    let bitness = app.bitness();

    // Shared with the cross-reference search, which used to compute this
    // differently and got every PE address wrong as a result. This also drops a
    // full `goblin::Object::parse` of the buffer per scan - the image was already
    // parsed when the file was opened.
    let code_sections = crate::disasm::sections::code_sections(app, filesize);

    let mut formatter = crate::disasm::make_formatter(false);

    let mut raw_text = String::new();

    for section in code_sections {
        let (sec_start, sec_end, sec_va) = (section.start, section.end, section.va);
        let sec_bytes = &buffer[sec_start..sec_end];
        let decoder = Decoder::with_ip(bitness, sec_bytes, sec_va, DecoderOptions::NONE);

        let mut current_offset = sec_start;

        for instr in decoder {
            let len = instr.len();
            let va = instr.ip();
            let mut target_va = None;
            let mnem = instr.mnemonic();

            if bitness == 64 {
                if instr.is_ip_rel_memory_operand() {
                    let mem_addr = instr.ip_rel_memory_address();
                    if mem_addr >= 0x1000 {
                        target_va = Some(mem_addr);
                    }
                } else {
                    for op in 0..instr.op_count() {
                        match instr.op_kind(op) {
                            OpKind::Immediate64
                            | OpKind::Immediate32
                            | OpKind::Immediate32to64 => {
                                let imm = instr.immediate(op);
                                let rebased = app.rebase_va(imm);
                                if rebased >= 0x1000 {
                                    target_va = Some(rebased);
                                    break;
                                }
                            }
                            OpKind::Memory
                                if instr.memory_base() == iced_x86::Register::None
                                    && instr.memory_index() == iced_x86::Register::None =>
                            {
                                let disp = instr.memory_displacement64();
                                if disp != 0 {
                                    let rebased = app.rebase_va(disp);
                                    if rebased >= 0x1000 && app.va_to_offset(rebased).is_some() {
                                        target_va = Some(rebased);
                                        break;
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            } else {
                // In 32-bit, allow PUSH, MOV, LEA
                let is_valid_32 = matches!(mnem, Mnemonic::Push | Mnemonic::Mov | Mnemonic::Lea);
                if !is_valid_32 {
                    current_offset += len;
                    if current_offset >= sec_end {
                        break;
                    }
                    continue;
                }

                if instr.is_ip_rel_memory_operand() {
                    let mem_addr = instr.ip_rel_memory_address();
                    if mem_addr >= 0x1000 {
                        target_va = Some(mem_addr);
                    }
                } else {
                    for op in 0..instr.op_count() {
                        match instr.op_kind(op) {
                            OpKind::Immediate32
                            | OpKind::Immediate64
                            | OpKind::Immediate32to64 => {
                                let imm = instr.immediate(op);
                                let rebased = app.rebase_va(imm);
                                if rebased >= 0x1000 {
                                    target_va = Some(rebased);
                                    break;
                                }
                            }
                            OpKind::Memory
                                if instr.memory_base() == iced_x86::Register::None
                                    && instr.memory_index() == iced_x86::Register::None =>
                            {
                                let disp = instr.memory_displacement64();
                                if disp != 0 {
                                    let rebased = app.rebase_va(disp);
                                    if rebased >= 0x1000 && app.va_to_offset(rebased).is_some() {
                                        target_va = Some(rebased);
                                        break;
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }

            if let Some(t_va) = target_va
                && let Some(str_offset) = app.va_to_offset(t_va)
                && str_offset < filesize
                && let Some((str_val, enc_kind)) = try_read_string_at_offset(buffer, str_offset)
            {
                raw_text.clear();
                formatter.format(&instr, &mut raw_text);
                let clean_instr = crate::disasm::draw::clean_instruction_text(app, &instr, &raw_text);

                let va_str_64 = if va >= 0x1_0000_0000 {
                    format!("{:X}", va)
                } else {
                    format!("{:08X}", va)
                };
                let va_str_32 = format!("{:08X}", va);
                let full_text_str = format!("{} {}", enc_kind, str_val);

                items.push(StringRefItem {
                    offset: current_offset,
                    va,
                    string_offset: str_offset,
                    string_va: t_va,
                    va_str_64,
                    va_str_32,
                    instr_text: clean_instr,
                    string_text: str_val,
                    encoding_kind: enc_kind,
                    full_text_str,
                });
                if items.len() >= MAX_STRING_REF_ITEMS {
                    return items;
                }
            }

            current_offset += len;
            if current_offset >= sec_end {
                break;
            }
        }
    }

    items
}

#[cfg(test)]
mod string_location_tests {
    use super::*;

    /// Every item has to point at the string it reports, not just at the
    /// instruction: Ctrl+Enter navigates by `string_offset`, so a wrong value there
    /// would send the cursor somewhere arbitrary with nothing to show it had.
    #[test]
    fn the_string_location_matches_the_text_that_was_reported() {
        let mut app = crate::app::App::new();
        app.config.database = false;
        let Ok(exe) = std::env::current_exe() else { return };
        let Some(path) = exe.to_str() else { return };
        if app.load_file(path, 0, false).is_err() {
            return;
        }
        if app.header_view.pe.is_none() {
            return;
        }

        let items = scan_string_references(&app);
        if items.is_empty() {
            return;
        }

        let checked = app.with_effective_buffer(|buffer| {
            let mut checked = 0usize;
            for item in items.iter().take(50) {
                assert!(
                    item.string_offset < buffer.len(),
                    "string offset 0x{:X} is past the end of the file",
                    item.string_offset
                );
                let read = try_read_string_at_offset(buffer, item.string_offset);
                let Some((text, encoding)) = read else {
                    panic!(
                        "nothing readable at the reported string offset 0x{:X} (instruction 0x{:X})",
                        item.string_offset, item.va
                    );
                };
                assert_eq!(text, item.string_text, "at offset 0x{:X}", item.string_offset);
                assert_eq!(encoding, item.encoding_kind);
                checked += 1;
            }
            checked
        });

        // And the two addresses agree with the section layout.
        for item in items.iter().take(50) {
            assert_eq!(
                app.va_to_offset(item.string_va),
                Some(item.string_offset),
                "0x{:X} does not map to offset 0x{:X}",
                item.string_va,
                item.string_offset
            );
            assert_ne!(
                item.string_offset, item.offset,
                "the string and the instruction that points at it cannot be the same byte"
            );
        }

        assert!(checked > 0);
    }

    #[test]
    fn utf16_cjk_chinese_string_is_decoded_properly() {
        // "分辨率 " in UTF-16LE: 06 52 A8 8F 87 73 20 00 00 00
        let bytes = vec![0x06, 0x52, 0xA8, 0x8F, 0x87, 0x73, 0x20, 0x00, 0x00, 0x00];
        let read = try_read_string_at_offset(&bytes, 0);
        assert!(read.is_some());
        let (s, enc) = read.unwrap();
        assert_eq!(enc, "UTF-16LE");
        assert_eq!(s, "L\"分辨率\"");
    }

    #[test]
    fn utf16_user_string_is_decoded_as_utf16_in_auto_and_utf16_mode() {
        // FA 59 9A 5B 30 52 D1 C9 00 00 = "妸定到집" in UTF-16LE
        let bytes = vec![0xFA, 0x59, 0x9A, 0x5B, 0x30, 0x52, 0xD1, 0xC9, 0x00, 0x00];

        // 1. Auto mode: must not be hijacked by CP936 (which decoded it as "鶼歔0R焉")
        let read_auto = try_read_string_at_offset_enc(&bytes, 0, crate::disasm::DisasmCommentEncoding::Auto);
        assert!(read_auto.is_some());
        let (s_auto, enc_auto) = read_auto.unwrap();
        assert_eq!(enc_auto, "UTF-16LE");
        assert_eq!(s_auto, "L\"姺定到집\"");

        // 2. Forced UTF-16LE mode
        let read_u16 = try_read_string_at_offset_enc(&bytes, 0, crate::disasm::DisasmCommentEncoding::Utf16Le);
        assert!(read_u16.is_some());
        let (s_u16, enc_u16) = read_u16.unwrap();
        assert_eq!(enc_u16, "UTF-16LE");
        assert_eq!(s_u16, "L\"姺定到집\"");

        // 3. Forced CP936 mode
        let read_cp936 = try_read_string_at_offset_enc(&bytes, 0, crate::disasm::DisasmCommentEncoding::Cp936);
        assert!(read_cp936.is_some());
        let (s_936, enc_936) = read_cp936.unwrap();
        assert_eq!(enc_936, "CP936");
        assert_eq!(s_936, "\"鶼歔0R焉\"");
    }

    #[test]
    fn cp949_string_is_not_hijacked_by_utf16le_in_auto_mode() {
        // "안녕하세요\0" in CP949: BE C8 B3 E7 C7 CF BC BC BF E4 00
        let bytes = vec![0xBE, 0xC8, 0xB3, 0xE7, 0xC7, 0xCF, 0xBC, 0xBC, 0xBF, 0xE4, 0x00];
        let read = try_read_string_at_offset_enc(&bytes, 0, crate::disasm::DisasmCommentEncoding::Auto);
        assert!(read.is_some());
        let (s, enc) = read.unwrap();
        assert_eq!(enc, "CP949");
        assert_eq!(s, "\"안녕하세요\"");
    }

    #[test]
    fn inspect_string_references_finds_all_references() {
        let path = match std::env::var("DEZES_TEST_PECMD_PATH") {
            Ok(p) if std::path::Path::new(&p).exists() => p,
            _ => return,
        };
        let mut app = crate::app::App::new();
        app.config.database = false;
        if app.load_file(&path, 0, false).is_err() {
            return;
        }
        let items = scan_string_references(&app);
        assert!(items.len() > 1000, "Expected thousands of string references, got {}", items.len());
        let found = items.iter().any(|it| it.string_offset == 0x1206A8 && it.string_text.contains("分辨率"));
        assert!(found, "Expected to find reference to string at 0x1206A8");
    }

    #[test]
    fn utf16le_starting_with_low_zero_byte_is_recognized() {
        // "가나다\0" in UTF-16LE: 00 AC 98 B0 E4 B2 00 00
        let bytes = vec![0x00, 0xAC, 0x98, 0xB0, 0xE4, 0xB2, 0x00, 0x00];
        let read = try_read_string_at_offset_enc(
            &bytes,
            0,
            crate::disasm::DisasmCommentEncoding::Utf16Le,
        );
        assert!(read.is_some(), "UTF-16LE string starting with U+AC00 ('가') must be detected");
        let (s, enc) = read.unwrap();
        assert_eq!(enc, "UTF-16LE");
        assert!(s.contains("가나다"), "got {s}");
    }
}