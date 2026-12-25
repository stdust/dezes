pub mod draw;
pub mod events;

use std::collections::HashMap;
use std::io;
use std::path::Path;

use ratatui::layout::Rect;

use crate::app::{App, FileInfo};
use crate::editor::{AppView, EditingTarget, UIState};
use crate::hex::{
    blocks::ColoredBlock,
    bookmark::Bookmark,
    comment::Comment,
    search::Search,
    selection::Selection,
};

/// Chunk size used for fast slice-equality scanning during F3 / Shift+F3 diff navigation.
const DIFF_SCAN_CHUNK: usize = 16 * 1024;
/// Upper bound on cached contiguous diff blocks so pathological huge random files stay bounded in memory.
const MAX_DIFF_BLOCKS: usize = 500_000;

#[derive(Debug, Copy, Clone, PartialEq, Eq, Default)]
pub enum DiffPaneId {
    #[default]
    Top,
    Bottom,
}

/// Stored state of the *inactive* pane in Diff Mode.
///
/// The *active* pane lives directly in `App::file_info`, `App::hex_view`, and
/// `DiffView::active_page_start`, so every existing Hex View tool (`Ctrl+K` Modify Block,
/// `Ctrl+E` Edit Data, `Ctrl+B` Find Pattern, `Ctrl+H` Replace Pattern, `Ctrl+P` Patches,
/// `F6` Strings + in-place String Edit, `Shift+Arrows` / `[` `]` selection, `:wb`, `;`
/// comments, `Alt+M` colored blocks, `Alt+H` byte highlights, `Ctrl+D`/`Alt+B` bookmarks)
/// operates natively on the active pane with zero duplication.
pub struct DiffPane {
    pub file_info: FileInfo,
    pub page_start: usize,
    pub offset: usize,
    pub changed_bytes: HashMap<usize, u8>,
    pub disabled_bytes: HashMap<usize, u8>,
    pub changed_history: Vec<usize>,
    pub redo_history: Vec<(usize, u8)>,
    pub nibble_pending: Option<usize>,
    pub selection: Selection,
    pub shift_anchor: Option<usize>,
    pub selection_target: EditingTarget,
    pub search: Search,
    pub blocks: Vec<ColoredBlock>,
    pub comments: HashMap<usize, String>,
    pub comment_name_list: Vec<Comment>,
    pub bookmarks: Vec<Bookmark>,
}

impl DiffPane {
    pub fn open(filepath: &str, initial_offset: usize, read_only: bool) -> io::Result<Self> {
        let file_info = FileInfo::open_from_path(filepath, read_only)?;
        let clamped_offset = if file_info.buffer_len() == 0 {
            0
        } else {
            initial_offset.min(file_info.buffer_len() - 1)
        };
        Ok(Self {
            file_info,
            page_start: 0,
            offset: clamped_offset,
            changed_bytes: HashMap::new(),
            disabled_bytes: HashMap::new(),
            changed_history: Vec::new(),
            redo_history: Vec::new(),
            nibble_pending: None,
            selection: Selection::default(),
            shift_anchor: None,
            selection_target: EditingTarget::Hex,
            search: Search::default(),
            blocks: Vec::new(),
            comments: HashMap::new(),
            comment_name_list: Vec::new(),
            bookmarks: Vec::new(),
        })
    }

    pub fn reload(&mut self) -> io::Result<()> {
        let path = self.file_info.path.clone();
        let ro = self.file_info.cli_read_only;
        if path.is_empty() {
            return Ok(());
        }
        self.file_info = FileInfo::open_from_path(&path, ro)?;
        self.changed_bytes.clear();
        self.disabled_bytes.clear();
        self.changed_history.clear();
        self.redo_history.clear();
        self.nibble_pending = None;
        self.selection.clear();
        self.shift_anchor = None;
        self.search = Search::default();
        let len = self.buffer_len();
        if len == 0 {
            self.offset = 0;
            self.page_start = 0;
        } else {
            let last = len - 1;
            if self.offset > last {
                self.offset = last;
            }
            if self.page_start > last {
                self.page_start = last;
            }
        }
        Ok(())
    }

    #[inline]
    pub fn buffer_len(&self) -> usize {
        self.file_info.buffer_len()
    }

    #[inline]
    pub fn is_dirty(&self) -> bool {
        !self.changed_bytes.is_empty()
    }

    pub fn save(&mut self, backup: bool) -> io::Result<(usize, Option<String>)> {
        if self.file_info.path.is_empty() {
            return Err(io::Error::other("no file loaded"));
        }
        if self.file_info.cli_read_only {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "{}: file was opened in read-only mode (--readonly)",
                    self.file_info.name
                ),
            ));
        }

        let (total_written, backup_used) =
            App::save_file_with_edits(&mut self.file_info, &self.changed_bytes, backup)?;

        self.changed_bytes.clear();
        self.disabled_bytes.clear();
        self.changed_history.clear();
        self.redo_history.clear();
        self.nibble_pending = None;
        self.file_info.is_read_only = false;
        self.file_info.is_running_locked = false;

        let meta = Path::new(&self.file_info.path).metadata()?;
        self.file_info.size = meta.len() as usize;
        self.file_info.reopen_mmap()?;

        Ok((total_written, backup_used))
    }
}

/// Borrowed read-only view of either pane (Top or Bottom) for rendering and diff scanning.
pub struct PaneSnapshot<'a> {
    pub file_info: &'a FileInfo,
    pub page_start: usize,
    pub offset: usize,
    pub changed_bytes: &'a HashMap<usize, u8>,
    pub selection: &'a Selection,
    pub search: &'a Search,
    pub blocks: &'a [ColoredBlock],
    pub comments: &'a HashMap<usize, String>,
    pub is_active: bool,
    pub selection_active: bool,
}

impl<'a> PaneSnapshot<'a> {
    #[inline]
    pub fn buffer_len(&self) -> usize {
        self.file_info.buffer_len()
    }

    #[inline]
    pub fn effective_byte(&self, offset: usize) -> Option<u8> {
        if offset >= self.buffer_len() {
            return None;
        }
        if let Some(&b) = self.changed_bytes.get(&offset) {
            return Some(b);
        }
        self.file_info.get_buffer_ref().get(offset).copied()
    }

    #[inline]
    pub fn is_dirty(&self) -> bool {
        !self.changed_bytes.is_empty()
    }

    #[inline]
    pub fn in_match(&self, offset: usize) -> bool {
        let len = self.search.match_len;
        if len == 0 || self.search.matches.is_empty() {
            return false;
        }
        let idx = self.search.matches.partition_point(|&m| m <= offset);
        if idx == 0 {
            return false;
        }
        let m = self.search.matches[idx - 1];
        offset < m.saturating_add(len)
    }

    fn has_change_in_range(&self, start: usize, end: usize) -> bool {
        if self.changed_bytes.is_empty() {
            return false;
        }
        self.changed_bytes.keys().any(|&k| k >= start && k < end)
    }
}

pub struct DiffView {
    pub active_pane: DiffPaneId,
    pub active_page_start: usize,
    pub other: DiffPane,
    /// Number of visible data rows per pane (updated on draw).
    pub pane_rows: usize,
    pub top_content_area: Rect,
    pub bottom_content_area: Rect,
    /// Cached start positions (along the aligned comparison stream) of contiguous diff blocks.
    pub diff_block_starts: Vec<usize>,
    pub diff_cache_valid: bool,
    pub diff_cache_gen: u64,
    pub diff_cache_shift: isize,
    pub diff_cache_truncated: bool,
}

impl App {
    /// Opens two files side-by-side (top/bottom) in binary diff & edit mode.
    /// Top pane is loaded into `App::file_info` + `App::hex_view`; Bottom pane lives in `diff.other`.
    pub fn load_diff_files(
        &mut self,
        path1: &str,
        path2: &str,
        initial_offset: usize,
        read_only: bool,
    ) -> io::Result<()> {
        let top_fi = FileInfo::open_from_path(path1, read_only)?;
        let mut bot_pane = DiffPane::open(path2, initial_offset, read_only)?;

        let bpl = self.config.hex_mode_bytes_per_line.max(1);
        let max_last = top_fi
            .buffer_len()
            .max(bot_pane.buffer_len())
            .saturating_sub(1);
        let start_ofs = initial_offset.min(max_last);
        let page_start = (start_ofs / bpl) * bpl;

        self.persist_annotations();
        self.file_info = top_fi;
        self.strings.clear();
        self.last_result = None;
        self.result_return = None;
        self.disasm_selection_anchor = None;
        self.header_view.pe = None;
        self.header_view.elf = None;
        self.import_labels.clear();
        self.image_base_override = None;
        self.config.bitness_override = None;

        self.hex_view.reset_for_new_file();
        self.hex_view.offset = start_ofs;
        self.hex_view.editing_target = EditingTarget::Hex;
        self.hex_view.editing_hex = true;
        self.reader.page_start = page_start;

        bot_pane.offset = start_ofs;
        bot_pane.page_start = page_start;

        self.log(format!(
            "Diff opened: top='{}' ({} bytes), bottom='{}' ({} bytes)",
            self.file_info.name,
            self.file_info.size,
            bot_pane.file_info.name,
            bot_pane.file_info.size
        ));

        self.diff_view = Some(DiffView {
            active_pane: DiffPaneId::Top,
            active_page_start: page_start,
            other: bot_pane,
            pane_rows: 10,
            top_content_area: Rect::default(),
            bottom_content_area: Rect::default(),
            diff_block_starts: Vec::new(),
            diff_cache_valid: false,
            diff_cache_gen: 0,
            diff_cache_shift: 0,
            diff_cache_truncated: false,
        });
        self.editor_view = AppView::Diff;
        self.prev_editor_view = AppView::Diff;
        self.last_primary_view = AppView::Diff;
        self.state = UIState::Normal;
        self.dialog_renderer = None;
        self.dialog_2nd_renderer = None;
        self.view_generation = self.view_generation.wrapping_add(1);
        self.bump_file_generation();
        Ok(())
    }

    /// Enters dual-file Diff Mode comparing the currently loaded file with `second_path`,
    /// preserving the current file's pending edits, offset, and annotations as the Top (active) pane.
    /// If already in Diff Mode, replaces the inactive pane with `second_path`.
    pub fn open_compare_with_file(&mut self, second_path: &str) -> io::Result<()> {
        let bpl = self.config.hex_mode_bytes_per_line.max(1);
        let cur_ofs = self.hex_view.offset;
        let page_start = (cur_ofs / bpl) * bpl;

        let mut other_pane = DiffPane::open(second_path, cur_ofs, self.file_info.cli_read_only)?;
        other_pane.offset = cur_ofs;
        other_pane.page_start = page_start;

        if self.editor_view == AppView::Diff
            && let Some(diff) = self.diff_view.as_mut()
        {
            let other_name = other_pane.file_info.name.clone();
            let other_size = other_pane.file_info.size;
            diff.other = other_pane;
            diff.active_page_start = page_start;
            diff.diff_cache_valid = false;
            diff.diff_block_starts.clear();
            self.reader.page_start = page_start;
            self.view_generation = self.view_generation.wrapping_add(1);
            self.log(format!(
                "Diff updated: active='{}' ({} bytes), other='{}' ({} bytes)",
                self.file_info.name,
                self.file_info.size,
                other_name,
                other_size
            ));
            return Ok(());
        }

        self.reader.page_start = page_start;
        let other_name = other_pane.file_info.name.clone();
        let other_size = other_pane.file_info.size;

        self.diff_view = Some(DiffView {
            active_pane: DiffPaneId::Top,
            active_page_start: page_start,
            other: other_pane,
            pane_rows: 10,
            top_content_area: Rect::default(),
            bottom_content_area: Rect::default(),
            diff_block_starts: Vec::new(),
            diff_cache_valid: false,
            diff_cache_gen: 0,
            diff_cache_shift: 0,
            diff_cache_truncated: false,
        });
        self.editor_view = AppView::Diff;
        self.prev_editor_view = AppView::Diff;
        self.last_primary_view = AppView::Diff;
        self.state = UIState::Normal;
        self.dialog_renderer = None;
        self.dialog_2nd_renderer = None;
        self.view_generation = self.view_generation.wrapping_add(1);

        self.log(format!(
            "Diff opened: top='{}' ({} bytes), bottom='{}' ({} bytes)",
            self.file_info.name, self.file_info.size, other_name, other_size
        ));
        Ok(())
    }

    /// Closes `pane_to_close` (`Top` via `Ctrl+[`, `Bottom` via `Ctrl+]`) and returns to
    /// single-pane Hex View with the surviving file, keeping its pending edits and offset intact.
    pub fn diff_close_pane(&mut self, pane_to_close: DiffPaneId) {
        if self.diff_view.is_none() {
            return;
        }
        let keep_pane = match pane_to_close {
            DiffPaneId::Top => DiffPaneId::Bottom,
            DiffPaneId::Bottom => DiffPaneId::Top,
        };

        self.diff_set_active_pane(keep_pane);
        self.diff_view = None;

        // Scrub Diff entries from jump history so Alt/Ctrl+Left cannot land on
        // a dead "No diff files loaded." screen.
        self.hex_view
            .jump_history_back
            .retain(|(_, v)| *v != AppView::Diff);
        self.hex_view
            .jump_history_forward
            .retain(|(_, v)| *v != AppView::Diff);

        self.editor_view = AppView::Hex;
        self.prev_editor_view = AppView::Hex;
        self.last_primary_view = AppView::Hex;
        self.state = UIState::Normal;
        self.dialog_renderer = None;
        self.dialog_2nd_renderer = None;
        self.hex_view.nibble_pending = None;

        self.header_view.pe = None;
        self.header_view.elf = None;
        self.file_info.r#type = "";
        self.import_labels.clear();
        self.image_base_override = None;
        self.config.bitness_override = None;

        if self.file_info.size > 0 {
            self.id_file();
        }
        if let Some(pe) = self.header_view.pe.as_ref() {
            let base = self.get_image_base();
            self.import_labels = crate::disasm::imports::build_labels(pe, base);
        }

        let max_ofs = self.file_info.buffer_len().saturating_sub(1);
        let target_ofs = self.hex_view.offset.min(max_ofs);
        let bpl = self.config.hex_mode_bytes_per_line.max(1);
        self.reader.page_start = (target_ofs / bpl) * bpl;
        self.hex_view.offset = target_ofs;
        self.align_page_for_view();
        if self.file_info.buffer_len() > 0 {
            self.goto_with_history(target_ofs, false);
        }

        self.view_generation = self.view_generation.wrapping_add(1);
        self.bump_file_generation();

        let template = match pane_to_close {
            DiffPaneId::Top => crate::i18n::M::DiffClosedTop.tr(self.config.lang),
            DiffPaneId::Bottom => crate::i18n::M::DiffClosedBot.tr(self.config.lang),
        };
        let msg = crate::i18n::fill(template, &[&self.file_info.name]);
        self.log(msg.clone());
        self.info(msg);
    }

    /// Borrowed snapshot of `pane_id` (`Top` or `Bottom`) for rendering or comparison.
    pub fn diff_pane_snapshot(&self, pane_id: DiffPaneId) -> Option<PaneSnapshot<'_>> {
        let diff = self.diff_view.as_ref()?;
        if diff.active_pane == pane_id {
            let sel_active = self.state == UIState::HexSelection
                || self.hex_view.selection.start != self.hex_view.selection.end;
            Some(PaneSnapshot {
                file_info: &self.file_info,
                page_start: diff.active_page_start,
                offset: self.hex_view.offset,
                changed_bytes: &self.hex_view.changed_bytes,
                selection: &self.hex_view.selection,
                search: &self.hex_view.search,
                blocks: &self.hex_view.blocks,
                comments: &self.hex_view.comments,
                is_active: true,
                selection_active: sel_active,
            })
        } else {
            let o = &diff.other;
            let sel_active = o.selection.start != o.selection.end;
            Some(PaneSnapshot {
                file_info: &o.file_info,
                page_start: o.page_start,
                offset: o.offset,
                changed_bytes: &o.changed_bytes,
                selection: &o.selection,
                search: &o.search,
                blocks: &o.blocks,
                comments: &o.comments,
                is_active: false,
                selection_active: sel_active,
            })
        }
    }

    #[inline]
    pub fn diff_has_unsaved_edits(&self) -> bool {
        if !self.hex_view.changed_bytes.is_empty() {
            return true;
        }
        self.diff_view
            .as_ref()
            .is_some_and(|d| d.other.is_dirty())
    }

    #[inline]
    pub fn diff_clear_nibble_pending(&mut self) {
        self.hex_view.nibble_pending = None;
        if let Some(diff) = self.diff_view.as_mut() {
            diff.other.nibble_pending = None;
        }
    }

    /// Relative offset shift between Bottom and Top (`bottom.page_start - top.page_start`).
    #[inline]
    pub fn diff_relative_shift(&self) -> isize {
        let Some(diff) = self.diff_view.as_ref() else {
            return 0;
        };
        match diff.active_pane {
            DiffPaneId::Top => diff.other.page_start as isize - diff.active_page_start as isize,
            DiffPaneId::Bottom => diff.active_page_start as isize - diff.other.page_start as isize,
        }
    }

    /// Swaps the active pane (`self.file_info` + `self.hex_view` + `active_page_start`)
    /// with `diff.other` in O(1).
    fn diff_swap_active_with_other(&mut self) {
        let Some(diff) = self.diff_view.as_mut() else {
            return;
        };
        let o = &mut diff.other;
        std::mem::swap(&mut self.file_info, &mut o.file_info);
        std::mem::swap(&mut diff.active_page_start, &mut o.page_start);
        std::mem::swap(&mut self.hex_view.offset, &mut o.offset);
        std::mem::swap(&mut self.hex_view.changed_bytes, &mut o.changed_bytes);
        std::mem::swap(&mut self.hex_view.disabled_bytes, &mut o.disabled_bytes);
        std::mem::swap(&mut self.hex_view.changed_history, &mut o.changed_history);
        std::mem::swap(&mut self.hex_view.redo_history, &mut o.redo_history);
        std::mem::swap(&mut self.hex_view.nibble_pending, &mut o.nibble_pending);
        std::mem::swap(&mut self.hex_view.selection, &mut o.selection);
        std::mem::swap(&mut self.hex_view.shift_anchor, &mut o.shift_anchor);
        std::mem::swap(&mut self.hex_view.selection_target, &mut o.selection_target);
        std::mem::swap(&mut self.hex_view.search, &mut o.search);
        std::mem::swap(&mut self.hex_view.blocks, &mut o.blocks);
        std::mem::swap(&mut self.hex_view.comments, &mut o.comments);
        std::mem::swap(&mut self.hex_view.comment_name_list, &mut o.comment_name_list);
        std::mem::swap(&mut self.hex_view.bookmarks, &mut o.bookmarks);

        self.reader.page_start = diff.active_page_start;
        self.strings.clear();
        self.hex_view.strings_filtered.clear();
        self.hex_view.strings_selection_anchor = None;
        self.view_generation = self.view_generation.wrapping_add(1);
    }

    /// Switches keyboard/edit focus to `target` pane (`Top` or `Bottom`).
    pub fn diff_set_active_pane(&mut self, target: DiffPaneId) {
        let need_swap = self
            .diff_view
            .as_ref()
            .is_some_and(|d| d.active_pane != target);
        if need_swap {
            self.diff_clear_nibble_pending();
            self.diff_swap_active_with_other();
            if let Some(diff) = self.diff_view.as_mut() {
                diff.active_pane = target;
            }
        }
    }

    /// Ctrl+U: Swaps Top and Bottom files (preserving each file's scroll, offset, edits, selection).
    pub fn diff_swap_panes(&mut self) {
        self.diff_clear_nibble_pending();
        self.diff_swap_active_with_other();
    }

    /// Tab / Shift+Tab focus cycle:
    /// Without enc2: Top Hex -> Top Enc1 -> Bottom Hex -> Bottom Enc1 -> Top Hex.
    /// With enc2:    Top Hex -> Top Enc1 -> Top Enc2 -> Bottom Hex -> Bottom Enc1 -> Bottom Enc2 -> Top Hex.
    pub fn diff_cycle_focus(&mut self, forward: bool) {
        let Some(cur_pane) = self.diff_view.as_ref().map(|d| d.active_pane) else {
            return;
        };
        self.diff_clear_nibble_pending();
        let has_enc2 = self.hex_view.enc2_table.is_some();
        let slots: &[(DiffPaneId, EditingTarget)] = if has_enc2 {
            &[
                (DiffPaneId::Top, EditingTarget::Hex),
                (DiffPaneId::Top, EditingTarget::Enc1),
                (DiffPaneId::Top, EditingTarget::Enc2),
                (DiffPaneId::Bottom, EditingTarget::Hex),
                (DiffPaneId::Bottom, EditingTarget::Enc1),
                (DiffPaneId::Bottom, EditingTarget::Enc2),
            ]
        } else {
            &[
                (DiffPaneId::Top, EditingTarget::Hex),
                (DiffPaneId::Top, EditingTarget::Enc1),
                (DiffPaneId::Bottom, EditingTarget::Hex),
                (DiffPaneId::Bottom, EditingTarget::Enc1),
            ]
        };

        let cur_target = self.hex_view.editing_target;
        let cur_idx = slots
            .iter()
            .position(|&(p, t)| p == cur_pane && t == cur_target)
            .unwrap_or(0);
        let next_idx = if forward {
            (cur_idx + 1) % slots.len()
        } else {
            (cur_idx + slots.len() - 1) % slots.len()
        };

        let (next_pane, next_target) = slots[next_idx];
        self.diff_set_active_pane(next_pane);
        self.hex_view.editing_target = next_target;
        self.hex_view.editing_hex = next_target == EditingTarget::Hex;
    }

    #[inline]
    fn diff_cursor_rel(&self) -> usize {
        let page_start = self
            .diff_view
            .as_ref()
            .map(|d| d.active_page_start)
            .unwrap_or(0);
        self.hex_view.offset.saturating_sub(page_start)
    }

    /// Independently scrolls ONLY `pane_id` by `delta` bytes while keeping the other pane fixed.
    pub fn diff_scroll_pane(&mut self, pane_id: DiffPaneId, delta: isize) -> bool {
        self.diff_clear_nibble_pending();
        if delta == 0 {
            return false;
        }
        let Some(active_id) = self.diff_view.as_ref().map(|d| d.active_pane) else {
            return false;
        };

        if pane_id == active_id {
            let len = self.file_info.buffer_len();
            if len == 0 {
                return false;
            }
            let last = len - 1;
            let diff = self.diff_view.as_mut().unwrap();
            if delta > 0 {
                let max_page = last.saturating_sub(diff.active_page_start);
                let max_ofs = last.saturating_sub(self.hex_view.offset);
                let step = (delta as usize).min(max_page).min(max_ofs);
                if step == 0 {
                    return false;
                }
                diff.active_page_start = diff.active_page_start.saturating_add(step);
                self.hex_view.offset = self.hex_view.offset.saturating_add(step).min(last);
                self.reader.page_start = diff.active_page_start;
                true
            } else {
                let step = delta.unsigned_abs().min(diff.active_page_start);
                if step == 0 {
                    return false;
                }
                diff.active_page_start = diff.active_page_start.saturating_sub(step);
                self.hex_view.offset = self.hex_view.offset.saturating_sub(step);
                self.reader.page_start = diff.active_page_start;
                true
            }
        } else {
            let diff = self.diff_view.as_mut().unwrap();
            let len = diff.other.buffer_len();
            if len == 0 {
                return false;
            }
            let last = len - 1;
            if delta > 0 {
                let max_page = last.saturating_sub(diff.other.page_start);
                let max_ofs = last.saturating_sub(diff.other.offset);
                let step = (delta as usize).min(max_page).min(max_ofs);
                if step == 0 {
                    return false;
                }
                diff.other.page_start = diff.other.page_start.saturating_add(step);
                diff.other.offset = diff.other.offset.saturating_add(step).min(last);
                true
            } else {
                let step = delta.unsigned_abs().min(diff.other.page_start);
                if step == 0 {
                    return false;
                }
                diff.other.page_start = diff.other.page_start.saturating_sub(step);
                diff.other.offset = diff.other.offset.saturating_sub(step);
                true
            }
        }
    }

    fn diff_ensure_visible(&mut self) {
        let bpl = self.config.hex_mode_bytes_per_line.max(1);
        let Some(diff) = self.diff_view.as_mut() else {
            return;
        };
        let rows = diff.pane_rows.max(1);
        let page_size = rows * bpl;

        let a_ofs = self.hex_view.offset;
        let o_ofs = diff.other.offset;

        if a_ofs < diff.active_page_start || o_ofs < diff.other.page_start {
            let under_a = diff.active_page_start.saturating_sub(a_ofs);
            let under_o = diff.other.page_start.saturating_sub(o_ofs);
            let under = under_a.max(under_o);
            let rows_up = under.div_ceil(bpl);
            let shift = (rows_up * bpl).min(diff.active_page_start.min(diff.other.page_start));
            diff.active_page_start = diff.active_page_start.saturating_sub(shift);
            diff.other.page_start = diff.other.page_start.saturating_sub(shift);

            if a_ofs < diff.active_page_start || o_ofs < diff.other.page_start {
                let extra = diff
                    .active_page_start
                    .saturating_sub(a_ofs)
                    .max(diff.other.page_start.saturating_sub(o_ofs))
                    .min(diff.active_page_start.min(diff.other.page_start));
                diff.active_page_start = diff.active_page_start.saturating_sub(extra);
                diff.other.page_start = diff.other.page_start.saturating_sub(extra);
            }
        } else {
            let rel = a_ofs.saturating_sub(diff.active_page_start);
            if rel >= page_size {
                let over = rel - page_size + 1;
                let rows_down = over.div_ceil(bpl);
                let shift = rows_down * bpl;
                diff.active_page_start = diff.active_page_start.saturating_add(shift);
                diff.other.page_start = diff.other.page_start.saturating_add(shift);
            }
        }
        self.reader.page_start = diff.active_page_start;
    }

    /// Synchronously moves BOTH panes by `delta` bytes, preserving their relative shift.
    /// If `extend_selection` is true, updates `self.hex_view.selection` on the active pane.
    pub fn diff_move_synced(&mut self, delta: isize, extend_selection: bool) {
        self.diff_clear_nibble_pending();
        if delta == 0 {
            return;
        }
        let Some(diff) = self.diff_view.as_mut() else {
            return;
        };

        let a_len = self.file_info.buffer_len();
        let o_len = diff.other.buffer_len();
        let a_last = a_len.saturating_sub(1);
        let o_last = o_len.saturating_sub(1);

        let anchor_before = if extend_selection && a_len > 0 {
            Some(*self.hex_view.shift_anchor.get_or_insert(self.hex_view.offset.min(a_last)))
        } else {
            None
        };

        if delta > 0 {
            let max_fwd_a = if a_len > 0 {
                a_last.saturating_sub(self.hex_view.offset)
            } else {
                0
            };
            let max_fwd_o = if o_len > 0 {
                o_last.saturating_sub(diff.other.offset)
            } else {
                0
            };
            let step = (delta as usize).min(max_fwd_a.max(max_fwd_o));
            self.hex_view.offset = self.hex_view.offset.saturating_add(step);
            diff.other.offset = diff.other.offset.saturating_add(step);
        } else {
            let max_back = self.hex_view.offset.min(diff.other.offset);
            let step = delta.unsigned_abs().min(max_back);
            self.hex_view.offset = self.hex_view.offset.saturating_sub(step);
            diff.other.offset = diff.other.offset.saturating_sub(step);
        }

        if let Some(anchor) = anchor_before {
            let target = self.hex_view.offset.min(a_last);
            self.hex_view.selection_target = self.hex_view.editing_target;
            self.hex_view.selection.start = anchor.min(target);
            self.hex_view.selection.end = anchor.max(target);
            self.hex_view.selection.direction = None;
            self.hex_view.selection.is_mouse = false;
        } else if !extend_selection
            && (self.hex_view.shift_anchor.is_some()
                || self.hex_view.selection.start != self.hex_view.selection.end)
        {
            self.hex_view.shift_anchor = None;
            self.hex_view.selection.clear();
        }

        self.diff_ensure_visible();
    }

    pub fn diff_move_to_line_boundary(&mut self, to_end: bool, extend_selection: bool) {
        let bpl = self.config.hex_mode_bytes_per_line.max(1);
        let col = self.diff_cursor_rel() % bpl;
        let delta = if to_end {
            (bpl - 1 - col) as isize
        } else {
            -(col as isize)
        };
        self.diff_move_synced(delta, extend_selection);
    }

    pub fn diff_goto_start(&mut self, extend_selection: bool) {
        if extend_selection {
            let cur = self.hex_view.offset;
            self.diff_move_synced(-(cur as isize), true);
            return;
        }
        self.diff_clear_nibble_pending();
        self.hex_view.selection.clear();
        self.hex_view.shift_anchor = None;
        self.hex_view.offset = 0;
        self.reader.page_start = 0;
        if let Some(diff) = self.diff_view.as_mut() {
            diff.active_page_start = 0;
            diff.other.page_start = 0;
            diff.other.offset = 0;
        }
    }

    pub fn diff_goto_end(&mut self, extend_selection: bool) {
        let Some(diff) = self.diff_view.as_ref() else {
            return;
        };
        let a_len = self.file_info.buffer_len();
        let o_len = diff.other.buffer_len();
        let max_fwd_a = if a_len > 0 {
            (a_len - 1).saturating_sub(self.hex_view.offset)
        } else {
            0
        };
        let max_fwd_o = if o_len > 0 {
            (o_len - 1).saturating_sub(diff.other.offset)
        } else {
            0
        };
        let step = max_fwd_a.max(max_fwd_o) as isize;
        self.diff_move_synced(step, extend_selection);
    }

    /// Jumps the active pane to `target`, keeping the inactive pane synchronized with
    /// the current relative offset shift (clamped safely at 0).
    pub fn diff_goto_active_offset(&mut self, target: usize) {
        self.diff_clear_nibble_pending();
        let bpl = self.config.hex_mode_bytes_per_line.max(1);
        let a_len = self.file_info.buffer_len();
        let Some(diff) = self.diff_view.as_mut() else {
            return;
        };

        let shift_other_minus_active = diff.other.page_start as isize - diff.active_page_start as isize;
        let new_active = if a_len > 0 {
            target.min(a_len - 1)
        } else {
            0
        };
        let new_other = (new_active as isize + shift_other_minus_active).max(0) as usize;

        let min_ofs = new_active.min(new_other);
        let a_base = new_active - min_ofs;
        let o_base = new_other - min_ofs;

        let rows = diff.pane_rows.max(1);
        let page_size = rows * bpl;

        let already_visible = new_active >= diff.active_page_start
            && new_active < diff.active_page_start.saturating_add(page_size)
            && new_other >= diff.other.page_start
            && new_other < diff.other.page_start.saturating_add(page_size)
            && (new_active - diff.active_page_start) == (new_other - diff.other.page_start);

        self.hex_view.last_visited_offset = self.hex_view.offset;
        self.hex_view.offset = new_active;
        diff.other.offset = new_other;

        if !already_visible {
            let row_k = (min_ofs / bpl) * bpl;
            diff.active_page_start = a_base + row_k;
            diff.other.page_start = o_base + row_k;
        }
        self.reader.page_start = diff.active_page_start;
    }

    /// Handles mouse click or drag at visual cell `(row, col)` in `pane_id`.
    pub fn diff_click_cell(
        &mut self,
        pane_id: DiffPaneId,
        target: EditingTarget,
        row: usize,
        col: usize,
        is_drag: bool,
    ) {
        let bpl = self.config.hex_mode_bytes_per_line.max(1);
        if !is_drag {
            self.diff_set_active_pane(pane_id);
            self.hex_view.editing_target = target;
            self.hex_view.editing_hex = target == EditingTarget::Hex;
        } else if self.diff_view.as_ref().is_some_and(|d| d.active_pane != pane_id) {
            return;
        }

        self.diff_clear_nibble_pending();
        let Some(diff) = self.diff_view.as_mut() else {
            return;
        };

        let rel = row.saturating_mul(bpl).saturating_add(col.min(bpl - 1));
        let a_len = self.file_info.buffer_len();
        let o_len = diff.other.buffer_len();

        let a_max_rel = a_len
            .saturating_sub(1)
            .saturating_sub(diff.active_page_start);
        let o_max_rel = o_len
            .saturating_sub(1)
            .saturating_sub(diff.other.page_start);
        let max_rel = if a_len > diff.active_page_start {
            a_max_rel
        } else {
            a_max_rel.max(o_max_rel)
        };
        let clamped_rel = rel.min(max_rel);

        let new_active = diff.active_page_start.saturating_add(clamped_rel);
        let new_other = diff.other.page_start.saturating_add(clamped_rel);

        self.hex_view.offset = new_active;
        diff.other.offset = new_other;

        if a_len > 0 {
            let clamped_sel_ofs = new_active.min(a_len - 1);
            if !is_drag {
                self.hex_view.selection.start = clamped_sel_ofs;
                self.hex_view.selection.end = clamped_sel_ofs;
                self.hex_view.selection.direction = None;
                self.hex_view.selection.is_mouse = true;
                self.hex_view.selection_target = target;
                self.hex_view.shift_anchor = Some(clamped_sel_ofs);
            } else {
                let anchor = self
                    .hex_view
                    .shift_anchor
                    .unwrap_or(self.hex_view.selection.start);
                self.hex_view.selection.start = anchor.min(clamped_sel_ofs);
                self.hex_view.selection.end = anchor.max(clamped_sel_ofs);
                self.hex_view.selection.is_mouse = true;
                if self.state == UIState::Normal {
                    self.state = UIState::HexSelection;
                }
            }
        }
    }

    fn diff_aligned_basis(&self) -> Option<(usize, usize, usize, usize)> {
        let top = self.diff_pane_snapshot(DiffPaneId::Top)?;
        let bot = self.diff_pane_snapshot(DiffPaneId::Bottom)?;
        let cur_k = top.offset.min(bot.offset);
        let top_base = top.offset - cur_k;
        let bot_base = bot.offset - cur_k;
        let top_rem = top.buffer_len().saturating_sub(top_base);
        let bot_rem = bot.buffer_len().saturating_sub(bot_base);
        let total_k = top_rem.max(bot_rem);
        Some((top_base, bot_base, cur_k, total_k))
    }

    /// Rebuilds the cached list of contiguous diff block starts whenever the files,
    /// pending edits (`view_generation`), or relative scroll shift changed.
    pub fn diff_ensure_block_cache(&mut self) {
        let cur_gen = self.view_generation;
        let cur_shift = self.diff_relative_shift();
        if let Some(diff) = self.diff_view.as_ref()
            && diff.diff_cache_valid
            && diff.diff_cache_gen == cur_gen
            && diff.diff_cache_shift == cur_shift
        {
            return;
        }

        let Some((top_base, bot_base, _cur_k, total_k)) = self.diff_aligned_basis() else {
            return;
        };

        let mut starts = Vec::new();
        let mut truncated = false;

        if let (Some(top), Some(bot)) = (
            self.diff_pane_snapshot(DiffPaneId::Top),
            self.diff_pane_snapshot(DiffPaneId::Bottom),
        ) {
            let top_buf = top.file_info.get_buffer_ref();
            let bot_buf = bot.file_info.get_buffer_ref();
            let common_k = top
                .buffer_len()
                .saturating_sub(top_base)
                .min(bot.buffer_len().saturating_sub(bot_base));

            let mut k = 0usize;
            let mut in_diff = false;

            let mut top_changed: Vec<usize> = top.changed_bytes.keys().copied().collect();
            top_changed.sort_unstable();
            let mut bot_changed: Vec<usize> = bot.changed_bytes.keys().copied().collect();
            bot_changed.sort_unstable();

            let has_sorted_in_range = |sorted: &[usize], start: usize, end: usize| -> bool {
                let idx = sorted.partition_point(|&k| k < start);
                sorted.get(idx).is_some_and(|&k| k < end)
            };

            while k < common_k {
                let chunk_end = (k + DIFF_SCAN_CHUNK).min(common_k);
                let t0 = top_base + k;
                let t1 = top_base + chunk_end;
                let b0 = bot_base + k;
                let b1 = bot_base + chunk_end;

                if !has_sorted_in_range(&top_changed, t0, t1)
                    && !has_sorted_in_range(&bot_changed, b0, b1)
                    && top_buf[t0..t1] == bot_buf[b0..b1]
                {
                    in_diff = false;
                    k = chunk_end;
                    continue;
                }

                for idx in k..chunk_end {
                    let is_diff =
                        top.effective_byte(top_base + idx) != bot.effective_byte(bot_base + idx);
                    if is_diff && !in_diff {
                        if starts.len() >= MAX_DIFF_BLOCKS {
                            truncated = true;
                            break;
                        }
                        starts.push(idx);
                        in_diff = true;
                    } else if !is_diff {
                        in_diff = false;
                    }
                }
                if truncated {
                    break;
                }
                k = chunk_end;
            }

            // Unequal length tail past common_k forms a diff block if we weren't already in one.
            if !truncated && common_k < total_k && !in_diff {
                if starts.len() < MAX_DIFF_BLOCKS {
                    starts.push(common_k);
                } else {
                    truncated = true;
                }
            }
        }

        if let Some(diff) = self.diff_view.as_mut() {
            diff.diff_block_starts = starts;
            diff.diff_cache_valid = true;
            diff.diff_cache_gen = cur_gen;
            diff.diff_cache_shift = cur_shift;
            diff.diff_cache_truncated = truncated;
        }
    }

    /// Returns `(current_diff_1based, total_diffs, truncated)` for the top header bar
    /// (`Diff (current/total)`).
    pub fn diff_counter(&mut self) -> (usize, usize, bool) {
        self.diff_ensure_block_cache();
        let Some((_tb, _bb, cur_k, _total_k)) = self.diff_aligned_basis() else {
            return (0, 0, false);
        };
        let Some(diff) = self.diff_view.as_ref() else {
            return (0, 0, false);
        };
        let total = diff.diff_block_starts.len();
        let current = diff.diff_block_starts.partition_point(|&start| start <= cur_k);
        (current, total, diff.diff_cache_truncated)
    }

    fn diff_scan_forward_for(
        top: &PaneSnapshot<'_>,
        bot: &PaneSnapshot<'_>,
        top_base: usize,
        bot_base: usize,
        start_k: usize,
        total_k: usize,
        want_diff: bool,
    ) -> Option<usize> {
        let top_buf = top.file_info.get_buffer_ref();
        let bot_buf = bot.file_info.get_buffer_ref();
        let common_k = top
            .buffer_len()
            .saturating_sub(top_base)
            .min(bot.buffer_len().saturating_sub(bot_base));

        let mut k = start_k;
        while k < total_k {
            if want_diff && k < common_k {
                let chunk_end = (k + DIFF_SCAN_CHUNK).min(common_k);
                let t0 = top_base + k;
                let t1 = top_base + chunk_end;
                let b0 = bot_base + k;
                let b1 = bot_base + chunk_end;
                if !top.has_change_in_range(t0, t1)
                    && !bot.has_change_in_range(b0, b1)
                    && top_buf[t0..t1] == bot_buf[b0..b1]
                {
                    k = chunk_end;
                    continue;
                }
            }

            if k >= common_k {
                return if want_diff { Some(k) } else { None };
            }

            let is_diff = top.effective_byte(top_base + k) != bot.effective_byte(bot_base + k);
            if is_diff == want_diff {
                return Some(k);
            }
            k += 1;
        }
        None
    }

    fn diff_scan_backward_for(
        top: &PaneSnapshot<'_>,
        bot: &PaneSnapshot<'_>,
        top_base: usize,
        bot_base: usize,
        end_k: usize,
        want_diff: bool,
    ) -> Option<usize> {
        let top_buf = top.file_info.get_buffer_ref();
        let bot_buf = bot.file_info.get_buffer_ref();
        let common_k = top
            .buffer_len()
            .saturating_sub(top_base)
            .min(bot.buffer_len().saturating_sub(bot_base));

        let mut k = end_k;
        while k > 0 {
            if want_diff && k <= common_k {
                let chunk_start = k.saturating_sub(DIFF_SCAN_CHUNK);
                let t0 = top_base + chunk_start;
                let t1 = top_base + k;
                let b0 = bot_base + chunk_start;
                let b1 = bot_base + k;
                if !top.has_change_in_range(t0, t1)
                    && !bot.has_change_in_range(b0, b1)
                    && top_buf[t0..t1] == bot_buf[b0..b1]
                {
                    k = chunk_start;
                    continue;
                }
            }

            if k > common_k {
                if want_diff {
                    return Some(k - 1);
                } else {
                    k = common_k;
                    continue;
                }
            }

            let idx = k - 1;
            let is_diff = top.effective_byte(top_base + idx) != bot.effective_byte(bot_base + idx);
            if is_diff == want_diff {
                return Some(idx);
            }
            k = idx;
        }
        None
    }

    fn diff_jump_to_aligned_k(&mut self, top_base: usize, bot_base: usize, target_k: usize) {
        self.diff_clear_nibble_pending();
        let bpl = self.config.hex_mode_bytes_per_line.max(1);
        let Some(diff) = self.diff_view.as_mut() else {
            return;
        };

        let new_top = top_base + target_k;
        let new_bot = bot_base + target_k;

        let (new_active, new_other, active_base, other_base) = match diff.active_pane {
            DiffPaneId::Top => (new_top, new_bot, top_base, bot_base),
            DiffPaneId::Bottom => (new_bot, new_top, bot_base, top_base),
        };

        self.hex_view.offset = new_active;
        diff.other.offset = new_other;

        let rows = diff.pane_rows.max(1);
        let page_size = rows * bpl;

        let already_visible = new_active >= diff.active_page_start
            && new_active < diff.active_page_start.saturating_add(page_size)
            && new_other >= diff.other.page_start
            && new_other < diff.other.page_start.saturating_add(page_size);

        if !already_visible {
            let target_row_k = (target_k / bpl) * bpl;
            let context_rows = rows.saturating_sub(1).min(2);
            let page_k = target_row_k.saturating_sub(context_rows * bpl);
            diff.active_page_start = active_base + page_k;
            diff.other.page_start = other_base + page_k;
        }
        self.reader.page_start = diff.active_page_start;
    }

    /// F3: Jump to the start of the next differing block.
    pub fn diff_find_next_diff(&mut self) -> Option<(usize, usize)> {
        let (top_base, bot_base, cur_k, total_k) = self.diff_aligned_basis()?;
        if total_k == 0 || cur_k >= total_k {
            return None;
        }

        let target_k = {
            let top = self.diff_pane_snapshot(DiffPaneId::Top)?;
            let bot = self.diff_pane_snapshot(DiffPaneId::Bottom)?;
            let cur_is_diff = top.effective_byte(top_base + cur_k) != bot.effective_byte(bot_base + cur_k);
            let search_start = if cur_is_diff {
                Self::diff_scan_forward_for(&top, &bot, top_base, bot_base, cur_k + 1, total_k, false)?
            } else {
                cur_k
            };
            Self::diff_scan_forward_for(&top, &bot, top_base, bot_base, search_start, total_k, true)?
        };

        self.diff_jump_to_aligned_k(top_base, bot_base, target_k);
        Some((top_base + target_k, bot_base + target_k))
    }

    /// Shift+F3: Jump to the start of the previous differing block.
    pub fn diff_find_prev_diff(&mut self) -> Option<(usize, usize)> {
        let (top_base, bot_base, cur_k, total_k) = self.diff_aligned_basis()?;
        if total_k == 0 || cur_k == 0 {
            return None;
        }
        let clamped_k = cur_k.min(total_k);

        let target_k = {
            let top = self.diff_pane_snapshot(DiffPaneId::Top)?;
            let bot = self.diff_pane_snapshot(DiffPaneId::Bottom)?;

            let in_middle_of_diff = clamped_k < total_k
                && (top.effective_byte(top_base + clamped_k) != bot.effective_byte(bot_base + clamped_k))
                && (top.effective_byte(top_base + clamped_k - 1)
                    != bot.effective_byte(bot_base + clamped_k - 1));

            if in_middle_of_diff {
                match Self::diff_scan_backward_for(&top, &bot, top_base, bot_base, clamped_k, false) {
                    Some(match_idx) => match_idx + 1,
                    None => 0,
                }
            } else {
                let prev_diff_end =
                    Self::diff_scan_backward_for(&top, &bot, top_base, bot_base, clamped_k, true)?;
                match Self::diff_scan_backward_for(&top, &bot, top_base, bot_base, prev_diff_end, false) {
                    Some(match_idx) => match_idx + 1,
                    None => 0,
                }
            }
        };

        self.diff_jump_to_aligned_k(top_base, bot_base, target_k);
        Some((top_base + target_k, bot_base + target_k))
    }

    /// Saves all modified panes (active and/or inactive).
    pub fn diff_save_all(&mut self) -> io::Result<Vec<(String, usize, Option<String>)>> {
        let backup = self.config.backup;
        let mut results = Vec::new();

        if !self.hex_view.changed_bytes.is_empty() {
            let name = self.file_info.name.clone();
            let (n, bak) =
                Self::save_file_with_edits(&mut self.file_info, &self.hex_view.changed_bytes, backup)?;
            self.hex_view.changed_bytes.clear();
            self.hex_view.disabled_bytes.clear();
            self.hex_view.changed_history.clear();
            self.hex_view.redo_history.clear();
            self.hex_view.nibble_pending = None;
            self.file_info.is_read_only = false;
            self.file_info.is_running_locked = false;
            let meta = Path::new(&self.file_info.path).metadata()?;
            self.file_info.size = meta.len() as usize;
            self.file_info.reopen_mmap()?;
            self.view_generation = self.view_generation.wrapping_add(1);
            results.push((name, n, bak));
        }

        if let Some(diff) = self.diff_view.as_mut()
            && diff.other.is_dirty()
        {
            let name = diff.other.file_info.name.clone();
            let (n, bak) = diff.other.save(backup)?;
            results.push((name, n, bak));
        }

        self.view_generation = self.view_generation.wrapping_add(1);
        Ok(results)
    }

    /// Reloads both Top and Bottom files from disk.
    pub fn diff_reload_all(&mut self) -> io::Result<()> {
        let active_path = self.file_info.path.clone();
        let active_ro = self.file_info.cli_read_only;
        if !active_path.is_empty() {
            self.file_info = FileInfo::open_from_path(&active_path, active_ro)?;
            self.hex_view.reset_for_new_file();
        }
        if let Some(diff) = self.diff_view.as_mut() {
            diff.other.reload()?;
            let max_last = self
                .file_info
                .buffer_len()
                .max(diff.other.buffer_len())
                .saturating_sub(1);
            let min_ofs = self.hex_view.offset.min(diff.other.offset).min(max_last);
            self.hex_view.offset = min_ofs;
            diff.other.offset = min_ofs;
            diff.active_page_start = diff.active_page_start.min(min_ofs);
            diff.other.page_start = diff.active_page_start;
            self.reader.page_start = diff.active_page_start;
        }
        self.view_generation = self.view_generation.wrapping_add(1);
        Ok(())
    }
}

#[cfg(test)]
mod diff_tests {
    use super::*;
    use crate::editor::{AppView, EditingTarget, UIState};
    use ratatui::crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers};
    use ratatui::{Terminal, backend::TestBackend};
    use std::sync::atomic::{AtomicUsize, Ordering};

    static DIFF_SEQ: AtomicUsize = AtomicUsize::new(0);

    fn temp_pair(a: &[u8], b: &[u8]) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join("dezes_diff_tests");
        std::fs::create_dir_all(&dir).expect("temp dir");
        let id = DIFF_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let p1 = dir.join(format!("a_{pid}_{id}.bin"));
        let p2 = dir.join(format!("b_{pid}_{id}.bin"));
        std::fs::write(&p1, a).expect("write a");
        std::fs::write(&p2, b).expect("write b");
        (p1, p2)
    }

    fn press(app: &mut App, code: KeyCode, modifiers: KeyModifiers) {
        let ev = Event::Key(KeyEvent {
            code,
            modifiers,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        });
        crate::events::dispatch_event(app, ev).expect("dispatch");
    }

    #[test]
    fn f3_and_shift_f3_navigate_diff_blocks_and_unequal_lengths() {
        let mut a = vec![0x11u8; 64];
        let mut b = vec![0x11u8; 72];
        b[0x08] = 0xAA;
        b[0x09] = 0xBB;
        b[0x0A] = 0xCC;
        b[0x0B] = 0xDD;
        a[0x24] = 0xEE;
        a[0x25] = 0xFF;

        let (p1, p2) = temp_pair(&a, &b);
        let mut app = App::new();
        app.config.backup = false;
        app.load_diff_files(p1.to_str().unwrap(), p2.to_str().unwrap(), 0, false)
            .expect("load diff");
        assert_eq!(app.editor_view, AppView::Diff);

        press(&mut app, KeyCode::F(3), KeyModifiers::NONE);
        assert_eq!(app.diff_pane_snapshot(DiffPaneId::Top).unwrap().offset, 0x08);
        assert_eq!(app.diff_pane_snapshot(DiffPaneId::Bottom).unwrap().offset, 0x08);

        press(&mut app, KeyCode::F(3), KeyModifiers::NONE);
        assert_eq!(app.diff_pane_snapshot(DiffPaneId::Top).unwrap().offset, 0x24);

        press(&mut app, KeyCode::F(3), KeyModifiers::NONE);
        assert_eq!(app.diff_pane_snapshot(DiffPaneId::Top).unwrap().offset, 0x40);
        assert_eq!(app.diff_pane_snapshot(DiffPaneId::Bottom).unwrap().offset, 0x40);

        press(&mut app, KeyCode::F(3), KeyModifiers::NONE);
        assert_eq!(app.diff_pane_snapshot(DiffPaneId::Top).unwrap().offset, 0x40);
        assert!(app.status_info.is_some());

        press(&mut app, KeyCode::F(3), KeyModifiers::SHIFT);
        assert_eq!(app.diff_pane_snapshot(DiffPaneId::Top).unwrap().offset, 0x24);

        press(&mut app, KeyCode::F(3), KeyModifiers::SHIFT);
        assert_eq!(app.diff_pane_snapshot(DiffPaneId::Top).unwrap().offset, 0x08);

        press(&mut app, KeyCode::F(3), KeyModifiers::SHIFT);
        assert_eq!(app.diff_pane_snapshot(DiffPaneId::Top).unwrap().offset, 0x08);
        assert!(app.status_info.is_some());
    }

    #[test]
    fn ctrl_u_swaps_top_and_bottom_files_and_edits() {
        let (p1, p2) = temp_pair(b"AAAABBBBCCCCDDDD", b"1111222233334444");
        let mut app = App::new();
        app.load_diff_files(p1.to_str().unwrap(), p2.to_str().unwrap(), 0, false)
            .expect("load diff");

        let top_name_before = app.diff_pane_snapshot(DiffPaneId::Top).unwrap().file_info.name.clone();
        let bot_name_before = app.diff_pane_snapshot(DiffPaneId::Bottom).unwrap().file_info.name.clone();

        crate::hex::edit::record_edit(&mut app, 0, 0x99);
        press(&mut app, KeyCode::Right, KeyModifiers::CONTROL);
        assert_eq!(app.diff_pane_snapshot(DiffPaneId::Top).unwrap().offset, 0);
        assert_eq!(app.diff_pane_snapshot(DiffPaneId::Bottom).unwrap().offset, 1);

        press(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
        let top = app.diff_pane_snapshot(DiffPaneId::Top).unwrap();
        let bot = app.diff_pane_snapshot(DiffPaneId::Bottom).unwrap();
        assert_eq!(top.file_info.name, bot_name_before);
        assert_eq!(bot.file_info.name, top_name_before);
        assert_eq!(top.offset, 1);
        assert_eq!(bot.offset, 0);
        assert_eq!(bot.effective_byte(0), Some(0x99));
        assert!(!top.is_dirty());
        assert!(bot.is_dirty());
    }

    #[test]
    fn ctrl_arrows_scroll_bottom_only_and_alt_arrows_scroll_top_only() {
        let data = vec![0x41u8; 128];
        let (p1, p2) = temp_pair(&data, &data);
        let mut app = App::new();
        app.config.hex_mode_bytes_per_line = 16;
        app.load_diff_files(p1.to_str().unwrap(), p2.to_str().unwrap(), 0, false)
            .expect("load diff");

        press(&mut app, KeyCode::Down, KeyModifiers::CONTROL);
        {
            let t = app.diff_pane_snapshot(DiffPaneId::Top).unwrap();
            let b = app.diff_pane_snapshot(DiffPaneId::Bottom).unwrap();
            assert_eq!((t.page_start, t.offset), (0, 0));
            assert_eq!((b.page_start, b.offset), (16, 16));
        }

        press(&mut app, KeyCode::Right, KeyModifiers::CONTROL);
        {
            let t = app.diff_pane_snapshot(DiffPaneId::Top).unwrap();
            let b = app.diff_pane_snapshot(DiffPaneId::Bottom).unwrap();
            assert_eq!((t.page_start, t.offset), (0, 0));
            assert_eq!((b.page_start, b.offset), (17, 17));
        }

        press(&mut app, KeyCode::Down, KeyModifiers::ALT);
        {
            let t = app.diff_pane_snapshot(DiffPaneId::Top).unwrap();
            let b = app.diff_pane_snapshot(DiffPaneId::Bottom).unwrap();
            assert_eq!((t.page_start, t.offset), (16, 16));
            assert_eq!((b.page_start, b.offset), (17, 17));
        }

        press(&mut app, KeyCode::Right, KeyModifiers::ALT);
        {
            let t = app.diff_pane_snapshot(DiffPaneId::Top).unwrap();
            let b = app.diff_pane_snapshot(DiffPaneId::Bottom).unwrap();
            assert_eq!((t.page_start, t.offset), (17, 17));
            assert_eq!((b.page_start, b.offset), (17, 17));
        }

        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        {
            let t = app.diff_pane_snapshot(DiffPaneId::Top).unwrap();
            let b = app.diff_pane_snapshot(DiffPaneId::Bottom).unwrap();
            assert_eq!(t.offset, 33);
            assert_eq!(b.offset, 33);
        }
    }

    #[test]
    fn tab_cycles_top_hex_enc_bottom_hex_enc_and_backtab_reverses() {
        let (p1, p2) = temp_pair(b"0123456789ABCDEF", b"0123456789ABCDEF");
        let mut app = App::new();
        app.hex_view.enc2_table = None;
        app.load_diff_files(p1.to_str().unwrap(), p2.to_str().unwrap(), 0, false)
            .expect("load diff");

        let state = |a: &App| {
            (a.diff_view.as_ref().unwrap().active_pane, a.hex_view.editing_target)
        };

        assert_eq!(state(&app), (DiffPaneId::Top, EditingTarget::Hex));
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(state(&app), (DiffPaneId::Top, EditingTarget::Enc1));
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(state(&app), (DiffPaneId::Bottom, EditingTarget::Hex));
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(state(&app), (DiffPaneId::Bottom, EditingTarget::Enc1));
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(state(&app), (DiffPaneId::Top, EditingTarget::Hex));

        press(&mut app, KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(state(&app), (DiffPaneId::Bottom, EditingTarget::Enc1));
        press(&mut app, KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(state(&app), (DiffPaneId::Bottom, EditingTarget::Hex));

        app.hex_view.enc2_table = Some(encoding_rs::EUC_KR);
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(state(&app), (DiffPaneId::Bottom, EditingTarget::Enc1));
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(state(&app), (DiffPaneId::Bottom, EditingTarget::Enc2));
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(state(&app), (DiffPaneId::Top, EditingTarget::Hex));
    }

    #[test]
    fn edit_both_panes_hex_and_encoding_and_save_both_to_disk() {
        let (p1, p2) = temp_pair(b"AAAAAAAAAAAAAAAA", b"BBBBBBBBBBBBBBBB");
        let mut app = App::new();
        app.config.backup = false;
        app.hex_view.enc2_table = None;
        app.text_view.table = encoding_rs::UTF_8;
        app.load_diff_files(p1.to_str().unwrap(), p2.to_str().unwrap(), 0, false)
            .expect("load diff");

        press(&mut app, KeyCode::F(2), KeyModifiers::NONE);
        assert_eq!(app.state, UIState::HexEditing);

        press(&mut app, KeyCode::Char('d'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('e'), KeyModifiers::NONE);
        assert_eq!(app.diff_pane_snapshot(DiffPaneId::Top).unwrap().effective_byte(0), Some(0xDE));
        assert_eq!(app.diff_pane_snapshot(DiffPaneId::Top).unwrap().offset, 1);

        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('Z'), KeyModifiers::NONE);
        assert_eq!(app.diff_pane_snapshot(DiffPaneId::Top).unwrap().effective_byte(1), Some(b'Z'));
        assert_eq!(app.diff_pane_snapshot(DiffPaneId::Top).unwrap().offset, 2);

        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('a'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('d'), KeyModifiers::NONE);
        assert_eq!(app.diff_pane_snapshot(DiffPaneId::Bottom).unwrap().effective_byte(2), Some(0xAD));
        assert_eq!(app.diff_pane_snapshot(DiffPaneId::Bottom).unwrap().offset, 3);

        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('Q'), KeyModifiers::NONE);
        assert_eq!(app.diff_pane_snapshot(DiffPaneId::Bottom).unwrap().effective_byte(3), Some(b'Q'));

        press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
        assert_eq!(app.state, UIState::DialogSaveFile);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(!app.diff_has_unsaved_edits());

        let disk_a = std::fs::read(&p1).expect("read a");
        let disk_b = std::fs::read(&p2).expect("read b");
        assert_eq!(disk_a[0], 0xDE);
        assert_eq!(disk_a[1], b'Z');
        assert_eq!(disk_a[2], b'A');
        assert_eq!(disk_b[0], b'B');
        assert_eq!(disk_b[2], 0xAD);
        assert_eq!(disk_b[3], b'Q');
    }

    #[test]
    fn block_selection_fill_modify_and_find_work_in_diff_mode() {
        let (p1, p2) = temp_pair(b"0123456789ABCDEF", b"ZZZZZZZZZZZZZZZZ");
        let mut app = App::new();
        app.config.backup = false;
        app.hex_view.enc2_table = None;
        app.load_diff_files(p1.to_str().unwrap(), p2.to_str().unwrap(), 0, false)
            .expect("load diff");

        // Select bytes 0..=3 on Top via Shift+Right x3
        press(&mut app, KeyCode::Right, KeyModifiers::SHIFT);
        press(&mut app, KeyCode::Right, KeyModifiers::SHIFT);
        press(&mut app, KeyCode::Right, KeyModifiers::SHIFT);
        assert_eq!(app.hex_view.selection.start, 0);
        assert_eq!(app.hex_view.selection.end, 3);

        // Fill selected block with 0x90 (Delete key)
        press(&mut app, KeyCode::Delete, KeyModifiers::NONE);
        for ofs in 0..=3 {
            assert_eq!(app.diff_pane_snapshot(DiffPaneId::Top).unwrap().effective_byte(ofs), Some(0x90));
        }
        // Bottom untouched
        assert_eq!(app.diff_pane_snapshot(DiffPaneId::Bottom).unwrap().effective_byte(0), Some(b'Z'));

        // Switch to Bottom pane via Tab x2, mark block [ .. ] on offsets 4..=7 and Modify Block (Ctrl+K) XOR 0xFF
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(app.diff_view.as_ref().unwrap().active_pane, DiffPaneId::Bottom);

        app.diff_goto_active_offset(4);
        press(&mut app, KeyCode::Char('['), KeyModifiers::NONE);
        app.diff_goto_active_offset(7);
        press(&mut app, KeyCode::Char(']'), KeyModifiers::NONE);
        assert_eq!((app.hex_view.selection.start, app.hex_view.selection.end), (4, 7));

        // Open Modify Block dialog (Ctrl+K)
        press(&mut app, KeyCode::Char('k'), KeyModifiers::CONTROL);
        assert_eq!(app.state, UIState::DialogModifyBlock);
        app.hex_view.modify_dialog.op_index = 4; // XOR
        app.hex_view.modify_dialog.is_hex = true;
        app.hex_view.modify_dialog.operand_input = tui_input::Input::new("FF".to_string());
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.state, UIState::Normal);

        for ofs in 4..=7 {
            assert_eq!(
                app.diff_pane_snapshot(DiffPaneId::Bottom).unwrap().effective_byte(ofs),
                Some(b'Z' ^ 0xFF)
            );
        }

        // Ctrl+S opens Save File dialog; Enter saves BOTH Top and Bottom modifications
        press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
        assert_eq!(app.state, UIState::DialogSaveFile);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let disk_a = std::fs::read(&p1).expect("read a");
        let disk_b = std::fs::read(&p2).expect("read b");
        assert_eq!(&disk_a[0..4], &[0x90, 0x90, 0x90, 0x90]);
        assert_eq!(&disk_b[4..8], &[b'Z' ^ 0xFF; 4]);
    }

    #[test]
    fn diff_render_uses_active_theme_not_hardcoded_black() {
        let (p1, p2) = temp_pair(b"Hello World 0000", b"Hello_World 0000");
        let mut app = App::new();
        app.config.theme = crate::themes::get_default_gray();
        app.load_diff_files(p1.to_str().unwrap(), p2.to_str().unwrap(), 0, false)
            .expect("load diff");

        let mut terminal = Terminal::new(TestBackend::new(100, 24)).expect("terminal");
        terminal
            .draw(|f| {
                app.screen = f.area();
                crate::draw::draw(f, &mut app);
            })
            .expect("draw");

        let buf = terminal.backend().buffer();
        let gray_bg = app.config.theme.main.bg.unwrap();
        let diff_fg = app.config.theme.diff.fg.unwrap();

        let mut found_gray_bg = false;
        let mut found_diff_fg = false;
        for x in 0..100u16 {
            let cell = &buf[(x, 1)];
            if cell.bg == gray_bg {
                found_gray_bg = true;
            }
            if cell.fg == diff_fg {
                found_diff_fg = true;
            }
        }
        assert!(found_gray_bg, "diff view must use active theme background");
        assert!(found_diff_fg, "differing byte must use active theme diff foreground");
    }

    #[test]
    fn find_pattern_patches_color_block_and_wb_work_in_diff_mode() {
        let (p1, p2) = temp_pair(b"xxABCDyyyyABCDzz", b"1122334455667788");
        let mut app = App::new();
        app.config.backup = false;
        app.load_diff_files(p1.to_str().unwrap(), p2.to_str().unwrap(), 0, false)
            .expect("load diff");

        // Ctrl+B Find Pattern "ABCD" in Top pane
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(app.state, UIState::DialogFindPattern);
        app.hex_view.find_dialog.focus = crate::hex::edit_dialog::EditDialogFocus::Utf8;
        app.hex_view.find_dialog.input_utf8 = tui_input::Input::new("ABCD".to_string());
        app.hex_view.find_dialog.sync_from_focus(app.text_view.table);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.hex_view.search.matches, vec![2, 10]);
        assert_eq!(app.hex_view.offset, 2);
        // Close Find dialog (Find dialog stays open on Enter by design so Enter steps matches)
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(app.state, UIState::Normal);

        // Ctrl+F3 jumps to next pattern match (offset 10) while keeping Bottom synced
        press(&mut app, KeyCode::F(3), KeyModifiers::CONTROL);
        assert_eq!(app.hex_view.offset, 10);
        assert_eq!(app.diff_pane_snapshot(DiffPaneId::Bottom).unwrap().offset, 10);

        // Select 10..=13, color with Alt+M, and export with write_block_to_file
        press(&mut app, KeyCode::Char('['), KeyModifiers::NONE);
        app.diff_goto_active_offset(13);
        press(&mut app, KeyCode::Char(']'), KeyModifiers::NONE);

        let dump_path = p1.with_extension("blk");
        let written = app.write_block_to_file(&dump_path).expect("write block");
        assert_eq!(written, 4);
        assert_eq!(std::fs::read(&dump_path).expect("read block"), b"ABCD");
        let _ = std::fs::remove_file(&dump_path);

        press(&mut app, KeyCode::Char('m'), KeyModifiers::ALT);
        assert_eq!(app.hex_view.blocks.len(), 1);
        assert_eq!((app.hex_view.blocks[0].start, app.hex_view.blocks[0].end), (10, 13));

        // Ctrl+P opens Patches dialog cleanly
        press(&mut app, KeyCode::Char('p'), KeyModifiers::CONTROL);
        assert_eq!(app.state, UIState::DialogPatches);
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(app.state, UIState::Normal);
    }

    #[test]
    fn header_shows_diff_counter_and_unpadded_hex_offsets_with_long_path_truncation() {
        let a = vec![0x11u8; 0x320];
        let mut b = vec![0x11u8; 0x320];
        // 3 diff blocks: at 0x10..0x12, at 0x5A, and at 0x100..0x104
        b[0x10] = 0xAA;
        b[0x11] = 0xBB;
        b[0x5A] = 0xCC;
        b[0x100] = 0xDD;
        b[0x101] = 0xEE;

        let dir = std::env::temp_dir()
            .join("dezes_diff_tests")
            .join("very_long_nested_directory_name_for_truncation_verification_check");
        std::fs::create_dir_all(&dir).expect("long temp dir");
        let id = DIFF_SEQ.fetch_add(1, Ordering::Relaxed);
        let p1 = dir.join(format!("long_file_alpha_{id}.bin"));
        let p2 = dir.join(format!("long_file_beta_{id}.bin"));
        std::fs::write(&p1, &a).expect("write a");
        std::fs::write(&p2, &b).expect("write b");

        let mut app = App::new();
        app.load_diff_files(p1.to_str().unwrap(), p2.to_str().unwrap(), 0, false)
            .expect("load diff");

        // Initially at 0 -> Diff (0/3)
        assert_eq!(app.diff_counter(), (0, 3, false));

        // F3 -> 0x10 (Diff 1/3)
        press(&mut app, KeyCode::F(3), KeyModifiers::NONE);
        assert_eq!(app.diff_counter(), (1, 3, false));

        // F3 -> 0x5A (Diff 2/3)
        press(&mut app, KeyCode::F(3), KeyModifiers::NONE);
        assert_eq!(app.hex_view.offset, 0x5A);
        assert_eq!(app.diff_counter(), (2, 3, false));

        // Render into 80x24 terminal and inspect Top header bar (row 0)
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("terminal");
        terminal
            .draw(|f| {
                app.screen = f.area();
                crate::draw::draw(f, &mut app);
            })
            .expect("draw");
        let buf = terminal.backend().buffer();
        let top_row: String = (0..80u16).map(|x| buf[(x, 0)].symbol()).collect();
        assert!(
            top_row.contains("Diff (2/3)"),
            "top header must show Diff (2/3), got: '{}'",
            top_row
        );
        assert!(
            top_row.contains("5A/320"),
            "top header must show unpadded 5A/320 without leading zeros, got: '{}'",
            top_row
        );
        assert!(
            !top_row.contains("0000005A"),
            "top header must not show leading zeros, got: '{}'",
            top_row
        );
        assert!(
            top_row.contains(".."),
            "long path must be truncated on left with '..', got: '{}'",
            top_row
        );

        // Editing byte at 0x5A on Top to match Bottom (0xCC) reduces total diffs from 3 to 2
        crate::hex::edit::record_edit(&mut app, 0x5A, 0xCC);
        assert_eq!(app.diff_counter(), (1, 2, false));
    }

    #[test]
    fn ctrl_f9_opens_compare_dialog_and_enters_diff_preserving_edits() {
        let (p1, p2) = temp_pair(b"0123456789ABCDEF", b"0123XXXX89ABCDEF");
        let mut app = App::new();
        app.config.database = false;
        app.load_file(p1.to_str().unwrap(), 0, false).expect("load single");
        assert_eq!(app.editor_view, AppView::Hex);

        // Make a pending edit on file A and move cursor to offset 4
        crate::hex::edit::record_edit(&mut app, 0, 0xAA);
        app.goto(4);

        // Ctrl+F9 opens file dialog in Compare mode in p1's directory
        press(&mut app, KeyCode::F(9), KeyModifiers::CONTROL);
        assert_eq!(app.state, UIState::DialogFileDialog);
        assert_eq!(app.file_dialog.mode, crate::file_dialog::FileDialogMode::Compare);

        let target_name = p2.file_name().unwrap().to_string_lossy().to_string();
        let idx = app
            .file_dialog
            .items
            .iter()
            .position(|it| !it.is_dir && it.name == target_name)
            .expect("second file must appear in compare dialog dir");
        app.file_dialog.selected_index = idx;

        // Enter compares current file A (Top) with selected file B (Bottom)
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.state, UIState::Normal);
        assert_eq!(app.editor_view, AppView::Diff);

        let top = app.diff_pane_snapshot(DiffPaneId::Top).unwrap();
        let bot = app.diff_pane_snapshot(DiffPaneId::Bottom).unwrap();
        assert_eq!(top.file_info.name, p1.file_name().unwrap().to_string_lossy());
        assert_eq!(bot.file_info.name, p2.file_name().unwrap().to_string_lossy());
        assert_eq!(top.offset, 4);
        assert_eq!(bot.offset, 4);
        assert_eq!(top.effective_byte(0), Some(0xAA));
        assert!(top.is_dirty());
        assert!(!bot.is_dirty());
    }

    #[test]
    fn ctrl_brackets_close_top_or_bottom_pane_to_single_hex_view() {
        // Case 1: Ctrl+[ closes Top pane -> keeps Bottom file and its edits
        let (p1, p2) = temp_pair(b"AAAAAAAAAAAAAAAA", b"BBBBBBBBBBBBBBBB");
        let mut app = App::new();
        app.config.database = false;
        app.load_diff_files(p1.to_str().unwrap(), p2.to_str().unwrap(), 0, false)
            .expect("load diff");

        // Switch to Bottom and edit offset 2 to 0x77
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(app.diff_view.as_ref().unwrap().active_pane, DiffPaneId::Bottom);
        crate::hex::edit::record_edit(&mut app, 2, 0x77);
        app.diff_goto_active_offset(2);

        press(&mut app, KeyCode::Char('['), KeyModifiers::CONTROL);
        assert_eq!(app.editor_view, AppView::Hex);
        assert!(app.diff_view.is_none());
        assert_eq!(app.file_info.name, p2.file_name().unwrap().to_string_lossy());
        assert_eq!(app.read_u8(2), Some(0x77));
        assert_eq!(app.hex_view.offset, 2);

        // Case 2: Ctrl+] closes Bottom pane -> keeps Top file and its edits even when Bottom is active
        let (p3, p4) = temp_pair(b"CCCCCCCCCCCCCCCC", b"DDDDDDDDDDDDDDDD");
        app.load_diff_files(p3.to_str().unwrap(), p4.to_str().unwrap(), 0, false)
            .expect("load diff 2");

        // Edit Top offset 1 to 0x55
        crate::hex::edit::record_edit(&mut app, 1, 0x55);
        // Move focus to Bottom
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(app.diff_view.as_ref().unwrap().active_pane, DiffPaneId::Bottom);

        press(&mut app, KeyCode::Char(']'), KeyModifiers::CONTROL);
        assert_eq!(app.editor_view, AppView::Hex);
        assert!(app.diff_view.is_none());
        assert_eq!(app.file_info.name, p3.file_name().unwrap().to_string_lossy());
        assert_eq!(app.read_u8(1), Some(0x55));
    }
}
