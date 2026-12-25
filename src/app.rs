use std::{
    collections::HashSet,
    fs::{File, OpenOptions},
    io::{self, Seek, SeekFrom, Write},
    path::Path,
};

use arboard::Clipboard;
use goblin::Object;
use mmap_io::{MemoryMappedFile, MmapMode};
use tui_input::Input;
use ratatui::{Frame, layout::Rect, widgets::ListState};

use crate::{
    config::*,
    editor::*,
    global::calculator::Calculator,
    header::header_view::{Elf, HeaderView, Pe},
    hex::{hex_view::HexView, strings::FoundString},
    input_history::InputHistory,
    reader::Reader,
};

#[derive(Default)]
pub struct FileInfo {
    pub file: Option<File>,
    pub path: String,
    pub is_read_only: bool,
    pub cli_read_only: bool,
    pub is_running_locked: bool,
    pub name: String,
    pub r#type: &'static str,
    pub size: usize,
    pub mmap: Option<MemoryMappedFile>,
    /// Bytes staged after the physical end of the mapped file (e.g. a newly
    /// added PE section's payload) that have not been written to disk yet.
    /// Empty for the overwhelming majority of sessions - only the "Add
    /// Section" header tool populates it. `:w` appends it to the file and
    /// clears it; loading a file always clears it.
    pub staged_extension: Vec<u8>,
    /// `mmap` bytes + `staged_extension` concatenated. Rebuilt only when
    /// `staged_extension` grows (see `stage_extension`), so sessions that
    /// never use that feature keep reading straight from the mmap
    /// (zero-copy, unchanged from before). `None` means "no extension
    /// staged".
    combined_cache: Option<Vec<u8>>,
    /// True when the file was shrunk below its physical length and then extended
    /// again, so saving must rewrite the full `combined_cache` rather than
    /// appending to the old physical EOF and truncating.
    pub needs_full_rewrite: bool,
}

impl FileInfo {
    /// Get memory mapped file buffer.
    ///
    /// This slice appears to have all file, but beware it is just a mapping from it and every
    /// time you access a page that is not mapped it will load from disk to memory by the OS,
    /// which also takes care of unloading it if memory constrained.
    pub fn get_buffer(&self) -> &[u8] {
        if let Some(combined) = self.combined_cache.as_deref() {
            return combined;
        }
        if let Some(mmap) = self.mmap.as_ref() {
            let len = (self.size as u64).min(mmap.len());
            // `as_slice_bytes` fails when the requested length is past the end of
            // the mapping (e.g. the file shrank on disk after it was mapped).
            // Returning an empty slice instead of unwrapping keeps every caller
            // that does `buffer[offset]` from aborting the process.
            return mmap.as_slice_bytes(0, len).unwrap_or(&[]);
        }

        &[]
    }

    #[inline]
    pub fn get_buffer_ref(&self) -> &[u8] {
        self.get_buffer()
    }

    /// Number of bytes actually reachable through the mapping.
    ///
    /// Always use this - never `file_info.size` - when the result is going to
    /// index into the buffer. `size` comes from the directory entry and can
    /// legitimately disagree with the mapping.
    pub fn buffer_len(&self) -> usize {
        if let Some(combined) = &self.combined_cache {
            return self.size.min(combined.len());
        }
        match self.mmap.as_ref() {
            Some(mmap) => self.size.min(mmap.len() as usize),
            None => 0,
        }
    }

    /// Appends `bytes` after the current end of the file (physical file plus
    /// any bytes already staged) and grows `size` to match, so the new
    /// region reads back correctly in every view (Hex/Text/Disasm/Header)
    /// without touching the file on disk.
    ///
    /// This is what lets the PE "Add Section" tool hand the new section real,
    /// readable/editable bytes immediately: `changed_bytes` can only overlay
    /// offsets that already exist in the buffer, so growing the file itself
    /// (not just recording an edit) requires materializing the extra bytes
    /// here instead.
    pub fn reopen_mmap(&mut self) -> io::Result<()> {
        if self.path.is_empty() || self.size == 0 {
            self.mmap = None;
            return Ok(());
        }
        match MemoryMappedFile::builder(&self.path).mode(MmapMode::ReadOnly).open() {
            Ok(mmap) => {
                self.mmap = Some(mmap);
                Ok(())
            }
            Err(e) => Err(io::Error::other(format!("could not reopen mmap: {}", e))),
        }
    }

    pub fn stage_extension(&mut self, bytes: &[u8]) -> Result<(), String> {
        if bytes.is_empty() {
            return Ok(());
        }

        let mut combined = match self.combined_cache.take() {
            Some(c) => c,
            None => match self.mmap.as_ref() {
                Some(mmap) => {
                    let len = (self.size as u64).min(mmap.len());
                    let mmap_slice = mmap.as_slice_bytes(0, len).unwrap_or(&[]);
                    let mut v = Vec::new();
                    if v.try_reserve(mmap_slice.len() + bytes.len()).is_err() {
                        return Err("Memory allocation failed (out of memory)".to_string());
                    }
                    v.extend_from_slice(mmap_slice);
                    v
                }
                None => Vec::new(),
            },
        };

        if combined.len() < self.physical_len() {
            self.needs_full_rewrite = true;
        }

        if combined.try_reserve(bytes.len()).is_err() {
            self.combined_cache = Some(combined);
            return Err("Memory allocation failed while extending buffer".to_string());
        }
        combined.extend_from_slice(bytes);
        self.size = combined.len();
        self.staged_extension.extend_from_slice(bytes);
        self.combined_cache = Some(combined);
        Ok(())
    }

    /// Bytes covered by the mmap alone, ignoring any staged extension - i.e.
    /// the file's real length on disk right now.
    #[allow(dead_code)]
    pub fn physical_len(&self) -> usize {
        self.mmap.as_ref().map(|m| m.len() as usize).unwrap_or(0)
    }

    /// Shrinks the virtual file buffer to `new_size` bytes.
    ///
    /// Used by PE section deletion to truncate the file buffer when removing
    /// trailing sections.
    pub fn shrink_to(&mut self, new_size: usize) {
        if new_size >= self.size {
            return;
        }
        self.size = new_size;
        if let Some(mut combined) = self.combined_cache.take() {
            combined.truncate(new_size);
            self.combined_cache = Some(combined);
        }
        let phys = self.physical_len();
        if new_size <= phys {
            self.staged_extension.clear();
        } else {
            self.staged_extension.truncate(new_size - phys);
        }
    }

    fn clear_staged_extension(&mut self) {
        self.staged_extension.clear();
        self.combined_cache = None;
        self.needs_full_rewrite = false;
    }

    /// Records that the staged bytes are now on disk, without dropping them from
    /// the readable buffer.
    ///
    /// Used by `write_to_file` right after the append succeeds. Two things must
    /// not happen here:
    ///
    /// * Leaving `staged_extension` populated - a later failure in the same `:w`
    ///   returns early, and because only `load_file` used to clear the field, the
    ///   *next* `:w` appended the whole payload a second time.
    /// * Calling `clear_staged_extension`, which also drops `combined_cache`.
    ///   `size` already counts the appended bytes while the mmap does not, so
    ///   reads would clamp to the stale mapping and the new section's bytes would
    ///   vanish from every view until the reload completed.
    fn mark_extension_written(&mut self) {
        self.staged_extension.clear();
    }

    /// Opens a file into a standalone `FileInfo` (used by Diff Mode panes).
    pub fn open_from_path(filepath: &str, read_only: bool) -> io::Result<Self> {
        let path = Path::new(filepath);
        let meta = path.metadata()?;

        let (is_ro, is_running) = if read_only {
            (true, false)
        } else {
            match OpenOptions::new().write(true).open(path) {
                Ok(_) => (false, false),
                Err(err) => {
                    let is_sharing_violation = {
                        #[cfg(windows)]
                        {
                            matches!(err.raw_os_error(), Some(32) | Some(33))
                        }
                        #[cfg(not(windows))]
                        {
                            matches!(err.raw_os_error(), Some(26))
                        }
                    };
                    if is_sharing_violation {
                        (false, true)
                    } else {
                        (true, false)
                    }
                }
            }
        };

        let mmap = if meta.len() == 0 {
            None
        } else {
            match MemoryMappedFile::builder(path)
                .mode(MmapMode::ReadOnly)
                .open()
            {
                Ok(m) => Some(m),
                Err(_) => return Err(io::Error::other(format!("could not open file: {}", filepath))),
            }
        };

        let name = path
            .file_name()
            .and_then(|f| f.to_str())
            .map(String::from)
            .unwrap_or_else(|| filepath.to_string());

        Ok(Self {
            file: None,
            path: filepath.to_string(),
            is_read_only: is_ro,
            cli_read_only: read_only,
            is_running_locked: is_running,
            name,
            r#type: "RAW",
            size: meta.len() as usize,
            mmap,
            staged_extension: Vec::new(),
            combined_cache: None,
            needs_full_rewrite: false,
        })
    }
}

impl App {
    pub fn bump_file_generation(&mut self) {
        self.file_generation = NEXT_FILE_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn is_executable(&self) -> bool {
        self.header_view.pe.is_some() || self.file_info.r#type.contains("PE") || self.file_info.r#type.contains("ELF")
    }

    pub const ADDR_COL_WIDTH_32: usize = 10;
    pub const ADDR_HEX_DIGITS_64_MIN: usize = 9;
    pub const ADDR_COL_PADDING: usize = 2;

    pub fn get_addr_col_width(&self) -> usize {
        if self.editor_view == crate::editor::AppView::Diff {
            if let Some(diff) = &self.diff_view {
                let max_size = self.file_info.size.max(diff.other.file_info.size) as u64;
                if max_size > u32::MAX as u64 {
                    let hex_len = (64 - max_size.leading_zeros())
                        .div_ceil(4)
                        .max(Self::ADDR_HEX_DIGITS_64_MIN as u32) as usize;
                    return hex_len + Self::ADDR_COL_PADDING;
                }
            }
            return Self::ADDR_COL_WIDTH_32;
        }
        if self.is_64() {
            let max_addr = if self.hex_view.show_va || self.editor_view == crate::editor::AppView::Disasm {
                let last_offset = self.file_info.size.saturating_sub(1);
                self.get_va(last_offset)
            } else {
                self.file_info.size as u64
            };
            let hex_len = if max_addr == 0 {
                1
            } else {
                (64 - max_addr.leading_zeros()).div_ceil(4) as usize
            }.max(Self::ADDR_HEX_DIGITS_64_MIN);
            hex_len + Self::ADDR_COL_PADDING
        } else {
            Self::ADDR_COL_WIDTH_32
        }
    }

    pub fn get_va(&self, offset: usize) -> u64 {
        // One source for the base, so an override reaches every address the UI
        // shows. This used to re-derive it from the optional header right here,
        // which is why overriding it had to be threaded through by hand.
        let image_base = self.get_image_base();

        if let Some(pe) = &self.header_view.pe {
            let default_header_size = pe.optional_header.as_ref()
                .map(|opt| opt.windows_fields.size_of_headers as usize)
                .unwrap_or(0x400);
            let first_section_offset = pe.sections.iter()
                .map(|s| s.pointer_to_raw_data as usize)
                .filter(|&off| off > 0)
                .min()
                .unwrap_or(default_header_size);
            if offset < first_section_offset {
                return image_base.wrapping_add(offset as u64);
            }

            for section in &pe.sections {
                let section_offset = section.pointer_to_raw_data as usize;
                let raw_size = section.size_of_raw_data as usize;
                if raw_size > 0
                    && offset >= section_offset
                    && offset < section_offset.saturating_add(raw_size)
                {
                    let rva = (section.virtual_address as usize).saturating_add(offset - section_offset);
                    return image_base.wrapping_add(rva as u64);
                }
            }
            return image_base.wrapping_add(offset as u64);
        }

        if let Some(elf) = &self.header_view.elf {
            let delta = self.rebase_delta();
            for ph in &elf.phdrs {
                if ph.p_type != goblin::elf::program_header::PT_LOAD {
                    continue;
                }
                let file_offset = ph.p_offset as usize;
                let file_size = ph.p_filesz as usize;
                if offset >= file_offset && offset < file_offset.saturating_add(file_size) {
                    let va = ph.p_vaddr.wrapping_add((offset - file_offset) as u64);
                    return va.wrapping_add_signed(delta);
                }
            }
            return image_base.wrapping_add(offset as u64);
        }

        // No header at all: with an override this is what makes a raw dump or a
        // shellcode blob show the addresses it will actually run at. Without one
        // the base is 0 and this stays the plain file offset.
        image_base.wrapping_add(offset as u64)
    }

    /// Converts a Relative Virtual Address (RVA) to a raw file offset.
    pub fn rva_to_offset(&self, rva: u64) -> Option<usize> {
        let limit = self.file_info.buffer_len() as u64;

        if let Some(pe) = &self.header_view.pe {
            for section in &pe.sections {
                let sec_rva = section.virtual_address as u64;
                let sec_vsize = (section.virtual_size as u64).max(section.size_of_raw_data as u64);
                if rva >= sec_rva && rva < sec_rva.saturating_add(sec_vsize) {
                    let offset_in_sec = rva - sec_rva;
                    if offset_in_sec >= section.size_of_raw_data as u64 {
                        return None;
                    }
                    let offset = (section.pointer_to_raw_data as u64).checked_add(offset_in_sec)?;
                    if offset < limit {
                        return Some(offset as usize);
                    }
                    return None;
                }
            }

            let default_header_size = pe
                .optional_header
                .as_ref()
                .map(|opt| opt.windows_fields.size_of_headers as u64)
                .unwrap_or(0x400);
            if rva < default_header_size && rva < limit {
                return Some(rva as usize);
            }
            return None;
        }

        if let Some(elf) = &self.header_view.elf {
            let base_vaddr = elf
                .phdrs
                .iter()
                .filter(|ph| ph.p_type == goblin::elf::program_header::PT_LOAD)
                .map(|ph| ph.p_vaddr)
                .min()
                .unwrap_or(0);
            let target_va = base_vaddr.wrapping_add(rva);
            for ph in &elf.phdrs {
                if ph.p_type != goblin::elf::program_header::PT_LOAD {
                    continue;
                }
                let p_vaddr = ph.p_vaddr;
                let p_filesz = ph.p_filesz;
                if target_va >= p_vaddr && target_va < p_vaddr.saturating_add(ph.p_memsz.max(p_filesz)) {
                    if target_va >= p_vaddr.saturating_add(p_filesz) {
                        return None;
                    }
                    let offset = ph.p_offset.checked_add(target_va - p_vaddr)?;
                    if offset < limit {
                        return Some(offset as usize);
                    }
                    return None;
                }
            }
            return None;
        }

        None
    }

    pub fn va_to_offset(&self, va: u64) -> Option<usize> {
        // Validated against what is actually readable, not `file_info.size`.
        //
        // `size` comes from the directory entry and can exceed the mapping, so
        // the old checks handed back offsets that every subsequent read clamps
        // away - a Follow or an Xref jump landed on an empty viewport instead of
        // reporting that the target isn't in the file.
        let limit = self.file_info.buffer_len() as u64;

        // Same single source as `get_va`, so the two stay each other's inverse
        // when the base is overridden.
        let image_base = self.get_image_base();

        if self.header_view.pe.is_some() {
            let old_base = self.header_image_base();
            let rva = if self.is_in_image(va, image_base) {
                va - image_base
            } else if self.image_base_override.is_some() && self.is_in_image(va, old_base) {
                va - old_base
            } else {
                return None;
            };

            return self.rva_to_offset(rva);
        }

        if let Some(elf) = &self.header_view.elf {
            let old_base = self.header_image_base();
            let target_va = if self.is_in_image(va, image_base) {
                va.wrapping_add_signed(self.rebase_delta().wrapping_neg())
            } else if self.image_base_override.is_some() && self.is_in_image(va, old_base) {
                va
            } else {
                return None;
            };
            for ph in &elf.phdrs {
                if ph.p_type != goblin::elf::program_header::PT_LOAD {
                    continue;
                }
                let p_vaddr = ph.p_vaddr;
                let p_filesz = ph.p_filesz;
                if target_va >= p_vaddr && target_va < p_vaddr.saturating_add(ph.p_memsz.max(p_filesz)) {
                    if target_va >= p_vaddr.saturating_add(p_filesz) {
                        return None;
                    }
                    let offset = ph.p_offset.checked_add(target_va - p_vaddr)?;
                    if offset < limit {
                        return Some(offset as usize);
                    }
                    return None;
                }
            }
            return None;
        }

        // Headerless (or overridden) case: subtract the base, so `get_va` and this
        // remain inverses. A bare `va as usize` treated the address as an offset,
        // which with a base set pointed at a completely different byte.
        let flat = if va >= image_base { va - image_base } else { va };
        if flat < limit {
            Some(flat as usize)
        } else {
            None
        }
    }

    /// Determine which section (or Header / Overlay) a raw file offset belongs to.
    pub fn section_at_offset(&self, offset: usize) -> Option<String> {
        if let Some(pe) = &self.header_view.pe {
            let default_header_size = pe
                .optional_header
                .as_ref()
                .map(|opt| opt.windows_fields.size_of_headers as usize)
                .unwrap_or(0x400);

            let first_section_offset = pe
                .sections
                .iter()
                .map(|s| s.pointer_to_raw_data as usize)
                .filter(|&off| off > 0)
                .min()
                .unwrap_or(default_header_size);

            if offset < first_section_offset {
                return Some("Header".to_string());
            }

            for section in &pe.sections {
                let section_offset = section.pointer_to_raw_data as usize;
                let raw_size = section.size_of_raw_data as usize;
                if raw_size > 0 && offset >= section_offset && offset < section_offset.saturating_add(raw_size) {
                    return Some(section.name().unwrap_or("?").to_string());
                }
            }

            let max_raw_end = pe
                .sections
                .iter()
                .map(|s| (s.pointer_to_raw_data as usize).saturating_add(s.size_of_raw_data as usize))
                .max()
                .unwrap_or(first_section_offset);

            if offset >= max_raw_end && max_raw_end > 0 {
                return Some("Overlay".to_string());
            }

            return None;
        }

        if let Some(elf) = &self.header_view.elf {
            let strtab = elf.sections.get(elf.header.e_shstrndx as usize);
            let buf = self.file_info.get_buffer_ref();

            for sec in elf.sections.iter() {
                if sec.sh_type == goblin::elf::section_header::SHT_NULL
                    || sec.sh_type == goblin::elf::section_header::SHT_NOBITS
                {
                    continue;
                }
                let sec_start = sec.sh_offset as usize;
                let sec_size = sec.sh_size as usize;
                if sec_size > 0 && offset >= sec_start && offset < sec_start.saturating_add(sec_size) {
                    if let Some(strtab) = strtab {
                        let start = (strtab.sh_offset as usize).saturating_add(sec.sh_name);
                        if let Some(tail) = buf.get(start..) {
                            let end = tail.iter().position(|b| *b == 0).unwrap_or(tail.len());
                            if let Ok(name) = std::str::from_utf8(&tail[..end])
                                && !name.is_empty()
                            {
                                return Some(name.to_string());
                            }
                        }
                    }
                    return Some(format!("sec_{:X}", sec.sh_name));
                }
            }

            let has_sections = elf.header.e_shnum > 0 && !elf.sections.is_empty();
            if !has_sections {
                // Stripped ELF: map by program headers (segments)
                for (idx, ph) in elf.phdrs.iter().enumerate() {
                    let p_start = ph.p_offset as usize;
                    let p_size = ph.p_filesz as usize;
                    if p_size > 0 && offset >= p_start && offset < p_start.saturating_add(p_size) {
                        let type_name = match ph.p_type {
                            goblin::elf::program_header::PT_LOAD => {
                                if (ph.p_flags & goblin::elf::program_header::PF_X) != 0 {
                                    "LOAD_TEXT"
                                } else if (ph.p_flags & goblin::elf::program_header::PF_W) != 0 {
                                    "LOAD_DATA"
                                } else {
                                    "LOAD_RODATA"
                                }
                            }
                            goblin::elf::program_header::PT_DYNAMIC => "DYNAMIC",
                            goblin::elf::program_header::PT_INTERP => "INTERP",
                            goblin::elf::program_header::PT_NOTE => "NOTE",
                            goblin::elf::program_header::PT_PHDR => "PHDR",
                            _ => "SEGMENT",
                        };
                        return Some(format!("{}_{}", type_name, idx));
                    }
                }
            }

            let ehsize = elf.header.e_ehsize as usize;
            let first_sec_offset = elf
                .sections
                .iter()
                .filter(|s| {
                    s.sh_type != goblin::elf::section_header::SHT_NULL
                        && s.sh_type != goblin::elf::section_header::SHT_NOBITS
                })
                .map(|s| s.sh_offset as usize)
                .filter(|&off| off > 0)
                .min()
                .unwrap_or(ehsize);

            if offset < first_sec_offset {
                return Some("Header".to_string());
            }

            let max_sec_end = elf
                .sections
                .iter()
                .filter(|s| s.sh_type != goblin::elf::section_header::SHT_NOBITS)
                .map(|s| (s.sh_offset as usize).saturating_add(s.sh_size as usize))
                .max()
                .unwrap_or(ehsize);

            let sh_table_end = (elf.header.e_shoff as usize).saturating_add(
                (elf.header.e_shnum as usize).saturating_mul(elf.header.e_shentsize as usize),
            );
            let max_ph_end = elf
                .phdrs
                .iter()
                .map(|p| (p.p_offset as usize).saturating_add(p.p_filesz as usize))
                .max()
                .unwrap_or(ehsize);
            let ph_table_end = (elf.header.e_phoff as usize).saturating_add(
                (elf.header.e_phnum as usize).saturating_mul(elf.header.e_phentsize as usize),
            );
            let max_file_structure_end = max_sec_end.max(sh_table_end).max(max_ph_end).max(ph_table_end);

            if offset >= max_file_structure_end && max_file_structure_end > 0 {
                return Some("Overlay".to_string());
            }

            return None;
        }

        None
    }

    pub fn is_64(&self) -> bool {
        // A forced width decides this too, not just the decoder: it drives the
        // address column width and the 8- vs 9-digit VA format, and showing 64-bit
        // addresses beside 32-bit instructions would be its own kind of wrong.
        if let Some(bits) = self.config.bitness_override {
            return bits == 64;
        }
        if let Some(pe) = &self.header_view.pe {
            return pe.optional_header.as_ref().map(|opt| opt.standard_fields.magic == goblin::pe::optional_header::MAGIC_64).unwrap_or(false);
        }
        if let Some(elf) = &self.header_view.elf {
            return elf.header.e_ident[goblin::elf::header::EI_CLASS] == goblin::elf::header::ELFCLASS64;
        }
        self.file_info.r#type.contains("64") || self.file_info.r#type == "PE64"
    }

    /// Width every decoder in the app is built with.
    ///
    /// Cannot be derived from `is_64` alone any more: 16 and 32 are both "not 64",
    /// and they decode differently.
    pub fn bitness(&self) -> u32 {
        match self.config.bitness_override {
            Some(bits) => bits,
            None if self.is_64() => 64,
            None => 32,
        }
    }

    /// Widths `:set bitness` and the Alt+F7 cycle accept.
    pub const BITNESS_CHOICES: [u32; 3] = [16, 32, 64];

    /// Cycles auto -> 16 -> 32 -> 64 -> auto and returns the label to log.
    ///
    /// A cycle rather than a dialog: checking whether a region is 16-bit code is a
    /// back-and-forth activity (a PE's DOS stub is the usual case), and a modal box
    /// per attempt would make that tedious.
    pub fn cycle_bitness(&mut self) -> String {
        self.config.bitness_override = match self.config.bitness_override {
            None => Some(16),
            Some(16) => Some(32),
            Some(32) => Some(64),
            _ => None,
        };
        self.view_generation = self.view_generation.wrapping_add(1);
        self.describe_bitness()
    }

    pub fn bump_view_generation(&mut self) {
        self.view_generation = self.view_generation.wrapping_add(1);
    }

    pub fn describe_bitness(&self) -> String {
        match self.config.bitness_override {
            Some(bits) => format!("{}-bit (forced)", bits),
            None => format!("{}-bit (from header)", self.bitness()),
        }
    }

    #[allow(dead_code)]
    pub fn is_pe(&self) -> bool {
        self.header_view.pe.is_some() || self.file_info.r#type.starts_with("PE")
    }

    /// Image base every address in the UI is computed from.
    ///
    /// An explicit override (Alt+F6) wins over the value in
    /// the header. That matters for a memory dump or a relocated module, where the
    /// bytes on disk were loaded somewhere other than what `ImageBase` claims, and
    /// for a raw blob, which has no header to ask.
    pub fn get_image_base(&self) -> u64 {
        if let Some(base) = self.image_base_override {
            return base;
        }
        self.header_image_base()
    }

    /// The base as declared by the file itself, ignoring any override.
    ///
    /// Kept separate so the dialog can show what it would revert to.
    pub fn header_image_base(&self) -> u64 {
        if let Some(pe) = &self.header_view.pe {
            let is_64 = pe.optional_header.as_ref().map(|opt| opt.standard_fields.magic == goblin::pe::optional_header::MAGIC_64).unwrap_or(true);
            let default_base = if is_64 { 0x0000000140000000 } else { 0x00400000 };
            return pe.optional_header.map(|opt| opt.windows_fields.image_base).unwrap_or(default_base);
        }
        if let Some(elf) = &self.header_view.elf {
            let load_base = elf
                .phdrs
                .iter()
                .filter(|ph| ph.p_type == goblin::elf::program_header::PT_LOAD)
                .map(|ph| ph.p_vaddr)
                .min();
            if let Some(base) = load_base {
                return base;
            }
            let is_64 = elf.header.e_ident[goblin::elf::header::EI_CLASS] == goblin::elf::header::ELFCLASS64;
            return if is_64 { 0x00400000 } else { 0x08048000 };
        }
        0
    }

    pub fn rebase_delta(&self) -> i64 {
        if self.image_base_override.is_none() {
            return 0;
        }
        (self.get_image_base() as i128 - self.header_image_base() as i128) as i64
    }

    pub fn is_in_image(&self, addr: u64, base: u64) -> bool {
        if let Some(pe) = &self.header_view.pe {
            if addr < base {
                return false;
            }
            let sec_max = pe.sections
                .iter()
                .map(|s| (s.virtual_address as u64).saturating_add((s.virtual_size as u64).max(s.size_of_raw_data as u64)))
                .max()
                .unwrap_or(0);
            let opt_size = pe.optional_header.map(|opt| opt.windows_fields.size_of_image as u64).unwrap_or(0);
            let size = opt_size.max(sec_max);
            if size > 0 && addr >= base && addr < base.saturating_add(size) {
                return true;
            }
            return false;
        }
        if let Some(elf) = &self.header_view.elf {
            let delta = (base as i128 - self.header_image_base() as i128) as i64;
            for ph in &elf.phdrs {
                if ph.p_type != goblin::elf::program_header::PT_LOAD {
                    continue;
                }
                let p_vaddr = ph.p_vaddr.wrapping_add_signed(delta);
                let p_memsz = ph.p_memsz.max(ph.p_filesz);
                if addr >= p_vaddr && addr < p_vaddr.saturating_add(p_memsz) {
                    return true;
                }
            }
            return false;
        }
        false
    }

    pub fn rebase_va(&self, addr: u64) -> u64 {
        let delta = self.rebase_delta();
        if delta == 0 {
            return addr;
        }
        let old_base = self.header_image_base();
        if self.is_in_image(addr, old_base) {
            addr.wrapping_add_signed(delta)
        } else {
            addr
        }
    }

    pub fn unrebase_va(&self, addr: u64) -> u64 {
        let delta = self.rebase_delta();
        if delta == 0 {
            return addr;
        }
        let new_base = self.get_image_base();
        if self.is_in_image(addr, new_base) {
            addr.wrapping_add_signed(delta.wrapping_neg())
        } else {
            addr
        }
    }

    pub fn get_oep(&self) -> u64 {
        if let Some(pe) = &self.header_view.pe {
            let image_base = self.get_image_base();
            let entry_rva = pe.optional_header.map(|opt| opt.standard_fields.address_of_entry_point).unwrap_or(0);
            return image_base.wrapping_add(entry_rva as u64);
        }
        if let Some(elf) = &self.header_view.elf {
            return elf.header.e_entry.wrapping_add_signed(self.rebase_delta());
        }
        0
    }


}

static NEXT_FILE_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Size of one PE section-table entry on disk, used to bound how many entries
/// we are willing to parse from an attacker-controlled `number_of_sections`.
const PE_SECTION_ENTRY_SIZE: usize = 40;

/// Startup-config filename, shared by the reader in `initfile.rs` and the writer
/// in `save_initfile`.
pub const INIT_FILE: &str = ".dzsrc";

/// Startup-config filename used before the program was renamed from `dz6`.
///
/// Read, never written: a user who already has a `.dz6init` keeps their settings
/// without having to move the file, and the next `:set` that persists writes the
/// new name.
pub const LEGACY_INIT_FILE: &str = ".dz6init";

/// Extension of the per-file annotation sidecar (`<file>.dzdb`).
pub const DB_EXT: &str = "dzdb";

/// Sidecar extension used before the rename. Read, never written.
pub const LEGACY_DB_EXT: &str = "dz6";

/// How much has to be parsed again after a staged header edit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderScope {
    /// A DOS, COFF or Optional header field changed. Only the header structures
    /// can differ, so a prefix of the file is enough and the import list stands.
    Headers,
    /// A section header, a data directory or the file layout changed, which moves
    /// the data the import directory is read from. Everything is parsed again.
    Everything,
}

/// Owned outcome of sniffing a file, so the parse can borrow the buffer and the
/// results still be moved into `App` afterwards.
enum FileIdent {
    Pe(Box<Pe>, &'static str),
    Elf(Box<Elf>),
    Type(&'static str),
}

fn collect_pe_imports(imports: Vec<goblin::pe::import::Import<'_>>) -> Vec<crate::header::header_view::PEImport> {
    imports
        .into_iter()
        .map(|imp| crate::header::header_view::PEImport {
            dll: imp.dll.to_string(),
            name: imp.name.to_string(),
            offset: imp.offset,
            _ordinal: imp.ordinal,
            rva: imp.rva,
            _size: imp.size,
        })
        .collect()
}

/// Parses the DOS / COFF / Optional headers and the section table, and nothing
/// else.
///
/// This is what the Header view actually shows and edits. The full
/// [`goblin::pe::PE::parse_with_opts`] also walks the import and export
/// directories, which means resolving RVAs into section data: work that costs
/// more than everything else in a re-parse put together, and that a field edit in
/// the DOS, COFF or Optional header cannot change.
///
/// `buffer` may be only the front of the file - see `App::reparse_headers` - so
/// nothing here may read past the section table.
fn parse_pe_headers(buffer: &[u8]) -> Option<(Pe, &'static str)> {
    let header = goblin::pe::header::Header::parse(buffer).ok()?;

    let mut offset = header.dos_header.pe_pointer as usize
        + 4
        + std::mem::size_of::<goblin::pe::header::CoffHeader>()
        + header.coff_header.size_of_optional_header as usize;

    // `number_of_sections` is a u16 straight out of the file: a corrupt or
    // hostile header could ask us to allocate 65535 entries. Cap it by what the
    // remaining bytes could possibly hold.
    let max_sections = buffer.len().saturating_sub(offset) / PE_SECTION_ENTRY_SIZE;
    let nsections = (header.coff_header.number_of_sections as usize).min(max_sections);

    let mut sections = Vec::with_capacity(nsections);
    for _ in 0..nsections {
        match goblin::pe::section_table::SectionTable::parse(
            buffer,
            &mut offset,
            header.coff_header.pointer_to_symbol_table as usize,
        ) {
            Ok(sec) => sections.push(sec),
            Err(_) => break,
        }
    }

    let is_64 = header
        .optional_header
        .as_ref()
        .map(|opt| opt.standard_fields.magic == goblin::pe::optional_header::MAGIC_64)
        .unwrap_or(true);

    Some((
        Pe {
            dos_header: header.dos_header,
            coff_header: header.coff_header,
            optional_header: header.optional_header,
            sections,
            imports: Vec::new(),
        },
        if is_64 { "PE64" } else { "PE" },
    ))
}

fn identify_buffer(buffer: &[u8]) -> FileIdent {
    if buffer.len() >= 2 && &buffer[0..2] == b"MZ" {
        let mut opts = goblin::pe::options::ParseOptions::default();
        opts.resolve_rva = true;

        if let Ok(pe) = goblin::pe::PE::parse_with_opts(buffer, &opts) {
            let is_64 = pe
                .header
                .optional_header
                .as_ref()
                .map(|opt| opt.standard_fields.magic == goblin::pe::optional_header::MAGIC_64)
                .unwrap_or(pe.is_64);

            return FileIdent::Pe(
                Box::new(Pe {
                    dos_header: pe.header.dos_header,
                    coff_header: pe.header.coff_header,
                    optional_header: pe.header.optional_header,
                    sections: pe.sections,
                    imports: collect_pe_imports(pe.imports),
                }),
                if is_64 { "PE64" } else { "PE" },
            );
        } else if let Some((pe, kind)) = parse_pe_headers(buffer) {
            // A PE whose imports or exports do not parse is still a PE, and its
            // headers are exactly what the Header view is for.
            return FileIdent::Pe(Box::new(pe), kind);
        }
    }

    match Object::parse(buffer) {
        Ok(Object::COFF(_)) => FileIdent::Type("COFF"),
        Ok(Object::Elf(elf)) => FileIdent::Elf(Box::new(Elf {
            header: elf.header,
            phdrs: elf.program_headers,
            sections: elf.section_headers,
            symtab: elf.syms.to_vec(),
            strtab: elf
                .syms
                .iter()
                .map(|s| s.st_name)
                .filter_map(|idx| elf.strtab.get_at(idx).map(|name| (idx, name.to_owned())))
                .collect(),
        })),
        Ok(Object::Mach(_)) => FileIdent::Type("Mach-O"),
        Ok(Object::PE(pe)) => FileIdent::Pe(
            Box::new(Pe {
                dos_header: pe.header.dos_header,
                coff_header: pe.header.coff_header,
                optional_header: pe.header.optional_header,
                sections: pe.sections,
                imports: collect_pe_imports(pe.imports),
            }),
            "PE",
        ),
        Ok(Object::TE(_)) => FileIdent::Type("TE"),
        Ok(_) => FileIdent::Type("RAW"),
        Err(_) => FileIdent::Type("RAW"),
    }
}

#[derive(Debug, Clone)]
pub struct TextView {
    pub area_height: u16,
    /// Width of the text viewport, i.e. how many bytes one screen row decodes to
    /// in a single-byte encoding. The arrows move the file window by this much.
    pub area_width: u16,
    pub lines_to_show: usize,
    pub scroll_offset: (u16, u16), // order is (y, x)
    pub table: &'static encoding_rs::Encoding,
    pub cursor: (usize, usize), // (line, col)
    pub selection_anchor: Option<(usize, usize)>, // (line, col)
}

impl TextView {
    pub fn normalized_selection(&self) -> Option<((usize, usize), (usize, usize))> {
        let anchor = self.selection_anchor?;
        let cursor = self.cursor;
        if anchor == cursor {
            return None;
        }
        if anchor <= cursor {
            Some((anchor, cursor))
        } else {
            Some((cursor, anchor))
        }
    }
}

pub struct Dz6Error {
    // pub code: u16,
    pub message: String,
}

pub struct App {
    pub calculator: Calculator,
    pub clipboard: Result<Clipboard, arboard::Error>,
    pub command_area: Rect,
    pub scrollbar_area: Rect,
    pub command_input: InputHistory,
    pub config: Config,
    pub dialog_2nd_renderer: Option<fn(&mut App, &mut Frame)>,
    pub dialog_renderer: Option<fn(&mut App, &mut Frame)>,
    pub editor_view: AppView,
    pub prev_editor_view: AppView,
    pub last_primary_view: AppView,
    pub assemble_input: Input,
    pub assemble_selection_all: bool,
    pub assemble_selection_anchor: Option<usize>,
    pub disasm_selection_anchor: Option<usize>,
    pub disasm_comment_encoding: crate::disasm::DisasmCommentEncoding,
    pub disasm_string_ref_dialog: crate::disasm::string_ref_dialog::StringRefDialog,
    pub disasm_xref_dialog: crate::disasm::xref_dialog::XrefDialog,
    pub goto_input: Input,
    pub goto_mode: crate::goto_dialog::GotoMode,
    /// Character a Shift-selection in the image-base box started from, or `None`.
    pub base_anchor: Option<usize>,
    pub goto_selection_all: bool,
    pub goto_selection_anchor: Option<usize>,
    pub goto_history: crate::input_history::HistoryQueue<String>,
    pub file_dialog: crate::file_dialog::FileDialogState,
    pub drive_dialog: crate::file_dialog::DriveSelectState,
    pub file_info: FileInfo,
    pub header_view: HeaderView,
    pub hex_view: HexView,
    pub last_error: Dz6Error,
    /// One-line error shown in the command bar until the next key press.
    ///
    /// Read-only mode refuses a fair number of shortcuts; those refusals used to
    /// be a bare `beep!()` (or nothing at all), which left no indication of *why*
    /// the key did nothing. `App::error` / `App::read_only_error` fill this in,
    /// `draw` renders it over the command bar and `handle_events` clears it as
    /// soon as another key arrives.
    pub status_error: Option<String>,
    pub status_info: Option<String>,
    pub status_bar_selection: Option<(u16, u16)>,
    pub status_bar_dragging: bool,
    pub scrollbar_dragging: bool,
    pub help_scroll_offset: u16,
    /// Scroll position of the `:set` table.
    pub settings_scroll_offset: u16,
    pub list_state: ListState,
    pub log_scroll_offset: (u16, u16),
    pub logs: Vec<String>,
    /// State of the digital-rain easter egg. Empty until it is asked for.
    pub matrix: crate::global::matrix::Matrix,
    /// Last left click timestamp and position (Instant, row, column) for double-click detection.
    pub last_left_click: Option<(std::time::Instant, u16, u16)>,

    pub reader: Reader,
    pub running: bool,
    pub screen: Rect,
    pub state: UIState,
    /// Scan-time filter for the strings sweep. Empty means no filter.
    ///
    /// Not written by the interface any more: the F6 box filters the scanned list
    /// instead, which cannot leave the window stuck on an empty result. Kept because
    /// `load_strings` still honours it for a programmatic caller.
    #[allow(dead_code)]
    pub string_regex: String,
    pub strings: Vec<FoundString>,
    pub text_view: TextView,
    /// True only while `read_initfile` is replaying `.dz6init`, so `:set`
    /// handlers can tell "the user typed this" from "we are restoring saved
    /// state" and skip writing the file back out.
    pub loading_initfile: bool,
    /// Path `.dz6init` was actually read from, or `None` if no candidate
    /// existed. Surfaced by the About dialog: the candidate list spans three
    /// directories, so "my `set enc1` line is being ignored" is otherwise only
    /// answerable by guessing which one won.
    pub initfile_loaded: Option<std::path::PathBuf>,
    pub about_scroll_offset: u16,
    /// Image base entered by the user, overriding whatever the header declares.
    ///
    /// `None` means "use the file's own value". Reset when a file is opened, since
    /// a base belongs to the image it was entered for.
    pub image_base_override: Option<u64>,
    /// Input backing the Set Image Base dialog.
    pub base_input: Input,
    pub base_selection_all: bool,
    /// Input backing the Save File dialog (Ctrl+S).
    pub save_input: Input,
    pub save_anchor: Option<usize>,
    /// Virtual address of each PE import-table slot mapped to `DLL.Function`.
    ///
    /// Built once when the file is opened and read by the disassembly view, which
    /// would otherwise have to walk the import list for every instruction of every
    /// frame. Empty for non-PE files.
    pub import_labels: std::collections::HashMap<u64, String>,
    /// Incremented every time the loaded file changes.
    ///
    /// The disassembly view caches rendered rows in a process-global, and its key
    /// was built only from positions and sizes - `page_start`, cursor offset,
    /// selection anchor, edit fingerprint, area size. Nothing identified the
    /// file, so opening a different one that happened to land on the same
    /// position with no pending edits produced an identical key and the previous
    /// file's disassembly was rendered from cache.
    pub view_generation: u64,
    /// Incremented only when the file layout, loaded image, image base, or
    /// decoding bitness changes (NOT on byte edits/comments/encoding toggles).
    /// Used by heavy caches (`PDATA_CACHE`, `CALL_TARGETS_CACHE`) so editing a
    /// single byte does not clone and disassemble the entire binary on every frame.
    pub file_generation: u64,
    /// True when the current file's existing annotation database failed to load
    /// (corrupt TOML, oversized, or I/O error). Prevents `save_database` from
    /// deleting or overwriting the unreadable sidecar on exit.
    pub database_load_failed: bool,
    /// Result dialog that was last jumped out of, so Alt+Left can bring it back
    /// with its results instead of re-running the scan.
    pub last_result: Option<UIState>,
    /// Where Alt+Left was pressed from, for Alt+Right to return to.
    pub result_return: Option<(AppView, usize)>,
    /// Dual-file binary diff & edit session (active when 2 files are opened via CLI).
    pub diff_view: Option<crate::diff::DiffView>,
}

impl App {
    pub fn new() -> Self {
        let (dark_theme, _, _) = crate::themes::ensure_and_load_themes();


        App {
            calculator: Calculator::default(),
            clipboard: Clipboard::new(),
            command_area: Rect::default(),
            scrollbar_area: Rect::default(),
            command_input: InputHistory::default(),
            config: Config {
                database: true,
                dim_control_chars: false,
                dim_zeroes: true,
                hex_mode_bytes_per_line: 16,
                hex_mode_bytes_per_line_auto: false,
                hex_mode_non_graphic_char: '.',
                // Was 3,000, which is not a display limit but a *scan* limit: the
            // sweep stopped there, 12% into a 2.6 MB binary, so a correct filter
            // regex found nothing simply because the rest of the file had never
            // been looked at. An uncapped scan of that file costs 13-18 ms and
            // 2.5 MB, so the ceiling only has to stop a pathological file from
            // eating the heap.
            maximum_strings_to_show: 100_000,
                minimum_string_length: 4,
                search_wrap: true,
                hint_bar: true,
                lang: crate::i18n::Lang::default(),
                bitness_override: None,
                syntax_highlight: true,
                backup: true,
                scrollbar: true,
                show_ime: false,
                block_base: 16,
                theme: dark_theme,
                disasm_theme: crate::disasm::theme::load_disasm_theme(),
                // hex_mode_dword_separator: '-',
                // text_mode_tab_spaces: 4,
            },
            dialog_renderer: None,
            dialog_2nd_renderer: None,
            editor_view: AppView::Hex,
            prev_editor_view: AppView::Hex,
            last_primary_view: AppView::Hex,
            assemble_input: Input::default(),
            assemble_selection_all: false,
            assemble_selection_anchor: None,
            disasm_selection_anchor: None,
            disasm_comment_encoding: crate::disasm::DisasmCommentEncoding::Auto,
            disasm_string_ref_dialog: crate::disasm::string_ref_dialog::StringRefDialog::new(),
            disasm_xref_dialog: crate::disasm::xref_dialog::XrefDialog::new(),
            goto_input: Input::default(),
            goto_mode: crate::goto_dialog::GotoMode::default(),
            base_anchor: None,
            goto_selection_all: false,
            goto_selection_anchor: None,
            goto_history: crate::input_history::HistoryQueue::default(),
            file_dialog: crate::file_dialog::FileDialogState::default(),
            drive_dialog: crate::file_dialog::DriveSelectState::default(),
            file_info: FileInfo::default(),
            header_view: HeaderView {
                // elf_header_table_state: TableState::new().with_selected_cell(Some((0, 1))),
                ..Default::default()
            },
            hex_view: HexView {
                editing_hex: true,
                highlights: HashSet::with_capacity(8),
                ..Default::default()
            },
            help_scroll_offset: 0,
            settings_scroll_offset: 0,
            list_state: ListState::default(),
            log_scroll_offset: (0, 0),
            logs: Vec::with_capacity(100),
            matrix: Default::default(),
            last_left_click: None,

            reader: Reader::new(),
            running: true,
            screen: Rect::default(),
            state: UIState::Normal,
            string_regex: String::new(),
            strings: Vec::new(),
            text_view: TextView {
                area_height: 0,
                area_width: 0,
                lines_to_show: 0,
                scroll_offset: (0, 0),
                table: encoding_rs::UTF_8,
                cursor: (0, 0),
                selection_anchor: None,
            },
            last_error: Dz6Error {
                message: "Success".to_string(),
            },
            status_error: None,
            status_info: None,
            status_bar_selection: None,
            status_bar_dragging: false,
            scrollbar_dragging: false,
            loading_initfile: false,
            initfile_loaded: None,
            about_scroll_offset: 0,
            image_base_override: None,
            base_input: Input::default(),
            base_selection_all: false,
            save_input: Input::default(),
            save_anchor: None,
            import_labels: std::collections::HashMap::new(),
            view_generation: 0,
            file_generation: NEXT_FILE_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            database_load_failed: false,
            last_result: None,
            result_return: None,
            diff_view: None,
        }
    }

    pub fn open_file_dialog(&mut self) {
        let cur_dir = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        self.file_dialog = crate::file_dialog::FileDialogState::new(cur_dir);
        self.state = UIState::DialogFileDialog;
        self.dialog_renderer = Some(crate::file_dialog::draw_file_dialog);
    }

    /// Opens the File Dialog in "Compare With File" mode (Ctrl+F9), starting in the
    /// current file's directory when available.
    pub fn open_compare_file_dialog(&mut self) {
        if self.file_info.path.is_empty() {
            self.open_file_dialog();
            return;
        }
        let start_dir = Path::new(&self.file_info.path)
            .parent()
            .filter(|p| !p.as_os_str().is_empty() && p.exists())
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| {
                std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
            });
        self.file_dialog = crate::file_dialog::FileDialogState::new_with_mode(
            start_dir,
            crate::file_dialog::FileDialogMode::Compare,
        );
        self.state = UIState::DialogFileDialog;
        self.dialog_renderer = Some(crate::file_dialog::draw_file_dialog);
    }

    pub fn open_drive_dialog(&mut self) {
        self.drive_dialog = crate::file_dialog::DriveSelectState::new();
        self.state = UIState::DialogDriveSelect;
        self.dialog_2nd_renderer = Some(crate::file_dialog::draw_drive_dialog);
    }

    /// Re-parses after a staged header edit.
    ///
    /// [`HeaderScope::Headers`] is the cheap path: it reads a bounded prefix of
    /// the file and leaves the import list alone. [`HeaderScope::Everything`] is
    /// the old behaviour - the whole file is copied so the pending edits are
    /// visible to the parser, and the import and export directories are walked
    /// again. Measured at 90 ms on a 27 MB image, which is why the choice exists
    /// and why the timing is logged.
    ///
    /// Either way it can fail: an edit that makes the image unparseable leaves the
    /// previous parse in place, so the table on screen keeps showing the old
    /// values. That looks exactly like the edit having been ignored, so it is
    /// reported.
    pub fn update_file_headers_scoped(&mut self, scope: HeaderScope) {
        if self.editor_view == crate::editor::AppView::Diff || self.file_info.size == 0 {
            return;
        }

        let had_pe = self.header_view.pe.is_some();
        let had_elf = self.header_view.elf.is_some();
        let started = std::time::Instant::now();

        let parsed_kind = match scope {
            HeaderScope::Headers if had_pe => self.reparse_pe_headers(),
            _ => self.id_file_kind(),
        };

        let elapsed = started.elapsed();
        if elapsed.as_millis() >= 50 {
            self.log(format!("Header re-parse: {:?}", elapsed));
        }

        // `id_file` only ever assigns `Some(..)`, so a failed re-parse is silent:
        // the stale structure stays on screen.
        if !parsed_kind && (had_pe || had_elf) {
            self.log(
                "Headers no longer parse with the pending edits - the table below still shows the previous values"
                    .to_string(),
            );
            crate::beep!();
        } else if parsed_kind && had_pe
            && let Some(pe) = self.header_view.pe.as_ref()
        {
            let base = self.get_image_base();
            self.import_labels = crate::disasm::imports::build_labels(pe, base);
        }
    }

    /// Re-parses everything, including the import directory. The entry point for
    /// callers that changed the file layout rather than a header field.
    pub fn update_file_headers(&mut self) {
        self.update_file_headers_scoped(HeaderScope::Everything);
    }

    /// Re-parses the header structures from a bounded prefix of the file, keeping
    /// the import list that is already loaded.
    ///
    /// The expensive parts of a full re-parse are copying the file (so the staged
    /// edits are visible to the parser) and resolving the import directory through
    /// the section table. Neither is needed to redraw a DOS, COFF or Optional
    /// header field: everything those tabs show lives in the first few kilobytes.
    ///
    /// Returns false when the prefix no longer parses, in which case nothing is
    /// replaced.
    fn reparse_pe_headers(&mut self) -> bool {
        let prefix_len = self.header_prefix_len();

        // The staged edits are applied to the copy, which is the whole point: a
        // header field edit is in `changed_bytes`, not on disk.
        let mut prefix = {
            let base = self.file_info.get_buffer_ref();
            let end = prefix_len.min(base.len());
            base[..end].to_vec()
        };
        for (&ofs, &b) in &self.hex_view.changed_bytes {
            if ofs < prefix.len() {
                prefix[ofs] = b;
            }
        }

        let Some((mut pe, kind)) = parse_pe_headers(&prefix) else {
            // The prefix may simply have been too short for a section table this
            // file's headers point at, so this is not yet a failed edit: fall back
            // to the full parse and let that decide.
            return self.id_file_kind();
        };

        // Imports come from section data, which this parse never looked at. A DOS,
        // COFF or Optional field edit cannot move them; the edits that can (a
        // section header, a data directory) go through `HeaderScope::Everything`.
        if let Some(previous) = self.header_view.pe.as_mut() {
            pe.imports = std::mem::take(&mut previous.imports);
        }

        self.header_view.pe = Some(pe);
        self.file_info.r#type = kind;
        true
    }

    /// Bytes at the front of the file that hold the headers and the section table.
    ///
    /// Derived from the parse already in hand, with slack for the edit that is
    /// being applied - `SizeOfOptionalHeader` and `NumberOfSections` are
    /// themselves editable, so the region can grow by the time it is re-read. A
    /// generous floor covers a file whose headers are not parsed yet.
    fn header_prefix_len(&self) -> usize {
        const FLOOR: usize = 0x1000;
        const SLACK: usize = 0x1000;

        let measured = self
            .header_view
            .pe
            .as_ref()
            .map(|pe| {
                let sections_start = pe.dos_header.pe_pointer as usize
                    + 24
                    + pe.coff_header.size_of_optional_header as usize;
                // Room for more sections than are currently listed, since
                // `NumberOfSections` can be edited upwards.
                sections_start + (pe.sections.len() + 16) * PE_SECTION_ENTRY_SIZE
            })
            .unwrap_or(0);

        measured.saturating_add(SLACK).max(FLOOR)
    }

    /// Re-identifies the file, reporting whether it still parsed as an executable
    /// image.
    fn id_file_kind(&mut self) -> bool {
        match self.with_effective_buffer(identify_buffer) {
            FileIdent::Pe(pe, kind) => {
                self.header_view.pe = Some(*pe);
                self.file_info.r#type = kind;
                true
            }
            FileIdent::Elf(elf) => {
                self.header_view.elf = Some(*elf);
                self.file_info.r#type = "ELF";
                true
            }
            FileIdent::Type(kind) => {
                self.file_info.r#type = kind;
                false
            }
        }
    }

    /// this function tries to identify a file type; this is a boilerplate implementation.
    /// this function tries to identify a file type; this is a boilerplate implementation.
    pub(crate) fn id_file(&mut self) {
        // Sniffing runs against a borrowed buffer and returns owned results, so
        // opening a file no longer copies the whole thing onto the heap first.
        match self.with_effective_buffer(identify_buffer) {
            FileIdent::Pe(pe, kind) => {
                self.header_view.pe = Some(*pe);
                self.file_info.r#type = kind;
            }
            FileIdent::Elf(elf) => {
                self.header_view.elf = Some(*elf);
                self.file_info.r#type = "ELF";
            }
            FileIdent::Type(kind) => self.file_info.r#type = kind,
        }
    }

    /// load a file
    pub fn load_file(
        &mut self,
        filepath: &str,
        initial_offset: usize,
        read_only: bool,
    ) -> io::Result<()> {
        let path = Path::new(&filepath);

        // Flush the *outgoing* file's annotations before any of the state below is
        // overwritten. Without this, opening a second file inside the same session
        // silently discarded every comment, bookmark and block made in the first
        // one - `load_database` only ever replaces them.
        //
        // Deliberately before the `metadata()` check: if the new path turns out to
        // be unopenable we return early, and the previous file's work should
        // already be safe by then.
        self.persist_annotations();

        let meta = path.metadata()?;

        // Set read-only / running-locked status based on parameter and file writability test without keeping the handle open
        let (is_ro, is_running) = if read_only {
            (true, false)
        } else {
            match OpenOptions::new().write(true).open(path) {
                Ok(_) => (false, false),
                Err(err) => {
                    let is_sharing_violation = {
                        #[cfg(windows)]
                        {
                            matches!(err.raw_os_error(), Some(32) | Some(33))
                        }
                        #[cfg(not(windows))]
                        {
                            matches!(err.raw_os_error(), Some(26))
                        }
                    };
                    if is_sharing_violation {
                        (false, true)
                    } else {
                        (true, false)
                    }
                }
            }
        };
        let new_mmap = if meta.len() == 0 {
            None
        } else {
            match MemoryMappedFile::builder(path)
                .mode(MmapMode::ReadOnly)
                .open()
            {
                Ok(m) => Some(m),
                Err(_) => return Err(std::io::Error::other("could not open file")),
            }
        };

        self.file_info.is_read_only = is_ro;
        self.file_info.cli_read_only = read_only;
        self.file_info.is_running_locked = is_running;
        self.file_info.file = None;
        self.file_info.mmap = new_mmap;

        self.file_info.name = path
            .file_name()
            .and_then(|f| f.to_str())
            .map(String::from)
            .unwrap_or_else(|| String::from(filepath));
        self.file_info.path = String::from(filepath);

        self.file_info.clear_staged_extension();
        self.file_info.size = meta.len() as usize;
        self.strings.clear();
        self.last_result = None;
        self.result_return = None;
        self.disasm_selection_anchor = None;
        self.disasm_string_ref_dialog.reset();
        self.disasm_xref_dialog.reset();

        // Everything tied to the file being replaced goes now - pending edits,
        // annotations and stale offsets. See `HexView::reset_for_new_file` for
        // what is kept and why.
        self.hex_view.reset_for_new_file();

        // Invalidates every cache keyed on "which file is this".
        self.view_generation = self.view_generation.wrapping_add(1);
        self.bump_file_generation();

        // The parsed image has to be cleared, not just overwritten: `id_file`
        // only ever assigns `Some(..)`, and for a non-executable it sets just
        // `r#type`. Without this, opening a text file after a PE left the old
        // section table in place, so `is_executable()` stayed true, the Disasm
        // view remained reachable, and `get_va`/`va_to_offset` translated
        // addresses through the previous file's layout. A zero-length file skips
        // `id_file` entirely, which made it stick even harder.
        self.header_view.pe = None;
        self.header_view.elf = None;
        self.file_info.r#type = "";
        self.import_labels.clear();
        // A base belongs to the image it was entered for; carrying it into the next
        // file would silently translate every address through the wrong layout.
        self.image_base_override = None;
        // Same reasoning as the base: a forced width belongs to the image it was
        // chosen for, and carrying it over would decode the next file wrongly with
        // no visible cause.
        self.config.bitness_override = None;

        if self.file_info.size > 0 {
            self.id_file();
        }

        // Built once per file: the disassembly view looks this up per instruction
        // per frame, and the import directory cannot change while the file is open.
        if let Some(pe) = self.header_view.pe.as_ref() {
            let base = self.get_image_base();
            self.import_labels = crate::disasm::imports::build_labels(pe, base);
        }

        self.log(format!(
            "filesize: {} (0x{:x})",
            self.file_info.size, self.file_info.size
        ));

        self.goto(initial_offset);

        // try to load a database for this file, but preserve unreadable sidecars
        self.database_load_failed = false;
        if self.config.database
            && let Err(e) = self.load_database()
            && self.database_load_failed
        {
            App::log(
                self,
                format!("Failed to load annotations database (preserving existing file): {}", e),
            );
        }

        // Opening a single file exits Diff Mode.
        self.diff_view = None;
        if self.editor_view == crate::editor::AppView::Diff {
            self.editor_view = crate::editor::AppView::Hex;
        }

        // If file is not PE/ELF executable, do not allow Disasm view to be active
        if !self.is_executable() && self.editor_view == crate::editor::AppView::Disasm {
            self.editor_view = crate::editor::AppView::Hex;
        }

        Ok(())
    }

    pub fn reload_file(&mut self) -> io::Result<()> {
        if self.editor_view == crate::editor::AppView::Diff {
            self.diff_reload_all()?;
            if let Some(diff) = self.diff_view.as_ref() {
                let msg = format!(
                    "Reloaded {} & {}",
                    self.file_info.name, diff.other.file_info.name
                );
                self.info(msg);
            }
            return Ok(());
        }
        let fp = self.file_info.path.clone();
        if fp.is_empty() {
            return Ok(());
        }
        let ofs = self.hex_view.offset;
        let ro = self.file_info.cli_read_only;
        let current_view = self.editor_view;
        let current_va = self.hex_view.show_va;

        self.load_file(&fp, ofs, ro)?;

        if current_view != crate::editor::AppView::Disasm || self.is_executable() {
            self.editor_view = current_view;
            if current_view == crate::editor::AppView::Disasm {
                self.align_page_for_view();
            }
        }
        self.hex_view.show_va = current_va;

        let message = crate::i18n::fill(
            crate::i18n::M::FileReloaded.tr(self.config.lang),
            &[&self.file_info.name, &self.file_info.size.to_string()],
        );
        Self::log(self, message);
        Ok(())
    }

    /// Re-reads the file from disk after `:w` without resetting session state
    /// (overrides, search, jump history, in-memory annotations/comments).
    pub fn reload_after_save(&mut self) -> io::Result<()> {
        let fp = self.file_info.path.clone();
        if fp.is_empty() {
            return Ok(());
        }

        let path = Path::new(&fp);
        let meta = path.metadata()?;
        self.file_info.size = meta.len() as usize;
        self.file_info.clear_staged_extension();

        if self.file_info.size > 0 {
            self.file_info.reopen_mmap()?;
        } else {
            self.file_info.mmap = None;
        }

        self.header_view.pe = None;
        self.header_view.elf = None;
        self.file_info.r#type = "";
        self.import_labels.clear();

        if self.file_info.size > 0 {
            self.id_file();
        }

        if let Some(pe) = self.header_view.pe.as_ref() {
            let base = self.get_image_base();
            self.import_labels = crate::disasm::imports::build_labels(pe, base);
        }

        self.view_generation = self.view_generation.wrapping_add(1);
        self.bump_file_generation();

        let max_offset = self.file_info.size.saturating_sub(1);
        if self.hex_view.offset > max_offset {
            self.hex_view.offset = max_offset;
        }
        if self.reader.page_start > max_offset {
            self.reader.page_start = max_offset;
        }

        if self.editor_view == crate::editor::AppView::Disasm {
            self.align_page_for_view();
        }

        let message = crate::i18n::fill(
            crate::i18n::M::FileReloaded.tr(self.config.lang),
            &[&self.file_info.name, &self.file_info.size.to_string()],
        );
        Self::log(self, message);
        Ok(())
    }

    /// Apply every pending byte edit to an already-open file handle.
    ///
    /// The edits live in a `HashMap`, so iterating it directly produced one
    /// `seek` + one 1-byte `write` syscall pair per changed byte in random order.
    /// Sorting first turns that into sequential access, and the `BufWriter`
    /// coalesces runs of adjacent bytes into a single write.
    fn flush_changed_bytes(
        file: File,
        changed_bytes: &std::collections::HashMap<usize, u8>,
    ) -> io::Result<usize> {
        let mut edits: Vec<(usize, u8)> = changed_bytes
            .iter()
            .map(|(&k, &v)| (k, v))
            .collect();
        edits.sort_unstable_by_key(|(ofs, _)| *ofs);

        let mut writer = io::BufWriter::new(file);
        let mut total_written = 0usize;
        let mut run: Vec<u8> = Vec::new();
        let mut run_start = 0usize;

        for (ofs, byte) in edits {
            if !run.is_empty() && ofs == run_start + run.len() {
                run.push(byte);
                continue;
            }
            if !run.is_empty() {
                writer.seek(SeekFrom::Start(run_start as u64))?;
                writer.write_all(&run)?;
                total_written += run.len();
                run.clear();
            }
            run_start = ofs;
            run.push(byte);
        }

        if !run.is_empty() {
            writer.seek(SeekFrom::Start(run_start as u64))?;
            writer.write_all(&run)?;
            total_written += run.len();
        }

        writer.flush()?;
        Ok(total_written)
    }

    /// Saves `changed_bytes` into `file_info.path` with optional backup and
    /// Windows Rename-and-Replace fallback for locked/read-only files.
    pub(crate) fn save_file_with_edits(
        file_info: &mut FileInfo,
        changed_bytes: &std::collections::HashMap<usize, u8>,
        backup: bool,
    ) -> io::Result<(usize, Option<String>)> {
        let path = file_info.path.clone();
        if path.is_empty() {
            return Err(io::Error::other("no file loaded"));
        }
        if file_info.cli_read_only {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "file was opened in read-only mode (--readonly)",
            ));
        }

        // Try in-place write when not marked read-only/running-locked.
        let in_place_res: io::Result<usize> = if file_info.is_read_only || file_info.is_running_locked {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "file is read-only or locked",
            ))
        } else {
            match OpenOptions::new().write(true).open(&path) {
                Ok(file) => {
                    if backup {
                        let orig_path = Path::new(&path);
                        let bak_path = Self::generate_backup_path(orig_path);
                        std::fs::copy(orig_path, &bak_path).map_err(|e| {
                            io::Error::new(
                                e.kind(),
                                format!("failed to create backup '{}': {}", bak_path.display(), e),
                            )
                        })?;
                    }
                    Self::flush_changed_bytes(file, changed_bytes)
                }
                Err(e) => Err(e),
            }
        };

        match in_place_res {
            Ok(n) => Ok((n, None)),
            Err(in_place_err) => {
                // Fallback: Rename & Replace
                let orig_path = Path::new(&path);
                if !orig_path.exists() {
                    return Err(in_place_err);
                }
                let old_path = Self::generate_backup_path(orig_path);
                if std::fs::rename(orig_path, &old_path).is_err() {
                    return Err(in_place_err);
                }
                if let Err(e) = std::fs::copy(&old_path, orig_path) {
                    let _ = std::fs::rename(&old_path, orig_path);
                    return Err(e);
                }
                let _ = crate::util::make_writable(orig_path);
                let file = match OpenOptions::new().write(true).open(orig_path) {
                    Ok(f) => f,
                    Err(e) => {
                        let _ = std::fs::remove_file(orig_path);
                        let _ = std::fs::rename(&old_path, orig_path);
                        return Err(e);
                    }
                };
                match Self::flush_changed_bytes(file, changed_bytes) {
                    Ok(n) => {
                        let backup_name = old_path
                            .file_name()
                            .map(|s| s.to_string_lossy().to_string())
                            .unwrap_or_else(|| old_path.to_string_lossy().to_string());
                        Ok((n, Some(backup_name)))
                    }
                    Err(e) => {
                        let _ = std::fs::remove_file(orig_path);
                        let _ = std::fs::rename(&old_path, orig_path);
                        Err(e)
                    }
                }
            }
        }
    }

    pub(crate) fn generate_backup_path(orig_path: &Path) -> std::path::PathBuf {
        let parent = orig_path.parent().unwrap_or_else(|| Path::new(""));
        let file_name = orig_path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "file".to_string());

        let mut bak_path = parent.join(format!("Backup-{}", file_name));
        if bak_path.exists() {
            let mut counter = 1;
            loop {
                let candidate = parent.join(format!("Backup-{}-{}", counter, file_name));
                if !candidate.exists() {
                    bak_path = candidate;
                    break;
                }
                counter += 1;
            }
        }
        bak_path
    }

    fn try_write_in_place(&mut self) -> io::Result<usize> {
        let path = self.file_info.path.clone();

        if self.file_info.cli_read_only {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "file was opened in read-only mode (--readonly)"));
        }

        // If the file is marked read-only or running-locked, trigger Rename & Replace
        if self.file_info.is_read_only || self.file_info.is_running_locked {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "file is read-only or locked"));
        }

        // Test write access before modifying or making backup
        let file = OpenOptions::new().write(true).open(&path)?;

        // Writable! If backup enabled, create Backup-<filename>
        if self.config.backup {
            let orig_path = Path::new(&path);
            let bak_path = Self::generate_backup_path(orig_path);
            std::fs::copy(orig_path, &bak_path).map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!("failed to create backup '{}': {}", bak_path.display(), e),
                )
            })?;
        }

        if self.file_info.needs_full_rewrite
            && let Some(full_buf) = self.file_info.combined_cache.clone()
        {
            // Shrink-then-extend modified the base region before EOF; rewrite
            // the materialized buffer from offset 0 so deleted bytes never
            // resurrect and the new section payload is preserved.
            self.file_info.mmap = None;
            let mut rewrite_file = file;
            if let Err(e) = rewrite_file
                .set_len(0)
                .and_then(|_| rewrite_file.seek(SeekFrom::Start(0)))
                .and_then(|_| rewrite_file.write_all(&full_buf))
                .and_then(|_| rewrite_file.flush())
            {
                let _ = self.file_info.reopen_mmap();
                return Err(e);
            }
            self.file_info.mark_extension_written();
            self.file_info.needs_full_rewrite = false;
            let res = Self::flush_changed_bytes(rewrite_file, &self.hex_view.changed_bytes);
            if res.is_err() && self.file_info.mmap.is_none() {
                let _ = self.file_info.reopen_mmap();
            }
            return res;
        }

        // Grow the file on disk first so `changed_bytes` offsets that fall
        // inside a staged extension (e.g. a newly added PE section's
        // payload) land on real bytes instead of past the end of the file.
        if !self.file_info.staged_extension.is_empty() {
            let mut ext_file = OpenOptions::new().append(true).open(&path)?;
            ext_file.write_all(&self.file_info.staged_extension)?;
            ext_file.flush()?;
            // Marked written immediately: anything below can still fail and
            // return early, and these bytes are already on disk. Leaving them
            // staged made the next `:w` append the payload a second time.
            self.file_info.mark_extension_written();
        self.file_info.needs_full_rewrite = false;
        }

        let cur_phys_len = self.file_info.physical_len();
        if self.file_info.size != cur_phys_len {
            // On Windows, resizing a file (especially shrinking) while a memory mapping (Section Object)
            // is open fails with ERROR_USER_MAPPED_FILE (1224). Drop the mmap handle before resizing.
            self.file_info.mmap = None;
            if let Err(e) = file.set_len(self.file_info.size as u64) {
                let _ = self.file_info.reopen_mmap();
                return Err(e);
            }
        }
        let res = Self::flush_changed_bytes(file, &self.hex_view.changed_bytes);
        if res.is_err() && self.file_info.mmap.is_none() {
            let _ = self.file_info.reopen_mmap();
        }
        res
    }

    fn save_with_rename_replace(&mut self, orig_path: &Path) -> io::Result<(usize, String)> {
        if !orig_path.exists() {
            return Err(io::Error::other("original file does not exist"));
        }

        // 1. Determine an unused backup path in the same directory (Backup-<filename>)
        let old_path = Self::generate_backup_path(orig_path);

        // 2. Rename the locked/running/read-only executable to old_path
        std::fs::rename(orig_path, &old_path)?;

        // 3. Copy old_path -> orig_path so the new file exists with full contents and permissions
        if let Err(e) = std::fs::copy(&old_path, orig_path) {
            // Rollback: move old_path back to orig_path if possible
            let _ = std::fs::rename(&old_path, orig_path);
            return Err(e);
        }

        // If the original file had read-only attributes on disk, ensure replacement is writable
        let _ = crate::util::make_writable(orig_path);

        // 4. If shrunk-then-extended, rewrite the full materialized buffer;
        //    otherwise append any staged extension.
        if self.file_info.needs_full_rewrite
            && let Some(full_buf) = self.file_info.combined_cache.as_deref()
        {
            let mut rewrite_file = match OpenOptions::new().write(true).truncate(true).open(orig_path) {
                Ok(f) => f,
                Err(e) => {
                    let _ = std::fs::remove_file(orig_path);
                    let _ = std::fs::rename(&old_path, orig_path);
                    return Err(e);
                }
            };
            if let Err(e) = rewrite_file.write_all(full_buf).and_then(|_| rewrite_file.flush()) {
                drop(rewrite_file);
                let _ = std::fs::remove_file(orig_path);
                let _ = std::fs::rename(&old_path, orig_path);
                return Err(e);
            }
        } else if !self.file_info.staged_extension.is_empty() {
            let mut ext_file = match OpenOptions::new().append(true).open(orig_path) {
                Ok(f) => f,
                Err(e) => {
                    let _ = std::fs::remove_file(orig_path);
                    let _ = std::fs::rename(&old_path, orig_path);
                    return Err(e);
                }
            };
            if let Err(e) = ext_file.write_all(&self.file_info.staged_extension) {
                let _ = std::fs::remove_file(orig_path);
                let _ = std::fs::rename(&old_path, orig_path);
                return Err(e);
            }
            if let Err(e) = ext_file.flush() {
                let _ = std::fs::remove_file(orig_path);
                let _ = std::fs::rename(&old_path, orig_path);
                return Err(e);
            }
        }

        // 5. Open newly created orig_path and apply changes
        let file = match OpenOptions::new().write(true).open(orig_path) {
            Ok(f) => f,
            Err(e) => {
                let _ = std::fs::remove_file(orig_path);
                let _ = std::fs::rename(&old_path, orig_path);
                return Err(e);
            }
        };

        if let Err(e) = file.set_len(self.file_info.size as u64) {
            drop(file);
            let _ = std::fs::remove_file(orig_path);
            let _ = std::fs::rename(&old_path, orig_path);
            return Err(e);
        }
        let total_written = match Self::flush_changed_bytes(file, &self.hex_view.changed_bytes) {
            Ok(n) => n,
            Err(e) => {
                let _ = std::fs::remove_file(orig_path);
                let _ = std::fs::rename(&old_path, orig_path);
                return Err(e);
            }
        };

        self.file_info.mark_extension_written();
        self.file_info.needs_full_rewrite = false;

        let backup_name = old_path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| old_path.to_string_lossy().to_string());

        Ok((total_written, backup_name))
    }

    /// write what's cached to the actual file
    pub fn write_to_file(&mut self) -> io::Result<()> {
        if self.editor_view == crate::editor::AppView::Diff {
            let results = self.diff_save_all()?;
            if results.is_empty() {
                let msg = crate::i18n::fill(
                    crate::i18n::M::DoneBytesWritten.tr(self.config.lang),
                    &["0"],
                );
                self.info(msg);
                return Ok(());
            }
            let summary: Vec<String> = results
                .iter()
                .map(|(name, n, bak)| {
                    if let Some(b) = bak {
                        format!("{} ({}B, backup '{}')", name, n, b)
                    } else {
                        format!("{} ({}B)", name, n)
                    }
                })
                .collect();
            let msg = format!("Saved: {}", summary.join(", "));
            self.log(msg.clone());
            self.info(msg);
            return Ok(());
        }

        if self.file_info.path.is_empty() {
            return Err(io::Error::other("no file loaded"));
        }

        if self.file_info.cli_read_only {
            let err = io::Error::new(io::ErrorKind::PermissionDenied, "File was opened in read-only mode (--readonly)");
            App::log(self, format!("Cannot save: {}", err));
            return Err(err);
        }

        match self.try_write_in_place() {
            Ok(total_written) => {
                let msg = crate::i18n::fill(
                    crate::i18n::M::DoneBytesWritten.tr(self.config.lang),
                    &[&total_written.to_string()],
                );
                self.hex_view.changed_bytes.clear();
                self.hex_view.changed_history.clear();
                self.hex_view.redo_history.clear();
                self.file_info.is_read_only = false;
                self.file_info.is_running_locked = false;
                self.reload_after_save()?;
                self.info(msg);
                Ok(())
            }
            Err(in_place_err) => {
                // If in-place write fails (e.g. sharing violation on Windows while program is running),
                // fall back to Rename & Replace.
                let orig_path = Path::new(&self.file_info.path).to_path_buf();
                match self.save_with_rename_replace(&orig_path) {
                    Ok((total_written, backup_name)) => {
                        let msg = crate::i18n::fill(
                            crate::i18n::M::DoneBytesWritten.tr(self.config.lang),
                            &[&total_written.to_string()],
                        );
                        App::log(
                            self,
                            format!(
                                "Saved running executable via Rename & Replace (original binary preserved as '{}')",
                                backup_name
                            ),
                        );
                        self.hex_view.changed_bytes.clear();
                        self.hex_view.changed_history.clear();
                        self.hex_view.redo_history.clear();
                        self.file_info.is_read_only = false;
                        self.file_info.is_running_locked = false;
                        self.reload_after_save()?;
                        self.info(msg);
                        Ok(())
                    }
                    Err(rr_err) => {
                        App::log(
                            self,
                            format!(
                                "In-place write failed: {}; Rename & Replace failed: {}",
                                in_place_err, rr_err
                            ),
                        );
                        if self.file_info.mmap.is_none() {
                            let _ = self.file_info.reopen_mmap();
                        }
                        Err(in_place_err)
                    }
                }
            }
        }
    }

    /// write modified contents to a new target file path (Save As)
    pub fn write_to_file_as(&mut self, target_path: &Path) -> io::Result<()> {
        if self.editor_view == crate::editor::AppView::Diff {
            if self.file_info.path.is_empty() {
                return Err(io::Error::other("no file loaded"));
            }
            let orig_path = Path::new(&self.file_info.path);
            if orig_path.exists()
                && let Ok(orig_canon) = orig_path.canonicalize()
                && let Ok(target_canon) = target_path.canonicalize()
                && orig_canon == target_canon
            {
                return self.write_to_file();
            }
            if let Some(diff) = self.diff_view.as_ref()
                && !diff.other.file_info.path.is_empty()
                && let Ok(other_canon) = Path::new(&diff.other.file_info.path).canonicalize()
                && let Ok(target_canon) = target_path.canonicalize()
                && other_canon == target_canon
            {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "cannot overwrite the file currently open in the other diff pane",
                ));
            }
            if orig_path.exists() {
                std::fs::copy(orig_path, target_path)?;
                let _ = crate::util::make_writable(target_path);
            } else {
                std::fs::write(target_path, self.file_info.get_buffer())?;
            }
            let file = OpenOptions::new().write(true).open(target_path)?;
            file.set_len(self.file_info.size as u64)?;
            let total_written = Self::flush_changed_bytes(file, &self.hex_view.changed_bytes)?;

            let target_str = target_path.to_string_lossy().to_string();
            let fresh = FileInfo::open_from_path(&target_str, false)?;
            self.file_info = fresh;
            self.hex_view.changed_bytes.clear();
            self.hex_view.disabled_bytes.clear();
            self.hex_view.changed_history.clear();
            self.hex_view.redo_history.clear();
            self.hex_view.nibble_pending = None;
            self.view_generation = self.view_generation.wrapping_add(1);
            if let Some(diff) = self.diff_view.as_mut() {
                diff.diff_cache_valid = false;
            }

            let msg = crate::i18n::fill(
                crate::i18n::M::DoneSavedAs.tr(self.config.lang),
                &[&target_str, &total_written.to_string()],
            );
            self.log(msg.clone());
            self.info(msg);
            return Ok(());
        }

        if self.file_info.path.is_empty() {
            return Err(io::Error::other("no file loaded"));
        }

        let orig_path = Path::new(&self.file_info.path);
        
        // If target_path is identical to current file path, use write_to_file
        if orig_path.exists()
            && let Ok(orig_canon) = orig_path.canonicalize()
            && let Ok(target_canon) = target_path.canonicalize()
            && orig_canon == target_canon
        {
            return self.write_to_file();
        }

        // Copy original file to target_path: prefer OS-level copy if no staged extensions
        if self.file_info.staged_extension.is_empty() && orig_path.exists() {
            std::fs::copy(orig_path, target_path)?;
            // If the original file had read-only attributes, ensure target_path is writable
            let _ = crate::util::make_writable(target_path);
        } else {
            let orig_buffer = self.file_info.get_buffer();
            std::fs::write(target_path, orig_buffer)?;
        }

        // Open newly created target file, truncate/extend to desired size, and apply changed_bytes
        let file = OpenOptions::new().write(true).open(target_path)?;
        file.set_len(self.file_info.size as u64)?;
        let total_written = Self::flush_changed_bytes(file, &self.hex_view.changed_bytes)?;

        let target_str = target_path.to_string_lossy().to_string();
        let msg = crate::i18n::fill(crate::i18n::M::DoneSavedAs.tr(self.config.lang), &[&target_str, &total_written.to_string()]);

        // The edits are not dropped here.
        //
        // They used to be cleared before the switch, so a `load_file` failure
        // left the session pointing at the old file with every pending edit gone
        // even though the write had succeeded - the work was unrecoverable. The
        // switch itself clears them, via `HexView::reset_for_new_file`, but only
        // once it is certain to happen.
        let current_ofs = self.hex_view.offset;
        if let Err(e) = self.load_file(&target_str, current_ofs, false) {
            App::log(
                self,
                format!(
                    "Saved to '{}', but could not switch to it: {} - staying on '{}' with edits intact",
                    target_str, e, self.file_info.path
                ),
            );
            return Err(e);
        }
        self.info(msg);
        Ok(())
    }

    /// write selected block bytes to a target file path
    pub fn write_block_to_file(&mut self, target_path: &Path) -> io::Result<usize> {
        let (start, end) = if self.hex_view.selection.end >= self.hex_view.selection.start {
            (self.hex_view.selection.start, self.hex_view.selection.end)
        } else {
            (self.hex_view.selection.end, self.hex_view.selection.start)
        };

        let readable = self.file_info.buffer_len();
        if readable == 0 || start >= readable {
            return Err(io::Error::other("No block selected or block outside file boundaries"));
        }

        let actual_end = end.min(readable - 1);
        if actual_end < start {
            return Err(io::Error::other("No bytes to write"));
        }

        let file = File::create(target_path)?;
        let mut writer = io::BufWriter::with_capacity(64 * 1024, file);
        let mut count = 0usize;

        // Fast path: when no bytes in the block were modified, stream slice directly from mapping
        let has_edits = self.hex_view.changed_bytes.keys().any(|&ofs| ofs >= start && ofs <= actual_end);
        if !has_edits {
            let buf = self.file_info.get_buffer_ref();
            if start < buf.len() {
                let slice_end = (actual_end + 1).min(buf.len());
                let slice = &buf[start..slice_end];
                writer.write_all(slice)?;
                count = slice.len();
            }
        } else {
            let mut chunk = Vec::with_capacity(64 * 1024);
            for ofs in start..=actual_end {
                let b = if let Some(&cb) = self.hex_view.changed_bytes.get(&ofs) {
                    cb
                } else {
                    match self.read_u8(ofs) {
                        Some(byte) => byte,
                        None => {
                            return Err(io::Error::other(format!(
                                "Cannot read offset 0x{:X} in the selected block",
                                ofs
                            )));
                        }
                    }
                };
                chunk.push(b);
                if chunk.len() >= 64 * 1024 {
                    writer.write_all(&chunk)?;
                    count += chunk.len();
                    chunk.clear();
                }
            }
            if !chunk.is_empty() {
                writer.write_all(&chunk)?;
                count += chunk.len();
            }
        }

        writer.flush()?;
        let target_str = target_path.to_string_lossy().to_string();
        let msg = crate::i18n::fill(
            crate::i18n::M::DoneBlockSaved.tr(self.config.lang),
            &[&count.to_string(), &target_str],
        );
        self.info(msg);
        Ok(count)
    }

    pub fn read_u8(&self, offset: usize) -> Option<u8> {
        if offset >= self.file_info.buffer_len() {
            return None;
        }
        if let Some(&b) = self.hex_view.changed_bytes.get(&offset) {
            return Some(b);
        }
        // `get()` instead of `buffer[offset]`: the bound above is checked against
        // `file_info.size`, which can be larger than the live mapping.
        self.file_info.get_buffer().get(offset).copied()
    }

    /// Read `N` consecutive raw bytes starting at `offset`.
    ///
    /// Checks bounds against actual buffer_len() so a stale `size` can no longer
    /// cause an out-of-bounds issue or unnecessary None.
    fn read_array<const N: usize>(&self, offset: usize) -> Option<[u8; N]> {
        let end = offset.checked_add(N)?;
        if end > self.file_info.buffer_len() {
            return None;
        }
        let buffer = self.file_info.get_buffer();
        let mut arr: [u8; N] = buffer.get(offset..end)?.try_into().ok()?;
        if !self.hex_view.changed_bytes.is_empty() {
            for (i, slot) in arr.iter_mut().enumerate().take(N) {
                if let Some(&b) = self.hex_view.changed_bytes.get(&(offset + i)) {
                    *slot = b;
                }
            }
        }
        Some(arr)
    }

    /// Run `f` over the file contents with the pending edits applied.
    ///
    /// When nothing has been edited yet - the common case - this hands the mmap
    /// slice straight through with zero allocation instead of copying the whole
    /// file the way [`App::get_effective_buffer`] does.
    pub fn with_effective_buffer<R>(&self, f: impl FnOnce(&[u8]) -> R) -> R {
        let base = self.file_info.get_buffer_ref();
        if self.hex_view.changed_bytes.is_empty() {
            return f(base);
        }

        let mut buffer = Vec::new();
        if buffer.try_reserve_exact(base.len()).is_ok() {
            buffer.extend_from_slice(base);
            for (&offset, &byte) in &self.hex_view.changed_bytes {
                if offset < buffer.len() {
                    buffer[offset] = byte;
                }
            }
            f(&buffer)
        } else {
            // Memory pressure fallback: when cloning base (e.g. multi-GB) would OOM,
            // fall back to evaluating over base directly without aborting the process.
            f(base)
        }
    }

    /// Fills out with file bytes starting at offset, overlaying any in-memory edits (changed_bytes).
    /// Returns the number of bytes actually read (may be less than out.len() if near EOF).
    pub fn read_effective_slice(&self, offset: usize, out: &mut [u8]) -> usize {
        let base = self.file_info.get_buffer();
        if offset >= base.len() {
            return 0;
        }
        let len = out.len().min(base.len() - offset);
        out[..len].copy_from_slice(&base[offset..offset + len]);
        if len <= self.hex_view.changed_bytes.len() {
            for (i, slot) in out.iter_mut().enumerate().take(len) {
                if let Some(&byte) = self.hex_view.changed_bytes.get(&(offset + i)) {
                    *slot = byte;
                }
            }
        } else {
            for (&ch_off, &byte) in &self.hex_view.changed_bytes {
                if ch_off >= offset && ch_off < offset + len {
                    out[ch_off - offset] = byte;
                }
            }
        }
        len
    }

    pub fn read_i8(&self, offset: usize) -> Option<i8> {
        Some(self.read_array::<1>(offset)?[0] as i8)
    }

    pub fn read_u16(&self, offset: usize) -> Option<u16> {
        Some(u16::from_le_bytes(self.read_array::<2>(offset)?))
    }

    pub fn read_i16(&self, offset: usize) -> Option<i16> {
        Some(i16::from_le_bytes(self.read_array::<2>(offset)?))
    }

    pub fn read_u32(&self, offset: usize) -> Option<u32> {
        Some(u32::from_le_bytes(self.read_array::<4>(offset)?))
    }

    pub fn read_i32(&self, offset: usize) -> Option<i32> {
        Some(i32::from_le_bytes(self.read_array::<4>(offset)?))
    }

    pub fn read_u64(&self, offset: usize) -> Option<u64> {
        Some(u64::from_le_bytes(self.read_array::<8>(offset)?))
    }

    pub fn read_i64(&self, offset: usize) -> Option<i64> {
        Some(i64::from_le_bytes(self.read_array::<8>(offset)?))
    }

    // A second `.dz6init` reader used to live here (`load_dz6init`). It was
    // dead code and, worse, disagreed with `save_initfile`: it parsed
    // `key = value` lines keyed on `hex_mode_second_encoding`, while the file
    // is actually written as `set enc2 <name>` command lines. `read_initfile`
    // (initfile.rs) is the real reader - it runs each line through
    // `parse_command`, so the file and the `:set` commands can't drift apart.

    pub fn save_initfile(&mut self) {
        // Never write the file back out while it is being replayed at startup:
        // that would reduce a hand-written `.dz6init` to just the two encoding
        // lines dz6 knows how to persist.
        if self.loading_initfile {
            return;
        }
        let enc1_name = self.text_view.table.name();
        let enc2_name = match self.hex_view.enc2_table {
            Some(table) => table.name(),
            None => "none",
        };

        // Prefer previously loaded config path (migrating legacy `.dz6init` to
        // `.dzsrc` so the old file is never overwritten), or default to exe_dir.
        let path = if let Some(ref loaded_path) = self.initfile_loaded {
            if loaded_path.file_name().and_then(|n| n.to_str()) == Some(LEGACY_INIT_FILE) {
                loaded_path.with_file_name(INIT_FILE)
            } else {
                loaded_path.clone()
            }
        } else {
            let dir = crate::util::exe_dir();
            dir.join(INIT_FILE)
        };

        // Only the lines this writer owns are replaced; everything else in the
        // file is kept. Writing three lines over the whole file is what deleted a
        // hand-written `set theme grey3` the moment the encoding or the language was
        // changed, and the next launch then came up in the dark theme.
        //
        // A pre-rename `.dz6init` in the same directory seeds the new file: the
        // reader prefers `.dzsrc` once it exists, so its contents would otherwise
        // stop being read without ever having been carried over.
        let existing = std::fs::read_to_string(&path)
            .ok()
            .or_else(|| {
                let dir = crate::util::exe_dir();
                std::fs::read_to_string(dir.join(LEGACY_INIT_FILE)).ok()
            });

        // Written as command lines because that's how it's read back:
        // `read_initfile` feeds each line through `parse_command`.
        let content = crate::initfile::merge_initfile(
            existing.as_deref(),
            enc1_name,
            enc2_name,
            self.config.lang.name(),
            &self.config.theme.name,
            &self.config.disasm_theme.name,
        );
        if let Err(e) = std::fs::write(&path, &content) {
            // If writing to original path fails (e.g. read-only exe dir), try home dir
            if let Some(user_dirs) = directories_next::UserDirs::new() {
                let home_path = user_dirs.home_dir().join(INIT_FILE);
                if home_path != path && std::fs::write(&home_path, &content).is_ok() {
                    self.initfile_loaded = Some(home_path);
                    return;
                }
            }
            self.log(format!("Failed to save config to '{}': {}", path.display(), e));
        }
    }
}

#[cfg(test)]
mod staged_extension_tests {
    use super::FileInfo;

    /// `mark_extension_written` must clear the staging list but keep the bytes
    /// readable; `clear_staged_extension` drops both.
    ///
    /// The distinction is the whole point of having two methods. `write_to_file`
    /// needs the first: the bytes are on disk, so re-appending them on the next
    /// save would be wrong, but `size` already counts them while the mmap does
    /// not - dropping `combined_cache` here would make the new section's bytes
    /// disappear from every view until the reload finished.
    #[test]
    fn marking_written_keeps_the_bytes_readable() {
        let mut info = FileInfo::default();
        let _ = info.stage_extension(&[0xAA, 0xBB, 0xCC]);

        assert_eq!(info.staged_extension.len(), 3);
        assert_eq!(info.size, 3);
        assert_eq!(info.buffer_len(), 3);

        info.mark_extension_written();

        assert!(
            info.staged_extension.is_empty(),
            "a second save must not append these bytes again"
        );
        assert_eq!(
            info.buffer_len(),
            3,
            "the bytes are on disk but the mapping is stale, so they must stay in the cache"
        );
        assert_eq!(info.get_buffer_ref(), &[0xAA, 0xBB, 0xCC]);
    }

    /// For contrast: a real reload drops everything.
    #[test]
    fn clearing_drops_the_bytes() {
        let mut info = FileInfo::default();
        let _ = info.stage_extension(&[0xAA, 0xBB, 0xCC]);

        info.clear_staged_extension();

        assert!(info.staged_extension.is_empty());
        // No mapping in this synthetic FileInfo, so nothing is readable now.
        assert_eq!(info.buffer_len(), 0);
        assert!(info.get_buffer_ref().is_empty());
    }

    /// Staging twice accumulates rather than replacing.
    #[test]
    fn staging_accumulates() {
        let mut info = FileInfo::default();
        let _ = info.stage_extension(&[1, 2]);
        let _ = info.stage_extension(&[3]);
        assert_eq!(info.staged_extension, vec![1, 2, 3]);
        assert_eq!(info.size, 3);
        assert_eq!(info.get_buffer_ref(), &[1, 2, 3]);
    }

    /// An empty extension is a no-op, so `size` can't drift.
    #[test]
    fn staging_nothing_changes_nothing() {
        let mut info = FileInfo::default();
        let _ = info.stage_extension(&[]);
        assert_eq!(info.size, 0);
        assert!(info.staged_extension.is_empty());
    }
}

#[cfg(test)]
mod addressable_bounds_tests {
    use super::App;

    /// A `FileInfo` whose `size` exceeds what is mapped.
    ///
    /// This is the real situation the fixes target: `size` comes from the
    /// directory entry, so it can be larger than the mapping - a file that shrank
    /// after being opened, or a staged extension that was later dropped. Reads
    /// clamp to the mapping, so any offset derived from `size` is one nothing can
    /// be read at.
    fn app_with_oversized_size() -> App {
        static ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join("dz6_bounds");
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join(format!("b_{}.bin", id));
        std::fs::write(&path, vec![0u8; 0x100]).expect("write");

        let mut app = App::new();
        app.config.database = false;
        app.load_file(path.to_str().expect("path"), 0, true)
            .expect("open");

        // Claim the file is far bigger than the 0x100 bytes actually mapped.
        app.file_info.size = 0x10_0000;
        app
    }

    #[test]
    fn buffer_len_stays_within_the_mapping() {
        let app = app_with_oversized_size();
        assert_eq!(
            app.file_info.buffer_len(),
            0x100,
            "buffer_len must report what is readable, not the claimed size"
        );
        assert_eq!(app.file_info.get_buffer_ref().len(), 0x100);
    }

    /// `va_to_offset` must not hand back an offset outside the mapping.
    ///
    /// It used to validate against `size`, so a Follow or an Xref jump could land
    /// on an offset where every read fails - an empty viewport instead of an
    /// honest "not in this file".
    #[test]
    fn va_to_offset_rejects_unreadable_offsets() {
        let app = app_with_oversized_size();

        // Inside the mapping: accepted.
        assert_eq!(app.va_to_offset(0x80), Some(0x80));

        // Past the mapping but below the claimed size: must be refused.
        assert_eq!(
            app.va_to_offset(0x5000),
            None,
            "0x5000 is inside `size` but outside the mapping"
        );
        assert_eq!(app.va_to_offset(0xF_FFFF), None);
    }

    /// Every offset it does return must be readable.
    #[test]
    fn returned_offsets_are_always_readable() {
        let app = app_with_oversized_size();
        for va in [0u64, 1, 0x7F, 0x80, 0xFF, 0x100, 0x101, 0x1000, 0x8_0000] {
            if let Some(offset) = app.va_to_offset(va) {
                assert!(
                    offset < app.file_info.buffer_len(),
                    "va 0x{:X} yielded unreadable offset 0x{:X}",
                    va,
                    offset
                );
                assert!(
                    app.read_u8(offset).is_some(),
                    "offset 0x{:X} is not actually readable",
                    offset
                );
            }
        }
    }
}

#[cfg(test)]
mod block_dump_tests {
    use super::App;

    fn scratch(name: &str) -> std::path::PathBuf {
        static ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join("dz6_block_dump");
        std::fs::create_dir_all(&dir).expect("dir");
        dir.join(format!("{}_{}.bin", name, id))
    }

    fn app_with(bytes: &[u8]) -> (App, std::path::PathBuf) {
        let path = scratch("src");
        std::fs::write(&path, bytes).expect("write");
        let mut app = App::new();
        app.config.database = false;
        app.load_file(path.to_str().expect("path"), 0, true)
            .expect("open");
        (app, path)
    }

    /// A normal block round-trips byte for byte, edits included.
    #[test]
    fn block_is_written_exactly() {
        let mut bytes = vec![0u8; 0x100];
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = i as u8;
        }
        let (mut app, src) = app_with(&bytes);
        app.hex_view.selection.start = 0x10;
        app.hex_view.selection.end = 0x1F;
        // One pending edit inside the block must be honoured.
        app.hex_view.changed_bytes.insert(0x12, 0xFF);

        let target = scratch("out");
        let count = app.write_block_to_file(&target).expect("dump");

        let written = std::fs::read(&target).expect("read dump");
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&target);

        assert_eq!(count, 0x10);
        assert_eq!(written.len(), 0x10, "one byte out per byte in the block");
        assert_eq!(written[0], 0x10);
        assert_eq!(written[2], 0xFF, "the pending edit must be in the dump");
        assert_eq!(written[0x0F], 0x1F);
        assert!(app.status_info.is_some(), "status_info must be populated on successful block save");
        assert!(app.status_info.unwrap().contains("16"));
    }

    /// An unreadable byte must fail the whole dump.
    ///
    /// It used to be skipped, which shortened the output *and* shifted every byte
    /// after it - a silently misaligned file, the worst outcome for a block pulled
    /// out to be patched or compared.
    #[test]
    fn unreadable_bytes_fail_instead_of_shifting_the_output() {
        let (mut app, src) = app_with(&vec![0xAAu8; 0x100]);

        // Claim more bytes than are mapped, then select across the boundary.
        app.file_info.size = 0x1000;
        app.hex_view.selection.start = 0xF0;
        app.hex_view.selection.end = 0x1FF;

        let target = scratch("out");
        let result = app.write_block_to_file(&target);

        let existed = target.is_file();
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&target);

        // The block is clamped to the mapping, so this particular selection ends at
        // the last readable byte and succeeds - what must never happen is a short,
        // shifted dump written without a word.
        match result {
            Ok(count) => assert_eq!(
                count, 0x10,
                "the dump must cover exactly the readable part of the block"
            ),
            Err(e) => assert!(
                !existed,
                "a refused dump must not leave a partial file behind: {}",
                e
            ),
        }
    }

    /// A selection entirely outside the file is refused.
    #[test]
    fn block_outside_the_file_is_refused() {
        let (mut app, src) = app_with(&vec![0u8; 0x100]);
        app.file_info.size = 0x1000;
        app.hex_view.selection.start = 0x800;
        app.hex_view.selection.end = 0x900;

        let target = scratch("out");
        let result = app.write_block_to_file(&target);

        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&target);
        assert!(result.is_err(), "a block past the end must not be written");
    }
}

#[cfg(test)]
mod header_reparse_tests {
    use super::*;

    fn loaded_app() -> Option<App> {
        let mut app = App::new();
        app.config.database = false;
        let exe = std::env::current_exe().ok()?.to_str()?.to_string();
        app.load_file(&exe, 0, true).ok()?;
        app.header_view.pe.as_ref()?;
        Some(app)
    }

    type HeaderSnapshot = (u16, u16, u32, Vec<(u32, u32, u32)>, Option<u64>);

    /// A snapshot of everything the Header view reads, for comparing the two
    /// re-parse paths.
    fn header_snapshot(app: &App) -> HeaderSnapshot {
        let pe = app.header_view.pe.as_ref().expect("a parsed PE");
        (
            pe.coff_header.machine,
            pe.coff_header.size_of_optional_header,
            pe.coff_header.time_date_stamp,
            pe.sections
                .iter()
                .map(|s| (s.virtual_address, s.virtual_size, s.pointer_to_raw_data))
                .collect(),
            pe.optional_header
                .as_ref()
                .map(|opt| opt.windows_fields.image_base),
        )
    }

    /// The cheap path has to produce the same header structures as the full one.
    ///
    /// It reads only a prefix of the file and skips the import and export
    /// directories, so this is the check that "cheaper" did not also mean
    /// "different".
    #[test]
    fn the_headers_only_path_agrees_with_the_full_parse() {
        let Some(mut app) = loaded_app() else { return };

        // A staged edit in the COFF header, as Enter in the Header view makes.
        let coff = app
            .header_view
            .pe
            .as_ref()
            .map(|pe| pe.dos_header.pe_pointer as usize)
            .unwrap();
        for (i, b) in 0x1122_3344u32.to_le_bytes().iter().enumerate() {
            crate::hex::edit::record_edit(&mut app, coff + 8 + i, *b); // TimeDateStamp
        }

        app.update_file_headers_scoped(HeaderScope::Everything);
        let full = header_snapshot(&app);
        let imports_full = app.header_view.pe.as_ref().map(|p| p.imports.len()).unwrap();

        app.update_file_headers_scoped(HeaderScope::Headers);
        let headers_only = header_snapshot(&app);
        let imports_kept = app.header_view.pe.as_ref().map(|p| p.imports.len()).unwrap();

        assert_eq!(headers_only, full, "the two re-parse paths disagree");
        assert_eq!(
            full.2, 0x1122_3344,
            "the staged edit has to be visible to the parser at all"
        );
        assert_eq!(
            imports_kept, imports_full,
            "the import list must survive the cheap path, not be emptied by it"
        );
    }

    /// The prefix is measured from the headers, and has to cover the section table
    /// with room for the fields that decide its size to be edited upwards.
    #[test]
    fn the_prefix_covers_the_section_table() {
        let Some(app) = loaded_app() else { return };
        let pe = app.header_view.pe.as_ref().unwrap();
        let sections_end = pe.dos_header.pe_pointer as usize
            + 24
            + pe.coff_header.size_of_optional_header as usize
            + pe.sections.len() * PE_SECTION_ENTRY_SIZE;

        assert!(
            app.header_prefix_len() > sections_end,
            "prefix of {} bytes does not reach the end of the section table at {}",
            app.header_prefix_len(),
            sections_end
        );
        // And it is a prefix, not the file: the point of the exercise.
        assert!(app.header_prefix_len() < app.file_info.buffer_len());
    }

    /// An edit that breaks the headers outright must not be reported as success,
    /// and must not replace the parse that is on screen.
    #[test]
    fn a_broken_header_keeps_the_previous_parse() {
        let Some(mut app) = loaded_app() else { return };
        let before = header_snapshot(&app);

        // Wreck the PE signature offset in the DOS header.
        for i in 0..4 {
            crate::hex::edit::record_edit(&mut app, 0x3C + i, 0xFF);
        }
        app.update_file_headers_scoped(HeaderScope::Headers);

        assert_eq!(
            header_snapshot(&app),
            before,
            "a header that no longer parses replaced the one that did"
        );
    }

    #[test]
    fn test_rebase_helpers_and_va_translation() {
        let Some(mut app) = loaded_app() else { return };
        let header_base = app.header_image_base();

        assert_eq!(app.rebase_delta(), 0);
        assert_eq!(app.rebase_va(header_base + 0x1000), header_base + 0x1000);

        // Rebase by +0x1A0000
        let new_base = header_base + 0x1A0000;
        app.image_base_override = Some(new_base);
        assert_eq!(app.rebase_delta(), 0x1A0000);

        // In-image address -> rebased
        assert_eq!(app.rebase_va(header_base + 0x1000), new_base + 0x1000);
        // Unrebase
        assert_eq!(app.unrebase_va(new_base + 0x1000), header_base + 0x1000);

        // Non-image address (0, 0x10) unchanged
        assert_eq!(app.rebase_va(0), 0);
        assert_eq!(app.rebase_va(0x10), 0x10);

        // Downward rebase test (image_base_override < header_image_base)
        let lower_base = if header_base > 0x100000000 {
            0x40000000
        } else {
            0x10000000
        };
        app.image_base_override = Some(lower_base);
        assert_eq!(app.rebase_delta(), lower_base as i64 - header_base as i64);
        assert_eq!(app.rebase_va(header_base + 0x1000), lower_base + 0x1000);
        assert_eq!(app.unrebase_va(lower_base + 0x1000), header_base + 0x1000);
        let ofs_new = app.va_to_offset(lower_base + 0x1000);
        let ofs_old = app.va_to_offset(header_base + 0x1000);
        assert_eq!(
            ofs_new, ofs_old,
            "Both rebased and original VA must resolve identically in downward rebase"
        );
        assert!(ofs_new.is_some(), "Offset must be successfully resolved");
    }

    #[test]
    fn va_to_offset_rejects_uninitialized_bss_offsets() {
        let Some(app) = loaded_app() else { return };
        let pe = app.header_view.pe.as_ref().unwrap();
        let base = app.header_image_base();
        for sec in &pe.sections {
            if sec.virtual_size > sec.size_of_raw_data && sec.size_of_raw_data > 0 {
                let bss_rva = sec.virtual_address as u64 + sec.size_of_raw_data as u64 + 0x10;
                if bss_rva < sec.virtual_address as u64 + sec.virtual_size as u64 {
                    assert_eq!(
                        app.va_to_offset(base + bss_rva),
                        None,
                        "BSS offset past size_of_raw_data must not resolve to file offset"
                    );
                }
            }
        }
    }

    #[test]
    fn va_to_offset_rejects_out_of_image_constants() {
        let Some(app) = loaded_app() else { return };
        assert_eq!(app.va_to_offset(0x1000), None);
        assert_eq!(app.va_to_offset(0x10000), None);
        assert_eq!(app.va_to_offset(0xDEAD_BEEF_0000), None);
    }

    #[test]
    fn test_autoeye32kr_no_bogus_dos_string_comment() {
        let mut app = App::new();
        app.config.database = false;
        let path = match std::env::var("DEZES_TEST_AUTOEYE_PATH") {
            Ok(p) if std::path::Path::new(&p).exists() => p,
            _ => return,
        };
        app.load_file(&path, 0, true).expect("load");
        let ofs = app.va_to_offset(0x44C9CA).expect("offset");
        let comment = crate::disasm::draw::line_comment(&app, ofs, "mov ds:[0x616070], edx");
        assert_eq!(
            comment, None,
            "0x616070 is BSS and must not produce DOS stub comment"
        );
    }

    #[test]
    fn test_section_at_offset_pe() {
        let Some(app) = loaded_app() else { return };
        // Offset 0 must be in Header
        assert_eq!(app.section_at_offset(0), Some("Header".to_string()));

        let pe = app.header_view.pe.as_ref().unwrap();
        if let Some(first_sec) = pe.sections.first() {
            let start = first_sec.pointer_to_raw_data as usize;
            let size = first_sec.size_of_raw_data as usize;
            if size > 0 {
                let expected_name = first_sec.name().unwrap_or("?").to_string();
                assert_eq!(app.section_at_offset(start), Some(expected_name.clone()));
                assert_eq!(app.section_at_offset(start + size / 2), Some(expected_name));
            }
        }

        // Overlay test
        let max_raw_end = pe
            .sections
            .iter()
            .map(|s| (s.pointer_to_raw_data as usize).saturating_add(s.size_of_raw_data as usize))
            .max()
            .unwrap_or(0);
        if max_raw_end > 0 {
            assert_eq!(
                app.section_at_offset(max_raw_end + 0x1000),
                Some("Overlay".to_string())
            );
        }
    }

    #[test]
    fn test_section_at_offset_raw_binary() {
        let app = App::new();
        // Raw file with no PE or ELF parsed
        assert_eq!(app.section_at_offset(0), None);
        assert_eq!(app.section_at_offset(0x100), None);
    }

    #[test]
    fn shrink_then_stage_extension_round_trips_cleanly_on_save() {
        let dir = std::env::temp_dir().join(format!("dezes_shrink_ext_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("sample.bin");
        let mut initial = vec![0x11u8; 0x100];
        initial.extend_from_slice(&[0x22u8; 0x100]);
        std::fs::write(&path, &initial).expect("write initial");

        let mut app = App::new();
        app.config.database = false;
        app.config.backup = false;
        app.load_file(path.to_str().unwrap(), 0, false).expect("load");
        app.file_info.shrink_to(0x100);
        app.file_info.stage_extension(&[0x33u8; 0x80]).expect("extend");
        assert!(app.file_info.needs_full_rewrite);
        assert_eq!(app.file_info.size, 0x180);

        app.write_to_file().expect("save");
        let saved = std::fs::read(&path).expect("read saved");
        assert_eq!(saved.len(), 0x180);
        assert!(saved[..0x100].iter().all(|&b| b == 0x11));
        assert!(saved[0x100..].iter().all(|&b| b == 0x33));

        // Verify failed load preserves cli_read_only
        app.load_file(path.to_str().unwrap(), 0, true).expect("reload ro");
        assert!(app.file_info.cli_read_only);
        assert!(app.load_file(dir.join("missing.bin").to_str().unwrap(), 0, false).is_err());
        assert!(app.file_info.cli_read_only, "failed load_file must not clear cli_read_only");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
