use std::borrow::Cow;

use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::{
    app::App,
    diff::{DiffPaneId, PaneSnapshot},
    editor::{EditingTarget, UIState},
    hex::draw::{block_bg, filter_safe_grid_char, hex2},
};

/// Truncates `text` from the left with `".."` when its display width exceeds `max_width`.
fn truncate_path_left(text: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if text.width() <= max_width {
        return text.to_string();
    }
    if max_width <= 2 {
        return ".".repeat(max_width);
    }
    let budget = max_width - 2;
    let chars: Vec<char> = text.chars().collect();
    let mut acc = 0usize;
    let mut start_idx = chars.len();
    for i in (0..chars.len()).rev() {
        let w = chars[i].width().unwrap_or(1);
        if acc + w > budget {
            break;
        }
        acc += w;
        start_idx = i;
    }
    let tail: String = chars[start_idx..].iter().collect();
    format!("..{}", tail)
}

/// Renders the full dual-file split diff area (Top header + Top pane + Bottom header + Bottom pane).
pub fn draw_diff_view(app: &mut App, frame: &mut Frame, area: Rect) {
    if app.diff_view.is_none() {
        let msg = Paragraph::new("No diff files loaded.").style(app.config.theme.main);
        frame.render_widget(msg, area);
        return;
    }

    if area.height < 4 {
        return;
    }

    let usable_rows = area.height.saturating_sub(2);
    let top_rows = (usable_rows / 2).max(1);
    let bot_rows = (usable_rows - top_rows).max(1);
    let common_rows = top_rows.min(bot_rows) as usize;

    let v_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(top_rows),
            Constraint::Length(1),
            Constraint::Length(bot_rows),
        ])
        .split(area);

    if let Some(diff) = app.diff_view.as_mut() {
        diff.pane_rows = common_rows;
        diff.top_content_area = v_layout[1];
        diff.bottom_content_area = v_layout[3];
    }

    let bpl = app.config.hex_mode_bytes_per_line.max(1);
    let addr_col_width = app.get_addr_col_width();
    let enc1_table = app.text_view.table;
    let enc2_table = app.hex_view.enc2_table;
    let shift = app.diff_relative_shift();
    let diff_counts = app.diff_counter();

    let Some(top) = app.diff_pane_snapshot(DiffPaneId::Top) else {
        return;
    };
    let Some(bot) = app.diff_pane_snapshot(DiffPaneId::Bottom) else {
        return;
    };

    draw_pane_header(
        app,
        &top,
        DiffPaneId::Top,
        shift,
        Some(diff_counts),
        frame,
        v_layout[0],
        enc1_table,
        enc2_table,
    );
    draw_pane_content(
        app,
        &top,
        &bot,
        frame,
        v_layout[1],
        addr_col_width,
        bpl,
        common_rows,
        enc1_table,
        enc2_table,
    );
    draw_pane_header(
        app,
        &bot,
        DiffPaneId::Bottom,
        shift,
        None,
        frame,
        v_layout[2],
        enc1_table,
        enc2_table,
    );
    draw_pane_content(
        app,
        &bot,
        &top,
        frame,
        v_layout[3],
        addr_col_width,
        bpl,
        common_rows,
        enc1_table,
        enc2_table,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_pane_header(
    app: &App,
    pane: &PaneSnapshot<'_>,
    pane_id: DiffPaneId,
    shift: isize,
    diff_counts: Option<(usize, usize, bool)>,
    frame: &mut Frame,
    area: Rect,
    enc1_table: &'static encoding_rs::Encoding,
    enc2_table: Option<&'static encoding_rs::Encoding>,
) {
    let is_active = pane.is_active;
    let is_editing = app.state == UIState::HexEditing;
    let theme = &app.config.theme;

    let base_style = if is_active {
        theme.topbar.add_modifier(Modifier::BOLD)
    } else {
        let muted_fg = theme
            .dimmed
            .fg
            .unwrap_or_else(|| theme.topbar.fg.unwrap_or(Color::Gray));
        let bar_bg = theme.topbar.bg.unwrap_or(Color::Reset);
        Style::default().fg(muted_fg).bg(bar_bg)
    };

    frame.render_widget(Paragraph::new("").style(base_style), area);

    let mut right_parts = String::new();

    if pane_id == DiffPaneId::Bottom {
        if shift > 0 {
            right_parts.push_str(&format!(" Δ+{:X} ", shift));
        } else if shift < 0 {
            right_parts.push_str(&format!(" Δ-{:X} ", shift.unsigned_abs()));
        }
    }

    if !pane.search.matches.is_empty() {
        let idx = pane.search.match_index.map_or(0, |i| i + 1);
        right_parts.push_str(&format!(" ({}/{}) ", idx, pane.search.matches.len()));
    }

    if let Some((cur, total, truncated)) = diff_counts {
        if truncated {
            right_parts.push_str(&format!(" Diff ({}/{}+) ", cur, total));
        } else {
            right_parts.push_str(&format!(" Diff ({}/{}) ", cur, total));
        }
    }

    right_parts.push_str(&format!(" {:X}/{:X} ", pane.offset, pane.file_info.size));

    let badge_text = if is_active {
        let target_lbl = match app.hex_view.editing_target {
            EditingTarget::Hex => "HEX".to_string(),
            EditingTarget::Enc1 => enc1_table.name().to_string(),
            EditingTarget::Enc2 => enc2_table
                .map(|t| t.name())
                .unwrap_or(enc1_table.name())
                .to_string(),
        };
        if is_editing {
            format!(" EDIT:{} ", target_lbl)
        } else {
            format!(" {} ", target_lbl)
        }
    } else {
        String::new()
    };

    let badge_style = if is_editing {
        theme.editing
    } else {
        theme.highlight.add_modifier(Modifier::BOLD)
    };

    let right_width = (right_parts.width() + badge_text.width()) as u16;
    let left_avail = area.width.saturating_sub(right_width) as usize;

    let prefix = if is_active { "▶ " } else { "  " };
    let mut flags = String::new();
    if pane.is_dirty() {
        flags.push_str(" [*]");
    }
    if pane.file_info.is_running_locked {
        flags.push_str(" [RUN]");
    } else if pane.file_info.is_read_only {
        flags.push_str(" [RO]");
    }

    let path_budget = left_avail.saturating_sub(prefix.width() + flags.width() + 1);
    let display_path = truncate_path_left(&pane.file_info.path, path_budget);
    let left_text = format!("{}{}{}", prefix, display_path, flags);

    let mut spans = vec![Span::styled(left_text, base_style)];
    let used_left = spans[0].content.width();
    let pad = (area.width as usize).saturating_sub(used_left + right_width as usize);
    if pad > 0 {
        spans.push(Span::styled(" ".repeat(pad), base_style));
    }
    if !right_parts.is_empty() {
        spans.push(Span::styled(right_parts, base_style));
    }
    if !badge_text.is_empty() {
        spans.push(Span::styled(badge_text, badge_style));
    }

    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

#[allow(clippy::too_many_arguments)]
fn draw_pane_content(
    app: &App,
    pane: &PaneSnapshot<'_>,
    other: &PaneSnapshot<'_>,
    frame: &mut Frame,
    area: Rect,
    addr_col_width: usize,
    bpl: usize,
    visible_rows: usize,
    enc1_table: &'static encoding_rs::Encoding,
    enc2_table: Option<&'static encoding_rs::Encoding>,
) {
    let is_editing = app.state == UIState::HexEditing;
    let active_target = app.hex_view.editing_target;
    let theme = &app.config.theme;

    let bpl_u16 = (bpl as u16).min(u16::MAX / 3);
    let hex_width = (bpl_u16 * 3).saturating_sub(1);
    let enc1_name_len = (enc1_table.name().len() + 2) as u16;
    let enc1_width = bpl_u16.max(enc1_name_len);

    let sep_fg = theme.dimmed.fg.unwrap_or(Color::Gray);
    let main_bg = theme.main.bg.unwrap_or(Color::Reset);
    let sep_style = Style::default().fg(sep_fg).bg(main_bg);

    let sep_height = area.height as usize;
    let sep_str = "│\n".repeat(sep_height);

    let digits = addr_col_width.saturating_sub(2).max(8);

    if let Some(enc2) = enc2_table {
        let enc2_name_len = (enc2.name().len() + 2) as u16;
        let enc2_width = bpl_u16.max(enc2_name_len);

        let h_layout = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Length(addr_col_width as u16),
                Constraint::Length(1),
                Constraint::Length(hex_width),
                Constraint::Length(1),
                Constraint::Length(enc1_width),
                Constraint::Length(1),
                Constraint::Length(enc2_width),
                Constraint::Length(1),
                Constraint::Min(0),
            ])
            .split(area);

        render_offsets_col(pane, frame, h_layout[0], addr_col_width, digits, bpl, visible_rows, theme);
        frame.render_widget(Paragraph::new(sep_str.as_str()).style(sep_style), h_layout[1]);
        render_hex_col(
            app,
            pane,
            other,
            is_editing,
            active_target,
            frame,
            h_layout[2],
            bpl,
            visible_rows,
            sep_style,
        );
        frame.render_widget(Paragraph::new(sep_str.as_str()).style(sep_style), h_layout[3]);
        render_encoding_col(
            app,
            pane,
            other,
            is_editing,
            active_target,
            EditingTarget::Enc1,
            enc1_table,
            frame,
            h_layout[4],
            bpl,
            visible_rows,
        );
        frame.render_widget(Paragraph::new(sep_str.as_str()).style(sep_style), h_layout[5]);
        render_encoding_col(
            app,
            pane,
            other,
            is_editing,
            active_target,
            EditingTarget::Enc2,
            enc2,
            frame,
            h_layout[6],
            bpl,
            visible_rows,
        );
        frame.render_widget(Paragraph::new(sep_str.as_str()).style(sep_style), h_layout[7]);
    } else {
        let h_layout = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Length(addr_col_width as u16),
                Constraint::Length(1),
                Constraint::Length(hex_width),
                Constraint::Length(1),
                Constraint::Length(enc1_width),
                Constraint::Length(1),
                Constraint::Min(0),
            ])
            .split(area);

        render_offsets_col(pane, frame, h_layout[0], addr_col_width, digits, bpl, visible_rows, theme);
        frame.render_widget(Paragraph::new(sep_str.as_str()).style(sep_style), h_layout[1]);
        render_hex_col(
            app,
            pane,
            other,
            is_editing,
            active_target,
            frame,
            h_layout[2],
            bpl,
            visible_rows,
            sep_style,
        );
        frame.render_widget(Paragraph::new(sep_str.as_str()).style(sep_style), h_layout[3]);
        render_encoding_col(
            app,
            pane,
            other,
            is_editing,
            active_target,
            EditingTarget::Enc1,
            enc1_table,
            frame,
            h_layout[4],
            bpl,
            visible_rows,
        );
        frame.render_widget(Paragraph::new(sep_str.as_str()).style(sep_style), h_layout[5]);
    }
}

#[allow(clippy::too_many_arguments)]
fn render_offsets_col(
    pane: &PaneSnapshot<'_>,
    frame: &mut Frame,
    area: Rect,
    col_width: usize,
    digits: usize,
    bpl: usize,
    visible_rows: usize,
    theme: &crate::themes::Theme,
) {
    let mut lines: Vec<Line> = Vec::with_capacity(visible_rows);
    let len = pane.buffer_len();

    for row in 0..visible_rows {
        let row_ofs = pane.page_start.saturating_add(row * bpl);
        if row_ofs < len {
            let addr_str = format!("{:0w$X}", row_ofs, w = digits);
            let padded = format!("{:^w$}", addr_str, w = col_width);
            lines.push(Line::from(Span::styled(padded, theme.offsets)));
        } else {
            let blank = " ".repeat(col_width);
            lines.push(Line::from(Span::styled(blank, theme.offsets)));
        }
    }

    frame.render_widget(Paragraph::new(lines).style(theme.offsets), area);
}

#[allow(clippy::too_many_arguments)]
fn hex_byte_style(
    app: &App,
    pane: &PaneSnapshot<'_>,
    other: &PaneSnapshot<'_>,
    rel: usize,
    byte: u8,
    is_editing: bool,
    active_target: EditingTarget,
) -> Style {
    let theme = &app.config.theme;
    let main_style = theme.main;
    let ofs = pane.page_start.saturating_add(rel);
    let other_ofs = other.page_start.saturating_add(rel);
    let is_diff = other.effective_byte(other_ofs) != Some(byte);
    let is_changed = pane.changed_bytes.contains_key(&ofs);
    let is_cursor = ofs == pane.offset;
    let in_selection = pane.selection_active && pane.selection.contains(ofs);
    let in_match = pane.in_match(ofs);

    let mut style = if in_selection {
        theme.highlight
    } else if in_match {
        theme.byte_highlight
    } else if is_changed {
        theme.changed_bytes.add_modifier(Modifier::BOLD)
    } else if is_diff {
        theme.diff
    } else if (byte == 0 && app.config.dim_zeroes)
        || (!byte.is_ascii_graphic() && app.config.dim_control_chars)
    {
        theme.dimmed
    } else {
        main_style
    };

    if !in_selection && let Some(bg) = block_bg(pane.blocks, ofs) {
        style = style.bg(Color::from_u32(bg));
    }

    if pane.comments.contains_key(&ofs) && !in_selection && !in_match {
        let comment_style = theme.comment;
        let current_bg = style.bg;
        style = style.patch(comment_style);
        if let Some(bg) = block_bg(pane.blocks, ofs) {
            style = style.bg(Color::from_u32(bg));
        } else if comment_style.bg == main_style.bg
            && let Some(bg) = current_bg
        {
            style = style.bg(bg);
        }
    }

    if app.hex_view.highlights.contains(&byte) && !in_selection {
        style = theme.byte_highlight;
    }

    if is_cursor {
        if pane.is_active && active_target == EditingTarget::Hex {
            style = if is_editing {
                theme.editing
            } else {
                theme.highlight
            };
        } else {
            style = style.add_modifier(Modifier::UNDERLINED);
        }
    }

    style
}

#[allow(clippy::too_many_arguments)]
fn render_hex_col(
    app: &App,
    pane: &PaneSnapshot<'_>,
    other: &PaneSnapshot<'_>,
    is_editing: bool,
    active_target: EditingTarget,
    frame: &mut Frame,
    area: Rect,
    bpl: usize,
    visible_rows: usize,
    sep_style: Style,
) {
    let theme = &app.config.theme;
    let main_style = theme.main;
    let mut lines: Vec<Line> = Vec::with_capacity(visible_rows);

    for row in 0..visible_rows {
        let mut spans: Vec<Span> = Vec::with_capacity(bpl * 2 + 1);
        for col in 0..bpl {
            let rel = row * bpl + col;
            let ofs = pane.page_start.saturating_add(rel);

            let cur_style = if let Some(byte) = pane.effective_byte(ofs) {
                let st = hex_byte_style(app, pane, other, rel, byte, is_editing, active_target);
                let text: Cow<'static, str> = Cow::Borrowed(hex2(byte));
                spans.push(Span::styled(text, st));
                st
            } else {
                let st = if ofs == pane.offset && pane.is_active && active_target == EditingTarget::Hex {
                    if is_editing { theme.editing } else { theme.highlight }
                } else {
                    main_style
                };
                spans.push(Span::styled("  ", st));
                st
            };

            if col + 1 < bpl {
                if (col + 1).is_multiple_of(8) {
                    spans.push(Span::styled("│", sep_style));
                } else {
                    // Paint separator with continuous background when adjacent cells share
                    // the same non-main background (e.g. a selected block or colored block).
                    let paints_bg = cur_style.bg.is_some() && cur_style.bg != main_style.bg;
                    let space_style = if paints_bg
                        && let Some(next_byte) = pane.effective_byte(ofs + 1)
                    {
                        let next_style = hex_byte_style(
                            app,
                            pane,
                            other,
                            rel + 1,
                            next_byte,
                            is_editing,
                            active_target,
                        );
                        if next_style.bg == cur_style.bg {
                            cur_style
                        } else {
                            main_style
                        }
                    } else {
                        main_style
                    };
                    spans.push(Span::styled(" ", space_style));
                }
            }
        }
        lines.push(Line::from(spans));
    }

    frame.render_widget(Paragraph::new(lines).style(main_style), area);
}

#[allow(clippy::too_many_arguments)]
fn render_encoding_col(
    app: &App,
    pane: &PaneSnapshot<'_>,
    other: &PaneSnapshot<'_>,
    is_editing: bool,
    active_target: EditingTarget,
    col_target: EditingTarget,
    encoding: &'static encoding_rs::Encoding,
    frame: &mut Frame,
    area: Rect,
    bpl: usize,
    visible_rows: usize,
) {
    let theme = &app.config.theme;
    let main_style = theme.main;
    let non_graphic = app.config.hex_mode_non_graphic_char;
    let page_cap = visible_rows * bpl;

    let buf_len = pane.buffer_len();
    let page_bytes_len = buf_len.saturating_sub(pane.page_start).min(page_cap);

    if page_bytes_len == 0 {
        let blank_lines = vec![Line::from(""); visible_rows];
        frame.render_widget(Paragraph::new(blank_lines).style(main_style), area);
        return;
    }

    let mut page_bytes = vec![0u8; page_bytes_len];
    for (i, slot) in page_bytes.iter_mut().enumerate() {
        *slot = pane.effective_byte(pane.page_start + i).unwrap_or(0);
    }

    let is_utf16_le = encoding == encoding_rs::UTF_16LE;
    let is_utf16_be = encoding == encoding_rs::UTF_16BE;
    let is_utf16 = is_utf16_le || is_utf16_be;

    let mut char_cells: Vec<(char, usize, usize)> = vec![(non_graphic, 1, 1); page_bytes_len];

    let mut idx = 0usize;
    while idx < page_bytes_len {
        if char_cells[idx].1 == 0 {
            idx += 1;
            continue;
        }
        let row_limit = (((idx / bpl) + 1) * bpl).min(page_bytes_len);

        if is_utf16 {
            if idx + 2 <= row_limit {
                let code_unit = if is_utf16_le {
                    u16::from_le_bytes([page_bytes[idx], page_bytes[idx + 1]])
                } else {
                    u16::from_be_bytes([page_bytes[idx], page_bytes[idx + 1]])
                };
                if code_unit == 0 || (0xD800..=0xDFFF).contains(&code_unit) {
                    char_cells[idx] = (non_graphic, 1, 1);
                    if idx + 1 < row_limit {
                        char_cells[idx + 1] = (non_graphic, 1, 1);
                    }
                } else if let Some(c) = char::from_u32(code_unit as u32) {
                    let (cell_char, char_width) = filter_safe_grid_char(c, non_graphic);
                    char_cells[idx] = (cell_char, char_width, 2);
                    if idx + 1 < row_limit {
                        char_cells[idx + 1] = if char_width > 1 {
                            ('\0', 0, 0)
                        } else {
                            (' ', 1, 0)
                        };
                    }
                }
                idx += 2;
            } else {
                char_cells[idx] = (non_graphic, 1, 1);
                idx += 1;
            }
        } else {
            if page_bytes[idx] == 0x0A {
                char_cells[idx] = ('◙', 1, 1);
                idx += 1;
                continue;
            }

            let mut found = false;
            for len in 1..=4 {
                if idx + len > row_limit {
                    break;
                }
                let slice = &page_bytes[idx..idx + len];
                let (decoded_str, had_errors) = encoding.decode_without_bom_handling(slice);
                if !had_errors && decoded_str.chars().count() == 1 {
                    let c = decoded_str.chars().next().unwrap();
                    let (cell_char, char_width) = filter_safe_grid_char(c, non_graphic);
                    if cell_char != non_graphic || len == 1 {
                        char_cells[idx] = (cell_char, char_width, len);
                        for j in 1..len {
                            if idx + j < row_limit {
                                char_cells[idx + j] = if j < char_width {
                                    ('\0', 0, 0)
                                } else {
                                    (' ', 1, 0)
                                };
                            }
                        }
                        found = true;
                        idx += len;
                        break;
                    }
                }
            }
            if !found {
                char_cells[idx] = (non_graphic, 1, 1);
                idx += 1;
            }
        }
    }

    let mut lines: Vec<Line> = Vec::with_capacity(visible_rows);
    for row in 0..visible_rows {
        let row_start = row * bpl;
        if row_start >= page_bytes_len {
            lines.push(Line::from(""));
            continue;
        }
        let row_end = (row_start + bpl).min(page_bytes_len);
        let mut spans: Vec<Span> = Vec::with_capacity(bpl);
        let mut col_idx = row_start;

        while col_idx < row_end {
            let (cell_char, char_width, byte_len) = char_cells[col_idx];
            if char_width == 0 {
                col_idx += 1;
                continue;
            }

            let effective_len = byte_len.max(1);
            let ofs = pane.page_start.saturating_add(col_idx);
            let other_ofs = other.page_start.saturating_add(col_idx);

            let is_cursor_on_char = pane.offset >= ofs && pane.offset < ofs + effective_len;
            let is_in_selection = pane.selection_active
                && (0..effective_len).any(|k| pane.selection.contains(ofs + k));
            let is_matched = (0..effective_len).any(|k| pane.in_match(ofs + k));
            let is_changed = (0..effective_len).any(|k| pane.changed_bytes.contains_key(&(ofs + k)));
            let is_commented = (0..effective_len).any(|k| pane.comments.contains_key(&(ofs + k)));
            let is_diff = (0..effective_len).any(|k| {
                pane.effective_byte(ofs + k) != other.effective_byte(other_ofs + k)
            });

            let mut span_style = if is_in_selection {
                theme.highlight
            } else if is_changed {
                theme.changed_bytes.add_modifier(Modifier::BOLD)
            } else if is_matched {
                theme.byte_highlight
            } else if is_commented {
                main_style.patch(theme.comment)
            } else if is_diff {
                theme.diff
            } else if (page_bytes[col_idx] == 0 && app.config.dim_zeroes)
                || (cell_char == non_graphic && app.config.dim_control_chars)
            {
                theme.dimmed
            } else {
                main_style
            };

            if !is_in_selection && let Some(bg) = block_bg(pane.blocks, ofs) {
                span_style = span_style.bg(Color::from_u32(bg));
            }

            if is_cursor_on_char {
                if pane.is_active && active_target == col_target {
                    span_style = if is_editing {
                        theme.editing
                    } else {
                        theme.highlight
                    };
                } else {
                    span_style = span_style.add_modifier(Modifier::UNDERLINED);
                }
            }

            let (draw_char, step_len) = if col_idx + char_width > row_end {
                (non_graphic, 1)
            } else {
                (cell_char, char_width)
            };

            spans.push(Span::styled(draw_char.to_string(), span_style));
            col_idx += step_len;
        }

        lines.push(Line::from(spans));
    }

    frame.render_widget(Paragraph::new(lines).style(main_style), area);
}
